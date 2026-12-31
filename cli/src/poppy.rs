//! `poppy join` (experimental): reading a Company's `poppy.json`.
//!
//! The daemon (`native::poppy`) runs discovery after policy and domain checks,
//! then the browser steps and the authorizer, so the one-time code never
//! reaches the CLI process.

use std::net::{IpAddr, SocketAddr};

use futures_util::StreamExt;
use reqwest::{redirect::Policy, Client};
use serde_json::Value;
use url::Url;

use crate::native::flow::net::{is_link_local_or_metadata, is_non_public};
use crate::tls::TrustOptions;

const WELL_KNOWN: &str = "/.well-known/poppy.json";
/// Discovery documents are small, so a larger body is refused instead of read.
const BODY_LIMIT: usize = 2 * 1024 * 1024;

/// A failed join with a machine-readable code.
#[derive(Debug, PartialEq, Eq)]
pub struct JoinError {
    pub code: &'static str,
    pub message: String,
}

fn discovery_failed(message: impl Into<String>) -> JoinError {
    JoinError {
        code: "discovery_failed",
        message: message.into(),
    }
}

/// Where a Company publishes `poppy.json`, before any request is made.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub origin: String,
    pub host: String,
    /// The one URL discovery requests.
    pub well_known: String,
}

/// What discovery learned about a Company.
#[derive(Debug, PartialEq, Eq)]
pub struct Discovery {
    pub origin: String,
    pub endpoint: String,
    /// Whether discovery started on this machine, which admits plain HTTP to
    /// loopback hosts and non-public addresses for local testing.
    pub local: bool,
}

/// `host` plus `:port` when the port is explicit and not the scheme default.
fn host_with_port(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{}:{}", host, port),
        None => host,
    })
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct TestAddresses {
    public: Option<IpAddr>,
    rebound: Option<IpAddr>,
}

#[cfg(test)]
thread_local! {
    static TEST_ADDRESS_HOOKS: std::cell::Cell<TestAddresses> =
        const { std::cell::Cell::new(TestAddresses { public: None, rebound: None }) };
}

/// Scoped address overrides for current-thread Tokio tests and their spawned tasks.
#[cfg(test)]
pub(crate) struct PublicAddressForTest {
    previous: TestAddresses,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(test)]
impl PublicAddressForTest {
    pub(crate) fn set(ip: IpAddr) -> Self {
        let mut addresses = TEST_ADDRESS_HOOKS.get();
        addresses.public = Some(ip);
        Self::replace(addresses)
    }

    /// This address passes the URL precheck but remains blocked at egress.
    pub(crate) fn rebound(ip: IpAddr) -> Self {
        let mut addresses = TEST_ADDRESS_HOOKS.get();
        if addresses.public == Some(ip) {
            addresses.public = None;
        }
        addresses.rebound = Some(ip);
        Self::replace(addresses)
    }

    fn replace(addresses: TestAddresses) -> Self {
        Self {
            previous: TEST_ADDRESS_HOOKS.replace(addresses),
            _thread_bound: std::marker::PhantomData,
        }
    }
}

#[cfg(test)]
impl Drop for PublicAddressForTest {
    fn drop(&mut self) {
        TEST_ADDRESS_HOOKS.set(self.previous);
    }
}

#[cfg(test)]
fn public_for_test(ip: IpAddr) -> bool {
    let addresses = TEST_ADDRESS_HOOKS.get();
    addresses.public == Some(ip) || addresses.rebound == Some(ip)
}

#[cfg(not(test))]
fn public_for_test(_ip: IpAddr) -> bool {
    false
}

/// Whether a test marked this address as public but then rebound it, which the
/// egress check must treat as non-public again.
#[cfg(test)]
fn is_rebound_for_test(ip: IpAddr) -> bool {
    TEST_ADDRESS_HOOKS.get().rebound == Some(ip)
}

#[cfg(not(test))]
fn is_rebound_for_test(_ip: IpAddr) -> bool {
    false
}

fn non_public(ip: IpAddr) -> bool {
    is_non_public(ip) && !public_for_test(ip)
}

fn redacted(url: &Url) -> String {
    match host_with_port(url) {
        Some(host) => format!("{}://{}", url.scheme(), host),
        None => format!("a {} URL", url.scheme()),
    }
}

/// The scheme and host of `raw`, never its path or query, so a URL the page
/// carried the one-time code in is safe to report.
pub fn redacted_url(raw: &str) -> String {
    Url::parse(raw)
        .map(|url| redacted(&url))
        .unwrap_or_else(|_| "a URL".to_string())
}

fn host_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(_) => None,
    }
}

/// Whether `host` is a loopback name or address, so a local join may use plain
/// HTTP to it: `localhost`, any `*.localhost` name, or an address in
/// `127.0.0.0/8` or `::1`. An IPv6 bracket pair and a trailing dot are
/// stripped first.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".localhost") {
        return true;
    }
    lower
        .parse::<IpAddr>()
        .is_ok_and(|ip: IpAddr| ip.is_loopback())
}

/// HTTPS, or plain HTTP to a loopback host when the join started on this
/// machine, for local testing.
fn check_scheme(url: &Url, local: bool) -> Result<(), JoinError> {
    let loopback = url.host_str().is_some_and(is_loopback_host);
    let test_public = host_ip(url).is_some_and(public_for_test);
    match url.scheme() {
        "https" => Ok(()),
        "http" if (loopback && local) || test_public => Ok(()),
        _ => Err(discovery_failed(format!(
            "{} is not an HTTPS URL",
            redacted(url)
        ))),
    }
}

/// Whether discovery began at a target on this machine, whose hops are not
/// third-party requests.
fn started_locally(start: &Url) -> bool {
    match start.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => non_public(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => non_public(IpAddr::V6(ip)),
        None => false,
    }
}

/// A hop reaches public addresses only, unless discovery started locally, and
/// never a link-local or cloud metadata address.
fn admitted(ip: IpAddr, local: bool) -> bool {
    !is_link_local_or_metadata(ip) && (local || !non_public(ip))
}

fn check_address(host: &str, ip: IpAddr, local: bool) -> Result<(), JoinError> {
    if admitted(ip, local) {
        return Ok(());
    }
    let ip = ip.to_canonical();
    Err(discovery_failed(if is_link_local_or_metadata(ip) {
        format!(
            "{} resolves to the link-local or cloud metadata address {}",
            host, ip
        )
    } else {
        format!("{} resolves to the non-public address {}", host, ip)
    }))
}

/// Resolves `host` once, within `deadline`.
async fn resolve(
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
) -> Result<Vec<SocketAddr>, JoinError> {
    let lookup = tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, port)));
    let addrs: Vec<SocketAddr> = lookup
        .await
        .map_err(|_| discovery_failed(format!("Resolving {} timed out", host)))?
        .map_err(|e| discovery_failed(format!("Could not resolve {}: {}", host, e)))?
        .collect();
    if addrs.is_empty() {
        return Err(discovery_failed(format!(
            "{} did not resolve to any address",
            host
        )));
    }
    Ok(addrs)
}

/// A client for one hop, pinned to the addresses that were checked, so the
/// address that passed `check_address` is the address that is used.
async fn client_for(
    url: &Url,
    local: bool,
    trust: &TrustOptions,
    deadline: tokio::time::Instant,
) -> Result<Client, JoinError> {
    let host = url
        .host_str()
        .ok_or_else(|| discovery_failed(format!("{} has no host", url)))?;
    let mut builder = crate::tls::apply_to_reqwest(Client::builder(), trust)
        .map_err(discovery_failed)?
        .redirect(Policy::none());
    match url.host() {
        Some(url::Host::Ipv4(ip)) => check_address(host, IpAddr::V4(ip), local)?,
        Some(url::Host::Ipv6(ip)) => check_address(host, IpAddr::V6(ip), local)?,
        _ => {
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs = resolve(host, port, deadline).await?;
            for addr in &addrs {
                check_address(host, addr.ip(), local)?;
            }
            builder = builder.resolve_to_addrs(host, &addrs);
        }
    }
    builder
        .build()
        .map_err(|e| discovery_failed(format!("Failed to create HTTP client: {}", e)))
}

fn parse_endpoint(endpoint: &str) -> Result<Url, JoinError> {
    Url::parse(endpoint)
        .map_err(|e| discovery_failed(format!("Invalid browser_session_endpoint: {}", e)))
}

/// The endpoint is a page this browser loads, so it reaches only the addresses
/// a discovery hop may: public ones unless the join started locally, and never
/// link-local or cloud metadata.
async fn check_endpoint(
    url: &Url,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<(), JoinError> {
    check_scheme(url, local)?;
    let host = url
        .host_str()
        .ok_or_else(|| discovery_failed(format!("{} has no host", redacted(url))))?;
    match url.host() {
        Some(url::Host::Ipv4(ip)) => check_address(host, IpAddr::V4(ip), local),
        Some(url::Host::Ipv6(ip)) => check_address(host, IpAddr::V6(ip), local),
        _ => {
            let port = url.port_or_known_default().unwrap_or(443);
            for addr in resolve(host, port, deadline).await? {
                check_address(host, addr.ip(), local)?;
            }
            Ok(())
        }
    }
}

/// Reads a `/.well-known/poppy.json` response for the Company at `host`.
fn interpret(host: &str, status: u16, body: &str, local: bool) -> Result<String, JoinError> {
    if status == 404 || status == 410 {
        return Err(JoinError {
            code: "not_supported",
            message: format!("{} does not publish poppy.json", host),
        });
    }
    if status != 200 {
        return Err(discovery_failed(format!(
            "poppy.json returned status {}",
            status
        )));
    }
    let doc: Value =
        serde_json::from_str(body).map_err(|_| discovery_failed("poppy.json is not valid JSON"))?;
    let version = doc
        .get("protocol_version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let compatible = version.split_once('.').is_some_and(|(major, minor)| {
        major == "1" && !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
    });
    if !compatible {
        return Err(discovery_failed(format!(
            "Unsupported protocol_version '{}'",
            version
        )));
    }
    let domain = doc
        .pointer("/organization/domain")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !domain.eq_ignore_ascii_case(host) {
        return Err(discovery_failed(format!(
            "organization.domain '{}' does not match {}",
            domain, host
        )));
    }
    if doc.pointer("/web/disabled").and_then(Value::as_bool) == Some(true) {
        return Err(JoinError {
            code: "web_disabled",
            message: "The Company asks Personal Agents not to browse its website".to_string(),
        });
    }
    let endpoint = doc
        .pointer("/web/browser_session_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| JoinError {
            code: "no_browser_session_endpoint",
            message: "The Company does not list web.browser_session_endpoint".to_string(),
        })?;
    let url = parse_endpoint(endpoint)?;
    // A join that started on a public host gets an HTTPS endpoint, so a remote
    // document cannot name a plain-HTTP service on this machine.
    check_scheme(&url, local)?;
    Ok(endpoint.to_string())
}

/// Resolves the discovery URL for `raw_url` without touching the network.
pub fn target(raw_url: &str) -> Result<Target, JoinError> {
    let url = crate::read::normalize_url(raw_url).map_err(discovery_failed)?;
    check_scheme(&url, started_locally(&url))?;
    let host =
        host_with_port(&url).ok_or_else(|| discovery_failed(format!("{} has no host", raw_url)))?;
    let origin = format!("{}://{}", url.scheme(), host);
    let well_known = format!("{}{}", origin, WELL_KNOWN);
    Ok(Target {
        origin,
        host,
        well_known,
    })
}

/// Redirect statuses that carry a `Location` to follow.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Fetches the Company's `poppy.json`, following redirects one hop at a time.
///
/// `check` runs on every URL, the endpoint the document names included, before
/// that URL is requested or resolved, so a refused host is never looked up. The
/// address checks then run before any connection. A hop fetches only the
/// well-known path with no query, so a file uploaded elsewhere on a host cannot
/// speak for it. The document's `organization.domain` must match the host that
/// finally serves it, and the endpoint it names is held to the same address
/// rules as a hop, so a remote document cannot aim the browser at a service on
/// this machine. Everything stops at `deadline`.
pub async fn fetch(
    target: Target,
    deadline: tokio::time::Instant,
    trust: &TrustOptions,
    check: impl Fn(&Url) -> Result<(), JoinError>,
) -> Result<Discovery, JoinError> {
    let mut url = Url::parse(&target.well_known)
        .map_err(|e| discovery_failed(format!("Invalid discovery URL: {}", e)))?;
    let local = started_locally(&url);
    let mut seen: Vec<Url> = Vec::new();
    let (response, host, origin) = loop {
        check_scheme(&url, local)?;
        // Only the well-known path speaks for a host; an upload elsewhere on it must not.
        if url.path() != WELL_KNOWN || url.query().is_some() {
            return Err(discovery_failed(format!(
                "Discovery would request {}, not {}",
                url, WELL_KNOWN
            )));
        }
        check(&url)?;
        if seen.contains(&url) {
            return Err(discovery_failed(format!("Redirect loop at {}", url)));
        }
        seen.push(url.clone());
        let client = client_for(&url, local, trust, deadline).await?;
        let request = client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .send();
        let response = tokio::time::timeout_at(deadline, request)
            .await
            .map_err(|_| discovery_failed(format!("Request to {} timed out", url)))?
            .map_err(|e| discovery_failed(format!("Request to {} failed: {}", url, e)))?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok());
        if let (true, Some(location)) = (is_redirect(status), location) {
            url = url
                .join(location)
                .map_err(|e| discovery_failed(format!("Invalid redirect Location: {}", e)))?;
            continue;
        }
        let host =
            host_with_port(&url).ok_or_else(|| discovery_failed(format!("{} has no host", url)))?;
        let origin = format!("{}://{}", url.scheme(), host);
        break (response, host, origin);
    };
    let status = response.status().as_u16();
    if status == 404 || status == 410 {
        return Err(interpret(&host, status, "", local).unwrap_err());
    }
    let body = read_body(response, &url, deadline).await?;
    let endpoint = interpret(&host, status, &body, local)?;
    let endpoint_url = parse_endpoint(&endpoint)?;
    // The caller's guard runs before the address check resolves the name.
    check(&endpoint_url)?;
    check_endpoint(&endpoint_url, local, deadline).await?;
    Ok(Discovery {
        origin,
        endpoint,
        local,
    })
}

fn request_blocked(message: String) -> JoinError {
    JoinError {
        code: "request_blocked",
        message,
    }
}

/// Holds an HTTP request the browser makes during the join to the rules the
/// endpoint passed in discovery, before it is sent: HTTPS to public addresses
/// unless the join started locally, and never a link-local or cloud metadata
/// address. Schemes that make no HTTP request are not checked here.
pub async fn check_request(
    raw: &str,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<(), JoinError> {
    let url = Url::parse(raw).map_err(|e| {
        request_blocked(format!(
            "The join would request a URL that is not valid: {}",
            e
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    let shown = redacted(&url);
    check_endpoint(&url, local, deadline)
        .await
        .map_err(|e| request_blocked(format!("The join would request {}: {}", shown, e.message)))
}

/// Holds a WebSocket URL the browser attempts during the join to the same
/// address rules as an HTTP request: WSS to public addresses unless the join
/// started locally, and never a link-local or cloud metadata address.
pub async fn check_websocket_request(
    raw: &str,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<(), JoinError> {
    let mut url = Url::parse(raw).map_err(|e| {
        request_blocked(format!(
            "The join would open a WebSocket to a URL that is not valid: {}",
            e
        ))
    })?;
    let shown = redacted(&url);
    let http_scheme = match url.scheme() {
        "ws" | "http" => "http",
        "wss" | "https" => "https",
        _ => {
            return Err(request_blocked(format!(
                "The join would open a WebSocket to {}",
                shown
            )))
        }
    };
    url.set_scheme(http_scheme)
        .map_err(|_| request_blocked(format!("The join would open a WebSocket to {}", shown)))?;
    check_endpoint(&url, local, deadline).await.map_err(|e| {
        request_blocked(format!(
            "The join would open a WebSocket to {}: {}",
            shown, e.message
        ))
    })
}

#[cfg(test)]
fn browser_address_trusted_for_test() -> bool {
    TEST_ADDRESS_HOOKS.get().public.is_some()
}

#[cfg(not(test))]
fn browser_address_trusted_for_test() -> bool {
    false
}

pub fn check_address_space(space: &str, local: bool) -> Result<(), JoinError> {
    if local || browser_address_trusted_for_test() {
        return Ok(());
    }
    match space {
        "Loopback" | "Local" | "Private" => Err(request_blocked(format!(
            "The browser connected to a non-public address ({}) during the join",
            space
        ))),
        _ => Ok(()),
    }
}

/// Refuses an address the join must not open a socket to. Link-local and cloud
/// metadata addresses are refused even for a local join, and a join that did
/// not start locally also refuses every non-public address.
fn check_egress_address(host: &str, ip: IpAddr, local: bool) -> Result<(), JoinError> {
    let ip = ip.to_canonical();
    if is_link_local_or_metadata(ip) {
        return Err(request_blocked(format!(
            "{} resolves to the link-local or cloud metadata address {}",
            host, ip
        )));
    }
    if !local && is_non_public(ip) && !(public_for_test(ip) && !is_rebound_for_test(ip)) {
        return Err(request_blocked(format!(
            "{} resolves to the non-public address {}",
            host, ip
        )));
    }
    Ok(())
}

/// Resolves `host` once and validates every address it reaches, returning the
/// exact addresses to connect to. The caller connects to these addresses, so
/// the check and the connection cannot disagree, and a rebound name is refused
/// before any socket is opened.
pub async fn resolve_and_validate_egress_host(
    host: &str,
    port: u16,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<Vec<SocketAddr>, JoinError> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => resolve(bare, port, deadline).await?,
    };
    for addr in &addrs {
        check_egress_address(host, addr.ip(), local)?;
    }
    Ok(addrs)
}

/// Refuses a plain-HTTP egress URL unless the join may use it.
pub fn check_egress_scheme(url: &Url, local: bool) -> Result<(), JoinError> {
    check_scheme(url, local)
}

/// Refuses a connection whose address a public join must not reach. Returns the
/// address when it is link-local, cloud metadata, or non-public for a join that
/// did not start locally, and `None` when the address is allowed.
pub fn connected_address_refused(remote: &str, local: bool) -> Option<IpAddr> {
    if local || browser_address_trusted_for_test() {
        return None;
    }
    let ip = remote
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok()?
        .to_canonical();
    (is_link_local_or_metadata(ip) || non_public(ip)).then_some(ip)
}

/// Refuses a response the browser received from a link-local or cloud metadata
/// address. Other non-public addresses are not refused here, because a proxy
/// the browser uses can be on one.
pub fn check_connected_address(url: &str, remote: &str) -> Result<(), JoinError> {
    let Ok(ip) = remote
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    else {
        return Ok(());
    };
    if is_link_local_or_metadata(ip) {
        let shown = Url::parse(url)
            .map(|u| redacted(&u))
            .unwrap_or_else(|_| "a page".to_string());
        return Err(request_blocked(format!(
            "The browser connected to the link-local or cloud metadata address {} for {}",
            ip.to_canonical(),
            shown
        )));
    }
    Ok(())
}

/// Reads the document, refusing one larger than `BODY_LIMIT`.
async fn read_body(
    response: reqwest::Response,
    url: &Url,
    deadline: tokio::time::Instant,
) -> Result<String, JoinError> {
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let chunk = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| discovery_failed(format!("Reading {} timed out", url)))?;
        let Some(chunk) = chunk else {
            break;
        };
        let chunk =
            chunk.map_err(|e| discovery_failed(format!("Could not read {}: {}", url, e)))?;
        if bytes.len() + chunk.len() > BODY_LIMIT {
            return Err(discovery_failed(format!(
                "{} is larger than {} bytes",
                url, BODY_LIMIT
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

#[cfg(test)]
mod tests;
