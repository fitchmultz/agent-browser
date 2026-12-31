use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{
    broadcast, mpsc, oneshot, watch, Mutex, Notify, OwnedRwLockReadGuard, OwnedRwLockWriteGuard,
    RwLock,
};
use tokio::task::JoinHandle;
#[cfg(test)]
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

use super::types::{CdpCommand, CdpError, CdpEvent, CdpMessage};

pub(crate) const DEFAULT_CDP_COMMAND_TIMEOUT_SECS: u64 = 30;

/// Returns the timeout for a single CDP command, honoring the test-only
/// `AGENT_BROWSER_TEST_CDP_TIMEOUT_MS` override when running tests.
pub(crate) fn cdp_command_timeout() -> Duration {
    #[cfg(test)]
    if let Ok(raw) = std::env::var("AGENT_BROWSER_TEST_CDP_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
    }
    Duration::from_secs(DEFAULT_CDP_COMMAND_TIMEOUT_SECS)
}

struct CommandRoute {
    session_id: Option<String>,
    needs_renderer: bool,
}

struct PendingCommand<T> {
    route: CommandRoute,
    tx: oneshot::Sender<T>,
}

type PendingMap = Arc<Mutex<HashMap<u64, PendingCommand<CdpMessage>>>>;

/// Responses whose caller wants the raw JSON text rather than a parsed
/// `serde_json::Value`. The accessibility tree of a large page is several
/// megabytes of JSON, and building a `Value` from it only to deserialize it
/// again costs more than the command itself, so those callers parse once.
type RawPendingMap = Arc<Mutex<HashMap<u64, PendingCommand<String>>>>;

/// Detached sessions remembered so a later command to one fails at once.
/// A page that keeps replacing a cross-site iframe detaches thousands of
/// sessions, so the oldest are forgotten past this count.
const DETACHED_SESSION_LIMIT: usize = 1024;

/// Sessions Chrome reported with `Target.detachedFromTarget`. Chrome does
/// not answer a command sent to a detached session, so without this a
/// command sent after the detach waits out the whole command timeout.
#[derive(Default)]
struct DetachedSessions {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl DetachedSessions {
    fn insert(&mut self, session_id: &str) {
        if !self.ids.insert(session_id.to_string()) {
            return;
        }
        self.order.push_back(session_id.to_string());
        if self.order.len() > DETACHED_SESSION_LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.ids.remove(&oldest);
            }
        }
    }

    fn remove(&mut self, session_id: &str) {
        if self.ids.remove(session_id) {
            self.order.retain(|known| known != session_id);
        }
    }

    fn contains(&self, session_id: &str) -> bool {
        self.ids.contains(session_id)
    }
}

type DetachedSessionSet = Arc<std::sync::Mutex<DetachedSessions>>;

const SESSION_PARENT_LIMIT: usize = 1024;

struct ParentEntry {
    parent: String,
    target_id: Option<String>,
}

#[derive(Default)]
struct SessionParents {
    entries: HashMap<String, ParentEntry>,
    order: VecDeque<String>,
}

impl SessionParents {
    fn insert(&mut self, session_id: &str, parent: &str, target_id: Option<&str>) {
        let entry = ParentEntry {
            parent: parent.to_string(),
            target_id: target_id.map(str::to_string),
        };
        if self.entries.insert(session_id.to_string(), entry).is_some() {
            return;
        }
        self.order.push_back(session_id.to_string());
        while self.entries.len() > SESSION_PARENT_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn take_subtree(&mut self, root: &str) -> Vec<String> {
        let mut tree = vec![root.to_string()];
        let mut next = 0;
        let mut removed_any = false;
        while next < tree.len() {
            if self.entries.remove(&tree[next]).is_some() {
                removed_any = true;
            }
            let children: Vec<String> = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.parent == tree[next])
                .map(|(child, _)| child.clone())
                .collect();
            tree.extend(children);
            next += 1;
        }
        if removed_any {
            self.order.retain(|sid| self.entries.contains_key(sid));
        }
        tree
    }

    fn take_target(&mut self, target_id: &str) -> Vec<String> {
        let sessions: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.target_id.as_deref() == Some(target_id))
            .map(|(sid, _)| sid.clone())
            .collect();
        let mut gone = Vec::new();
        for sid in sessions {
            if self.entries.contains_key(&sid) {
                gone.extend(self.take_subtree(&sid));
            }
        }
        gone
    }
}

type CrashedSessionSet = Arc<std::sync::Mutex<HashSet<Option<String>>>>;

const ENABLED_DOMAIN_SESSION_LIMIT: usize = 1024;

fn is_tracked_domain_enable(method: &str) -> bool {
    matches!(method, "DOM.enable" | "Accessibility.enable")
}

fn disabled_domain_enable_method(method: &str) -> Option<&'static str> {
    match method {
        "DOM.disable" => Some("DOM.enable"),
        "Accessibility.disable" => Some("Accessibility.enable"),
        _ => None,
    }
}

/// Tracks no-param domain enables (`DOM.enable`, `Accessibility.enable`) per
/// normalized CDP session ID so repeat snapshots skip redundant enable RPCs.
#[derive(Default)]
struct EnabledDomains {
    entries: HashMap<Option<String>, HashSet<String>>,
    order: VecDeque<Option<String>>,
}

impl EnabledDomains {
    fn contains(&self, session_id: &Option<String>, method: &str) -> bool {
        self.entries
            .get(session_id)
            .is_some_and(|methods| methods.contains(method))
    }

    fn insert(&mut self, session_id: Option<String>, method: &str) {
        if let Some(methods) = self.entries.get_mut(&session_id) {
            methods.insert(method.to_string());
            return;
        }
        while self.order.len() >= ENABLED_DOMAIN_SESSION_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(session_id.clone());
        let mut methods = HashSet::new();
        methods.insert(method.to_string());
        self.entries.insert(session_id, methods);
    }

    fn remove_domain(&mut self, session_id: &Option<String>, method: &str) {
        if let Some(methods) = self.entries.get_mut(session_id) {
            methods.remove(method);
            if methods.is_empty() {
                self.entries.remove(session_id);
                self.order.retain(|known| known != session_id);
            }
        }
    }

    fn remove_session(&mut self, session_id: &Option<String>) {
        if self.entries.remove(session_id).is_some() {
            self.order.retain(|known| known != session_id);
        }
    }
}

type EnabledDomainSet = Arc<std::sync::Mutex<EnabledDomains>>;

fn lock_enabled_domains(
    enabled_domains: &EnabledDomainSet,
) -> std::sync::MutexGuard<'_, EnabledDomains> {
    enabled_domains
        .lock()
        .expect("enabled_domains mutex poisoned")
}

const TARGET_CRASHED_MESSAGE: &str = "Target crashed: reload the page or navigate to bring it back";

pub fn is_target_crashed_error(error: &str) -> bool {
    command_error_reason(error) == Some(TARGET_CRASHED_MESSAGE)
}

fn needs_renderer(method: &str) -> bool {
    let Some((domain, command)) = method.split_once('.') else {
        return true;
    };
    match domain {
        "Browser" | "Fetch" | "IO" | "Security" | "Storage" | "Target" | "Tracing" => false,
        "Page" => !matches!(
            command,
            "bringToFront"
                | "getNavigationHistory"
                | "handleJavaScriptDialog"
                | "navigate"
                | "navigateToHistoryEntry"
                | "reload"
                | "screencastFrameAck"
                | "setWebLifecycleState"
                | "startScreencast"
                | "stopScreencast"
        ),
        "Network" => !matches!(
            command,
            "clearBrowserCookies" | "getAllCookies" | "getCookies" | "setCookies"
        ),
        "Emulation" => !matches!(
            command,
            "setDeviceMetricsOverride" | "setGeolocationOverride"
        ),
        _ => true,
    }
}

const SESSION_DETACHED_PREFIX: &str = "Target closed: CDP session";

fn session_detached_message(session_id: &str) -> String {
    format!("{} {} detached", SESSION_DETACHED_PREFIX, session_id)
}

/// Chrome's protocol error for a command sent to a session it no longer has.
const SESSION_NOT_FOUND_MESSAGE: &str = "Session with given id not found";

fn command_error_reason(error: &str) -> Option<&str> {
    let (method, reason) = error.strip_prefix("CDP error (")?.split_once("): ")?;
    let is_method = !method.is_empty()
        && method
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    is_method.then_some(reason)
}

/// Whether a command failed because its CDP session no longer exists: the
/// session detached before or while the command was pending, or Chrome no
/// longer knows the session id.
///
/// Only the whole error that `send_command` returns for such a command
/// matches. Other errors can carry page-controlled text (for example the
/// description of an exception thrown while a script was injected), and
/// that text must not pass as a detach.
pub fn is_session_detached_error(error: &str) -> bool {
    let Some(reason) = command_error_reason(error) else {
        return false;
    };
    if let Some(session_id) = reason
        .strip_prefix(SESSION_DETACHED_PREFIX)
        .and_then(|rest| rest.strip_prefix(' '))
        .and_then(|rest| rest.strip_suffix(" detached"))
    {
        return !session_id.is_empty() && !session_id.contains(char::is_whitespace);
    }
    reason
        .strip_prefix(SESSION_NOT_FOUND_MESSAGE)
        .is_some_and(|rest| rest.is_empty() || rest == ".")
}

type WsTx = Arc<
    Mutex<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
    >,
>;

/// Sessions whose events go to one private receiver instead of the broadcast.
type PrivateSessions = Arc<std::sync::Mutex<HashMap<String, mpsc::Sender<CdpEvent>>>>;

/// Events buffered for a private session receiver that has fallen behind.
/// Newer events are dropped once it is full; a screencast consumer that
/// cannot keep up should lose frames, not stall the reader.
const PRIVATE_SESSION_BUFFER: usize = 16;

enum MethodTapSender {
    Unbounded(mpsc::UnboundedSender<CdpEvent>),
    /// A bounded tap, and the flag a consumer checks to learn that it missed an
    /// event. A caller that must not conclude the stream was complete asks for
    /// the flag through `subscribe_methods_bounded_with_loss`.
    Bounded(mpsc::Sender<CdpEvent>, Option<Arc<AtomicBool>>),
}

impl MethodTapSender {
    fn is_closed(&self) -> bool {
        match self {
            Self::Unbounded(tx) => tx.is_closed(),
            Self::Bounded(tx, _) => tx.is_closed(),
        }
    }

    fn deliver(&self, event: CdpEvent) -> bool {
        match self {
            Self::Unbounded(tx) => tx.send(event).is_ok(),
            Self::Bounded(tx, dropped) => match tx.try_send(event) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // The tap lost an event, so its consumer can never claim the
                    // stream was complete. Keep the tap registered: later events
                    // are still useful.
                    if let Some(dropped) = dropped {
                        dropped.store(true, Ordering::Release);
                    }
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        }
    }
}

/// Lossless or bounded taps for events matching a fixed set of CDP methods.
type MethodTaps = Arc<std::sync::Mutex<Vec<(&'static [&'static str], MethodTapSender)>>>;

/// Interval between WebSocket ping frames sent to keep the connection alive
/// through intermediate proxies (reverse proxies, load balancers, service meshes).
const WS_KEEPALIVE_INTERVAL_SECS: u64 = 30;
const TRANSPORT_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const CONNECTION_CLOSED_ERROR: &str = "CDP connection closed";

/// Whether a `send_command` error reports the transport going away (closed
/// socket, failed write, or a reader that stopped answering) rather than the
/// browser answering with a protocol error.
pub fn is_transport_failure_error(error: &str) -> bool {
    error == CONNECTION_CLOSED_ERROR
        || error == "CDP response channel closed"
        || error.starts_with("Failed to send CDP command: ")
}

fn normalize_websocket_root_path(url: &str) -> String {
    let Some(scheme_end) = url.find("://").map(|index| index + 3) else {
        return url.to_string();
    };
    let authority = &url[scheme_end..];
    let Some(query_offset) = authority.find('?') else {
        return url.to_string();
    };
    if authority[..query_offset].contains('/') {
        return url.to_string();
    }
    let query_index = scheme_end + query_offset;
    format!("{}/{}", &url[..query_index], &url[query_index..])
}

/// Raw incoming CDP message (text) broadcast to all subscribers.
/// Used by the inspect proxy to forward responses and events to DevTools.
#[derive(Debug, Clone)]
pub struct RawCdpMessage {
    pub text: String,
    pub session_id: Option<String>,
}

#[derive(Deserialize)]
struct CdpIdEnvelope {
    id: Option<u64>,
    #[serde(rename = "result")]
    _result: Option<IgnoredAny>,
    #[serde(rename = "error")]
    _error: Option<IgnoredAny>,
    #[serde(rename = "method")]
    _method: Option<IgnoredAny>,
    #[serde(rename = "params")]
    _params: Option<IgnoredAny>,
    #[serde(rename = "sessionId")]
    _session_id: Option<IgnoredAny>,
}

fn sanitize_lone_surrogates(msg: &str) -> Option<String> {
    const ESCAPE_LEN: usize = 6;
    const HIGH_START: u32 = 0xD800;
    const LOW_START: u32 = 0xDC00;
    const SURROGATE_END: u32 = 0xE000;

    let read_escape = |bytes: &[u8], at: usize| -> Option<u32> {
        let end = at.checked_add(ESCAPE_LEN)?;
        if end > bytes.len() || bytes[at] != b'\\' || bytes[at + 1] != b'u' {
            return None;
        }
        let hex = &bytes[at + 2..end];
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };

    let bytes = msg.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] != b'u' {
            i += 2;
            continue;
        }

        let Some(unit) = read_escape(bytes, i) else {
            i += 1;
            continue;
        };

        let is_high = (HIGH_START..LOW_START).contains(&unit);
        let is_low = (LOW_START..SURROGATE_END).contains(&unit);
        let paired = is_high
            && read_escape(bytes, i + ESCAPE_LEN)
                .is_some_and(|next| (LOW_START..SURROGATE_END).contains(&next));

        if paired {
            i += ESCAPE_LEN * 2;
            continue;
        }

        if is_high || is_low {
            let buf = out.get_or_insert_with(String::new);
            buf.push_str(&msg[copied..i]);
            buf.push(char::REPLACEMENT_CHARACTER);
            copied = i + ESCAPE_LEN;
        }
        i += ESCAPE_LEN;
    }

    if let Some(buf) = out.as_mut() {
        buf.push_str(&msg[copied..]);
    }

    out
}

fn extract_command_id(msg: &str) -> Option<u64> {
    let envelope: CdpIdEnvelope = serde_json::from_str(msg).ok()?;
    envelope.id.filter(|id| *id > 0)
}

/// Response envelope for [`CdpClient::send_command_typed_raw`]. Unknown fields,
/// `sessionId` among them, are ignored.
#[derive(Deserialize)]
struct RawCommandResponse<T> {
    result: Option<T>,
    error: Option<CdpError>,
}

/// Read the command id from a CDP response without parsing the message.
///
/// Responses start with `{"id":<number>,`, so the id is available from the
/// first bytes even when the payload is megabytes of JSON. Returns `None` for
/// anything that is not shaped like a response envelope, which sends the
/// message down the normal parsed path.
fn leading_response_id(msg: &str) -> Option<u64> {
    let rest = msg.strip_prefix("{\"id\":")?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 || end > 20 {
        return None;
    }
    if !matches!(rest.as_bytes().get(end), None | Some(b',') | Some(b'}')) {
        return None;
    }
    rest[..end].parse::<u64>().ok().filter(|id| *id > 0)
}

fn take_commands<T>(
    pending: &mut HashMap<u64, PendingCommand<T>>,
    matches: &impl Fn(&CommandRoute) -> bool,
) -> Vec<(u64, PendingCommand<T>)> {
    let ids: Vec<u64> = pending
        .iter()
        .filter(|(_, command)| matches(&command.route))
        .map(|(id, _)| *id)
        .collect();
    ids.into_iter()
        .filter_map(|id| pending.remove(&id).map(|command| (id, command)))
        .collect()
}

fn fail_commands(
    pending: &mut HashMap<u64, PendingCommand<CdpMessage>>,
    raw_pending: &mut HashMap<u64, PendingCommand<String>>,
    message: &str,
    matches: impl Fn(&CommandRoute) -> bool,
) {
    for (id, command) in take_commands(pending, &matches) {
        let _ = command.tx.send(CdpMessage {
            id: Some(id),
            result: None,
            error: Some(CdpError {
                code: None,
                message: message.to_string(),
                data: None,
            }),
            method: None,
            params: None,
            session_id: command.route.session_id,
        });
    }
    for (id, command) in take_commands(raw_pending, &matches) {
        let _ = command
            .tx
            .send(serde_json::json!({ "id": id, "error": { "message": message } }).to_string());
    }
}

async fn release_detached_sessions(
    pending: &PendingMap,
    raw_pending: &RawPendingMap,
    detached: &DetachedSessionSet,
    crashed: &CrashedSessionSet,
    enabled_domains: &EnabledDomainSet,
    sessions: &[String],
) {
    let mut pending = pending.lock().await;
    let mut raw_pending = raw_pending.lock().await;
    for session_id in sessions {
        detached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id);
        crashed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&Some(session_id.clone()));
        lock_enabled_domains(enabled_domains).remove_session(&Some(session_id.clone()));
        fail_commands(
            &mut pending,
            &mut raw_pending,
            &session_detached_message(session_id),
            |route| route.session_id.as_deref() == Some(session_id.as_str()),
        );
    }
}

async fn release_crashed_session(
    pending: &PendingMap,
    raw_pending: &RawPendingMap,
    crashed: &CrashedSessionSet,
    enabled_domains: &EnabledDomainSet,
    session_id: Option<&str>,
) {
    let mut pending = pending.lock().await;
    let mut raw_pending = raw_pending.lock().await;
    let key = session_id.map(str::to_string);
    crashed
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone());
    lock_enabled_domains(enabled_domains).remove_session(&key);
    fail_commands(
        &mut pending,
        &mut raw_pending,
        TARGET_CRASHED_MESSAGE,
        |route| route.needs_renderer && route.session_id.as_deref() == session_id,
    );
}

pub struct CdpClient {
    ws_tx: WsTx,
    socket: socket2::Socket,
    closed: watch::Sender<bool>,
    connected_at: std::time::Instant,
    last_rx_ms: Arc<AtomicU64>,
    close_complete: AtomicBool,
    close_lock: Mutex<()>,
    next_id: AtomicU64,
    pending: PendingMap,
    raw_pending: RawPendingMap,
    event_tx: broadcast::Sender<CdpEvent>,
    maintenance_wake: Arc<OnceLock<Arc<Notify>>>,
    raw_tx: broadcast::Sender<RawCdpMessage>,
    /// Payloads of the Pong frames the reader observed, so a caller can prove
    /// the socket still round-trips while a command reply is slow.
    pong_tx: broadcast::Sender<Vec<u8>>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
    keepalive_handle: Mutex<Option<JoinHandle<()>>>,
    private_sessions: PrivateSessions,
    method_taps: MethodTaps,
    detached_sessions: DetachedSessionSet,
    crashed_sessions: CrashedSessionSet,
    enabled_domains: EnabledDomainSet,
    /// Gate serializing `Page.captureScreenshot` against other screenshots,
    /// input dispatch, and device-metrics updates while screenshot-mode
    /// recording is active. `None` when no screenshot-mode recording is running.
    screenshot_gate: ScreenshotGateSlot,
}

struct ScreenshotGateState {
    gate: Option<Arc<RwLock<()>>>,
    leases: usize,
}

type ScreenshotGateSlot = Arc<std::sync::Mutex<ScreenshotGateState>>;

/// RAII lease that keeps the client's screenshot gate active for the lifetime
/// of a screenshot-mode recording take.
pub struct ScreenshotGateLease {
    slot: ScreenshotGateSlot,
    gate: Arc<RwLock<()>>,
}

impl Drop for ScreenshotGateLease {
    fn drop(&mut self) {
        let mut state = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        state.leases = state.leases.saturating_sub(1);
        if state.leases > 0 {
            return;
        }
        if !state
            .gate
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.gate))
        {
            return;
        }
        if self.gate.try_write().is_ok() {
            state.gate = None;
            return;
        }
        drop(state);
        let slot = self.slot.clone();
        let gate = self.gate.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _write = gate.clone().write_owned().await;
                let mut state = slot.lock().unwrap_or_else(|e| e.into_inner());
                if state.leases == 0
                    && state
                        .gate
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &gate))
                {
                    state.gate = None;
                }
            });
        }
    }
}

enum ScreenshotGateGuard {
    None,
    Read(#[allow(dead_code)] OwnedRwLockReadGuard<()>),
    Write(InFlightScreenshot),
}

struct InFlightScreenshot {
    guard: Option<OwnedRwLockWriteGuard<()>>,
    pending: PendingMap,
    id: u64,
    rx: Option<oneshot::Receiver<CdpMessage>>,
    settled: bool,
    deadline: tokio::time::Instant,
}

impl Drop for InFlightScreenshot {
    fn drop(&mut self) {
        if self.settled || self.rx.is_none() {
            return;
        }
        let Some(guard) = self.guard.take() else {
            return;
        };
        let Some(rx) = self.rx.take() else {
            return;
        };
        let pending = self.pending.clone();
        let id = self.id;
        let deadline = self.deadline;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let _guard = guard;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(remaining, rx).await.is_err() {
                pending.lock().await.remove(&id);
            }
        });
    }
}

/// Removes a pending entry if `send_command` is cancelled mid-await (e.g. an
/// outer timeout on the liveness probe), so a command whose response never
/// comes can't leak until the connection closes (#1528). Normal exits disarm
/// it via `done`.
struct PendingGuard {
    pending: PendingMap,
    raw_pending: RawPendingMap,
    id: u64,
    done: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let pending = self.pending.clone();
        let raw_pending = self.raw_pending.clone();
        let id = self.id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                pending.lock().await.remove(&id);
                raw_pending.lock().await.remove(&id);
            });
        }
    }
}

fn cdp_websocket_connect_error(error: tokio_tungstenite::tungstenite::Error) -> String {
    if let tokio_tungstenite::tungstenite::Error::Http(response) = &error {
        if matches!(response.status().as_u16(), 401 | 403) {
            return format!(
                "CDP authentication failed (HTTP {})",
                response.status().as_u16()
            );
        }
    }
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        if let Some(tls) = current.downcast_ref::<rustls::Error>() {
            return format!("CDP TLS error: {tls}");
        }
        if current.is::<tokio_tungstenite::tungstenite::error::TlsError>() {
            return format!("CDP TLS error: {error}");
        }
        cause = current.source();
    }
    format!("CDP WebSocket connect failed: {error}")
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_headers(url, None).await
    }

    pub async fn connect_with_headers(
        url: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<Self, String> {
        Self::connect_with_headers_and_tls(url, headers, &crate::tls::TrustOptions::default()).await
    }

    pub async fn connect_with_headers_and_tls(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
    ) -> Result<Self, String> {
        let normalized_url = normalize_websocket_root_path(url);
        let request = crate::native::connect::Endpoint::websocket_request(
            &normalized_url,
            headers.as_deref().unwrap_or_default(),
        )?;

        let ws_config = crate::native::connect::websocket_config();

        let connector = if url::Url::parse(&normalized_url)
            .is_ok_and(|parsed| parsed.scheme().eq_ignore_ascii_case("wss"))
        {
            crate::tls::tungstenite_connector(trust)?
        } else {
            None
        };

        Self::connect_request(request, ws_config, connector).await
    }

    async fn connect_request(
        request: Request<()>,
        ws_config: WebSocketConfig,
        connector: Option<Connector>,
    ) -> Result<Self, String> {
        let ws_stream = super::proxy::connect(request, Some(ws_config), connector)
            .await
            .map_err(|error| match error {
                super::proxy::ConnectError::Routing(message) => {
                    format!("CDP WebSocket connect failed: {message}")
                }
                super::proxy::ConnectError::Handshake(error) => cdp_websocket_connect_error(*error),
            })?;

        Self::from_stream(ws_stream)
    }

    /// Creates a client from an already connected WebSocket.
    pub fn from_stream(
        ws_stream: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> Result<Self, String> {
        enable_tcp_keepalive(ws_stream.get_ref());
        let tcp_stream = underlying_tcp_stream(ws_stream.get_ref())
            .ok_or_else(|| "Unsupported CDP stream type".to_string())?;
        let socket = socket2::SockRef::from(tcp_stream)
            .try_clone()
            .map_err(|error| format!("Failed to duplicate CDP socket: {}", error))?;

        let (ws_tx, mut ws_rx) = ws_stream.split();
        let ws_tx = Arc::new(Mutex::new(ws_tx));

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let raw_pending: RawPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, _) = broadcast::channel(4096);
        let maintenance_wake = Arc::new(OnceLock::<Arc<Notify>>::new());
        let (raw_tx, _) = broadcast::channel(4096);
        let (pong_tx, _) = broadcast::channel(16);
        let (closed, mut closed_rx) = watch::channel(false);
        let connected_at = std::time::Instant::now();
        let last_rx_ms = Arc::new(AtomicU64::new(u64::MAX));

        let private_sessions: PrivateSessions = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let method_taps: MethodTaps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let detached_sessions: DetachedSessionSet = Arc::default();
        let crashed_sessions: CrashedSessionSet = Arc::default();
        let enabled_domains: EnabledDomainSet = Arc::default();
        let screenshot_gate: ScreenshotGateSlot =
            Arc::new(std::sync::Mutex::new(ScreenshotGateState {
                gate: None,
                leases: 0,
            }));

        let pending_clone = pending.clone();
        let raw_pending_clone = raw_pending.clone();
        let event_tx_clone = event_tx.clone();
        let reader_wake = maintenance_wake.clone();
        let raw_tx_clone = raw_tx.clone();
        let pong_tx_clone = pong_tx.clone();
        let closed_reader = closed.clone();
        let last_rx_reader = last_rx_ms.clone();
        let private_clone = private_sessions.clone();
        let taps_clone = method_taps.clone();
        let detached_clone = detached_sessions.clone();
        let crashed_clone = crashed_sessions.clone();
        let enabled_domains_clone = enabled_domains.clone();

        let reader_handle = tokio::spawn(async move {
            let mut parents = SessionParents::default();
            while let Some(msg) = ws_rx.next().await {
                // Accept both Text and Binary frames — remote CDP proxies
                // (e.g. Browserless) may send responses as Binary frames.
                let msg = match msg {
                    Ok(Message::Text(text)) => {
                        last_rx_reader
                            .store(connected_at.elapsed().as_millis() as u64, Ordering::Relaxed);
                        text
                    }
                    Ok(Message::Binary(data)) => {
                        last_rx_reader
                            .store(connected_at.elapsed().as_millis() as u64, Ordering::Relaxed);
                        match String::from_utf8(data) {
                            Ok(text) => text,
                            Err(_) => continue,
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                            let reason = frame
                                .as_ref()
                                .map(|f| format!("code={}, reason={}", f.code, f.reason))
                                .unwrap_or_else(|| "no frame".to_string());
                            let _ =
                                writeln!(std::io::stderr(), "[cdp] WebSocket Close: {}", reason);
                        }
                        break;
                    }
                    Ok(Message::Pong(payload)) => {
                        last_rx_reader
                            .store(connected_at.elapsed().as_millis() as u64, Ordering::Relaxed);
                        let _ = pong_tx_clone.send(payload);
                        continue;
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                            let _ = writeln!(std::io::stderr(), "[cdp] WebSocket Error: {}", e);
                        }
                        break;
                    }
                };

                // Broadcast raw message for inspect proxy subscribers before typed parse,
                // so messages with negative IDs (used by the inspect proxy) are still delivered.
                if raw_tx_clone.receiver_count() > 0 {
                    let session_id = serde_json::from_str::<serde_json::Value>(&msg)
                        .ok()
                        .and_then(|v| v.get("sessionId")?.as_str().map(String::from));
                    let _ = raw_tx_clone.send(RawCdpMessage {
                        text: msg.clone(),
                        session_id,
                    });
                }

                // Responses registered for raw delivery skip the `Value` parse
                // entirely: the caller deserializes the payload once, straight
                // from this text (large accessibility trees).
                if let Some(id) = leading_response_id(&msg) {
                    let waiter = raw_pending_clone.lock().await.remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.tx.send(msg);
                        continue;
                    }
                }

                let parsed: CdpMessage = match serde_json::from_str(&msg) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        let repaired = sanitize_lone_surrogates(&msg);
                        let candidate = repaired.as_deref().unwrap_or(&msg);
                        match serde_json::from_str(candidate) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                if let Some(id) = extract_command_id(candidate) {
                                    // Hand the unparsable text to a raw waiter
                                    // so it fails fast instead of timing out.
                                    let raw_waiter = raw_pending_clone.lock().await.remove(&id);
                                    if let Some(waiter) = raw_waiter {
                                        let _ = waiter.tx.send(candidate.to_string());
                                        continue;
                                    }
                                    let waiter = pending_clone.lock().await.remove(&id);
                                    if let Some(waiter) = waiter {
                                        let _ = waiter.tx.send(CdpMessage {
                                            id: Some(id),
                                            result: None,
                                            error: Some(CdpError {
                                                code: None,
                                                message: format!(
                                                    "Malformed CDP response: {}",
                                                    error
                                                ),
                                                data: None,
                                            }),
                                            method: None,
                                            params: None,
                                            session_id: None,
                                        });
                                    }
                                }
                                continue;
                            }
                        }
                    }
                };

                if let Some(id) = parsed.id {
                    // Responses from servers that do not lead with the id still
                    // reach a raw waiter, at the cost of the parse above.
                    let raw_waiter = raw_pending_clone.lock().await.remove(&id);
                    if let Some(waiter) = raw_waiter {
                        let _ = waiter.tx.send(msg);
                        continue;
                    }
                    // Response to a command
                    let mut pending = pending_clone.lock().await;
                    if let Some(waiter) = pending.remove(&id) {
                        let _ = waiter.tx.send(parsed);
                    }
                } else if let Some(ref method) = parsed.method {
                    // Event
                    let event = CdpEvent {
                        method: method.clone(),
                        params: parsed.params.clone().unwrap_or(Value::Null),
                        session_id: parsed.session_id.clone(),
                    };
                    // Chrome never answers a command to a detached session.
                    // Settle the session before subscribers see the event, so
                    // a handler reacting to it cannot send into the gap.
                    let target_session = event.params.get("sessionId").and_then(Value::as_str);
                    match (event.method.as_str(), target_session) {
                        ("Target.detachedFromTarget", Some(sid)) => {
                            let gone = parents.take_subtree(sid);
                            release_detached_sessions(
                                &pending_clone,
                                &raw_pending_clone,
                                &detached_clone,
                                &crashed_clone,
                                &enabled_domains_clone,
                                &gone,
                            )
                            .await;
                        }
                        ("Target.attachedToTarget", Some(sid)) => {
                            if let Some(parent) = &event.session_id {
                                let target_id = event
                                    .params
                                    .get("targetInfo")
                                    .and_then(|info| info.get("targetId"))
                                    .and_then(Value::as_str);
                                parents.insert(sid, parent, target_id);
                            }
                            detached_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(sid);
                            crashed_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&Some(sid.to_string()));
                            lock_enabled_domains(&enabled_domains_clone)
                                .remove_session(&Some(sid.to_string()));
                        }
                        ("Target.targetDestroyed", _) => {
                            if let Some(tid) = event.params.get("targetId").and_then(Value::as_str)
                            {
                                let gone = parents.take_target(tid);
                                if !gone.is_empty() {
                                    release_detached_sessions(
                                        &pending_clone,
                                        &raw_pending_clone,
                                        &detached_clone,
                                        &crashed_clone,
                                        &enabled_domains_clone,
                                        &gone,
                                    )
                                    .await;
                                }
                            }
                        }
                        ("Inspector.targetCrashed", _) => {
                            release_crashed_session(
                                &pending_clone,
                                &raw_pending_clone,
                                &crashed_clone,
                                &enabled_domains_clone,
                                event.session_id.as_deref(),
                            )
                            .await;
                        }
                        ("Inspector.targetReloadedAfterCrash", _) => {
                            crashed_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&event.session_id);
                            lock_enabled_domains(&enabled_domains_clone)
                                .remove_session(&event.session_id);
                        }
                        ("Page.frameNavigated", _) => {
                            let is_main_frame = event
                                .params
                                .get("frame")
                                .and_then(Value::as_object)
                                .is_some_and(|frame| {
                                    frame
                                        .get("parentId")
                                        .and_then(Value::as_str)
                                        .is_none_or(str::is_empty)
                                });
                            if is_main_frame {
                                crashed_clone
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&event.session_id);
                            }
                        }
                        _ => {}
                    }
                    let routed = event.session_id.as_deref().is_some_and(|sid| {
                        let mut routes = private_clone.lock().unwrap_or_else(|e| e.into_inner());
                        match routes.get(sid) {
                            Some(tx) => match tx.try_send(event.clone()) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    routes.remove(sid);
                                    false
                                }
                            },
                            None => false,
                        }
                    });
                    if !routed {
                        let mut taps = taps_clone.lock().unwrap_or_else(|e| e.into_inner());
                        taps.retain(|(methods, tx)| {
                            !tx.is_closed()
                                && (!methods.contains(&event.method.as_str())
                                    || tx.deliver(event.clone()))
                        });
                        drop(taps);
                        let _ = event_tx_clone.send(event);
                        if let Some(wake) = reader_wake.get() {
                            wake.notify_one();
                        }
                    }
                }
            }

            // Reader loop exited (connection closed or error). Drop all pending
            // command senders so callers get an immediate channel-closed error
            // instead of waiting for the 30-second timeout.
            closed_reader.send_replace(true);
            // Every tap ends with the reader, so a consumer waiting on one sees
            // the end now instead of waiting out its own deadline.
            taps_clone.lock().unwrap_or_else(|e| e.into_inner()).clear();
            pending_clone.lock().await.clear();
            raw_pending_clone.lock().await.clear();
        });

        // Spawn a keepalive task that sends WebSocket Ping frames at a regular
        // interval. This prevents intermediate proxies (Envoy, nginx, OpenResty,
        // cloud load balancers) from closing idle WebSocket connections. A failed
        // send means the socket is gone, so it is marked closed here instead of
        // waiting for the reader, which may never see the drop.
        let keepalive_tx = ws_tx.clone();
        let closed_keepalive = closed.clone();
        let keepalive_handle = tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(WS_KEEPALIVE_INTERVAL_SECS);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = closed_rx.changed() => break,
                }
                let mut tx = keepalive_tx.lock().await;
                if *closed_rx.borrow() {
                    break;
                }
                if tx.send(Message::Ping(Vec::new())).await.is_err() {
                    closed_keepalive.send_replace(true);
                    break;
                }
            }
        });

        Ok(Self {
            ws_tx,
            socket,
            closed,
            connected_at,
            last_rx_ms,
            close_complete: AtomicBool::new(false),
            close_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
            pending,
            raw_pending,
            event_tx,
            maintenance_wake,
            raw_tx,
            pong_tx,
            reader_handle: Mutex::new(Some(reader_handle)),
            keepalive_handle: Mutex::new(Some(keepalive_handle)),
            private_sessions,
            method_taps,
            detached_sessions,
            crashed_sessions,
            enabled_domains,
            screenshot_gate,
        })
    }

    /// Enable the screenshot gate for the duration of a screenshot-mode
    /// recording take. Dropping the returned lease disables the gate once no
    /// lease or retained capture remains.
    pub fn enable_screenshot_gate(&self) -> ScreenshotGateLease {
        let mut state = self
            .screenshot_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let gate = state
            .gate
            .get_or_insert_with(|| Arc::new(RwLock::new(())))
            .clone();
        state.leases += 1;
        ScreenshotGateLease {
            slot: self.screenshot_gate.clone(),
            gate,
        }
    }

    async fn acquire_screenshot_gate(&self, method: &str) -> ScreenshotGateGuard {
        let is_write = method == "Page.captureScreenshot";
        let is_read = !is_write
            && (method.starts_with("Input.")
                || method == "Emulation.setDeviceMetricsOverride"
                || method == "Emulation.clearDeviceMetricsOverride");
        if !is_write && !is_read {
            return ScreenshotGateGuard::None;
        }
        let gate = self
            .screenshot_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gate
            .clone();
        let Some(gate) = gate else {
            return ScreenshotGateGuard::None;
        };
        if is_write {
            ScreenshotGateGuard::Write(InFlightScreenshot {
                guard: Some(gate.write_owned().await),
                pending: self.pending.clone(),
                id: 0,
                rx: None,
                settled: false,
                deadline: tokio::time::Instant::now(),
            })
        } else {
            ScreenshotGateGuard::Read(gate.read_owned().await)
        }
    }

    fn ensure_answerable(&self, method: &str, route: &CommandRoute) -> Result<(), String> {
        if let Some(session_id) = route.session_id.as_deref() {
            let detached = self
                .detached_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(session_id);
            if detached {
                return Err(format!(
                    "CDP error ({}): {}",
                    method,
                    session_detached_message(session_id)
                ));
            }
        }
        let crashed = route.needs_renderer
            && self
                .crashed_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&route.session_id);
        if crashed {
            return Err(format!(
                "CDP error ({}): {}",
                method, TARGET_CRASHED_MESSAGE
            ));
        }
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), String> {
        if !self.is_transport_open() {
            Err(CONNECTION_CLOSED_ERROR.to_string())
        } else {
            Ok(())
        }
    }

    /// Whether the WebSocket transport is still open. A slow command reply or a
    /// protocol error does not close it: only an observed EOF/close, a failed
    /// keepalive Ping, or a failed probe Ping does.
    pub fn is_transport_open(&self) -> bool {
        !*self.closed.borrow()
    }

    /// The closed state is retained even for subscribers that arrive after EOF.
    pub fn disconnect_signal(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }

    pub fn last_rx_elapsed(&self) -> Option<Duration> {
        let last_ms = self.last_rx_ms.load(Ordering::Relaxed);
        if last_ms == u64::MAX {
            return None;
        }
        let now_ms = self.connected_at.elapsed().as_millis() as u64;
        Some(Duration::from_millis(now_ms.saturating_sub(last_ms)))
    }

    /// Proves the socket still round-trips by sending a WebSocket Ping with a
    /// unique payload and waiting for the matching Pong.
    ///
    /// A command reply can stall on a wedged renderer while the socket is fine,
    /// and a silently dropped socket leaves `closed` false until the reader
    /// notices. Only a Pong within `timeout` says the transport is alive; a
    /// failed send marks the socket closed. The whole exchange is bounded, so a
    /// socket that stops draining its write buffer cannot hang the caller.
    pub async fn probe_transport_ping(&self, timeout: Duration) -> bool {
        if !self.is_transport_open() {
            return false;
        }
        matches!(
            tokio::time::timeout(timeout, self.ping_round_trip()).await,
            Ok(true)
        )
    }

    async fn ping_round_trip(&self) -> bool {
        let payload = self
            .next_id
            .fetch_add(1, Ordering::SeqCst)
            .to_be_bytes()
            .to_vec();
        let mut pongs = self.pong_tx.subscribe();
        {
            let mut ws_tx = self.ws_tx.lock().await;
            if !self.is_transport_open() {
                return false;
            }
            if ws_tx.send(Message::Ping(payload.clone())).await.is_err() {
                self.closed.send_replace(true);
                return false;
            }
        }
        loop {
            match pongs.recv().await {
                Ok(seen) if seen == payload => return true,
                // Keepalive pongs carry an empty payload and say nothing about
                // this probe.
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return false,
            }
        }
    }

    async fn abort_task(handle: &Mutex<Option<JoinHandle<()>>>) {
        let Some(task) = handle.lock().await.take() else {
            return;
        };
        task.abort();
        let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, task).await;
    }

    pub async fn close(&self) {
        let _close_guard = self.close_lock.lock().await;
        if self.close_complete.load(Ordering::SeqCst) {
            return;
        }
        self.closed.send_replace(true);
        Self::abort_task(&self.keepalive_handle).await;

        let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, async {
            let mut ws_tx = self.ws_tx.lock().await;
            let _ = ws_tx.close().await;
        })
        .await;

        let _ = self.socket.shutdown(Shutdown::Both);
        Self::abort_task(&self.reader_handle).await;
        // An aborted reader cannot run its own cleanup, so closing ends every tap
        // here too: a consumer waiting on one sees the end, not a full deadline.
        self.method_taps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending.lock().await.clear();
        self.raw_pending.lock().await.clear();
        self.close_complete.store(true, Ordering::SeqCst);
    }

    pub async fn send_command(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        let route = CommandRoute {
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            needs_renderer: needs_renderer(method),
        };
        let is_no_params = params.is_none();
        let tracked_session_key = route.session_id.clone();
        self.ensure_answerable(method, &route)?;
        if let Some(enable_method) = disabled_domain_enable_method(method) {
            lock_enabled_domains(&self.enabled_domains)
                .remove_domain(&tracked_session_key, enable_method);
        }
        let mut screenshot_guard = self.acquire_screenshot_gate(method).await;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);

        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params,
            session_id: route.session_id.clone(),
        };

        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let (tx, rx) = oneshot::channel();
        let mut command_rx = Some(rx);

        // Cleans up the pending entry if this future is cancelled mid-await (#1528).
        let mut guard = PendingGuard {
            pending: self.pending.clone(),
            raw_pending: self.raw_pending.clone(),
            id,
            done: false,
        };

        {
            let mut ws_tx = self.ws_tx.lock().await;
            self.ensure_open()?;
            let mut pending = self.pending.lock().await;
            if let Err(error) = self.ensure_answerable(method, &route) {
                guard.done = true;
                return Err(error);
            }
            pending.insert(id, PendingCommand { route, tx });
            drop(pending);
            if let ScreenshotGateGuard::Write(flight) = &mut screenshot_guard {
                if let Err(error) = std::future::poll_fn(|cx| ws_tx.poll_ready_unpin(cx)).await {
                    self.pending.lock().await.remove(&id);
                    guard.done = true;
                    return Err(format!("Failed to send CDP command: {error}"));
                }
                guard.done = true;
                flight.id = id;
                flight.deadline = tokio::time::Instant::now() + cdp_command_timeout();
                flight.rx = command_rx.take();
                if let Err(error) = ws_tx.start_send_unpin(Message::Text(json)) {
                    self.pending.lock().await.remove(&id);
                    flight.settled = true;
                    return Err(format!("Failed to send CDP command: {error}"));
                }
                if let Err(error) = std::future::poll_fn(|cx| ws_tx.poll_flush_unpin(cx)).await {
                    self.pending.lock().await.remove(&id);
                    flight.settled = true;
                    return Err(format!("Failed to send CDP command: {error}"));
                }
            } else if let Err(error) = ws_tx.send(Message::Text(json)).await {
                self.pending.lock().await.remove(&id);
                guard.done = true;
                return Err(format!("Failed to send CDP command: {error}"));
            }
        }

        let response = if let ScreenshotGateGuard::Write(flight) = &mut screenshot_guard {
            let remaining = flight
                .deadline
                .saturating_duration_since(tokio::time::Instant::now());
            let timed = {
                let waiter = flight.rx.as_mut().expect("screenshot response waiter");
                tokio::time::timeout(remaining, waiter).await
            };
            match timed {
                Ok(Ok(resp)) => {
                    flight.settled = true;
                    resp
                }
                Ok(Err(_)) => {
                    flight.settled = true;
                    return Err("CDP response channel closed".to_string());
                }
                Err(_) => {
                    self.pending.lock().await.remove(&id);
                    flight.settled = true;
                    return Err(format!("CDP command timed out: {method}"));
                }
            }
        } else {
            let rx = command_rx.take().expect("command response waiter");
            match tokio::time::timeout(cdp_command_timeout(), rx).await {
                Ok(Ok(resp)) => {
                    guard.done = true;
                    resp
                }
                Ok(Err(_)) => {
                    guard.done = true;
                    return Err("CDP response channel closed".to_string());
                }
                Err(_) => {
                    guard.done = true;
                    self.pending.lock().await.remove(&id);
                    return Err(format!("CDP command timed out: {}", method));
                }
            }
        };

        if let Some(error) = response.error {
            return Err(format!("CDP error ({}): {}", method, error));
        }
        if is_no_params && is_tracked_domain_enable(method) {
            lock_enabled_domains(&self.enabled_domains).insert(tracked_session_key, method);
        }

        Ok(response.result.unwrap_or(Value::Null))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.event_tx.subscribe()
    }

    /// Wake the daemon after the reader publishes events to the shared broadcast.
    pub(crate) fn wake_maintenance_on_events(&self, wake: Arc<Notify>) {
        if let Err(other) = self.maintenance_wake.set(wake) {
            let same = self
                .maintenance_wake
                .get()
                .is_some_and(|existing| Arc::ptr_eq(existing, &other));
            debug_assert!(
                same,
                "wake_maintenance_on_events called with a distinct Notify"
            );
            if !same {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: ignoring distinct maintenance_wake Notify"
                );
            }
        }
    }

    /// Deliver every event whose method is in `methods` to the returned
    /// receiver without loss. The events still reach the broadcast. Dropping
    /// the receiver ends the tap; closed taps are pruned on subsequent events
    /// and subscriptions.
    pub fn subscribe_methods(
        &self,
        methods: &'static [&'static str],
    ) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut taps = self.method_taps.lock().unwrap_or_else(|e| e.into_inner());
        taps.retain(|(_, existing)| !existing.is_closed());
        taps.push((methods, MethodTapSender::Unbounded(tx)));
        rx
    }

    /// Deliver events whose method is in `methods` into a bounded queue.
    /// Once full, newer matching events are dropped instead of growing memory.
    pub fn subscribe_methods_bounded(
        &self,
        methods: &'static [&'static str],
        capacity: usize,
    ) -> mpsc::Receiver<CdpEvent> {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let mut taps = self.method_taps.lock().unwrap_or_else(|e| e.into_inner());
        taps.retain(|(_, existing)| !existing.is_closed());
        taps.push((methods, MethodTapSender::Bounded(tx, None)));
        rx
    }

    /// [`subscribe_methods_bounded`](Self::subscribe_methods_bounded) plus the
    /// flag that turns `true` when a matching event is dropped because the queue
    /// was full. A consumer that must never claim the stream was complete reads
    /// it; the receiver also ends when the CDP reader exits.
    pub fn subscribe_methods_bounded_with_loss(
        &self,
        methods: &'static [&'static str],
        capacity: usize,
    ) -> (mpsc::Receiver<CdpEvent>, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let mut taps = self.method_taps.lock().unwrap_or_else(|e| e.into_inner());
        // Check under the tap mutex so shutdown cannot clear the taps and
        // then leave a sender registered after the reader has exited.
        if !self.is_transport_open() {
            return (rx, dropped);
        }
        taps.retain(|(_, existing)| !existing.is_closed());
        taps.push((
            methods,
            MethodTapSender::Bounded(tx, Some(Arc::clone(&dropped))),
        ));
        (rx, dropped)
    }

    /// Deliver every event carrying `session_id` to the returned receiver
    /// instead of the broadcast, so a high-volume session (a screencast) is
    /// neither cloned to every subscriber nor able to overflow their buffers.
    /// Events without a session id are unaffected. Call
    /// [`unsubscribe_session`](Self::unsubscribe_session) when done; a dropped
    /// receiver also ends the route on the next event for that session.
    pub fn subscribe_session(&self, session_id: &str) -> mpsc::Receiver<CdpEvent> {
        let (tx, rx) = mpsc::channel(PRIVATE_SESSION_BUFFER);
        self.private_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), tx);
        rx
    }

    pub fn unsubscribe_session(&self, session_id: &str) {
        self.private_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Subscribe to all raw incoming CDP messages (responses + events).
    /// Used by the inspect proxy to forward traffic to the DevTools frontend.
    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        self.raw_tx.subscribe()
    }

    /// Create a lightweight handle for the inspect WebSocket proxy.
    /// Contains only what's needed to forward messages bidirectionally.
    pub fn inspect_handle(&self) -> InspectProxyHandle {
        InspectProxyHandle {
            ws_tx: self.ws_tx.clone(),
            raw_tx: self.raw_tx.clone(),
            closed: self.closed.clone(),
        }
    }

    pub async fn send_command_typed<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
    ) -> Result<R, String> {
        let params_value = serde_json::to_value(params)
            .map_err(|e| format!("Failed to serialize params: {}", e))?;
        let result = self
            .send_command(method, Some(params_value), session_id)
            .await?;
        serde_json::from_value(result)
            .map_err(|e| format!("Failed to deserialize CDP response for {}: {}", method, e))
    }

    pub async fn send_command_no_params(
        &self,
        method: &str,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.send_command(method, None, session_id).await
    }

    /// Enable a parameterless domain (`DOM.enable` or `Accessibility.enable`)
    /// at most once per live CDP session until it is disabled, detached,
    /// crashed, or reloaded.
    pub async fn ensure_domain_enabled(
        &self,
        method: &str,
        session_id: Option<&str>,
    ) -> Result<(), String> {
        let route = CommandRoute {
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            needs_renderer: needs_renderer(method),
        };
        self.ensure_open()?;
        self.ensure_answerable(method, &route)?;
        if is_tracked_domain_enable(method)
            && lock_enabled_domains(&self.enabled_domains).contains(&route.session_id, method)
        {
            return Ok(());
        }
        self.send_command_no_params(method, session_id).await?;
        Ok(())
    }

    /// Send a command and deserialize its `result` straight from the response
    /// text, skipping the intermediate `serde_json::Value`.
    ///
    /// The reader hands the response over unparsed, so the payload is
    /// traversed once instead of twice. Use this for commands whose responses
    /// can be megabytes (the full accessibility tree of a large page).
    pub async fn send_command_typed_raw<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
    ) -> Result<R, String> {
        let route = CommandRoute {
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            needs_renderer: needs_renderer(method),
        };
        self.ensure_answerable(method, &route)?;
        if let Some(enable_method) = disabled_domain_enable_method(method) {
            lock_enabled_domains(&self.enabled_domains)
                .remove_domain(&route.session_id, enable_method);
        }
        let _screenshot_guard = self.acquire_screenshot_gate(method).await;
        let params_value = serde_json::to_value(params)
            .map_err(|e| format!("Failed to serialize params: {}", e))?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params: Some(params_value),
            session_id: route.session_id.clone(),
        };
        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let (tx, rx) = oneshot::channel();

        // Cleans up the pending entry if this future is cancelled mid-await (#1528).
        let mut guard = PendingGuard {
            pending: self.pending.clone(),
            raw_pending: self.raw_pending.clone(),
            id,
            done: false,
        };

        {
            let mut ws_tx = self.ws_tx.lock().await;
            self.ensure_open()?;
            let mut raw_pending = self.raw_pending.lock().await;
            if let Err(error) = self.ensure_answerable(method, &route) {
                guard.done = true;
                return Err(error);
            }
            raw_pending.insert(id, PendingCommand { route, tx });
            drop(raw_pending);
            if let Err(error) = ws_tx.send(Message::Text(json)).await {
                self.raw_pending.lock().await.remove(&id);
                guard.done = true;
                return Err(format!("Failed to send CDP command: {}", error));
            }
        }

        let text = match tokio::time::timeout(cdp_command_timeout(), rx).await {
            Ok(Ok(text)) => {
                guard.done = true;
                text
            }
            Ok(Err(_)) => {
                guard.done = true;
                return Err("CDP response channel closed".to_string());
            }
            Err(_) => {
                guard.done = true;
                self.raw_pending.lock().await.remove(&id);
                return Err(format!("CDP command timed out: {}", method));
            }
        };

        let parse = |text: &str| -> Result<RawCommandResponse<R>, String> {
            serde_json::from_str(text)
                .map_err(|e| format!("Failed to deserialize CDP response for {}: {}", method, e))
        };
        // Chrome can emit lone surrogate escapes; repair them the same way the
        // shared reader does and retry once.
        let response = parse(&text).or_else(|error| match sanitize_lone_surrogates(&text) {
            Some(repaired) => parse(&repaired),
            None => Err(error),
        })?;

        if let Some(error) = response.error {
            return Err(format!("CDP error ({}): {}", method, error));
        }
        response.result.ok_or_else(|| {
            format!(
                "Failed to deserialize CDP response for {}: missing result",
                method
            )
        })
    }

    /// Send a CDP command without waiting for its response.
    ///
    /// This is useful for best-effort commands where Chrome may not emit a
    /// response for every target session, but the command still needs to be
    /// written before the caller can continue processing events.
    pub async fn send_command_no_wait(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<(), String> {
        let _screenshot_guard = self.acquire_screenshot_gate(method).await;
        let normalized_session = session_id.filter(|s| !s.is_empty()).map(|s| s.to_string());
        if let Some(enable_method) = disabled_domain_enable_method(method) {
            lock_enabled_domains(&self.enabled_domains)
                .remove_domain(&normalized_session, enable_method);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params,
            session_id: normalized_session,
        };

        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let mut ws_tx = self.ws_tx.lock().await;
        self.ensure_open()?;
        ws_tx
            .send(Message::Text(json))
            .await
            .map_err(|e| format!("Failed to send CDP command: {}", e))
    }

    /// Send raw JSON through the WebSocket without tracking a response.
    /// Used by the inspect proxy to forward DevTools frontend messages.
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        let mut ws_tx = self.ws_tx.lock().await;
        self.ensure_open()?;
        ws_tx
            .send(Message::Text(json))
            .await
            .map_err(|e| format!("Failed to send raw CDP message: {}", e))
    }

    /// Test-only: count of in-flight commands still awaiting a response, so a
    /// test can assert a cancelled command left no orphaned entry (#1528).
    #[cfg(test)]
    pub(crate) async fn pending_len(&self) -> usize {
        self.pending.lock().await.len()
    }

    /// Test-only: count of in-flight raw commands still awaiting a response,
    /// so a test can assert close, reader EOF and cancellation released them.
    #[cfg(test)]
    pub(crate) async fn raw_pending_len(&self) -> usize {
        self.raw_pending.lock().await.len()
    }

    #[cfg(test)]
    pub(crate) fn is_screenshot_gate_active(&self) -> bool {
        self.screenshot_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gate
            .is_some()
    }
}

/// Lightweight handle for the inspect WebSocket proxy, holding only
/// the cloneable parts of CdpClient needed for bidirectional message forwarding.
pub struct InspectProxyHandle {
    ws_tx: WsTx,
    raw_tx: broadcast::Sender<RawCdpMessage>,
    closed: watch::Sender<bool>,
}

impl InspectProxyHandle {
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        let mut ws_tx = self.ws_tx.lock().await;
        if *self.closed.borrow() {
            return Err(CONNECTION_CLOSED_ERROR.to_string());
        }
        ws_tx
            .send(Message::Text(json))
            .await
            .map_err(|e| format!("Failed to send raw CDP message: {}", e))
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        self.raw_tx.subscribe()
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.closed.send_replace(true);
        drop(self.socket.shutdown(Shutdown::Both));
        if let Some(task) = self.keepalive_handle.get_mut().take() {
            task.abort();
        }
        if let Some(task) = self.reader_handle.get_mut().take() {
            task.abort();
        }
    }
}

/// Enable TCP SO_KEEPALIVE on the underlying socket of a WebSocket connection.
/// This is best-effort: failures are silently ignored since the WebSocket-level
/// Ping keepalive provides the primary connection liveness mechanism.
fn enable_tcp_keepalive(stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>) {
    let Some(tcp_stream) = underlying_tcp_stream(stream) else {
        return;
    };

    // SockRef borrows the fd without taking ownership.
    let sock = socket2::SockRef::from(tcp_stream);
    let keepalive = socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(30));

    // with_interval sets TCP_KEEPINTVL — the time between probes after the
    // first keepalive probe goes unanswered. Available on most platforms
    // (Linux, macOS, Windows, FreeBSD, etc.) but not OpenBSD or Haiku.
    #[cfg(not(any(target_os = "openbsd", target_os = "haiku")))]
    let keepalive = keepalive.with_interval(std::time::Duration::from_secs(10));

    let _ = tcp_stream.set_nodelay(true);
    let _ = sock.set_tcp_keepalive(&keepalive);
}

fn underlying_tcp_stream(
    stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
) -> Option<&tokio::net::TcpStream> {
    match stream {
        tokio_tungstenite::MaybeTlsStream::Plain(stream) => Some(stream),
        tokio_tungstenite::MaybeTlsStream::Rustls(stream) => Some(stream.get_ref().0),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
