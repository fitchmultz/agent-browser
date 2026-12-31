mod cdp_loop;
pub(crate) mod chat;
mod dashboard;
mod discovery;
mod http;
pub(crate) mod origin;
mod websocket;

use crate::native::bidi::stream::FirefoxLive;

pub use cdp_loop::{ack_screencast_frame, start_screencast, stop_screencast};
pub use dashboard::{
    is_valid_dashboard_access_token, normalize_dashboard_allowed_origins, run_dashboard_server,
};

use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex, Notify, RwLock};

use super::cdp::client::CdpClient;
use crate::session_settings::IdleTimeout;

/// Screencast encoding for the live stream, from `AGENT_BROWSER_STREAM_*`.
///
/// Invariant: `max_width` and `max_height` are overrides, so `None` keeps the
/// session viewport. Defaulting them to a fixed size would downscale every
/// viewport larger than it.
///
/// No format knob here on purpose: a `frame` message carries no format field, so
/// a daemon-wide switch would leave connected clients decoding blind, and png
/// measures about 3x larger.
///
/// Not an invariant, though. `screencast_start` reconfigures the same shared
/// screencast, so an explicit png request does reach stream clients mid-flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreencastConfig {
    pub quality: i32,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

impl Default for ScreencastConfig {
    fn default() -> Self {
        Self {
            quality: 80,
            max_width: None,
            max_height: None,
        }
    }
}

impl ScreencastConfig {
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var("AGENT_BROWSER_STREAM_QUALITY")
                .ok()
                .as_deref(),
            std::env::var("AGENT_BROWSER_STREAM_MAX_WIDTH")
                .ok()
                .as_deref(),
            std::env::var("AGENT_BROWSER_STREAM_MAX_HEIGHT")
                .ok()
                .as_deref(),
        )
    }

    /// Split from `from_env` so the parsing rules are testable without mutating
    /// process environment, which races across parallel tests.
    ///
    /// Invariant: an unset or unusable value leaves the default in place. A
    /// stream that silently stops is worse than one that ignores a typo.
    fn parse(quality: Option<&str>, max_width: Option<&str>, max_height: Option<&str>) -> Self {
        let d = Self::default();
        // CDP types these as signed, so a value past i32::MAX makes it reject
        // the whole command. The caller discards that error, so the stream
        // would stop with no frames and no signal.
        let dimension = |v: Option<&str>| {
            v.and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|n| *n > 0 && *n <= i32::MAX as u32)
        };
        Self {
            // Clamped, since CDP accepts an out-of-range quality and ignores it,
            // which reads as "the setting does nothing".
            quality: quality
                .and_then(|s| s.trim().parse::<i32>().ok())
                .map(|q| q.clamp(0, 100))
                .unwrap_or(d.quality),
            max_width: dimension(max_width),
            max_height: dimension(max_height),
        }
    }
}

/// Invariant: frame ids are process-wide, never per server. A per-server
/// counter restarts on browser relaunch, and an ack pacing client that banked a
/// higher id would never receive another frame.
static FRAME_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) fn next_frame_seq() -> u64 {
    FRAME_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// A serialized frame plus the id ack pacing waits on.
///
/// Invariant: `seq` equals the `"seq"` inside `json`. Assign it once and use it
/// for both, so the writer never reparses the payload. `None` means the frame
/// carries no id and the writer must not hold for an ack.
pub(super) struct StreamFrame {
    pub(super) seq: Option<u64>,
    pub(super) json: String,
}

/// Frame id inside an already-serialized frame. Only the legacy
/// `broadcast_frame` needs it, once per publish; every other producer knows the
/// id before serializing.
fn seq_in_serialized_frame(frame: &str) -> Option<u64> {
    serde_json::from_str::<Value>(frame)
        .ok()
        .and_then(|v| v.get("seq").and_then(|s| s.as_u64()))
}

/// Shared activity clock for daemon commands and dashboard input.
///
/// The timestamp lets the idle-shutdown path re-check activity after waiting
/// for a command to release the daemon state lock. The notification wakes the
/// timer promptly for ordinary command and dashboard activity.
pub(crate) struct IdleActivity {
    last: std::sync::Mutex<Instant>,
    notify: Notify,
    /// The idle timeout in effect. A session setting can change it while the
    /// daemon runs, so the shutdown loop reads it on every pass.
    timeout: std::sync::Mutex<Option<IdleTimeout>>,
}

impl IdleActivity {
    pub(crate) fn new() -> Self {
        Self {
            last: std::sync::Mutex::new(Instant::now()),
            notify: Notify::new(),
            timeout: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn timeout(&self) -> Option<IdleTimeout> {
        *self.timeout.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub(crate) fn set_timeout(&self, timeout: Option<IdleTimeout>) {
        *self.timeout.lock().unwrap_or_else(|err| err.into_inner()) = timeout;
    }

    pub(crate) fn mark(&self) {
        *self.last.lock().unwrap_or_else(|err| err.into_inner()) = Instant::now();
        self.notify.notify_one();
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.last
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .elapsed()
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }
}

/// Frame metadata from CDP Page.screencastFrame events.
#[derive(Debug, Clone)]
pub struct FrameMetadata {
    pub offset_top: f64,
    pub page_scale_factor: f64,
    pub device_width: u32,
    pub device_height: u32,
    pub scroll_offset_x: f64,
    pub scroll_offset_y: f64,
    pub timestamp: u64,
}

impl Default for FrameMetadata {
    fn default() -> Self {
        Self {
            offset_top: 0.0,
            page_scale_factor: 1.0,
            device_width: 1280,
            device_height: 720,
            scroll_offset_x: 0.0,
            scroll_offset_y: 0.0,
            timestamp: 0,
        }
    }
}

/// How long `/api/tabs` waits for a Firefox list before answering from the cache.
const TAB_REFRESH_TIMEOUT: Duration = Duration::from_secs(2);

/// Asks the poller that owns a Firefox session for a fresh tab list.
#[derive(Clone)]
pub(crate) struct TabRefresh {
    id: u64,
    tx: mpsc::UnboundedSender<oneshot::Sender<Option<Vec<Value>>>>,
}

impl TabRefresh {
    /// Reads the tabs from the poller, or `None` when it cannot answer in time.
    pub(crate) async fn request(&self) -> Option<Vec<Value>> {
        let (reply, answer) = oneshot::channel();
        self.tx.send(reply).ok()?;
        match tokio::time::timeout(TAB_REFRESH_TIMEOUT, answer).await {
            Ok(Ok(tabs)) => tabs,
            _ => None,
        }
    }
}

/// The Firefox poller that answers `/api/tabs`, if one is running. Every registration carries an
/// id, so a poller that is replaced only ever unregisters itself.
#[derive(Default)]
pub(crate) struct FirefoxTabs {
    next_id: AtomicU64,
    current: std::sync::Mutex<Option<TabRefresh>>,
}

impl FirefoxTabs {
    /// Registers the poller that answers tab reads from now on.
    pub(crate) fn attach(
        &self,
        tx: mpsc::UnboundedSender<oneshot::Sender<Option<Vec<Value>>>>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        *self.current.lock().unwrap() = Some(TabRefresh { id, tx });
        id
    }

    /// Drops the registration while it still belongs to `id`.
    pub(crate) fn detach(&self, id: u64) {
        let mut current = self.current.lock().unwrap();
        if current.as_ref().is_some_and(|refresh| refresh.id == id) {
            *current = None;
        }
    }

    pub(crate) fn refresher(&self) -> Option<TabRefresh> {
        self.current.lock().unwrap().clone()
    }
}

pub struct StreamServer {
    port: u16,
    session_name: String,
    frame_tx: broadcast::Sender<String>,
    pub(crate) screencast_config: Arc<ScreencastConfig>,
    /// Latest-value channel for screencast frames. Slow clients skip straight
    /// to the newest frame instead of draining a stale ordered backlog.
    frame_watch: watch::Sender<Option<Arc<StreamFrame>>>,
    client_count: watch::Sender<usize>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    firefox_live: Arc<RwLock<Option<FirefoxLive>>>,
    /// The active CDP page session ID (from Target.attachToTarget).
    cdp_session_id: Arc<RwLock<Option<String>>>,
    client_notify: Arc<Notify>,
    /// Shared activity clock used by the daemon idle timer.
    idle_activity: Arc<IdleActivity>,
    screencasting: Arc<Mutex<bool>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: Arc<RwLock<Vec<Value>>>,
    firefox_tabs: Arc<FirefoxTabs>,
    last_engine: Arc<RwLock<String>>,
    recording: Arc<Mutex<bool>>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    cdp_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StreamServer {
    pub async fn start(
        preferred_port: u16,
        client: Arc<CdpClient>,
        session_id: String,
    ) -> Result<Self, String> {
        let client_slot = Arc::new(RwLock::new(Some(client)));
        let idle_activity = Arc::new(IdleActivity::new());
        let (server, _) =
            Self::start_inner(preferred_port, client_slot, session_id, true, idle_activity).await?;
        Ok(server)
    }

    /// Start the stream server without a CDP client.
    /// Returns the server and a shared slot to set the client when the browser launches.
    /// Input messages are ignored until the client is set.
    /// When `allow_port_fallback` is true, binding to an occupied port falls back to an
    /// OS-assigned port (used by daemon startup). When false, the error propagates
    /// (used by the runtime `stream_enable` command).
    /// `idle_activity` is daemon-owned so replacement servers reset the same idle timer.
    pub async fn start_without_client(
        preferred_port: u16,
        session_id: String,
        allow_port_fallback: bool,
        idle_activity: Arc<IdleActivity>,
    ) -> Result<(Self, Arc<RwLock<Option<Arc<CdpClient>>>>), String> {
        let client_slot = Arc::new(RwLock::new(None::<Arc<CdpClient>>));
        Self::start_inner(
            preferred_port,
            client_slot,
            session_id,
            allow_port_fallback,
            idle_activity,
        )
        .await
    }

    /// Notify the background CDP listener that the client has changed (browser launched/closed).
    pub fn notify_client_changed(&self) {
        self.client_notify.notify_one();
    }

    /// Point dashboard input at a Firefox tab, or clear it with `None`.
    pub async fn set_firefox_live(&self, mut live: Option<FirefoxLive>) {
        let mut current = self.firefox_live.write().await;
        if let (Some(current), Some(next)) = (current.as_ref(), live.as_mut()) {
            if Arc::ptr_eq(&current.bidi, &next.bidi) {
                next.modifiers = Arc::clone(&current.modifiers);
            }
        }
        let same_session = match (current.as_ref(), live.as_ref()) {
            (Some(current), Some(next)) => Arc::ptr_eq(&current.bidi, &next.bidi),
            _ => false,
        };
        if !same_session {
            self.last_tabs.write().await.clear();
        }
        if current.as_ref().map(|live| &live.context) != live.as_ref().map(|live| &live.context) {
            self.frame_watch.send_replace(None);
            let _ = self
                .frame_tx
                .send(json!({"type": "frame_clear"}).to_string());
        }
        *current = live;
    }

    /// Context id the dashboard frames and input are currently pointed at.
    pub async fn firefox_live_context(&self) -> Option<String> {
        self.firefox_live
            .read()
            .await
            .as_ref()
            .map(|live| live.context.clone())
    }

    /// True when the dashboard already points at `context` on `bidi`.
    pub async fn firefox_live_serves(
        &self,
        bidi: &Arc<crate::native::bidi::client::BidiClient>,
        context: &str,
    ) -> bool {
        self.firefox_live
            .read()
            .await
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(&live.bidi, bidi) && live.context == context)
    }

    /// Tracks dashboard WebSocket connections without polling.
    pub(crate) fn viewer_count(&self) -> watch::Receiver<usize> {
        self.client_count.subscribe()
    }

    /// The registration slot a Firefox poller answers tab reads through.
    pub(crate) fn firefox_tabs(&self) -> Arc<FirefoxTabs> {
        Arc::clone(&self.firefox_tabs)
    }

    /// The tab list `/api/tabs` last published.
    pub async fn cached_tabs(&self) -> Vec<Value> {
        self.last_tabs.read().await.clone()
    }

    /// Check whether the server currently has active screencast running.
    pub async fn is_screencasting(&self) -> bool {
        *self.screencasting.lock().await
    }

    /// Update the stored viewport dimensions and restart the active screencast (if any)
    /// so frames are captured at the new size.
    pub async fn set_viewport(&self, width: u32, height: u32) {
        let mut vw = self.viewport_width.lock().await;
        let mut vh = self.viewport_height.lock().await;
        if *vw == width && *vh == height {
            return;
        }
        *vw = width;
        *vh = height;
        // A cached frame still carries the previous dimensions. Clear it while
        // holding the viewport locks so an in-flight CDP frame either publishes
        // before this invalidation or observes the new dimensions and is dropped.
        self.frame_watch.send_replace(None);
        drop(vw);
        drop(vh);
        self.client_notify.notify_one();
    }

    /// Get the current viewport dimensions.
    pub async fn viewport(&self) -> (u32, u32) {
        let w = *self.viewport_width.lock().await;
        let h = *self.viewport_height.lock().await;
        (w, h)
    }

    /// Override the cached screencast state for explicit CLI start/stop commands.
    pub async fn set_screencasting(&self, active: bool) {
        let mut guard = self.screencasting.lock().await;
        *guard = active;
    }

    /// Update and broadcast the recording state.
    pub async fn set_recording(&self, active: bool, engine: &str) {
        *self.recording.lock().await = active;
        let connected = self.client_slot.read().await.is_some();
        let sc = *self.screencasting.lock().await;
        let (vw, vh) = self.viewport().await;
        self.broadcast_status(connected, sc, vw, vh, engine).await;
    }

    /// Shut down the accept loop and background CDP listener, releasing the bound port.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);

        if let Some(task) = self.accept_task.lock().await.take() {
            let _ = task.await;
        }
        if let Some(task) = self.cdp_task.lock().await.take() {
            let _ = task.await;
        }
    }

    async fn start_inner(
        preferred_port: u16,
        client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
        session_id: String,
        allow_port_fallback: bool,
        idle_activity: Arc<IdleActivity>,
    ) -> Result<(Self, Arc<RwLock<Option<Arc<CdpClient>>>>), String> {
        let addr = format!("127.0.0.1:{}", preferred_port);
        let listener = match TcpListener::bind(&addr).await {
            Ok(l) => l,
            Err(_) if allow_port_fallback && preferred_port != 0 => {
                TcpListener::bind("127.0.0.1:0")
                    .await
                    .map_err(|e| format!("Failed to bind stream server: {}", e))?
            }
            Err(e) => return Err(format!("Failed to bind stream server: {}", e)),
        };

        let actual_addr = listener
            .local_addr()
            .map_err(|e| format!("Failed to get stream address: {}", e))?;
        let port = actual_addr.port();

        let (frame_tx, _) = broadcast::channel::<String>(64);
        let (frame_watch_tx, frame_watch_rx) = watch::channel::<Option<Arc<StreamFrame>>>(None);
        let screencast_config = Arc::new(ScreencastConfig::from_env());
        let (client_count, _) = watch::channel(0);
        let client_notify = Arc::new(Notify::new());
        let screencasting = Arc::new(Mutex::new(false));
        let cdp_session_id = Arc::new(RwLock::new(None::<String>));
        let viewport_width = Arc::new(Mutex::new(1280u32));
        let viewport_height = Arc::new(Mutex::new(720u32));
        let last_tabs = Arc::new(RwLock::new(Vec::<Value>::new()));
        let firefox_tabs = Arc::new(FirefoxTabs::default());
        let last_engine = Arc::new(RwLock::new("chrome".to_string()));
        let recording = Arc::new(Mutex::new(false));
        let firefox_live = Arc::new(RwLock::new(None::<FirefoxLive>));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let frame_tx_clone = frame_tx.clone();
        let client_count_clone = client_count.clone();
        let client_slot_clone = client_slot.clone();
        let notify_clone = client_notify.clone();
        let idle_activity_clone = idle_activity.clone();
        let screencasting_clone = screencasting.clone();
        let cdp_session_clone = cdp_session_id.clone();

        let vw_clone = viewport_width.clone();
        let vh_clone = viewport_height.clone();
        let last_tabs_clone = last_tabs.clone();
        let firefox_tabs_accept = firefox_tabs.clone();
        let last_engine_clone = last_engine.clone();
        let recording_clone = recording.clone();
        let accept_shutdown_rx = shutdown_rx.clone();
        let session_name_clone = session_id.clone();
        let frame_watch_accept = frame_watch_rx.clone();
        let firefox_live_accept = firefox_live.clone();
        let accept_task = tokio::spawn(async move {
            websocket::accept_loop(
                listener,
                frame_tx_clone,
                frame_watch_accept,
                client_count_clone,
                client_slot_clone,
                firefox_live_accept,
                notify_clone,
                idle_activity_clone,
                screencasting_clone,
                cdp_session_clone,
                vw_clone,
                vh_clone,
                last_tabs_clone,
                firefox_tabs_accept,
                last_engine_clone,
                recording_clone,
                accept_shutdown_rx,
                session_name_clone,
            )
            .await;
        });

        let frame_tx_bg = frame_tx.clone();
        let client_slot_bg = client_slot.clone();
        let client_notify_bg = client_notify.clone();
        let screencasting_bg = screencasting.clone();
        let client_count_bg = client_count.subscribe();
        let cdp_session_bg = cdp_session_id.clone();
        let vw_bg = viewport_width.clone();
        let vh_bg = viewport_height.clone();
        let last_tabs_bg = last_tabs.clone();
        let last_engine_bg = last_engine.clone();
        let recording_bg = recording.clone();
        let frame_watch_bg = frame_watch_tx.clone();
        let screencast_cfg_bg = screencast_config.clone();
        let cdp_task = tokio::spawn(async move {
            cdp_loop::cdp_event_loop(
                frame_tx_bg,
                frame_watch_bg,
                screencast_cfg_bg,
                client_slot_bg,
                client_notify_bg,
                screencasting_bg,
                client_count_bg,
                cdp_session_bg,
                vw_bg,
                vh_bg,
                last_tabs_bg,
                last_engine_bg,
                recording_bg,
                shutdown_rx,
            )
            .await;
        });

        Ok((
            Self {
                port,
                session_name: session_id,
                frame_tx,
                frame_watch: frame_watch_tx,
                screencast_config,
                client_count,
                client_slot: client_slot.clone(),
                firefox_live,
                cdp_session_id,
                client_notify,
                idle_activity,
                screencasting,
                viewport_width,
                viewport_height,
                last_tabs,
                firefox_tabs,
                last_engine,
                recording,
                shutdown_tx,
                accept_task: Mutex::new(Some(accept_task)),
                cdp_task: Mutex::new(Some(cdp_task)),
            },
            client_slot,
        ))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Broadcast a raw frame string (legacy). The caller owns the payload, so
    /// the id is read back out of it. A payload without one is delivered but
    /// never held for an ack.
    pub fn broadcast_frame(&self, frame_json: &str) {
        self.frame_watch.send_replace(Some(Arc::new(StreamFrame {
            seq: seq_in_serialized_frame(frame_json),
            json: frame_json.to_string(),
        })));
    }

    /// Broadcast a screencast frame with structured metadata.
    pub fn broadcast_screencast_frame(&self, base64_data: &str, metadata: &FrameMetadata) {
        let seq = next_frame_seq();
        let msg = json!({
            "type": "frame",
            "seq": seq,
            "data": base64_data,
            "metadata": {
                "offsetTop": metadata.offset_top,
                "pageScaleFactor": metadata.page_scale_factor,
                "deviceWidth": metadata.device_width,
                "deviceHeight": metadata.device_height,
                "scrollOffsetX": metadata.scroll_offset_x,
                "scrollOffsetY": metadata.scroll_offset_y,
                "timestamp": metadata.timestamp,
            }
        });
        self.frame_watch.send_replace(Some(Arc::new(StreamFrame {
            seq: Some(seq),
            json: msg.to_string(),
        })));
    }

    /// Broadcast a status message to all connected clients.
    pub async fn broadcast_status(
        &self,
        connected: bool,
        screencasting: bool,
        viewport_width: u32,
        viewport_height: u32,
        engine: &str,
    ) {
        {
            let mut guard = self.last_engine.write().await;
            *guard = engine.to_string();
        }
        let rec = *self.recording.lock().await;
        let msg = json!({
            "type": "status",
            "connected": connected,
            "screencasting": screencasting,
            "viewportWidth": viewport_width,
            "viewportHeight": viewport_height,
            "engine": engine,
            "recording": rec,
        });
        let _ = self.frame_tx.send(msg.to_string());
    }

    /// Broadcast an error message to all connected clients.
    pub fn broadcast_error(&self, message: &str) {
        let msg = json!({
            "type": "error",
            "message": message,
        });
        let _ = self.frame_tx.send(msg.to_string());
    }

    /// Broadcast a command event when a command begins executing.
    pub fn broadcast_command(&self, action: &str, id: &str, params: &Value) {
        let msg = json!({
            "type": "command",
            "action": action,
            "id": id,
            "params": params,
            "timestamp": timestamp_ms(),
        });
        let _ = self.frame_tx.send(msg.to_string());
    }

    /// Broadcast a result event after a command finishes executing.
    pub fn broadcast_result(
        &self,
        id: &str,
        action: &str,
        success: bool,
        data: &Value,
        duration_ms: u64,
    ) {
        let msg = json!({
            "type": "result",
            "id": id,
            "action": action,
            "success": success,
            "data": data,
            "duration_ms": duration_ms,
            "timestamp": timestamp_ms(),
        });
        let _ = self.frame_tx.send(msg.to_string());
    }

    /// Broadcast where an agent action landed, in viewport CSS pixels.
    pub fn broadcast_pointer(&self, action: &str, x: f64, y: f64) {
        let msg = json!({
            "type": "pointer",
            "action": action,
            "x": x,
            "y": y,
            "timestamp": timestamp_ms(),
        });
        let _ = self.frame_tx.send(msg.to_string());
    }

    /// Broadcast a console event from the browser.
    pub fn broadcast_console(&self, level: &str, text: &str, args: &[Value]) {
        let mut msg = json!({
            "type": "console",
            "level": level,
            "text": text,
            "timestamp": timestamp_ms(),
        });
        if !args.is_empty() {
            msg.as_object_mut()
                .unwrap()
                .insert("args".to_string(), Value::Array(args.to_vec()));
        }
        let _ = self.frame_tx.send(msg.to_string());
    }

    /// Broadcast a page error (uncaught exception) and the source it was thrown from.
    pub fn broadcast_page_error(
        &self,
        text: &str,
        url: Option<&str>,
        line: Option<i64>,
        column: Option<i64>,
    ) {
        let _ = self
            .frame_tx
            .send(page_error_message(text, url, line, column).to_string());
    }

    /// Broadcast the current tab list so the dashboard can render a tab bar.
    /// Also caches the list so newly connected WebSocket clients receive it immediately.
    pub async fn broadcast_tabs(&self, tabs: &[Value]) {
        {
            let mut guard = self.last_tabs.write().await;
            *guard = tabs.to_vec();
        }
        let msg = json!({
            "type": "tabs",
            "tabs": tabs,
            "timestamp": timestamp_ms(),
        });
        let _ = self.frame_tx.send(msg.to_string());
    }

    pub async fn bind_cdp_session_and_broadcast_tabs(
        &self,
        session_id: Option<String>,
        tabs: &[Value],
    ) {
        let mut session_guard = self.cdp_session_id.write().await;
        let mut tabs_guard = self.last_tabs.write().await;
        let session_changed = *session_guard != session_id;
        *session_guard = session_id;
        *tabs_guard = tabs.to_vec();
        // New WebSocket clients seed themselves from the frame watch before
        // they notify the CDP loop. Never let that seed belong to another tab.
        if session_changed {
            self.frame_watch.send_replace(None);
        }
        let msg = json!({
            "type": "tabs",
            "tabs": tabs,
            "timestamp": timestamp_ms(),
        });
        let _ = self.frame_tx.send(msg.to_string());
        drop(tabs_guard);
        drop(session_guard);
        self.client_notify.notify_one();
    }
}

pub(crate) fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The stream message for one page error.
pub(super) fn page_error_message(
    text: &str,
    url: Option<&str>,
    line: Option<i64>,
    column: Option<i64>,
) -> Value {
    let mut msg = json!({
        "type": "page_error",
        "text": text,
        "line": line,
        "column": column,
        "timestamp": timestamp_ms(),
    });
    if let Some(url) = url {
        msg["url"] = json!(url);
    }
    msg
}

#[cfg(test)]
mod tests;
