//! Proxy routing for remote CDP WebSocket connections.
//!
//! A `--cdp` endpoint or a provider-issued `wss://` URL can be reachable only
//! through the outbound HTTP proxy the environment names. The WebSocket
//! handshake dials the endpoint itself, so such an endpoint fails name
//! resolution even when the provider API answered through the proxy. This
//! module selects the proxy for one endpoint from `HTTP_PROXY`, `HTTPS_PROXY`
//! and `ALL_PROXY`, honors `NO_PROXY`, and dials the endpoint through an HTTP
//! CONNECT tunnel. TLS verification and the WebSocket handshake then run over
//! that tunnel exactly as on a direct connection.
//!
//! Loopback endpoints are never proxied, which keeps a directly launched
//! browser working when a sandbox exports a proxy without `NO_PROXY`. A proxy
//! setting this module cannot tunnel through is an error rather than a silent
//! direct connection, so a request never leaves outside the proxy the user
//! configured.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::{Request, Uri};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::Connector;
use url::Url;

/// The stream a connected CDP WebSocket holds, over TLS for `wss://`.
pub(crate) type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// How long the proxy has to accept the TCP connection, take the CONNECT
/// request, and answer it. A proxy that stalls mid-response cannot hang a
/// command for the life of the process.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A CONNECT response is a status line and a few headers. A peer that sends
/// more than this is not speaking HTTP, so stop reading instead of buffering
/// an unbounded reply.
const MAX_RESPONSE_HEAD_BYTES: usize = 16 * 1024;

/// Marks a message as a routing failure, meaning the proxy setting itself
/// cannot carry the connection. Protocol detection stops on one instead of
/// probing another protocol, which would leave the configured proxy.
const ROUTING_ERROR_PREFIX: &str = "CDP proxy routing failed: ";

/// Whether `message` is a routing failure from this module.
pub(crate) fn is_routing_error(message: &str) -> bool {
    message.contains(ROUTING_ERROR_PREFIX)
}

/// Prefix a message as a routing failure. The message never carries a proxy
/// value, so credentials cannot reach an error report.
pub(crate) fn routing_error(message: impl std::fmt::Display) -> String {
    format!("{ROUTING_ERROR_PREFIX}{message}")
}

/// One proxy variable as the environment holds it. A variable that is set but
/// not valid UTF-8 stays distinct from an unset one: it cannot name a proxy,
/// and the connection must not be sent direct instead.
pub(crate) enum EnvValue {
    Unset,
    Value(String),
    NotUtf8,
}

/// Reads the proxy variables, so the process environment and a test map share
/// one resolver.
pub(crate) trait ProxyEnv {
    fn get(&self, name: &str) -> EnvValue;
}

impl<F: Fn(&str) -> Option<String>> ProxyEnv for F {
    fn get(&self, name: &str) -> EnvValue {
        match self(name) {
            Some(value) => EnvValue::Value(value),
            None => EnvValue::Unset,
        }
    }
}

/// The process environment. `var_os` keeps a set-but-non-UTF-8 variable
/// visible, where `var` would report it unset and send the request direct.
pub(crate) struct ProcessEnv;

impl ProxyEnv for ProcessEnv {
    fn get(&self, name: &str) -> EnvValue {
        match std::env::var_os(name) {
            None => EnvValue::Unset,
            Some(value) => match value.into_string() {
                Ok(value) => EnvValue::Value(value),
                Err(_) => EnvValue::NotUtf8,
            },
        }
    }
}

/// A proxy selected for one WebSocket endpoint.
pub(crate) struct ProxyTunnel {
    /// The proxy as configured, credentials included. They are used for the
    /// `Proxy-Authorization` header only and never reach an error message.
    proxy: Url,
    /// The `host:port` of the endpoint, as written into the CONNECT request.
    authority: String,
}

impl ProxyTunnel {
    /// Open a TCP connection to the proxy and ask it to tunnel to the endpoint.
    /// The returned stream carries the raw tunnel, so the caller can run TLS
    /// and the WebSocket handshake over it.
    pub(crate) async fn open(&self) -> Result<TcpStream, String> {
        if !authority_is_safe(&self.authority) {
            return Err(
                "CDP proxy tunnel target carries characters a CONNECT request cannot".to_string(),
            );
        }
        let host = host_without_brackets(&self.proxy)
            .ok_or_else(|| format!("CDP proxy {} has no host", self.endpoint()))?;
        let port = self.proxy.port_or_known_default().unwrap_or(80);
        let exchange = async {
            let mut stream = dial(&host, port).await.map_err(|error| {
                format!("CDP proxy {} is unreachable: {}", self.endpoint(), error)
            })?;
            stream
                .write_all(self.connect_request().as_bytes())
                .await
                .map_err(|error| {
                    format!(
                        "CDP proxy {} closed before the CONNECT request: {}",
                        self.endpoint(),
                        error
                    )
                })?;
            let head = read_response_head(&mut stream, &self.endpoint()).await?;
            let response = ProxyResponse::parse(&head);
            if response.is_success() {
                return Ok(stream);
            }
            if response.code == Some(407) {
                return Err(format!(
                    "CDP proxy {} requires authentication",
                    self.endpoint()
                ));
            }
            Err(format!(
                "CDP proxy {} refused the tunnel: {}",
                self.endpoint(),
                response.describe()
            ))
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, exchange).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "CDP proxy {} did not answer CONNECT within {} seconds",
                self.endpoint(),
                CONNECT_TIMEOUT.as_secs()
            )),
        }
    }

    fn connect_request(&self) -> String {
        let mut request = format!(
            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n",
            authority = self.authority
        );
        if let Some(authorization) = self.authorization() {
            request.push_str("Proxy-Authorization: ");
            request.push_str(&authorization);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        request
    }

    /// The `Basic` credential for the proxy, when its URL carries one. The
    /// value is built per request and never logged.
    fn authorization(&self) -> Option<String> {
        if self.proxy.username().is_empty() && self.proxy.password().is_none() {
            return None;
        }
        let user = decode_credential(self.proxy.username());
        let password = self
            .proxy
            .password()
            .map(decode_credential)
            .unwrap_or_default();
        use base64::Engine as _;
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Some(format!("Basic {token}"))
    }

    /// The proxy without its credentials, for error messages.
    fn endpoint(&self) -> String {
        let scheme = self.proxy.scheme();
        let Some(host) = host_without_brackets(&self.proxy) else {
            return scheme.to_string();
        };
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        match self.proxy.port() {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        }
    }
}

/// The host of `url` with no IPv6 brackets. `Url::host_str` keeps the brackets
/// `Url` needs, while a DNS lookup and a `SocketAddr` want the bare literal, so
/// both the dial and the error text start from this form.
fn host_without_brackets(url: &Url) -> Option<String> {
    match url.host()? {
        url::Host::Domain(name) => Some(name.to_string()),
        url::Host::Ipv4(address) => Some(address.to_string()),
        url::Host::Ipv6(address) => Some(address.to_string()),
    }
}

/// Open a TCP connection to `host:port`. A host without brackets that parses as
/// an address is dialled as that address, so an IPv6 literal such as `::1`
/// never reaches a name lookup.
async fn dial(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let stream = match host.parse::<IpAddr>() {
        Ok(address) => TcpStream::connect(SocketAddr::new(address, port)).await?,
        Err(_) => TcpStream::connect((host, port)).await?,
    };
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// The proxy that applies to `target`, if one does. `Ok(None)` means connect
/// directly: the endpoint is loopback, `NO_PROXY` covers it, or no proxy
/// variable is set for its scheme.
pub(crate) fn tunnel_for<E: ProxyEnv + ?Sized>(
    target: &Url,
    env: &E,
) -> Result<Option<ProxyTunnel>, String> {
    tunnel_decision(target, env).map_err(routing_error)
}

/// [`tunnel_for`] before its errors are marked as routing failures.
fn tunnel_decision<E: ProxyEnv + ?Sized>(
    target: &Url,
    env: &E,
) -> Result<Option<ProxyTunnel>, String> {
    let Some((host, port)) = target_endpoint(target) else {
        return Ok(None);
    };
    if is_loopback(&host) {
        return Ok(None);
    }
    if bypassed(&host, port, env)? {
        return Ok(None);
    }
    let Some((source, raw)) = proxy_setting(target.scheme(), env)? else {
        return Ok(None);
    };
    let proxy = parse_proxy_url(&raw, source)?;
    ensure_tunnelable(&proxy, source, &host)?;
    Ok(Some(ProxyTunnel {
        proxy,
        authority: authority(&host, port),
    }))
}

/// Whether a connection to the CDP endpoint `input` goes through a proxy. A
/// proxy setting this module rejects counts too, since the endpoint must not be
/// dialled directly either way. Callers use this to skip a direct TCP probe,
/// which would both leave the proxy and stall the connect it is waiting for.
pub(crate) fn applies_to(input: &str) -> bool {
    applies_to_with(input, &ProcessEnv)
}

/// `applies_to`, reading the proxy variables from `env` instead of the process.
pub(crate) fn applies_to_with<E: ProxyEnv + ?Sized>(input: &str, env: &E) -> bool {
    let Ok(url) = Url::parse(input) else {
        return false;
    };
    let Some(target) = as_websocket_url(&url) else {
        return false;
    };
    !matches!(tunnel_for(&target, env), Ok(None))
}

/// The proxy an HTTP request to `url` must use. Discovery and the WebSocket
/// attach must route identically, so the request client asks here instead of
/// reading the proxy variables itself. `Ok(None)` means connect directly.
pub(crate) fn http_proxy<E: ProxyEnv + ?Sized>(url: &Url, env: &E) -> Result<Option<Url>, String> {
    let Some(target) = as_websocket_url(url) else {
        return Ok(None);
    };
    Ok(tunnel_for(&target, env)?.map(|tunnel| tunnel.proxy))
}

/// Route a request client through the proxy this module selects for `url`.
/// Callers keep their TLS and redirect settings; the routing decision stays in
/// one place, so an HTTP request and the WebSocket attach that follows it never
/// diverge.
pub(crate) fn route_through_proxy<E: ProxyEnv + ?Sized>(
    builder: reqwest::ClientBuilder,
    url: &Url,
    env: &E,
) -> Result<reqwest::ClientBuilder, String> {
    let builder = builder.no_proxy();
    match http_proxy(url, env)? {
        Some(proxy) => Ok(builder.proxy(
            reqwest::Proxy::all(proxy.as_str())
                .map_err(|error| routing_error(format!("invalid proxy URL: {error}")))?,
        )),
        None => Ok(builder),
    }
}

/// The WebSocket URL a CDP URL stands for. Discovery probes an `http` endpoint
/// over `ws` and an `https` endpoint over `wss`, so routing a discovery request
/// uses the same scheme decision as the attach that follows it.
fn as_websocket_url(url: &Url) -> Option<Url> {
    let mut url = url.clone();
    match url.scheme() {
        "ws" | "wss" => Some(url),
        "http" => {
            url.set_scheme("ws").ok()?;
            Some(url)
        }
        "https" => {
            url.set_scheme("wss").ok()?;
            Some(url)
        }
        _ => None,
    }
}

/// Why a proxied WebSocket connect failed. Routing errors come from the proxy
/// decision or the tunnel before the handshake; a handshake error stays typed
/// so callers keep their HTTP status and TLS classification.
#[derive(Debug)]
pub(crate) enum ConnectError {
    Routing(String),
    Handshake(Box<tokio_tungstenite::tungstenite::Error>),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Routing(message) => f.write_str(message),
            Self::Handshake(error) => write!(f, "{error}"),
        }
    }
}

/// Open `request` as a WebSocket, through the proxy the environment names.
pub(crate) async fn connect(
    request: Request<()>,
    ws_config: Option<WebSocketConfig>,
    connector: Option<Connector>,
) -> Result<WsStream, ConnectError> {
    connect_with(request, ws_config, connector, &ProcessEnv).await
}

/// `connect`, reading the proxy variables from `env` instead of the process.
pub(crate) async fn connect_with<E: ProxyEnv + ?Sized>(
    request: Request<()>,
    ws_config: Option<WebSocketConfig>,
    connector: Option<Connector>,
    env: &E,
) -> Result<WsStream, ConnectError> {
    let target = Url::parse(&request.uri().to_string())
        .map_err(|error| ConnectError::Routing(format!("Invalid WebSocket URL: {error}")))?;
    let Some(tunnel) = tunnel_for(&target, env).map_err(ConnectError::Routing)? else {
        return tokio_tungstenite::connect_async_tls_with_config(
            request, ws_config, false, connector,
        )
        .await
        .map(|(stream, _)| stream)
        .map_err(|error| ConnectError::Handshake(Box::new(error)));
    };
    let stream = tunnel.open().await.map_err(ConnectError::Routing)?;
    tokio_tungstenite::client_async_tls_with_config(request, stream, ws_config, connector)
        .await
        .map(|(stream, _)| stream)
        .map_err(|error| ConnectError::Handshake(Box::new(error)))
}

/// The endpoint's host and port. `port_or_known_default` knows the `ws` and
/// `wss` defaults, and the host arrives without IPv6 brackets.
fn target_endpoint(target: &Url) -> Option<(String, u16)> {
    if !matches!(target.scheme(), "ws" | "wss") {
        return None;
    }
    let host = match target.host()? {
        url::Host::Domain(name) => name.to_string(),
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Ipv6(address) => address.to_string(),
    };
    Some((host, target.port_or_known_default()?))
}

/// `host:port`, with brackets around an IPv6 literal as HTTP requires.
fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Whether an authority can sit in a CONNECT request line and `Host` header
/// unchanged. Only printable, non-space ASCII may, so a host can never add a
/// header or end the request line early.
fn authority_is_safe(authority: &str) -> bool {
    !authority.is_empty() && authority.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Whether `host` names this machine. Chrome bypasses these names implicitly,
/// so a locally launched browser keeps working with a proxy in the
/// environment. A trailing DNS root dot and an IPv4-mapped IPv6 literal name
/// the same loopback address, so both are canonicalized first.
fn is_loopback(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    match lower.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => address.is_loopback(),
        Ok(IpAddr::V6(address)) => {
            address.is_loopback()
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
        Err(_) => false,
    }
}

/// Whether `NO_PROXY` sends this endpoint direct. `NO_PROXY` wins over
/// `no_proxy`, as in curl and reqwest.
fn bypassed<E: ProxyEnv + ?Sized>(host: &str, port: u16, env: &E) -> Result<bool, String> {
    let raw = match env.get("NO_PROXY") {
        EnvValue::Unset => env.get("no_proxy"),
        value => value,
    };
    let raw = match raw {
        EnvValue::Unset => return Ok(false),
        EnvValue::NotUtf8 => return Err(not_utf8_error("NO_PROXY")),
        EnvValue::Value(raw) => raw,
    };
    Ok(raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| pattern_matches(entry, host, port)))
}

/// A proxy variable this process cannot read must fail closed rather than look
/// unset, which would connect around the proxy the user configured.
fn not_utf8_error(name: &str) -> String {
    format!("{name} is set but is not valid UTF-8; unset it or use an http:// proxy URL")
}

/// One `NO_PROXY` entry. `*` matches every host, an address or CIDR matches
/// addresses, and any other entry matches that domain and its subdomains. An
/// entry may end in `:port` to cover one port. Matching ignores case.
fn pattern_matches(pattern: &str, host: &str, port: u16) -> bool {
    if pattern == "*" {
        return true;
    }
    let Some((pattern, pattern_port)) = split_pattern_port(pattern) else {
        return false;
    };
    if pattern_port.is_some_and(|pattern_port| pattern_port != port) {
        return false;
    }
    if let Some((network, bits)) = split_cidr(pattern) {
        return host
            .parse::<IpAddr>()
            .is_ok_and(|address| in_network(address, network, bits));
    }
    if let Ok(address) = pattern.parse::<IpAddr>() {
        return host.parse::<IpAddr>().is_ok_and(|target| target == address);
    }
    let domain = pattern
        .strip_prefix("*.")
        .unwrap_or(pattern)
        .trim_matches('.');
    if domain.is_empty() {
        return false;
    }
    let domain = domain.to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Split a trailing `:port` from an entry, leaving IPv6 literals intact. A
/// bracketed entry must hold a valid IPv6 literal and then either nothing or a
/// valid `:port`; a malformed entry is rejected instead of matching a broader
/// host than it names.
fn split_pattern_port(pattern: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = pattern.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if pattern.contains(['[', ']']) {
        return None;
    }
    if pattern.matches(':').count() == 1 {
        if let Some((host, port)) = pattern.rsplit_once(':') {
            if let Ok(port) = port.parse() {
                return Some((host, Some(port)));
            }
        }
    }
    Some((pattern, None))
}

fn split_cidr(pattern: &str) -> Option<(IpAddr, u8)> {
    let (address, bits) = pattern.split_once('/')?;
    let address = address.parse::<IpAddr>().ok()?;
    let bits = bits.parse::<u8>().ok()?;
    let width = if address.is_ipv4() { 32 } else { 128 };
    (bits <= width).then_some((address, bits))
}

fn in_network(target: IpAddr, network: IpAddr, bits: u8) -> bool {
    match (target, network) {
        (IpAddr::V4(target), IpAddr::V4(network)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            (u32::from(target) & mask) == (u32::from(network) & mask)
        }
        (IpAddr::V6(target), IpAddr::V6(network)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            (u128::from(target) & mask) == (u128::from(network) & mask)
        }
        _ => false,
    }
}

/// The proxy variable for a WebSocket scheme, and its value. `ALL_PROXY`
/// covers a scheme with no variable of its own.
fn proxy_setting<E: ProxyEnv + ?Sized>(
    scheme: &str,
    env: &E,
) -> Result<Option<(&'static str, String)>, String> {
    // httpoxy: a CGI request can set HTTP_PROXY, so no proxy variable is
    // trusted there.
    if !matches!(env.get("REQUEST_METHOD"), EnvValue::Unset) {
        return Ok(None);
    }
    let names: [&'static str; 4] = if scheme.eq_ignore_ascii_case("wss") {
        ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for name in names {
        if let Some(value) = read_var(env, name)? {
            return Ok(Some((name, value)));
        }
    }
    Ok(None)
}

fn read_var<E: ProxyEnv + ?Sized>(env: &E, name: &str) -> Result<Option<String>, String> {
    match env.get(name) {
        EnvValue::Unset => Ok(None),
        EnvValue::NotUtf8 => Err(not_utf8_error(name)),
        EnvValue::Value(value) => {
            let value = value.trim().to_string();
            Ok((!value.is_empty()).then_some(value))
        }
    }
}

/// Parse a proxy variable, naming the variable rather than its value in an
/// error so an embedded credential stays out of the message.
fn parse_proxy_url(raw: &str, source: &str) -> Result<Url, String> {
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let proxy = Url::parse(&candidate)
        .map_err(|error| format!("invalid proxy URL in {source}: {error}"))?;
    ensure_http_proxy_uri(&proxy, source)?;
    Ok(proxy)
}

/// reqwest hands the proxy URL to hyper, which re-parses it as an `http::Uri`
/// and silently drops a proxy it cannot parse, sending the request direct.
/// `url::Url` accepts a few values `http::Uri` does not, so reject them here
/// and name the variable instead of its value.
fn ensure_http_proxy_uri(proxy: &Url, source: &str) -> Result<(), String> {
    match proxy.as_str().parse::<Uri>() {
        Ok(uri) if uri.authority().is_some() => Ok(()),
        _ => Err(format!(
            "the proxy in {source} cannot be parsed as an HTTP proxy URI; use an http:// proxy"
        )),
    }
}

/// Reject a proxy this module cannot tunnel through. Connecting directly
/// instead would send a request outside the proxy the user configured.
fn ensure_tunnelable(proxy: &Url, source: &str, host: &str) -> Result<(), String> {
    match proxy.scheme() {
        "http" if proxy.host_str().is_some() => Ok(()),
        "http" => Err(format!("the proxy in {source} has no host")),
        "https" => Err(format!(
            "{source} names an https:// proxy, which cannot tunnel a CDP connection; use an http:// proxy"
        )),
        "socks5" | "socks5h" | "socks4" | "socks4a" | "socks" => Err(format!(
            "{source} names a SOCKS proxy, which cannot tunnel a CDP connection; use an http:// proxy or add {host} to NO_PROXY"
        )),
        other => Err(format!(
            "{source} names an unsupported proxy scheme '{other}'; use an http:// proxy or add {host} to NO_PROXY"
        )),
    }
}

/// Read up to the end of the CONNECT response head.
async fn read_response_head(stream: &mut TcpStream, endpoint: &str) -> Result<String, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| format!("CDP proxy {endpoint} did not answer CONNECT: {error}"))?;
        if read == 0 {
            return Err(format!(
                "CDP proxy {endpoint} closed the connection before answering CONNECT"
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = head_end(&buffer) {
            return Ok(String::from_utf8_lossy(&buffer[..end]).into_owned());
        }
        if buffer.len() > MAX_RESPONSE_HEAD_BYTES {
            return Err(format!(
                "CDP proxy {endpoint} sent over {MAX_RESPONSE_HEAD_BYTES} bytes for its CONNECT response"
            ));
        }
    }
}

fn head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|start| start + 4)
        .or_else(|| {
            buffer
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|start| start + 2)
        })
}

/// The status of a CONNECT response. The proxy controls everything after the
/// numeric code, so the reason phrase is dropped instead of reported: it could
/// carry credentials or terminal escape sequences into an error message.
struct ProxyResponse {
    code: Option<u16>,
}

impl ProxyResponse {
    fn parse(head: &str) -> Self {
        let line = head.lines().next().unwrap_or_default().trim();
        let mut parts = line.split(' ');
        let version = parts.next().unwrap_or_default();
        let code = parts
            .next()
            .filter(|_| version.starts_with("HTTP/"))
            .and_then(|code| code.parse().ok());
        Self { code }
    }

    fn is_success(&self) -> bool {
        matches!(self.code, Some(200..=299))
    }

    /// The validated numeric status, never the proxy's own wording.
    fn describe(&self) -> String {
        match self.code {
            Some(407) => "407 Proxy Authentication Required".to_string(),
            Some(code) => format!("HTTP {code}"),
            None => "malformed response".to_string(),
        }
    }
}

/// Decode percent escapes in proxy credentials once, keeping the raw value
/// when the escapes do not decode.
fn decode_credential(credential: &str) -> String {
    urlencoding::decode(credential)
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| credential.to_string())
}

#[cfg(test)]
mod tests;
