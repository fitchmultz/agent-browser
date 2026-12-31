//! Parses endpoints and probes CDP, WebDriver, and BiDi without changing the browser.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::MaybeTlsStream;
use url::Url;

use super::bidi::client::BidiClient;
use super::browser::{BrowserManager, PreparedCdp};
use super::cdp::client::CdpClient;
use crate::tls::TrustOptions;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MESSAGE_SIZE: usize = 256 * 1024 * 1024;
const MAX_PROBE_BODY: usize = 2 * 1024 * 1024;
const PORT_WAIT: Duration = Duration::from_secs(2);
const PORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Whether `url` points at the local loopback interface, where ambient HTTP
/// proxies must not intercept unauthenticated browser-driver control traffic.
pub(crate) fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost")
                || host.to_ascii_lowercase().ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// WebSocket limits for every remote browser dial, so a peer cannot exhaust
/// daemon memory with an unbounded payload.
pub(crate) fn websocket_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE_SIZE),
        max_frame_size: Some(MAX_MESSAGE_SIZE),
        ..Default::default()
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A parsed connection target with endpoint-scoped headers and TLS trust.
///
/// Its label deliberately omits userinfo and query strings.
pub struct Endpoint {
    url: Url,
    headers: Vec<(String, String)>,
    trust: TrustOptions,
    explicit_port: bool,
}

impl Endpoint {
    /// Parses a port, an `http(s)://` URL, or a `ws(s)://` URL and keeps its
    /// path, query, IPv6 authority, and scheme.
    pub fn parse(
        target: &str,
        headers: Vec<(String, String)>,
        trust: TrustOptions,
    ) -> Result<Self, String> {
        let target = target.trim();
        if target.is_empty() {
            return Err("Invalid endpoint. Provide a port number or a URL.".to_string());
        }

        let (normalized, explicit_port) = if let Ok(port) = target.parse::<u16>() {
            if port == 0 {
                return Err("Invalid endpoint port 0".to_string());
            }
            (format!("http://127.0.0.1:{port}/"), true)
        } else {
            (target.to_string(), authority_has_port(target))
        };

        let url = Url::parse(&normalized)
            .map_err(|_| "Invalid endpoint. Provide a port number or a URL.".to_string())?;

        if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
            return Err(format!(
                "Unsupported endpoint scheme '{}'. Use http(s) or ws(s).",
                url.scheme()
            ));
        }
        if url.fragment().is_some() {
            return Err("Endpoint URLs cannot contain a fragment".to_string());
        }
        if url.host().is_none() {
            return Err("Endpoint URL has no host".to_string());
        }
        if url.port() == Some(0) {
            return Err("Invalid endpoint port 0".to_string());
        }

        for (name, value) in &headers {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with(':')
                || lower.starts_with("sec-websocket-")
                || matches!(
                    lower.as_str(),
                    "content-length"
                        | "transfer-encoding"
                        | "connection"
                        | "upgrade"
                        | "proxy-connection"
                        | "keep-alive"
                        | "te"
                        | "trailer"
                )
            {
                return Err(format!("Endpoint header {name} is reserved"));
            }
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("Invalid endpoint header name: {name}"))?;
            HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| format!("Invalid endpoint header value for {name}"))?;
        }

        Ok(Self {
            url,
            headers,
            trust,
            explicit_port,
        })
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    pub fn trust(&self) -> &TrustOptions {
        &self.trust
    }

    /// Returns `scheme://host:port` without userinfo, path, or query.
    pub fn label(&self) -> String {
        match (self.url.host_str(), self.url.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{}://{}:{}", self.url.scheme(), host, port),
            _ => "endpoint".to_string(),
        }
    }

    /// Returns the endpoint headers only for the exact same origin.
    pub fn headers_for(&self, target: &Url) -> &[(String, String)] {
        if target.origin() == self.url.origin() {
            &self.headers
        } else {
            &[]
        }
    }

    /// Builds the WebSocket request for either client, adding no `Origin` of
    /// its own and rejecting header names or values the HTTP stack would drop.
    pub fn websocket_request(
        url: &str,
        headers: &[(String, String)],
    ) -> Result<Request<()>, String> {
        let parsed = Url::parse(url).map_err(|_| "Invalid WebSocket URL".to_string())?;
        if !matches!(parsed.scheme(), "ws" | "wss") {
            return Err("WebSocket URL must use ws:// or wss://".to_string());
        }

        let mut request = parsed
            .as_str()
            .into_client_request()
            .map_err(|_| "Invalid WebSocket URL".to_string())?;
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("Invalid WebSocket header name: {name}"))?;
            let value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| format!("Invalid WebSocket header value for {name}"))?;
            request.headers_mut().insert(name, value);
        }
        Ok(request)
    }

    fn headers_for_derived(&self, target: &Url) -> Vec<(String, String)> {
        headers_on_origin(&self.url, target, &self.headers)
    }

    fn websocket_root(&self) -> Url {
        let mut url = self.url.clone();
        let scheme = match self.url.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => other,
        };
        let _ = url.set_scheme(scheme);
        url
    }

    fn direct_bidi_url(&self) -> Url {
        let mut url = self.websocket_root();
        let base = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{base}/session"));
        url
    }

    fn appended_path(&self, segment: &str) -> Url {
        let mut url = self.url.clone();
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{base}/{segment}"));
        url
    }

    fn redact(&self, message: &str) -> String {
        let mut secrets = Vec::new();
        if !self.url.username().is_empty() {
            secrets.push(self.url.username().to_string());
        }
        if let Some(password) = self.url.password() {
            if !password.is_empty() {
                secrets.push(password.to_string());
            }
        }
        if let Some(query) = self.url.query() {
            secrets.push(query.to_string());
            for (_, value) in self.url.query_pairs() {
                if !value.is_empty() {
                    secrets.push(value.into_owned());
                }
            }
        }
        for (_, value) in &self.headers {
            if !value.is_empty() {
                secrets.push(value.clone());
            }
        }
        secrets.push(self.url.as_str().to_string());
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));

        let mut redacted = message.to_string();
        for secret in secrets {
            if !secret.is_empty() {
                redacted = redacted.replace(secret.as_str(), "[redacted]");
            }
        }
        if redacted.chars().count() > 500 {
            redacted = redacted.chars().take(500).collect::<String>() + "...";
        }
        redacted
    }
}

/// Returns `headers` only when `target` keeps `origin`'s host, port, and
/// transport security, so endpoint credentials never leave the configured
/// origin or move between encrypted and cleartext transports.
pub(crate) fn headers_on_origin(
    origin: &Url,
    target: &Url,
    headers: &[(String, String)],
) -> Vec<(String, String)> {
    let same_security = transport_security(origin.scheme())
        .zip(transport_security(target.scheme()))
        .is_some_and(|(origin_secure, target_secure)| origin_secure == target_secure);
    if same_security
        && origin.host() == target.host()
        && origin.port_or_known_default() == target.port_or_known_default()
    {
        headers.to_vec()
    } else {
        Vec::new()
    }
}

/// Maps an endpoint scheme to whether it encrypts the transport, treating
/// HTTP and WebSocket schemes as one pair each.
fn transport_security(scheme: &str) -> Option<bool> {
    match scheme {
        "http" | "ws" => Some(false),
        "https" | "wss" => Some(true),
        _ => None,
    }
}

/// Returns true when `target` is an explicit WebSocket URL whose path starts with `/session`.
pub fn is_bidi_session_url(target: &str) -> bool {
    let Ok(url) = Url::parse(target.trim()) else {
        return false;
    };
    matches!(url.scheme(), "ws" | "wss")
        && (url.path() == "/session" || url.path().starts_with("/session/"))
}

/// What a probe found on the wire, with any already-dialed transport.
pub enum Probe {
    Cdp(PreparedCdp),
    Bidi { client: BidiClient, bound: bool },
    WebDriver,
}

impl Probe {
    /// Closes a probed transport without ending a session it does not own.
    pub async fn close(self) {
        match self {
            Probe::Cdp(prepared) => prepared.close().await,
            Probe::Bidi { client, .. } => drop(client),
            Probe::WebDriver => {}
        }
    }
}

struct Failure {
    message: String,
    terminal: bool,
    refused: bool,
}

impl Failure {
    fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
            refused: false,
        }
    }

    fn refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
            refused: true,
        }
    }

    fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: true,
            refused: false,
        }
    }
}

enum Wire {
    Cdp,
    Bidi { bound: bool },
}

enum WebDriverProbe {
    Ready,
    Unrecognized,
}

/// Detects the endpoint protocol without mutating the browser.
pub async fn probe(endpoint: &Endpoint) -> Result<Probe, String> {
    match probe_inner(endpoint).await {
        Ok(probe) => Ok(probe),
        Err(failure) => Err(endpoint.redact(&failure.message)),
    }
}

/// Polls the endpoint's port until it stops refusing connections or `window`
/// elapses, so a driver that starts a moment late is still reachable.
pub(super) async fn wait_while_port_refuses(url: &Url, window: Duration) {
    // An endpoint the environment routes through a proxy is left alone: a
    // direct TCP dial would leave the proxy and stall on a port the proxy never
    // exposes.
    if super::cdp::proxy::applies_to(url.as_str()) {
        return;
    }
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return;
    };
    let address = format!("{host}:{port}");
    let deadline = Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, TcpStream::connect(&address)).await {
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            _ => return,
        }
        if Instant::now() + PORT_POLL_INTERVAL >= deadline {
            return;
        }
        tokio::time::sleep(PORT_POLL_INTERVAL).await;
    }
}

async fn probe_inner(endpoint: &Endpoint) -> Result<Probe, Failure> {
    match endpoint.url().scheme() {
        "ws" | "wss" => {
            probe_websocket(endpoint, endpoint.url(), true, endpoint.explicit_port).await
        }
        "http" | "https" if !endpoint.explicit_port && is_root_path(endpoint.url()) => {
            probe_http_root(endpoint).await
        }
        "http" | "https" => {
            if endpoint.explicit_port {
                wait_while_port_refuses(endpoint.url(), PORT_WAIT).await;
            }
            probe_http_endpoint(endpoint).await
        }
        scheme => Err(Failure::terminal(format!(
            "Unsupported endpoint scheme '{scheme}'"
        ))),
    }
}

/// Probes a root HTTP(S) endpoint without a port: the root as a WebSocket, then
/// CDP discovery on the default port, WebDriver, and a BiDi session.
async fn probe_http_root(endpoint: &Endpoint) -> Result<Probe, Failure> {
    let root = endpoint.websocket_root();
    let ws_error = match probe_websocket(endpoint, &root, false, false).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => failure.message,
    };

    let (cdp_failure, credentials_rejected) =
        match BrowserManager::resolve_cdp_target_with_http_discovery(
            endpoint.url().as_str(),
            Some(endpoint.headers().to_vec()),
            endpoint.trust(),
        )
        .await
        {
            Ok(prepared) => return Ok(Probe::Cdp(prepared)),
            Err(error) => classify_cdp_failure(error),
        };
    if cdp_failure.terminal {
        return Err(cdp_failure);
    }
    let webdriver_error = match probe_webdriver(endpoint).await {
        Ok(WebDriverProbe::Ready) => return Ok(Probe::WebDriver),
        Ok(WebDriverProbe::Unrecognized) => None,
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => Some(failure.message),
    };

    let bidi_url = session_url(&root);
    let bidi_error = match probe_websocket(endpoint, &bidi_url, false, false).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => failure.message,
    };

    Err(connect_failure(
        &endpoint.label(),
        Some(ws_error),
        cdp_failure.message,
        webdriver_error,
        bidi_error,
        credentials_rejected,
    ))
}

/// Probes an HTTP(S) endpoint with CDP discovery, WebDriver, and then a BiDi session.
async fn probe_http_endpoint(endpoint: &Endpoint) -> Result<Probe, Failure> {
    let (cdp_failure, credentials_rejected) =
        match BrowserManager::resolve_cdp_target_with_discovery(
            endpoint.url().as_str(),
            Some(endpoint.headers().to_vec()),
            endpoint.trust(),
            endpoint.explicit_port,
        )
        .await
        {
            Ok(prepared) => return Ok(Probe::Cdp(prepared)),
            Err(error) => classify_cdp_failure(error),
        };
    if cdp_failure.terminal {
        return Err(cdp_failure);
    }
    let webdriver_error = match probe_webdriver(endpoint).await {
        Ok(WebDriverProbe::Ready) => return Ok(Probe::WebDriver),
        Ok(WebDriverProbe::Unrecognized) => None,
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => Some(failure.message),
    };

    let bidi_url = endpoint.direct_bidi_url();
    let bidi_error = match probe_websocket(endpoint, &bidi_url, false, false).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => failure.message,
    };

    Err(connect_failure(
        &endpoint.label(),
        None,
        cdp_failure.message,
        webdriver_error,
        bidi_error,
        credentials_rejected,
    ))
}

/// Sorts a failed CDP attempt into a terminal or retryable failure and reports
/// whether the endpoint rejected the credentials, which alone is not terminal.
fn classify_cdp_failure(error: String) -> (Failure, bool) {
    // A proxy setting that cannot carry this endpoint is terminal: probing
    // another protocol would leave the proxy the user configured.
    if is_tls_failure(&error) || super::cdp::proxy::is_routing_error(&error) {
        return (Failure::terminal(error), false);
    }
    let credentials_rejected = is_authentication_error(&error);
    (Failure::retry(error), credentials_rejected)
}

/// Builds the failure once every protocol attempt failed; rejected credentials
/// make it terminal.
fn connect_failure(
    label: &str,
    websocket_error: Option<String>,
    cdp_error: String,
    webdriver_error: Option<String>,
    bidi_error: String,
    credentials_rejected: bool,
) -> Failure {
    let mut message = format!("Could not connect to {label}");
    if let Some(error) = websocket_error {
        message.push_str(&format!(": WebSocket: {error}"));
    }
    message.push_str(&format!(
        ": CDP: {cdp_error}; WebDriver: {}; WebDriver BiDi: {bidi_error}",
        webdriver_error.as_deref().unwrap_or("no /status response")
    ));
    if credentials_rejected {
        Failure::terminal(message)
    } else {
        Failure::retry(message)
    }
}

async fn probe_websocket(
    endpoint: &Endpoint,
    target: &Url,
    allow_session_fallback: bool,
    retry_refused: bool,
) -> Result<Probe, Failure> {
    let mut selected = target.clone();
    let mut headers = endpoint.headers_for_derived(&selected);
    let mut stream =
        match dial_websocket_with_wait(endpoint, &selected, &headers, retry_refused).await {
            Ok(stream) => stream,
            Err(failure) if !failure.terminal && allow_session_fallback && is_root_path(target) => {
                selected = session_url(target);
                headers = endpoint.headers_for_derived(&selected);
                dial_websocket(endpoint, &selected, &headers).await?
            }
            Err(failure) => return Err(failure),
        };

    match classify_websocket(&mut stream, &endpoint.label()).await? {
        Wire::Cdp => {
            let client = CdpClient::from_stream(stream).map_err(|error| {
                Failure::retry(format!("CDP probe of {} failed: {error}", endpoint.label()))
            })?;
            Ok(Probe::Cdp(PreparedCdp::from_client(
                client,
                selected.as_str().to_string(),
            )))
        }
        Wire::Bidi { bound } => Ok(Probe::Bidi {
            client: BidiClient::from_stream(stream, 3),
            bound,
        }),
    }
}

/// Dials the WebSocket through the environment's proxy and, when `retry_refused`
/// is set, retries only `ConnectionRefused` for up to `PORT_WAIT` without
/// opening a throwaway TCP connection ahead of a ready server.
async fn dial_websocket_with_wait(
    endpoint: &Endpoint,
    target: &Url,
    headers: &[(String, String)],
    retry_refused: bool,
) -> Result<WsStream, Failure> {
    let deadline = Instant::now() + PORT_WAIT;
    loop {
        match dial_websocket(endpoint, target, headers).await {
            Ok(stream) => return Ok(stream),
            Err(failure)
                if retry_refused
                    && failure.refused
                    && Instant::now() + PORT_POLL_INTERVAL < deadline =>
            {
                tokio::time::sleep(PORT_POLL_INTERVAL).await;
            }
            Err(failure) => return Err(failure),
        }
    }
}

async fn dial_websocket(
    endpoint: &Endpoint,
    target: &Url,
    headers: &[(String, String)],
) -> Result<WsStream, Failure> {
    let request = Endpoint::websocket_request(target.as_str(), headers)
        .map_err(|error| Failure::retry(format!("{error} for {}", endpoint.label())))?;
    let connector = if target.scheme() == "wss" {
        crate::tls::tungstenite_connector(endpoint.trust())
            .map_err(|error| Failure::terminal(format!("Endpoint TLS error: {error}")))?
    } else {
        None
    };
    let config = websocket_config();
    let label = endpoint.label();
    match tokio::time::timeout(
        CONNECT_TIMEOUT,
        super::cdp::proxy::connect(request, Some(config), connector),
    )
    .await
    {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(super::cdp::proxy::ConnectError::Routing(message))) => {
            let detail = format!("WebSocket connection to {label} failed: {message}");
            // A proxy setting that cannot carry this endpoint is terminal:
            // probing another protocol would leave the proxy the user
            // configured. A tunnel that refused this one connection is not.
            if super::cdp::proxy::is_routing_error(&message) {
                Err(Failure::terminal(detail))
            } else {
                Err(Failure::retry(detail))
            }
        }
        Ok(Err(super::cdp::proxy::ConnectError::Handshake(error))) => {
            Err(websocket_failure(*error, &label))
        }
        Err(_) => Err(Failure::retry(format!("Timed out connecting to {label}"))),
    }
}

fn websocket_failure(error: tokio_tungstenite::tungstenite::Error, label: &str) -> Failure {
    if let tokio_tungstenite::tungstenite::Error::Http(response) = &error {
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Failure::terminal(format!(
                "Endpoint authentication failed (HTTP {status}) at {label}"
            ));
        }
    }
    if has_tls_error(&error) {
        return Failure::terminal(format!("Endpoint TLS error: {error}"));
    }
    if matches!(&error, tokio_tungstenite::tungstenite::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused)
    {
        return Failure::refused(format!("WebSocket connection to {label} failed: {error}"));
    }
    Failure::retry(format!("WebSocket connection to {label} failed: {error}"))
}

fn has_tls_error(error: &tokio_tungstenite::tungstenite::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(item) = current {
        if item.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        if item.is::<tokio_tungstenite::tungstenite::error::TlsError>() {
            return true;
        }
        current = item.source();
    }
    false
}

async fn classify_websocket(stream: &mut WsStream, label: &str) -> Result<Wire, Failure> {
    let status = probe_command(
        stream,
        1,
        json!({"id": 1, "method": "session.status", "params": {}}),
        label,
    )
    .await?;
    if !matches!(
        status.get("type").and_then(Value::as_str),
        Some("success") | Some("error")
    ) {
        return Ok(Wire::Cdp);
    }

    let tree = probe_command(
        stream,
        2,
        json!({"id": 2, "method": "browsingContext.getTree", "params": {}}),
        label,
    )
    .await?;
    match tree.get("type").and_then(Value::as_str) {
        Some("success") => Ok(Wire::Bidi { bound: true }),
        Some("error") => {
            let code = crate::native::bidi::client::safe_error_code(
                tree.get("error").and_then(Value::as_str),
            );
            if code == "invalid session id" {
                return Ok(Wire::Bidi { bound: false });
            }
            Err(Failure::retry(format!(
                "BiDi probe of {label} failed with {code}"
            )))
        }
        _ => Err(Failure::retry(format!(
            "BiDi probe of {label} returned an unrecognized response"
        ))),
    }
}

async fn probe_command(
    stream: &mut WsStream,
    id: u64,
    message: Value,
    label: &str,
) -> Result<Value, Failure> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let remaining = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(remaining, stream.send(Message::Text(message.to_string())))
        .await
        .map_err(|_| Failure::retry(format!("Timed out sending probe to {label}")))?
        .map_err(|error| Failure::retry(format!("Probe send to {label} failed: {error}")))?;
    read_reply(stream, id, deadline, label).await
}

async fn read_reply(
    stream: &mut WsStream,
    id: u64,
    deadline: Instant,
    label: &str,
) -> Result<Value, Failure> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Failure::retry(format!(
                "Timed out waiting for probe reply from {label}"
            )));
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Err(_) => {
                return Err(Failure::retry(format!(
                    "Timed out waiting for probe reply from {label}"
                )))
            }
            Ok(None) => {
                return Err(Failure::retry(format!(
                    "Probe connection to {label} closed"
                )))
            }
            Ok(Some(Err(error))) => {
                return Err(Failure::retry(format!(
                    "Probe connection to {label} failed: {error}"
                )))
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if value.get("id").and_then(Value::as_u64) == Some(id) {
                    return Ok(value);
                }
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn probe_webdriver(endpoint: &Endpoint) -> Result<WebDriverProbe, Failure> {
    let url = endpoint.appended_path("status");
    let label = endpoint.label();
    let mut builder = crate::tls::apply_to_reqwest(reqwest::Client::builder(), endpoint.trust())
        .map_err(|error| Failure::terminal(format!("Endpoint TLS error: {error}")))?
        .no_proxy();
    // The protocol fallback routes through the same proxy decision as the CDP
    // attach, so it never leaves the proxy the environment selects.
    builder = super::cdp::proxy::route_through_proxy(builder, &url, &super::cdp::proxy::ProcessEnv)
        .map_err(Failure::terminal)?;
    let client = builder
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let same_origin = attempt
                .previous()
                .first()
                .is_some_and(|first| first.origin() == attempt.url().origin());
            if same_origin {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|error| Failure::retry(format!("WebDriver client for {label} failed: {error}")))?;

    let mut request = client.get(url.clone());
    for (name, value) in endpoint.headers_for(&url) {
        request = request.header(name, value);
    }
    let request_target = format!("WebDriver status request to {label}");
    let response = request
        .send()
        .await
        .map_err(|error| transport_failure(error, &request_target))?;

    let status = response.status().as_u16();
    if matches!(status, 401 | 403) {
        return Err(Failure::terminal(authentication_failure(status, &label)));
    }
    if status != 200 {
        return Ok(WebDriverProbe::Unrecognized);
    }

    let body_target = format!("WebDriver status response from {label}");
    let body = read_bounded_body(response, MAX_PROBE_BODY, &body_target)
        .await
        .map_err(transport_failure_message)?;
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return Ok(WebDriverProbe::Unrecognized);
    };
    let value = &body["value"];
    match value.get("ready").and_then(Value::as_bool) {
        Some(_) => Ok(WebDriverProbe::Ready),
        None => Ok(WebDriverProbe::Unrecognized),
    }
}

/// Reads a response body up to `max_bytes`, failing as soon as the declared
/// or streamed size passes the limit.
pub(crate) async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let oversized = || body_limit_error(label, max_bytes);
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(oversized());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format_transport(&error, label, "Endpoint"))?
    {
        let remaining = max_bytes.saturating_sub(body.len());
        if chunk.len() > remaining {
            return Err(oversized());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) fn body_limit_error(label: &str, max_bytes: usize) -> String {
    format!("{label} exceeded {max_bytes} bytes")
}

/// Returns whether a request failed because of TLS.
pub(crate) fn is_tls_error(error: &reqwest::Error) -> bool {
    tls_cause(error).is_some()
}

/// Formats a request failure with its target, dropping the URL and naming the
/// TLS cause when there is one.
pub(crate) fn format_transport_error(error: &reqwest::Error, target: &str) -> String {
    format_transport(error, target, target)
}

fn format_transport(error: &reqwest::Error, target: &str, tls_target: &str) -> String {
    if let Some(tls) = tls_cause(error) {
        format!("{tls_target} TLS error: {tls}")
    } else if error.is_timeout() {
        format!("{target} timed out")
    } else if let Some(detail) = transport_detail(error) {
        format!("{target} failed: {detail}")
    } else {
        format!("{target} failed")
    }
}

fn tls_cause(error: &reqwest::Error) -> Option<&rustls::Error> {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(tls) = current.downcast_ref::<rustls::Error>() {
            return Some(tls);
        }
        cause = current.source();
    }
    None
}

/// Renders a request failure with the URL it names removed, or nothing when
/// the URL cannot be removed with certainty.
fn transport_detail(error: &reqwest::Error) -> Option<String> {
    let display = error.to_string();
    let Some(url) = error.url() else {
        return Some(display);
    };
    display
        .strip_suffix(&format!(" for url ({url})"))
        .map(str::to_string)
}

/// Maps a request failure to a terminal TLS failure or a retryable one.
fn transport_failure(error: reqwest::Error, target: &str) -> Failure {
    let message = format_transport(&error, target, "Endpoint");
    if is_tls_error(&error) {
        Failure::terminal(message)
    } else {
        Failure::retry(message)
    }
}

fn transport_failure_message(message: String) -> Failure {
    if is_tls_failure(&message) {
        Failure::terminal(message)
    } else {
        Failure::retry(message)
    }
}

fn authentication_failure(status: u16, label: &str) -> String {
    format!("Endpoint authentication failed (HTTP {status}) at {label}")
}

pub(super) fn is_tls_failure(message: &str) -> bool {
    message.starts_with("CDP TLS error:") || message.starts_with("Endpoint TLS error:")
}

fn is_authentication_error(error: &str) -> bool {
    error.starts_with("CDP authentication failed (")
        || error.starts_with("Endpoint authentication failed (")
}

fn authority_has_port(target: &str) -> bool {
    let Some((_, rest)) = target.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = host.strip_prefix('[') {
        let Some((_, after)) = rest.split_once(']') else {
            return false;
        };
        return after.strip_prefix(':').is_some_and(|port| {
            !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
        });
    }
    host.rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_root_path(url: &Url) -> bool {
    url.path().is_empty() || url.path() == "/"
}

fn session_url(url: &Url) -> Url {
    let mut next = url.clone();
    next.set_path("/session");
    next
}

#[cfg(test)]
mod tests;
