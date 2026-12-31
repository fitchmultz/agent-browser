use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::Instant;
use url::Url;

use crate::native::connect::{
    body_limit_error, format_transport_error, read_bounded_body, Endpoint,
};
use crate::tls::{apply_to_reqwest, TrustOptions};

/// The key a W3C WebDriver payload uses for an element reference.
pub const ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REDIRECTS: usize = 10;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// The target named in transport failures, including body reads.
const TRANSPORT_TARGET: &str = "WebDriver request";
const MAX_SMALL_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_LARGE_RESPONSE: usize = 64 * 1024 * 1024;
const MAX_DETAIL_CHARS: usize = 512;
const MAX_ERROR_CODE_CHARS: usize = 64;
const INVALID_SESSION_ID: &str = "invalid session id";
const INVALID_ARGUMENT: &str = "invalid argument";
const SESSION_NOT_CREATED: &str = "session not created";
const UNKNOWN_ERROR: &str = "unknown error";
const REDACTED: &str = "<redacted>";
const SECRET_KEYS: [&str; 10] = [
    "authorization",
    "token",
    "access_token",
    "api_key",
    "apikey",
    "key",
    "password",
    "passwd",
    "secret",
    "cookie",
];

/// A failure talking to a WebDriver endpoint. `error` is the W3C error code when
/// the endpoint sent one, and Display renders the message the CLI shows. The
/// capability flag is decided when the error is built, so no caller has to read
/// message text to classify it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError {
    pub error: Option<String>,
    status: Option<u16>,
    message: String,
    rejects_bidi: bool,
    remote_automation_disabled: bool,
}

impl ProtocolError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            error: None,
            status: None,
            message: message.into(),
            rejects_bidi: false,
            remote_automation_disabled: false,
        }
    }

    /// An HTTP status failure, which never includes the response body.
    fn status(code: u16) -> Self {
        Self {
            status: Some(code),
            message: format!("WebDriver request failed with HTTP {}", code),
            ..Self::new("")
        }
    }

    /// A W3C command error, with a code validated to a known shape. `message` is
    /// only kept for paths whose text is useful; sensitive paths drop it but still
    /// classify the raw text at construction.
    fn command(code: &str, message: &str, status: u16, path: &str) -> Self {
        let error = if valid_error_code(code) {
            code.to_string()
        } else {
            UNKNOWN_ERROR.to_string()
        };
        Self {
            rejects_bidi: path == "/session" && classify_capability_rejection(&error, message),
            remote_automation_disabled: classify_remote_automation(&error, message),
            message: if suppresses_driver_message(path) {
                String::new()
            } else {
                sanitize_detail(message)
            },
            error: Some(error),
            status: Some(status),
        }
    }

    fn is_authentication_failure(&self) -> bool {
        matches!(self.status, Some(401 | 403))
    }

    /// Whether the driver confirmed the session no longer exists, so teardown is already done.
    fn is_gone(&self) -> bool {
        self.error.as_deref() == Some(INVALID_SESSION_ID)
    }

    /// Whether session creation was refused over the BiDi capability, so retrying
    /// without it can succeed. Computed from the raw driver text at construction.
    pub(crate) fn rejects_bidi_capability(&self) -> bool {
        self.rejects_bidi
    }

    /// Whether Safari refused the session because Allow Remote Automation is off.
    pub(crate) fn is_remote_automation_disabled(&self) -> bool {
        self.remote_automation_disabled
    }
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            Some(error) if self.message.is_empty() => write!(f, "{}", error),
            Some(error) => write!(f, "{}: {}", error, self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl From<ProtocolError> for String {
    fn from(error: ProtocolError) -> Self {
        error.to_string()
    }
}

/// A WebDriver session on a local driver or a remote endpoint, reached through
/// the endpoint's base path with its headers and TLS trust.
pub struct WebDriverClient {
    client: reqwest::Client,
    base_url: Url,
    session_id: Option<String>,
    capabilities: Value,
    timeout: Duration,
    dead: std::sync::atomic::AtomicBool,
    frames_dirty: std::sync::atomic::AtomicBool,
}

impl WebDriverClient {
    /// Opens a W3C session on `endpoint` with `capabilities` as `alwaysMatch`.
    pub async fn new_session(
        endpoint: &Endpoint,
        capabilities: Value,
    ) -> Result<Self, ProtocolError> {
        let mut session = Self::from_endpoint(endpoint)?;
        let capabilities = if capabilities.get("alwaysMatch").is_some()
            || capabilities.get("firstMatch").is_some()
        {
            capabilities
        } else {
            json!({"alwaysMatch": capabilities})
        };
        let body = json!({"capabilities": capabilities});
        let response = session
            .request(Method::POST, "/session", Some(&body))
            .await?;

        let session_id = response
            .get("value")
            .and_then(|value| value.get("sessionId"))
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError::new("No sessionId in response"))?
            .to_string();
        session.session_id = Some(session_id);
        session.capabilities = response
            .get("value")
            .and_then(|value| value.get("capabilities"))
            .cloned()
            .unwrap_or(Value::Null);
        Ok(session)
    }

    fn from_endpoint(endpoint: &Endpoint) -> Result<Self, ProtocolError> {
        Ok(Self {
            client: http_client(endpoint.url(), endpoint.trust(), endpoint.headers())?,
            base_url: endpoint.url().clone(),
            session_id: None,
            capabilities: Value::Null,
            timeout: REQUEST_TIMEOUT,
            dead: std::sync::atomic::AtomicBool::new(false),
            frames_dirty: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The capabilities the driver negotiated for the session.
    pub fn negotiated_capabilities(&self) -> &Value {
        &self.capabilities
    }

    /// A client for tests that never reaches a driver.
    #[cfg(test)]
    pub fn new_stub() -> Self {
        Self::stub(1, None)
    }

    /// A client for tests on `port` that already has a session.
    #[cfg(test)]
    pub fn new_stub_with_session(port: u16, session_id: String) -> Self {
        Self::stub(port, Some(session_id))
    }

    #[cfg(test)]
    fn stub(port: u16, session_id: Option<String>) -> Self {
        let base_url = local_url(port);
        Self {
            client: http_client(&base_url, &TrustOptions::default(), &[])
                .expect("a test HTTP client builds"),
            base_url,
            session_id,
            capabilities: Value::Null,
            timeout: REQUEST_TIMEOUT,
            dead: std::sync::atomic::AtomicBool::new(false),
            frames_dirty: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Deletes the session within a bounded cleanup budget.
    ///
    /// A session the driver already dropped counts as closed; a real network or
    /// server failure is reported so teardown is not silently skipped.
    pub async fn delete_session(&mut self) -> Result<(), String> {
        let Some(session_id) = self.session_id.take() else {
            return Ok(());
        };
        let path = format!("/session/{session_id}");
        match tokio::time::timeout(CLEANUP_TIMEOUT, self.request(Method::DELETE, &path, None)).await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) if error.is_gone() => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("Timed out deleting the WebDriver session".to_string()),
        }
    }

    pub async fn navigate(&self, url: &str) -> Result<(), String> {
        self.call(Method::POST, "/url", Some(&json!({"url": url})))
            .await?;
        Ok(())
    }

    pub async fn get_window_handles(&self) -> Result<Vec<String>, String> {
        let response = self.call(Method::GET, "/window/handles", None).await?;
        serde_json::from_value(response["value"].clone())
            .map_err(|e| format!("Invalid window handles response: {}", e))
    }

    pub async fn get_url(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/url", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn get_title(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/title", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn find_element(&self, using: &str, value: &str) -> Result<String, String> {
        let response = self
            .call(
                Method::POST,
                "/element",
                Some(&json!({"using": using, "value": value})),
            )
            .await
            .map_err(|error| locator_error(error, using, value))?;
        let element_value = response.get("value").ok_or("No element in response")?;
        element_id_from_value(element_value)
    }

    /// Clicks an element with the driver's Element Click, which selects an `<option>` in a select.
    pub async fn click_element(&self, element_id: &str) -> Result<(), String> {
        self.call(
            Method::POST,
            &format!("/element/{}/click", element_id),
            Some(&json!({})),
        )
        .await?;
        Ok(())
    }

    /// Switches to the child frame `element` of the current frame, or to the top-level frame for `None`.
    pub async fn switch_to_frame(&self, element: Option<&str>) -> Result<(), String> {
        self.frames_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let id = element.map_or(Value::Null, |e| json!({ ELEMENT_KEY: e }));
        self.call(Method::POST, "/frame", Some(&json!({"id": id})))
            .await?;
        Ok(())
    }

    pub async fn switch_to_parent_frame(&self) -> Result<(), String> {
        self.frames_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.call(Method::POST, "/frame/parent", Some(&json!({})))
            .await?;
        Ok(())
    }

    pub async fn send_keys(&self, element_id: &str, text: &str) -> Result<(), String> {
        self.call(
            Method::POST,
            &format!("/element/{}/value", element_id),
            Some(&json!({"text": text})),
        )
        .await?;
        Ok(())
    }

    pub async fn execute_script(&self, script: &str, args: Vec<Value>) -> Result<Value, String> {
        let response = self
            .call(
                Method::POST,
                "/execute/sync",
                Some(&json!({"script": script, "args": args})),
            )
            .await?;
        Ok(response.get("value").cloned().unwrap_or(Value::Null))
    }

    /// Runs `script` as a W3C async script, returning the value its callback resolves with.
    pub async fn execute_async_script(
        &self,
        script: &str,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        let response = self
            .call(
                Method::POST,
                "/execute/async",
                Some(&json!({"script": script, "args": args})),
            )
            .await?;
        Ok(response.get("value").cloned().unwrap_or(Value::Null))
    }

    pub async fn screenshot(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/screenshot", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    /// Screenshots one element, which the session must already be switched into.
    pub async fn element_screenshot(&self, element_id: &str) -> Result<String, String> {
        let response = self
            .call(
                Method::GET,
                &format!("/element/{}/screenshot", element_id),
                None,
            )
            .await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn get_cookies(&self) -> Result<Value, String> {
        let response = self.call(Method::GET, "/cookie", None).await?;
        Ok(response.get("value").cloned().unwrap_or(Value::Null))
    }

    pub async fn get_page_source(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/source", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn back(&self) -> Result<(), String> {
        self.call(Method::POST, "/back", Some(&json!({}))).await?;
        Ok(())
    }

    pub async fn forward(&self) -> Result<(), String> {
        self.call(Method::POST, "/forward", Some(&json!({})))
            .await?;
        Ok(())
    }

    pub async fn refresh(&self) -> Result<(), String> {
        self.call(Method::POST, "/refresh", Some(&json!({})))
            .await?;
        Ok(())
    }

    /// Reads whether the endpoint is ready to create sessions.
    pub async fn status(endpoint: &Endpoint) -> Result<bool, String> {
        let client = Self::from_endpoint(endpoint).map_err(String::from)?;
        let response = client
            .request(Method::GET, "/status", None)
            .await
            .map_err(String::from)?;
        response["value"]["ready"]
            .as_bool()
            .ok_or_else(|| "Invalid WebDriver status response: missing value.ready".to_string())
    }

    /// Polls the endpoint until it is ready or the timeout expires.
    pub async fn wait_until_ready(endpoint: &Endpoint, timeout: Duration) -> Result<(), String> {
        let client = Self::from_endpoint(endpoint).map_err(String::from)?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, client.request(Method::GET, "/status", None))
                .await
            {
                Ok(Ok(response)) if response["value"]["ready"].as_bool() == Some(true) => {
                    return Ok(())
                }
                Ok(Err(error)) if error.is_authentication_failure() => {
                    return Err(error.to_string())
                }
                _ => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(READY_POLL_INTERVAL.min(remaining)).await;
        }
        Err("Timed out waiting for the WebDriver endpoint to become ready".to_string())
    }

    pub fn session_id_pub(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Dispatches W3C action sequences to the client's current session.
    pub async fn execute_actions(&self, actions: &Value) -> Result<(), String> {
        self.call(Method::POST, "/actions", Some(actions)).await?;
        Ok(())
    }

    /// Returns the active session id.
    pub fn session_id(&self) -> Result<&str, String> {
        self.session_id
            .as_deref()
            .ok_or_else(|| "No active WebDriver session".to_string())
    }

    /// Returns the endpoint's base URL.
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Whether a previous session request proved the session is gone.
    pub fn is_dead(&self) -> bool {
        self.dead.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Marks the session unusable when frame/context state can no longer be synchronized safely.
    pub(crate) fn mark_dead(&self) {
        self.dead.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a frame switch ran since the session last confirmed the caller's frame chain.
    pub(crate) fn frames_dirty(&self) -> bool {
        self.frames_dirty.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets whether a frame switch ran since the caller last confirmed its frame chain.
    pub(crate) fn set_frames_dirty(&self, dirty: bool) {
        self.frames_dirty
            .store(dirty, std::sync::atomic::Ordering::Relaxed);
    }

    /// Sends a W3C command for the active session.
    pub async fn call(
        &self,
        method: Method,
        session_path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let path = format!("/session/{}{}", self.session_id()?, session_path);
        match self.request(method, &path, body).await {
            Ok(value) => Ok(value),
            Err(err) => {
                if err.is_gone() {
                    self.dead.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Err(String::from(err))
            }
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ProtocolError> {
        let mut request = self
            .client
            .request(method, self.endpoint_url(path))
            .timeout(self.timeout);
        if let Some(body) = body {
            request = request.json(body);
        }

        let resp = request.send().await.map_err(|error| {
            ProtocolError::new(format_transport_error(&error, TRANSPORT_TARGET))
        })?;
        let status = resp.status();
        let limit = response_limit(path);
        let body = read_bounded_body(resp, limit, TRANSPORT_TARGET)
            .await
            .map_err(|message| {
                if message == body_limit_error(TRANSPORT_TARGET, limit) {
                    ProtocolError::new(format!(
                        "WebDriver response exceeded the {} MiB limit",
                        limit / (1024 * 1024)
                    ))
                } else {
                    ProtocolError::new(message)
                }
            })
            .and_then(|body| {
                String::from_utf8(body)
                    .map_err(|_| ProtocolError::new("WebDriver response was not valid UTF-8"))
            });
        let json_body = match body {
            Ok(body) => body,
            Err(_) if !status.is_success() => {
                return Err(ProtocolError::status(status.as_u16()));
            }
            Err(error) => return Err(error),
        };

        if json_body.trim().is_empty() {
            if !status.is_success() {
                return Err(ProtocolError::status(status.as_u16()));
            }
            return Ok(json!({}));
        }

        let response: Value = match serde_json::from_str(&json_body) {
            Ok(response) => response,
            Err(error) => {
                return Err(if !status.is_success() {
                    ProtocolError::status(status.as_u16())
                } else if suppresses_driver_message(path) {
                    ProtocolError::new(format!("Invalid JSON response: {error}"))
                } else {
                    ProtocolError::new(format!(
                        "Invalid JSON response: {} (body: {})",
                        error,
                        sanitize_detail(&json_body)
                    ))
                });
            }
        };
        if !status.is_success() {
            if let Some(error) = response["value"].get("error") {
                let code = error.as_str().unwrap_or_default();
                let message = response["value"]["message"].as_str().unwrap_or_default();
                return Err(ProtocolError::command(code, message, status.as_u16(), path));
            }
            return Err(ProtocolError::status(status.as_u16()));
        }
        Ok(response)
    }

    fn endpoint_url(&self, path: &str) -> Url {
        let mut url = self.base_url.clone();
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{}{}", base, path));
        url
    }
}

#[cfg(test)]
fn local_url(port: u16) -> Url {
    Url::parse(&format!("http://127.0.0.1:{}/", port)).expect("a loopback URL is valid")
}

/// Follows a redirect only while it keeps the endpoint's origin, so headers such
/// as `Authorization` never reach another host.
fn redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if same_origin {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Translates a find-element failure for the CLI.
///
/// A genuine locator miss arrives as a "no such element" WebDriver error. It
/// becomes the anchored locator-miss shape the rest of the CLI produces, so it
/// keeps the selector detail and receives the AI-friendly guidance that
/// `to_ai_friendly_error` reserves for locator misses. Other errors pass through.
fn locator_error(error: String, using: &str, value: &str) -> String {
    if error.starts_with("no such element") {
        format!("No element found by {} '{}'", using, value)
    } else {
        error
    }
}

/// Extracts the element id from a WebDriver find-element `value` payload. A
/// payload without an element id is malformed and keeps the protocol-shaped message.
fn element_id_from_value(element_value: &Value) -> Result<String, String> {
    element_value
        .get(ELEMENT_KEY)
        .or_else(|| element_value.get("ELEMENT"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or("No element ID in response".to_string())
}

/// A W3C error code is a short lowercase token such as `invalid session id`.
fn valid_error_code(code: &str) -> bool {
    code.len() <= MAX_ERROR_CODE_CHARS
        && !code.trim().is_empty()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b' ')
}

/// Whether session creation was refused over the requested capabilities rather
/// than an operational failure, so dropping the BiDi preference can succeed.
fn classify_capability_rejection(code: &str, message: &str) -> bool {
    match code {
        INVALID_ARGUMENT => true,
        SESSION_NOT_CREATED => {
            let message = message.to_ascii_lowercase();
            message.contains("websocket")
                || (message.contains("match") && message.contains("capabilit"))
        }
        _ => false,
    }
}

/// Whether Safari refused session creation over its Allow Remote Automation
/// setting, the only refusal no retry or capability change can fix.
fn classify_remote_automation(code: &str, message: &str) -> bool {
    code == SESSION_NOT_CREATED
        && message
            .to_ascii_lowercase()
            .contains("allow remote automation")
}

/// Session creation and status report text that can echo the request payload, so
/// their failures show only the error code.
fn suppresses_driver_message(path: &str) -> bool {
    matches!(path, "/session" | "/status")
}

fn http_client(
    base_url: &Url,
    trust: &TrustOptions,
    headers: &[(String, String)],
) -> Result<reqwest::Client, ProtocolError> {
    let mut default_headers = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ProtocolError::new("Invalid WebDriver endpoint header name"))?;
        let value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| ProtocolError::new("Invalid WebDriver endpoint header value"))?;
        default_headers.insert(name, value);
    }

    let builder = apply_to_reqwest(reqwest::Client::builder(), trust)
        .map_err(|error| ProtocolError::new(format!("Endpoint TLS error: {}", error)))?
        .default_headers(default_headers)
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_max_idle_per_host(0)
        .redirect(redirect_policy());
    // Route session requests through the same proxy decision as the CDP attach,
    // so a driver request never leaves the proxy the environment selects.
    let builder = crate::native::cdp::proxy::route_through_proxy(
        builder,
        base_url,
        &crate::native::cdp::proxy::ProcessEnv,
    )
    .map_err(ProtocolError::new)?;
    builder.build().map_err(|error| {
        ProtocolError::new(format!(
            "Failed to build HTTP client: {}",
            error.without_url()
        ))
    })
}

/// The largest body a command may return, which is generous only where the payload is an image,
/// a PDF, the page source, or a script result such as a large DOM snapshot.
fn response_limit(path: &str) -> usize {
    const LARGE: [&str; 5] = [
        "/screenshot",
        "/print",
        "/source",
        "/execute/sync",
        "/execute/async",
    ];
    if LARGE.iter().any(|suffix| path.ends_with(suffix)) {
        MAX_LARGE_RESPONSE
    } else {
        MAX_SMALL_RESPONSE
    }
}

/// One line of driver or proxy text with credentials, query strings, and secret values removed,
/// cut to a fixed length so an error never carries a whole page or a token.
fn sanitize_detail(raw: &str) -> String {
    let bounded: String = raw.chars().take(MAX_DETAIL_CHARS * 8).collect();
    let tokens: Vec<&str> = bounded.split_whitespace().collect();
    let mut kept: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        index += 1;
        if let Some((key, value)) = token.split_once('=') {
            if !value.is_empty() && is_secret_key(key) {
                kept.push(format!("{key}={REDACTED}"));
                continue;
            }
        }
        if let Some(key) = token.strip_suffix(':') {
            if is_secret_key(key) {
                kept.push(format!("{key}: {REDACTED}"));
                if tokens
                    .get(index)
                    .is_some_and(|next| next.eq_ignore_ascii_case("bearer"))
                {
                    index += 1;
                }
                index += 1;
                continue;
            }
        }
        if token.eq_ignore_ascii_case("bearer") && index < tokens.len() {
            kept.push(format!("Bearer {REDACTED}"));
            index += 1;
            continue;
        }
        if token.contains("://") {
            kept.push(redact_url(token));
            continue;
        }
        kept.push(token.to_string());
    }
    truncate_chars(&kept.join(" "), MAX_DETAIL_CHARS)
}

fn is_secret_key(name: &str) -> bool {
    let name = name
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .replace('-', "_")
        .to_ascii_lowercase();
    SECRET_KEYS.contains(&name.as_str())
}

/// Drops the userinfo and the query from a URL, keeping the host the reader needs.
fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest
        .find(|c: char| {
            matches!(
                c,
                '/' | '?' | '#' | '"' | '\'' | '<' | '>' | ')' | ']' | ','
            )
        })
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let tail = &rest[end..];
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("{REDACTED}@{host}"),
        None => authority.to_string(),
    };
    let without_query = tail.split_once('?').map_or(tail, |(head, _)| head);
    let without_query = without_query
        .split_once('#')
        .map_or(without_query, |(head, _)| head);
    let has_query = tail.contains('?');
    let suffix = if has_query {
        format!("?{REDACTED}")
    } else {
        String::new()
    };
    format!("{scheme}://{authority}{without_query}{suffix}")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max.saturating_sub(3)).collect();
    truncated.push_str("...");
    truncated
}

#[cfg(test)]
mod tests;
