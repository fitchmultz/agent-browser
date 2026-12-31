use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use tokio::sync::{broadcast, oneshot, Notify, RwLock};
use tokio::time::Instant;

use crate::connection::{get_socket_dir, INTERNAL_DAEMON_SHUTDOWN_ACTION};
use crate::session_files::SessionFile;
use crate::session_settings::{
    named, spec, Change, Connection, Effect, Engine, Key, Patch, Persist, Requested, Running,
    Store, Transition, RESTORE_UNIT,
};

use super::a11y;
use super::attach_record;
use super::auth;
use super::bidi;
use super::bidi::session::{BidiLink, BidiSession, OpenFallbackError};
use super::browser::{should_track_target, BrowserManager, TabKeep, WaitUntil, WedgeReport};
use super::browser_process;
use super::cdp::chrome::{prepare_nss_home, LaunchOptions};
use super::cdp::client::{is_session_detached_error, is_target_crashed_error, CdpClient};
use super::cdp::types::{
    session_matches, AttachToTargetParams, AttachToTargetResult, CdpEvent,
    DispatchMouseEventParams, ExceptionThrownEvent, GetFullAXTreeResult,
    JavascriptDialogOpeningEvent, PageError, TargetCreatedEvent, TargetDestroyedEvent, TargetInfo,
    TargetInfoChangedEvent,
};
use super::command_spec::{self, Protocol};
use super::connect::{self, Probe};
use super::cookies;
use super::diff;
use super::dom_walk::DOM_ACCESS_JS;
use super::downloads::{DownloadLedger, DownloadState};
use super::element::RefMap;
use super::error_code;
use super::forms;
use super::inspect_server::InspectServer;
use super::interaction;
use super::network::{self, DomainFilter, EventTracker};
use super::pointer::{ClickPlan, ClickSpec, MouseButton};
use super::policy::{ActionPolicy, ConfirmActions, PolicyResult};
use super::providers;
use super::react;
use super::recording::{self, RecordingState};
use super::screenshot::{self, screenshot_options, ScreenshotOptions};
use super::snapshot::{self, SnapshotOptions, SnapshotOutput};
use super::state;
use super::stream::{self, IdleActivity, StreamServer};
use super::tab_binding;
use super::tracing::{self as native_tracing, TracingState};
use super::webdriver::appium::AppiumManager;
use super::webdriver::backend::{open as open_webdriver, Opened, OwnedDriver, WebDriverSession};
use super::webdriver::driver::LocalDriver;
use super::webdriver::ios;
use super::webmcp;

/// Wait strategy used by `auth_login` when navigating to the login page.
///
/// We intentionally use `Load` (instead of `NetworkIdle`) because many modern
/// apps keep background requests active indefinitely (polling, analytics,
/// websockets), which can prevent network-idle from ever resolving.
///
/// After navigation completes, `auth_login` explicitly waits for form selectors
/// to appear before filling/clicking.
pub const AUTH_LOGIN_WAIT_UNTIL: WaitUntil = WaitUntil::Load;

/// Poll interval used while waiting for auth form selectors to appear.
const AUTH_LOGIN_SELECTOR_POLL_INTERVAL_MS: u64 = 100;

/// Time spent trying targeted username selectors before broad text-input
/// fallback selectors are allowed.
const AUTH_LOGIN_PREFERRED_SELECTOR_WINDOW_MS: u64 = 5_000;

const AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR: &str = "auth login --no-navigate requires an existing active HTTP(S) browser page; open the login page first";

/// Fail-closed diagnostics for credential writes that cannot prove the live
/// top-level document. They never include URL paths, queries, or secrets.
const AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR: &str =
    "Could not verify the live login page origin; aborting before filling credentials";
const AUTH_LOGIN_PAGE_CHANGED_ERROR: &str =
    "Login page changed during auth login; aborting before filling credentials";
const AUTH_LOGIN_PAGE_ORIGIN_CHANGED_ERROR: &str =
    "Login page origin changed during auth login; aborting before filling credentials";
const AUTH_LOGIN_ACTIVE_PAGE_CHANGED_ERROR: &str =
    "Active browser page changed during auth login; retry on the intended login page";

/// Stage diagnostics for `auth login`. They are fixed strings so raw URLs,
/// queries, provider output, and page text never reach the caller.
const AUTH_LOGIN_NAVIGATION_ERROR: &str =
    "Could not navigate to the login page; verify the credential URL is reachable";
const AUTH_LOGIN_USERNAME_FIELD_ERROR: &str = "Could not find the username field on the login page";
const AUTH_LOGIN_PASSWORD_FIELD_ERROR: &str = "Could not find the password field on the login page";
const AUTH_LOGIN_SUBMIT_BUTTON_ERROR: &str = "Could not find the submit button on the login page";
const AUTH_LOGIN_FILL_ERROR: &str =
    "Could not fill the selected login field; it may have changed or lost focus";
const AUTH_LOGIN_SUBMIT_ERROR: &str =
    "Could not submit the login form; it may have changed or lost focus";
const AUTH_LOGIN_SUBMIT_DISABLED_ERROR: &str =
    "Could not submit the login form; the submit control is disabled";
/// Terminal failure for a CDP transport, target, or session that went away
/// mid-login. A fixed string keeps transport and page text out of the caller.
const AUTH_LOGIN_SESSION_CLOSED_ERROR: &str =
    "Browser session closed during auth login; reconnect and retry";

pub struct PendingConfirmation {
    pub action: String,
    pub cmd: Value,
    approved_actions: Vec<String>,
    /// The flow a `flow_run` was checked against, so the confirmed run
    /// executes the same file rather than one read again from disk.
    flow: Option<Box<super::flow::Flow>>,
}

#[derive(Debug, Clone)]
struct ActiveProviderSession {
    session: providers::ProviderSession,
    plugins: Vec<crate::plugins::PluginConfig>,
    trust: crate::tls::TrustOptions,
}

/// Captured request/response metadata used to export HAR 1.2 files.
#[derive(Clone, Default)]
pub struct HarEntry {
    pub request_id: String,
    /// Seconds since Unix epoch from CDP `wallTime` or a BiDi event timestamp.
    pub wall_time: f64,
    // Request fields
    pub method: String,
    pub url: String,
    pub request_headers: Vec<(String, String)>,
    pub post_data: Option<String>,
    pub request_body_size: i64,
    pub resource_type: String,
    // Response fields — populated by `Network.responseReceived`
    pub status: Option<i64>,
    pub status_text: String,
    /// Failure text when the request ended without a response.
    pub error: Option<String>,
    /// Normalised from CDP `response.protocol` (e.g. `"h2"` → `"HTTP/2.0"`).
    pub http_version: String,
    pub response_headers: Vec<(String, String)>,
    pub mime_type: String,
    pub redirect_url: String,
    /// Updated by `Network.loadingFinished` for final accuracy.
    pub response_body_size: i64,
    /// Raw CDP `ResourceTiming` object from `Network.responseReceived`.
    pub cdp_timing: Option<Value>,
    /// Monotonic timestamp (seconds) from `Network.loadingFinished`; used to
    /// compute the `receive` timing phase.
    pub loading_finished_timestamp: Option<f64>,
    pub response_started_timestamp: Option<f64>,
    pub response_completed_timestamp: Option<f64>,
    /// Response body fetched via `Network.getResponseBody` when the entry
    /// finished loading, subject to the active [`HarContentMode`] and size caps.
    pub response_body: Option<String>,
    /// Whether `response_body` is base64-encoded (binary content).
    pub response_body_base64: bool,
    /// The address and port the browser connected to (CDP
    /// `remoteIPAddress` and `remotePort`).
    pub remote_addr: Option<std::net::SocketAddr>,
}

/// Which response bodies to embed in HAR output as `content.text`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum HarContentMode {
    /// Sizes and MIME types only (pre-0.33 behavior).
    None,
    /// Text-like bodies only: JSON, XML, HTML, JS, form data, SVG.
    #[default]
    Text,
    /// Every body; binary content is embedded base64-encoded.
    All,
}

impl HarContentMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "none" => Ok(Self::None),
            "text" => Ok(Self::Text),
            "all" => Ok(Self::All),
            other => Err(format!(
                "Invalid HAR content mode '{}'. Valid options: all, text, none",
                other
            )),
        }
    }
}

/// Bodies larger than this are not embedded in the HAR (the entry keeps its
/// size/MIME metadata either way).
pub(crate) const HAR_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Total budget for embedded bodies across one recording session.
pub(crate) const HAR_MAX_TOTAL_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Env var that turns passive flow recording off, on, or read-only.
const FLOW_AUTO_ENV: &str = "AGENT_BROWSER_FLOW_AUTO";
/// Most requests a passive recording keeps.
const PASSIVE_MAX_ENTRIES: usize = 200;
/// Largest response body a passive recording keeps.
const PASSIVE_MAX_BODY_BYTES: usize = 256 * 1024;
/// Total budget for passive response bodies.
const PASSIVE_MAX_TOTAL_BODY_BYTES: usize = 4 * 1024 * 1024;

/// How `AGENT_BROWSER_FLOW_AUTO` asks for passive recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlowAutoMode {
    /// Unset: record only a local, anonymous, throwaway session.
    Default,
    /// `1`: also record a session that carries a profile, state, or restore key.
    Always,
    /// `read`: record, but never save a flow that writes.
    Read,
}

impl FlowAutoMode {
    /// The mode a setting or the environment asks for, or nothing when it opts
    /// out. An unset or blank value asks for the default. A value this build
    /// does not know is not a value to guess at: it may be a typo for `off`, so
    /// it records nothing, the same as an explicit opt-out.
    fn from_value(value: Option<&str>) -> Option<FlowAutoMode> {
        let Some(value) = value else {
            return Some(FlowAutoMode::Default);
        };
        match value.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => None,
            "1" | "true" | "on" | "yes" => Some(FlowAutoMode::Always),
            "read" => Some(FlowAutoMode::Read),
            "" | "default" => Some(FlowAutoMode::Default),
            _ => None,
        }
    }

    /// The mode this process's own environment asks for. The daemon seeds the
    /// session's setting from it when it starts; from then on the setting the
    /// last command carried wins, so a running session follows the environment
    /// it is used from.
    fn from_env() -> Option<FlowAutoMode> {
        FlowAutoMode::from_value(std::env::var(FLOW_AUTO_ENV).ok().as_deref())
    }

    fn read_only(self) -> bool {
        self == FlowAutoMode::Read
    }
}

/// The mode this session's setting asks for. A session the daemon started
/// without a setting (one started before the CLI sent one) falls back to the
/// environment it was launched with.
fn flow_auto_mode(state: &DaemonState) -> Option<FlowAutoMode> {
    match state.settings.flow_auto() {
        Some(value) => FlowAutoMode::from_value(Some(&value)),
        None => FlowAutoMode::from_env(),
    }
}

/// Records a page error for `errors` and for live viewers.
fn record_page_error(tracker: &mut EventTracker, server: Option<&StreamServer>, error: &PageError) {
    tracker.add_error(error.text, error.url, error.line, error.column);
    if let Some(server) = server {
        server.broadcast_page_error(error.text, error.url, error.line, error.column);
    }
}

pub struct RouteEntry {
    pub url_pattern: String,
    pub response: Option<RouteResponse>,
    pub abort: bool,
    /// When non-empty, only requests whose `resourceType` (as reported by
    /// CDP Fetch.requestPaused) is in this list are matched. Values are
    /// compared case-insensitively. Empty means "match any resource type".
    pub resource_types: Vec<String>,
}

pub struct RouteResponse {
    pub status: Option<u16>,
    pub body: Option<String>,
    pub content_type: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    /// Origin a page must have to read the mock cross-origin (`--allow-origin`).
    pub allow_origin: Option<String>,
}

impl RouteEntry {
    /// Returns whether this route applies to the given URL and resource type.
    pub(crate) fn matches(&self, url: &str, resource_type: &str) -> bool {
        route_url_matches(&self.url_pattern, url)
            && (self.resource_types.is_empty()
                || self
                    .resource_types
                    .iter()
                    .any(|rt| rt.eq_ignore_ascii_case(resource_type)))
    }
}

pub use super::network::{RequestTracker, TrackedRequest};

pub struct FetchPausedRequest {
    pub request_id: String,
    pub url: String,
    pub resource_type: String,
    pub frame_id: String,
    pub session_id: String,
    /// `Fetch.requestPaused`'s `networkId`, absent for a browser-process
    /// download that never entered the page network stack (#2882).
    pub network_id: Option<String>,
    /// Original request headers from the Fetch.requestPaused event, needed
    /// because Fetch.continueRequest replaces (not merges) headers.
    pub request_headers: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Default)]
pub struct PendingDialog {
    pub dialog_type: String,
    pub message: String,
    pub url: String,
    pub default_prompt: Option<String>,
    /// Flat CDP session the dialog opened on. A dialog on a background tab
    /// must not block commands targeting the active tab.
    pub session_id: Option<String>,
    pub owner_context: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MouseState {
    pub x: f64,
    pub y: f64,
    pub buttons: i32,
    pub modifiers: i32,
}

#[derive(Debug, Clone)]
struct SnapshotRevision {
    revision: u64,
    url: String,
    options: String,
    tree: String,
    refs: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone)]
struct ScreenshotObservation {
    revision: u64,
    signature: String,
    decoded_hash: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Default)]
struct DrainedEvents {
    pending_acks: Vec<i64>,
    new_targets: Vec<TargetCreatedEvent>,
    changed_targets: Vec<TargetInfoChangedEvent>,
    destroyed_targets: Vec<String>,
    /// Top-level page/webview targets attached by browser-level auto-attach.
    attached_page_sessions: Vec<(TargetInfo, String)>,
    /// Cross-origin iframe (frame_id, session_id) pairs from Target.attachedToTarget.
    attached_iframe_sessions: Vec<(String, String)>,
    waiting_for_debugger_sessions: HashSet<String>,
    /// Worker-like targets that can initiate network traffic but do not support
    /// page-domain setup.
    attached_worker_sessions: Vec<(TargetInfo, String)>,
    /// Attached non-page targets that still need to be resumed when auto-attach
    /// pauses them, even though agent-browser does not track them as tabs.
    attached_other_sessions: Vec<String>,
    /// Session IDs from Target.detachedFromTarget.
    detached_iframe_sessions: Vec<String>,
    /// (request_id, event session_id) pairs from `Network.loadingFinished`
    /// while HAR recording; bodies are fetched for these in
    /// `apply_drained_events` before Chrome evicts them (e.g. on navigation).
    har_finished_requests: Vec<(String, Option<String>)>,
    /// (request_id, event session_id) pairs from `Network.loadingFinished`
    /// while a passive recording keeps the request; bodies are fetched under
    /// the passive caps in `apply_drained_events`.
    passive_finished_requests: Vec<(String, Option<String>)>,
    /// Console/exception events emitted by an iframe session that was just
    /// attached in this same drain (for example when `fetch_handler_task`
    /// enabled Runtime before `active_iframe_sessions` was refreshed).
    early_iframe_console_events: Vec<(String, String, Value)>,
    /// Sessions whose dialog closed, including background tabs, so the press
    /// that dialog blocked can finish releasing its keys.
    closed_dialog_sessions: Vec<Option<String>>,
}

fn is_active_iframe_network_event(
    method: &str,
    session_id: Option<&str>,
    tracking_enabled: bool,
    active_iframe_sessions: &HashSet<String>,
) -> bool {
    tracking_enabled
        && method.starts_with("Network.")
        && session_id.is_some_and(|sid| active_iframe_sessions.contains(sid))
}

pub(super) fn is_active_iframe_console_event(
    method: &str,
    session_id: Option<&str>,
    active_iframe_sessions: &HashSet<String>,
) -> bool {
    matches!(
        method,
        "Runtime.consoleAPICalled" | "Runtime.exceptionThrown"
    ) && session_id.is_some_and(|sid| active_iframe_sessions.contains(sid))
}

fn active_frame_scope_may_have_changed(
    drained: &DrainedEvents,
    active_session_changed: bool,
    detached_from_active_scope: bool,
) -> bool {
    active_session_changed
        || detached_from_active_scope
        || !drained.attached_iframe_sessions.is_empty()
        || !drained.attached_page_sessions.is_empty()
        || !drained.new_targets.is_empty()
}

/// Launch fields that only describe a browser agent-browser starts itself. The CLI never
/// sends them with an external target, so a launch that inherits one drops them.
const LOCAL_ONLY_LAUNCH_FIELDS: &[&str] = &[
    "allowFileAccess",
    "args",
    "engine",
    "executablePath",
    "extensions",
    "headless",
    "hideScrollbars",
    "noXvfb",
    "profile",
    "proxy",
    "proxyBypass",
    "storageState",
    "userAgent",
    "webgpu",
];

/// External browser a session attached to. A later launch that names no connection
/// target resolves to it, so the session stays on that browser until `close`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AttachedTarget {
    CdpUrl(String),
    CdpPort(u64),
    BiDi(String),
    AutoConnect,
    Provider(String),
}

impl AttachedTarget {
    /// Reads the connection target a launch command names, if any.
    fn named_by(cmd: &Value) -> Option<Self> {
        // Blank, zero and false name no browser, here and in the settings.
        if let Some(url) = cmd.get("cdpUrl").and_then(Value::as_str).and_then(named) {
            return Some(Self::CdpUrl(url.to_string()));
        }
        if let Some(port) = cmd
            .get("cdpPort")
            .and_then(Value::as_u64)
            .filter(|port| *port > 0)
        {
            return Some(Self::CdpPort(port));
        }
        if cmd.get("autoConnect").and_then(Value::as_bool) == Some(true) {
            return Some(Self::AutoConnect);
        }
        let provider = cmd
            .get("provider")
            .and_then(Value::as_str)
            .and_then(named)?;
        Some(Self::Provider(provider.to_ascii_lowercase()))
    }

    /// The target a successful launch leaves the session attached to. The iOS,
    /// Safari, and Ladybird providers are WebDriver-backed and have no CDP attach to resume.
    fn from_launch_command(cmd: &Value) -> Option<Self> {
        Self::named_by(cmd)
            .filter(|target| !matches!(target, Self::Provider(p) if is_webdriver_provider(p)))
    }

    fn from_successful_launch(cmd: &Value, is_bidi: bool) -> Option<Self> {
        Some(match Self::from_launch_command(cmd)? {
            Self::CdpUrl(url) if is_bidi => Self::BiDi(url),
            Self::CdpPort(port) if is_bidi => Self::BiDi(port.to_string()),
            target => target,
        })
    }

    /// Whether the browser runs on another machine than the daemon, so it
    /// reads local file paths on its own host.
    fn is_remote(&self) -> bool {
        match self {
            Self::Provider(_) => true,
            Self::CdpPort(_) | Self::AutoConnect => false,
            Self::CdpUrl(url) | Self::BiDi(url) => {
                let trimmed = url.trim();
                if trimmed.parse::<u16>().is_ok() {
                    return false;
                }
                !url::Url::parse(trimmed)
                    .ok()
                    .is_some_and(|parsed| super::connect::is_loopback_url(&parsed))
            }
        }
    }

    fn insert_into(&self, cmd: &mut serde_json::Map<String, Value>) {
        let (key, value) = match self {
            Self::CdpUrl(url) => ("cdpUrl", json!(url)),
            Self::CdpPort(port) => ("cdpPort", json!(port)),
            Self::BiDi(target) => ("cdpUrl", json!(target)),
            Self::AutoConnect => ("autoConnect", json!(true)),
            Self::Provider(provider) => ("provider", json!(provider)),
        };
        cmd.insert(key.to_string(), value);
    }
}

/// Points a launch that names no connection target at the browser the session is
/// attached to, without the fields only a local launch honors, so it runs exactly
/// like the original attach. A BiDi attachment supplies the endpoint without
/// becoming an engine setting. Returns `None` when the launch needs no rewrite.
fn resolve_launch_target(cmd: &Value, attached: Option<&AttachedTarget>) -> Option<Value> {
    let attached = attached?;
    if AttachedTarget::named_by(cmd).is_some() {
        return None;
    }
    let mut resolved = cmd.as_object()?.clone();
    for field in LOCAL_ONLY_LAUNCH_FIELDS {
        resolved.remove(*field);
    }
    attached.insert_into(&mut resolved);
    if matches!(attached, AttachedTarget::BiDi(_)) {
        if let Some(engine) = cmd.get("engine").and_then(Value::as_str) {
            resolved.insert("engine".to_string(), json!(engine));
        }
    }
    Some(Value::Object(resolved))
}

fn validate_ca_cert_launch_mode(
    options: &LaunchOptions,
    engine: Option<&str>,
    external_launch: bool,
) -> Result<(), String> {
    if options.ca_cert.is_none() {
        return Ok(());
    }
    if external_launch {
        return Err(
            "CA trust is active for this session and requires a locally launched Chromium browser on Linux. Pass --no-ca-cert to clear it before using CDP or auto-connect."
                .to_string(),
        );
    }
    if engine.is_some_and(|value| !value.eq_ignore_ascii_case("chrome")) {
        return Err("--ca-cert is supported only with the Chrome engine on Linux".to_string());
    }
    if options.ignore_https_errors {
        return Err("--ca-cert cannot be combined with --ignore-https-errors".to_string());
    }
    super::browser::validate_launch_options(
        options.extensions.as_deref(),
        false,
        options.profile.as_deref(),
        options.storage_state.as_deref(),
        options.allow_file_access,
        options.executable_path.as_deref(),
        options.ca_cert.as_deref(),
    )
}

#[derive(Clone, Debug)]
struct EffectiveCaCert {
    path: String,
    bundle: crate::ca_bundle::CaBundle,
}

fn resolve_effective_ca_cert(
    cmd: &Value,
    state: &DaemonState,
) -> Result<Option<EffectiveCaCert>, String> {
    let requested_path = cmd.get("caCert").and_then(Value::as_str);
    let clear = cmd
        .get("clearCaCert")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if requested_path.is_some() && clear {
        return Err("Cannot use --ca-cert with --no-ca-cert".to_string());
    }
    if clear {
        return Ok(None);
    }
    let Some(path) = requested_path else {
        return Ok(state.effective_ca_cert.clone());
    };
    let bundle = crate::ca_bundle::load(path)?;
    if state
        .effective_ca_cert
        .as_ref()
        .is_some_and(|current| current.bundle.digest() == bundle.digest())
    {
        return Ok(state.effective_ca_cert.clone());
    }
    Ok(Some(EffectiveCaCert {
        path: path.to_string(),
        bundle,
    }))
}

fn apply_effective_ca_cert(
    options: &mut LaunchOptions,
    effective_ca_cert: &Option<EffectiveCaCert>,
) {
    options.ca_cert = effective_ca_cert.as_ref().map(|ca| ca.path.clone());
    options.ca_bundle = effective_ca_cert.as_ref().map(|ca| ca.bundle.clone());
    options.ca_cert_digest = effective_ca_cert.as_ref().map(|ca| *ca.bundle.digest());
}

/// Arguments of the last `Emulation.setEmulatedMedia` call, kept so the same
/// emulation can be replayed onto a new page session.
#[derive(Debug, Clone, PartialEq)]
pub struct EmulatedMedia {
    pub media: Option<String>,
    /// `(name, value)` media features, e.g. `("prefers-color-scheme", "dark")`.
    pub features: Vec<(String, String)>,
}

/// An init script tracked across target sessions.
///
/// Chrome assigns script identifiers independently in each target session, so
/// two tabs can both return the same identifier for different scripts. The
/// daemon-owned `identifier` is the user-facing handle, while
/// `session_identifiers` records the target-local identifier to send when
/// removing it from a particular target.
#[derive(Debug, Clone)]
pub struct InitScriptSetup {
    pub identifier: String,
    pub source: String,
    pub session_identifiers: HashMap<String, String>,
    /// Registered from launch settings (`--init-script`, `--enable`, plugins),
    /// which a relaunch registers again itself.
    pub launch_owned: bool,
}

/// The launch settings [`SessionSetup::from_launch_options`] seeds from, kept
/// to tell a relaunch that changes them from one that does not.
#[derive(Debug, Default, Clone, PartialEq)]
struct LaunchSeed {
    owned_firefox: bool,
    user_agent: Option<String>,
    emulated_media: Option<EmulatedMedia>,
    /// The window-sizing launch arguments in effect.
    window_sizing: Vec<String>,
}

/// Viewport emulation installed by `viewport`, `device` or a launch viewport.
///
/// Touch emulation follows `mobile`: a mobile viewport enables it and any
/// later non-mobile viewport clears it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportSetup {
    pub width: i32,
    pub height: i32,
    pub device_scale_factor: f64,
    pub mobile: bool,
}

/// Page-level setup the daemon has applied to the active page session.
///
/// CDP scopes all of these to a single target session, so a tab the daemon
/// creates itself starts without them. This record lets
/// [`apply_session_setup`] replay them onto the new tab before its first
/// navigation. A browser agent-browser launches itself keeps this record across
/// implicit relaunches and gets it replayed; `close` and attached or provider
/// connections start empty. Permissions are not
/// tracked: `Browser.grantPermissions` is context-scoped and already covers
/// new tabs in the default context.
#[derive(Debug, Default, Clone)]
pub struct SessionSetup {
    /// `--user-agent`, `useragent`, or the UA half of `device`.
    pub user_agent: Option<String>,
    /// Last `Emulation.setEmulatedMedia` call: `--color-scheme` at launch or
    /// `set_media` / `emulatemedia`.
    pub emulated_media: Option<EmulatedMedia>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    /// `(latitude, longitude, accuracy)`.
    pub geolocation: Option<(f64, f64, Option<f64>)>,
    /// Global headers from the `headers` and `credentials` commands
    /// (`Network.setExtraHTTPHeaders`). Origin-scoped `--headers` live in
    /// `DaemonState::origin_headers`.
    pub extra_headers: Option<HashMap<String, String>>,
    pub offline: Option<bool>,
    /// Viewport size, scale factor and mobile (touch) emulation.
    pub viewport: Option<ViewportSetup>,
    launch_seed: LaunchSeed,
    /// Init scripts registered with `Page.addScriptToEvaluateOnNewDocument`:
    /// `--enable`, `--init-script`, plugin init scripts, and `addinitscript`.
    pub init_scripts: Vec<InitScriptSetup>,
    /// Monotonic source for daemon-owned init-script handles. CDP identifiers
    /// cannot be used here because each target session allocates them
    /// independently, commonly starting at `1`.
    next_init_script_handle: u64,
}

impl SessionSetup {
    fn from_launch_options(options: &LaunchOptions) -> Self {
        let user_agent = options.user_agent.clone();
        let emulated_media = options.color_scheme.as_ref().map(|scheme| EmulatedMedia {
            media: None,
            features: vec![("prefers-color-scheme".to_string(), scheme.clone())],
        });
        Self {
            launch_seed: LaunchSeed {
                owned_firefox: false,
                user_agent: user_agent.clone(),
                emulated_media: emulated_media.clone(),
                window_sizing: window_sizing_args(&options.args),
            },
            user_agent,
            emulated_media,
            ..Self::default()
        }
    }

    fn for_owned_firefox_launch(&self, options: &LaunchOptions) -> Self {
        let mut launch = Self::from_launch_options(options);
        launch.launch_seed.owned_firefox = true;
        let mut setup = if self.launch_seed.owned_firefox {
            self.clone().carried_into_relaunch(launch)
        } else {
            launch
        };
        if let Some((width, height)) = options.viewport_size {
            setup.viewport = Some(ViewportSetup {
                width: width as i32,
                height: height as i32,
                device_scale_factor: 1.0,
                mobile: false,
            });
        }
        setup
    }

    /// The setup for a relaunched browser: what was set at runtime, with the
    /// new launch's own settings taking over where they changed.
    fn carried_into_relaunch(mut self, launch: SessionSetup) -> Self {
        if self.launch_seed.user_agent != launch.launch_seed.user_agent {
            self.user_agent = launch.user_agent;
        }
        if self.launch_seed.emulated_media != launch.launch_seed.emulated_media {
            self.emulated_media = launch.emulated_media;
        }
        // Window sizing given to this relaunch wins over a remembered viewport.
        if !launch.launch_seed.window_sizing.is_empty()
            && self.launch_seed.window_sizing != launch.launch_seed.window_sizing
        {
            self.viewport = None;
        }
        self.launch_seed = launch.launch_seed;
        self.init_scripts.retain(|script| !script.launch_owned);
        for script in &mut self.init_scripts {
            script.session_identifiers.clear();
        }
        self
    }

    /// True when nothing has been configured, so there is nothing to replay.
    fn is_empty(&self) -> bool {
        self.user_agent.is_none()
            && self.emulated_media.is_none()
            && self.timezone.is_none()
            && self.locale.is_none()
            && self.geolocation.is_none()
            && self.extra_headers.as_ref().is_none_or(HashMap::is_empty)
            && !self.offline.unwrap_or(false)
            && self.viewport.is_none()
            && self.init_scripts.is_empty()
    }

    fn register_init_script(
        &mut self,
        source: String,
        session_id: String,
        session_identifier: String,
    ) -> String {
        self.next_init_script_handle += 1;
        let identifier = format!("init-script-{}", self.next_init_script_handle);
        let mut session_identifiers = HashMap::new();
        session_identifiers.insert(session_id, session_identifier);
        self.init_scripts.push(InitScriptSetup {
            identifier: identifier.clone(),
            source,
            session_identifiers,
            launch_owned: false,
        });
        identifier
    }
}

/// Raw Chrome switches that would defeat the join's TLS verification or send
/// its connections somewhere the egress proxy cannot pin.
const REFUSED_LAUNCH_SWITCHES: &[&str] = &[
    "--ignore-certificate-errors",
    "--ignore-certificate-errors-spki-list",
    "--allow-insecure-localhost",
    "--disable-web-security",
    "--proxy-server",
    "--proxy-pac-url",
    "--proxy-auto-detect",
    "--host-resolver-rules",
];

/// Page state an observation can change: refs, the delta baseline, and the
/// implicit `diff snapshot` baseline. A failed or stalled observation is rolled
/// back to this instead of leaving half-applied refs and revisions behind.
pub(crate) struct ObservationCheckpoint {
    ref_map: RefMap,
    snapshot_revisions: HashMap<String, SnapshotRevision>,
    last_snapshots: HashMap<String, LastSnapshot>,
    /// Firefox's ref/node-id tracking; a capture can move it and then cancel.
    firefox: Option<super::bidi::snapshot::SnapshotCheckpoint>,
}

pub(super) enum PendingTeardown {
    Browser(super::browser::BrowserProcess),
    Session(SessionProcess),
    Startup(browser_process::GroupChild),
}

#[derive(Clone, Default)]
struct PendingProcesses {
    handles: Arc<std::sync::Mutex<Vec<PendingTeardown>>>,
    wake: Arc<Notify>,
}

fn teardown_lock<T>(lock: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().expect("teardown queue mutex poisoned")
}

impl PendingProcesses {
    fn push(&self, process: PendingTeardown) {
        teardown_lock(&self.handles).push(process);
        self.wake.notify_one();
    }
}

#[derive(Default)]
pub(crate) struct TeardownQueue {
    pending: PendingProcesses,
    workers: std::sync::Mutex<tokio::task::JoinSet<()>>,
}

impl TeardownQueue {
    pub(super) fn push(&self, process: PendingTeardown) {
        self.pending.push(process);
    }

    pub(super) fn take(&self) -> Vec<PendingTeardown> {
        std::mem::take(&mut *teardown_lock(&self.pending.handles))
    }

    pub(super) fn is_empty(&self) -> bool {
        teardown_lock(&self.pending.handles).is_empty()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        teardown_lock(&self.pending.handles).len()
    }

    pub(super) fn defer_chrome(
        &self,
        launch: tokio::task::JoinHandle<Result<super::cdp::chrome::ChromeProcess, String>>,
    ) {
        let pending = self.pending.clone();
        teardown_lock(&self.workers).spawn(async move {
            match launch.await {
                Ok(Ok(chrome)) => pending.push(PendingTeardown::Browser(
                    super::browser::BrowserProcess::Chrome(chrome),
                )),
                Ok(Err(error)) => eprintln!("deferred Chrome launch failed: {error}"),
                Err(error) => eprintln!("could not join the deferred Chrome launch: {error}"),
            }
        });
    }

    /// Schedule the entire batch before returning a future. Cancellation can
    /// discard a receipt but never drops a process on the runtime thread.
    fn submit(
        &self,
        batch: Vec<PendingTeardown>,
        wake_on_failure: bool,
    ) -> impl std::future::Future<Output = Result<(), String>> + 'static {
        let pending = self.pending.clone();
        let (tx, rx) = oneshot::channel();
        let mut workers = teardown_lock(&self.workers);
        while let Some(result) = workers.try_join_next() {
            if let Err(error) = result {
                eprintln!("could not join a browser teardown worker: {error}");
            }
        }
        workers.spawn_blocking(move || {
            let mut errors = Vec::new();
            for mut process in batch {
                if let Err(error) = process.kill() {
                    teardown_lock(&pending.handles).push(process);
                    errors.push(error);
                }
            }
            let result = if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            };
            if wake_on_failure && result.is_err() {
                pending.wake.notify_one();
            }
            if let Err(Err(error)) = tx.send(result) {
                eprintln!("browser teardown failed: {error}");
            }
        });
        async move {
            rx.await
                .map_err(|_| "browser kill task was interrupted".to_string())?
        }
    }

    pub(super) fn stop(
        &self,
        process: PendingTeardown,
    ) -> impl std::future::Future<Output = Result<(), String>> + 'static {
        self.submit(vec![process], true)
    }

    pub(super) fn start_retry(
        &self,
    ) -> impl std::future::Future<Output = Result<(), String>> + 'static {
        // Maintenance arms a retry deadline. Don't wake it into a busy loop.
        self.submit(self.take(), false)
    }

    pub(super) async fn join_workers(&mut self) {
        let workers = self
            .workers
            .get_mut()
            .expect("teardown queue mutex poisoned");
        while let Some(result) = workers.join_next().await {
            if let Err(error) = result {
                eprintln!("could not join a browser teardown worker: {error}");
            }
        }
    }

    pub(super) async fn retry(&mut self) -> Result<(), String> {
        self.join_workers().await;
        if self.is_empty() {
            Ok(())
        } else {
            self.start_retry().await
        }
    }
}

pub(super) enum SessionProcess {
    Driver(OwnedDriver),
    Firefox(bidi::firefox::FirefoxProcess),
}

/// Keep process ownership with the daemon across cancellable protocol operations.
pub(super) struct ProcessGuard<'a, T: Into<PendingTeardown>> {
    inner: scopeguard::ScopeGuard<GuardedProcess<'a, T>, fn(GuardedProcess<'a, T>)>,
}

type GuardedProcess<'a, T> = (T, Option<&'a TeardownQueue>);

impl<'a, T: Into<PendingTeardown>> ProcessGuard<'a, T> {
    pub(super) fn new(process: T, pending: impl Into<Option<&'a TeardownQueue>>) -> Self {
        Self {
            inner: scopeguard::guard((process, pending.into()), |(process, pending)| {
                if let Some(queue) = pending {
                    queue.push(process.into());
                }
                // With no retry owner, the process reaps itself when dropped.
            }),
        }
    }

    pub(super) fn get(&mut self) -> &mut T {
        &mut self.inner.0
    }

    pub(super) fn ready(self) -> T {
        scopeguard::ScopeGuard::into_inner(self.inner).0
    }

    pub(super) async fn failed(self, message: String) -> String {
        let (process, pending) = scopeguard::ScopeGuard::into_inner(self.inner);
        let process = process.into();
        let cleanup = match pending {
            Some(queue) => queue.stop(process).await,
            None => process.finish().await,
        };
        match cleanup {
            Ok(()) => message,
            Err(cleanup) => format!("{message}; {cleanup}"),
        }
    }
}

impl From<SessionProcess> for PendingTeardown {
    fn from(process: SessionProcess) -> Self {
        Self::Session(process)
    }
}

impl From<browser_process::GroupChild> for PendingTeardown {
    fn from(child: browser_process::GroupChild) -> Self {
        Self::Startup(child)
    }
}

impl From<OwnedDriver> for PendingTeardown {
    fn from(driver: OwnedDriver) -> Self {
        Self::Session(SessionProcess::Driver(driver))
    }
}

impl From<bidi::firefox::FirefoxProcess> for PendingTeardown {
    fn from(firefox: bidi::firefox::FirefoxProcess) -> Self {
        Self::Session(SessionProcess::Firefox(firefox))
    }
}

impl PendingTeardown {
    fn kill(&mut self) -> Result<(), String> {
        match self {
            Self::Browser(process) => process.kill_and_wait(),
            Self::Session(SessionProcess::Driver(driver)) => driver.kill_process(),
            Self::Session(SessionProcess::Firefox(process)) => process.kill(),
            Self::Startup(child) => child.kill_tree(),
        }
    }

    /// A standalone operation has no retry queue. Report cleanup failures to
    /// the caller and leave Drop only the resources that are still owned.
    async fn finish(self) -> Result<(), String> {
        tokio::task::spawn_blocking(move || match self {
            Self::Browser(mut process) => process.kill_and_wait(),
            Self::Session(SessionProcess::Driver(driver)) => driver.finish_process(),
            Self::Session(SessionProcess::Firefox(mut firefox)) => firefox.finish_process(),
            Self::Startup(mut child) => child.finish_tree(),
        })
        .await
        .unwrap_or_else(|error| Err(format!("could not join the browser kill task: {error}")))
    }
}

impl SessionProcess {
    pub(super) async fn finish(
        result: Result<(), String>,
        process: Option<Self>,
    ) -> Result<(), String> {
        let Some(process) = process else {
            return result;
        };
        let cleanup = PendingTeardown::Session(process).finish().await;
        combine_close_results(result, cleanup)
    }
}

pub struct DaemonState {
    pub browser: Option<BrowserManager>,
    /// Processes with closed transports are never candidates for commands.
    pub(super) pending_teardown: TeardownQueue,
    pub webdriver: Option<WebDriverSession>,
    pub bidi: Option<bidi::session::BidiSession>,
    pub bidi_poller: Option<bidi::stream::Poller>,
    /// Page session key a unit test stands in for, so an observation test can
    /// reach the delta baseline without a live browser.
    #[cfg(test)]
    pub(crate) session_key_override: Option<String>,
    pub(super) maintenance_wake: Arc<Notify>,
    pub ref_map: RefMap,
    /// Last delta snapshot per page session. Bounded to the currently tracked tabs.
    snapshot_revisions: HashMap<String, SnapshotRevision>,
    /// Structured `data` for the failure of the command being run.
    error_data: Option<Value>,
    /// The last snapshot of each open tab, keyed by page session id; the implicit
    /// baseline of `diff snapshot`.
    last_snapshots: HashMap<String, LastSnapshot>,
    screenshot_observations: HashMap<(String, String), ScreenshotObservation>,
    pub domain_filter: Arc<RwLock<Option<DomainFilter>>>,
    pub event_tracker: EventTracker,
    pub session_name: Option<String>,
    pub restore_save: String,
    pub restore_check_url: Option<String>,
    pub restore_check_text: Option<String>,
    pub restore_check_fn: Option<String>,
    pub restore_status: String,
    pub restore_status_detail: Option<String>,
    /// Origins whose storage the last launch-time restore skipped because the page left that origin.
    pub restore_skipped_origins: Vec<String>,
    pub restore_loaded_path: Option<String>,
    pub restore_load_failed: bool,
    pub restore_validation_pending: bool,
    pub restore_save_status: String,
    pub restore_saved_path: Option<String>,
    pub restore_identity_unresolved: bool,
    /// When the most recent browser-touching command finished. Periodic
    /// autosaves wait for a quiet period after this so a multi-second save
    /// never lands in the middle of an active command burst.
    pub last_command_finished: Option<Instant>,
    /// When session state was last saved or a periodic autosave last failed,
    /// used to enforce the minimum interval between periodic saves.
    pub last_autosave_attempt: Option<Instant>,
    pub session_id: String,
    /// The settings this session runs with.
    pub settings: Running,
    /// Where the security settings are kept across daemon restarts.
    store: Arc<dyn Store>,
    pub tracing_state: TracingState,
    pub recording_state: RecordingState,
    event_rx: Option<broadcast::Receiver<CdpEvent>>,
    /// Downloads seen on the attached browser, for `wait --download`.
    downloads: DownloadLedger,
    pub webmcp: webmcp::RuntimeState,
    /// Whether the active launch opted into Chrome's experimental WebMCP features.
    pub webmcp_enabled: bool,
    pub screencasting: bool,
    pub policy: Option<ActionPolicy>,
    pub pending_confirmation: Option<PendingConfirmation>,
    /// A flow handed from a confirmation to the re-executed `flow_run`.
    preloaded_flow: Option<Box<super::flow::Flow>>,
    pub har_recording: bool,
    pub har_entries: Vec<HarEntry>,
    /// Whether this session records flows passively, without `--capture flow`:
    /// the steps and first-party JSON requests are kept for a flow distilled
    /// when the session closes.
    pub flow_passive: bool,
    /// First-party JSON requests a passive recording keeps, held apart from
    /// `har_entries` so the user's HAR recording stays untouched.
    pub passive_entries: Vec<HarEntry>,
    /// Bytes of passive response bodies kept so far; enforces
    /// [`PASSIVE_MAX_TOTAL_BODY_BYTES`].
    pub passive_body_bytes: usize,
    /// A passive recording dropped a request or a body its budget allows, so
    /// what it kept is not the whole traffic a flow would need.
    pub(crate) passive_overflow: bool,
    /// The session logged in, set cookies, or sent credentials, so the browser
    /// holds a user's account and no flow is distilled from it.
    pub(crate) session_touched_auth: bool,
    /// The session ran a script-bearing command (`evaluate`, `addscript`, etc.)
    /// whose opaque source may embed credentials, so no automatic flow is ever
    /// distilled from it in any `AGENT_BROWSER_FLOW_AUTO` mode.
    pub(crate) session_ran_script: bool,
    /// The page a passive recording measures first-party against.
    passive_page: Option<String>,
    /// Commands and request tags captured while `--capture flow` is on.
    pub flow: super::flow::FlowRecorder,
    /// Registrable domain whose saved flows were last announced.
    pub flow_hinted: Option<String>,
    /// Why the last `flow run` stopped, for the error response.
    pub flow_stop: Option<Value>,
    pub har_content_mode: HarContentMode,
    /// Bytes of response bodies embedded so far this recording; enforces
    /// [`HAR_MAX_TOTAL_BODY_BYTES`].
    pub har_body_total_bytes: usize,
    /// When each recorded request last received its headers or body bytes.
    pub har_progress: HashMap<String, std::time::Instant>,
    pub confirm_actions: Option<ConfirmActions>,
    pub inspect_server: Option<InspectServer>,
    pub routes: Arc<RwLock<Vec<RouteEntry>>>,
    pub tracked_requests: RequestTracker,
    pub request_tracking: bool,
    pub active_frame_id: Option<String>,
    follow_opened_tabs: bool,
    tab_notices: Vec<TabNotice>,
    /// Cross-origin iframe frame_id → dedicated CDP session_id.
    /// Populated by Target.attachedToTarget events from Target.setAutoAttach.
    /// Entries are retained across tab changes because Chrome does not emit a
    /// second attachment event when returning to an already-attached tab.
    /// Target.detachedFromTarget events remove stale sessions.
    pub iframe_sessions: HashMap<String, String>,
    /// (session_id, frame_id) -> default execution context id from
    /// `Runtime.executionContextCreated`.
    pub frame_contexts: HashMap<(String, String), i64>,
    /// Dedicated iframe sessions reachable from the currently active page.
    /// Network tracking and console/exception capture use this subset so
    /// background-tab iframe events are not mixed into the active tab.
    pub active_iframe_sessions: HashSet<String>,
    /// Origin-scoped extra HTTP headers set via `--headers` on navigate.
    /// Key is the origin (scheme + host + port), value is the headers map.
    /// Wrapped in Arc<RwLock<>> so the background Fetch handler can read it.
    pub origin_headers: Arc<RwLock<HashMap<String, HashMap<String, String>>>>,
    /// Last document URL the domain filter blocked, keyed by frame ID, so
    /// navigation can report a redirect that landed on the blocked page.
    pub blocked_documents: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Address rules for the tab a `poppy join` is running in, checked by the
    /// fetch handler before each of its requests is sent.
    pub poppy_guard: Arc<RwLock<Option<super::poppy::JoinGuard>>>,
    /// A failed join's browser process whose death could not be confirmed. While
    /// this is set, every browser command is refused until the kill succeeds.
    pub quarantined_poppy_process: Option<super::browser::BrowserProcess>,
    /// Why the last confirmed-kill attempt failed, for the refusal message.
    pub poppy_quarantine_error: Option<String>,
    /// Egress proxies a successful join keeps alive, so Chrome can keep using
    /// them until the browser closes.
    pub(super) poppy_proxies: Vec<super::poppy_proxy::PoppyProxyHandle>,
    /// Basic credentials per poppy proxy origin, answered only for a proxy
    /// authentication challenge from that exact origin.
    pub(super) poppy_proxy_auth: Arc<RwLock<HashMap<String, (String, String)>>>,
    /// Proxy authentication credentials (username, password) for handling
    /// Fetch.authRequired events from authenticated proxies.
    pub proxy_credentials: Arc<RwLock<Option<(String, String)>>>,
    /// `set offline on`, read by the fetch handler so a browser-process
    /// download, which `Network.emulateNetworkConditions` does not cover, is
    /// failed instead of sent (#2882). Set before Fetch interception starts
    /// and cleared only once it no longer has to fail those downloads.
    offline: Arc<AtomicBool>,
    /// Background task that processes Fetch.requestPaused events in real-time,
    /// handling domain filtering, route interception, and origin-scoped headers
    /// without deadlocking navigation/evaluate.
    fetch_handler_task: Option<tokio::task::JoinHandle<()>>,
    /// Background task that auto-accepts `alert` and `beforeunload` dialogs
    /// so they never block the agent.
    dialog_handler_task: Option<tokio::task::JoinHandle<()>>,
    pub mouse_state: MouseState,
    /// Session-wide pointer behavior, configured by `--input-mode`.
    pub input_mode: String,
    /// Tracks the currently open JavaScript dialog (alert/confirm/prompt), if any.
    pub pending_dialog: Option<PendingDialog>,
    /// A `page_wedged` report whose response may not have reached the client,
    /// keyed by the request id. The client's read timeout can expire before
    /// the daemon finishes replacing the tab, so a retry of the same request
    /// gets the report instead of running on the blank replacement tab.
    pub undelivered_wedge: Option<(String, WedgeReport)>,
    /// Warning set by a handler for the response of the current command.
    /// Drained once when the response is assembled; never read from `data`.
    pending_action_warning: Option<String>,
    /// A mouse button left logically down because a dialog opened between
    /// mousePressed and mouseReleased; released when the dialog is resolved.
    pub pending_pointer_release: Option<super::interaction::PendingRelease>,
    /// Key releases a dialog left unsent during `press`, per owner; each goes
    /// out once the dialog that blocked it closes.
    pub pending_key_releases: Vec<super::interaction::PendingKeyReleases>,
    /// Whether the attached browser runs on macOS, cached with a weak handle to
    /// the connection that answered, so reconnecting never reuses it.
    pub(crate) target_platform: Option<(std::sync::Weak<CdpClient>, bool)>,
    /// When true, automatically dismiss `beforeunload` dialogs and accept `alert`
    /// dialogs so they never block the agent.  Enabled by default.
    pub auto_dialog: bool,
    /// Shared slot for stream server to receive CDP client when browser launches.
    pub stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    /// Stream server instance kept alive so the broadcast channel remains open.
    pub stream_server: Option<Arc<StreamServer>>,
    /// Daemon-owned activity clock shared by commands and stream servers.
    pub idle_activity: Arc<IdleActivity>,
    /// Hash of launch options used for the current browser, for relaunch detection.
    launch_identity: Option<u64>,
    /// CDP endpoint and headers from the last explicit CDP launch, reused when
    /// the daemon reconnects to that same endpoint on its own.
    cdp_headers: Option<(String, Vec<(String, String)>)>,
    /// External browser this session attached to; target-less launches resolve to it.
    attached_target: Option<AttachedTarget>,
    effective_ca_cert: Option<EffectiveCaCert>,
    /// Resolved TLS trust options for provider API, cleanup, and CDP connections.
    pub trust: crate::tls::TrustOptions,
    /// Whether browser-level auto-attach has been enabled for the current
    /// browser so top-level popups pause before their first request.
    network_auto_attach_installed: bool,
    /// Browser engine name (e.g. "chrome", "lightpanda") for observability.
    pub engine: String,
    /// Default timeout for wait operations, from AGENT_BROWSER_DEFAULT_TIMEOUT env var.
    pub default_timeout_ms: u64,
    /// Session-scoped setup applied to the active page, re-applied to tabs the
    /// daemon creates. See [`SessionSetup`].
    pub session_setup: SessionSetup,
    /// Target sessions that touch emulation was enabled on. Disabling it is
    /// only sent to these: on any other target it also resets the hover and
    /// pointer types the browser was launched with.
    touch_sessions: HashSet<String>,
    /// Init script sources returned by launch mutator plugins for this launch.
    pub plugin_init_scripts: Vec<String>,
    /// Provider cleanup metadata for the active external browser session.
    active_provider_session: Option<ActiveProviderSession>,
    /// True when the connected CDP browser is owned by a cloud provider.
    ///
    /// This is tracked separately from cleanup metadata because provider
    /// plugins are allowed to omit a close-session payload.
    active_provider_connection: bool,
    /// Browser product whose outdated check already decided, so each product is
    /// decided once instead of on every command.
    browser_security_checked: Option<String>,
    /// Product string of the connected browser, read once per browser process so
    /// a pending security check can be retried without asking again.
    browser_product: Option<String>,
    /// Actions already approved while replaying a confirmed command.
    confirmed_policy_actions: HashSet<String>,
    /// Strict session-to-tab binding (`--pin-tab` / AGENT_BROWSER_PIN_TAB).
    /// Sticky per session: persisted in the binding file so later commands
    /// and daemon restarts keep the strict semantics.
    pub pin_tab: bool,
    /// Last binding written to disk, so persistence is write-on-change.
    last_persisted_binding: Option<tab_binding::TabBinding>,
    /// The WebDriver capabilities the running session was opened with, keyed
    /// by the endpoint or provider and effective `Host` header they were opened on.
    active_capabilities: Option<(Connection, Option<String>, Value)>,
    pub(crate) scroll_settle_cache: super::scroll_settle::ScrollSettleCache,
    pub(crate) last_input_settled_frame: AtomicBool,
}

fn default_idle_shutdown_is_blocked(
    headed_webdriver: bool,
    provider_owned: bool,
    browser_blocks_shutdown: bool,
) -> bool {
    headed_webdriver || (!provider_owned && browser_blocks_shutdown)
}

/// Records a HAR entry into `entries` while enforcing `HAR_MAX_ENTRIES`, URL/header size caps,
/// and the shared request/response body byte budget.
fn record_har_entry_into(
    entries: &mut Vec<HarEntry>,
    body_total_bytes: &mut usize,
    mut entry: HarEntry,
) -> bool {
    if entries.len() >= network::HAR_MAX_ENTRIES {
        return false;
    }
    entry.url = network::clip(&entry.url, network::MAX_REQUEST_URL_BYTES);
    entry.method = network::clip(&entry.method, network::MAX_REQUEST_LABEL_BYTES);
    entry.resource_type = network::clip(&entry.resource_type, network::MAX_REQUEST_LABEL_BYTES);
    entry.request_headers = network::clip_header_pairs(
        entry
            .request_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
        network::MAX_REQUEST_HEADERS_BYTES,
    );
    if let Some(body) = entry.post_data.take() {
        if !body.is_empty()
            && body.len() <= HAR_MAX_BODY_BYTES
            && *body_total_bytes + body.len() <= HAR_MAX_TOTAL_BODY_BYTES
        {
            *body_total_bytes += body.len();
            entry.post_data = Some(body);
        }
    }
    entries.push(entry);
    true
}

/// Whether an engine has the Chrome-only CDP extensions agent-browser relies on
/// for screencasts and WebMCP.
pub(crate) fn engine_has_chrome_extensions(engine: &str) -> bool {
    engine.eq_ignore_ascii_case("chrome")
}

impl DaemonState {
    pub(super) fn defer_browser_teardown(&mut self, process: super::browser::BrowserProcess) {
        self.pending_teardown
            .push(PendingTeardown::Browser(process));
    }

    pub fn protocol(&self) -> Option<Protocol> {
        if self.bidi.is_some() {
            Some(Protocol::Bidi)
        } else if self.webdriver.is_some() {
            Some(Protocol::WebDriver)
        } else if self.browser.is_some() {
            Some(Protocol::Cdp)
        } else {
            None
        }
    }

    /// Whether the active backend can evaluate inside a selected iframe.
    pub fn supports_frame_scope(&self) -> bool {
        self.protocol() == Some(Protocol::Cdp)
    }

    /// Whether the active backend exposes the Chrome-only WebMCP domain.
    pub fn supports_webmcp(&self) -> bool {
        self.protocol() == Some(Protocol::Cdp) && engine_has_chrome_extensions(&self.engine)
    }

    /// Whether the active backend can stream frames through `Page.startScreencast`.
    pub fn supports_screencast(&self) -> bool {
        self.protocol() == Some(Protocol::Cdp)
    }

    /// Fails when this session is attached through `--auto-connect`, which
    /// is the user's own browser, not one the agent controls.
    pub(super) fn refuse_auto_connect(&self) -> Result<(), String> {
        if self.attached_target == Some(AttachedTarget::AutoConnect)
            || self.settings.connection() == Connection::AutoConnect
        {
            return Err(
                "This session is attached through --auto-connect; start a dedicated session without --cdp or --auto-connect"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Whether the session launched Chrome to ignore TLS errors, which a join
    /// must refuse because it depends on certificate verification.
    pub(super) fn ignore_https_errors(&self) -> bool {
        self.settings.launch_options().ignore_https_errors
    }

    /// Whether the session launched Chrome behind an external proxy, which a
    /// join must refuse because pinned addresses bypass it.
    pub(super) fn has_configured_proxy(&self) -> bool {
        self.settings.launch_options().proxy.is_some()
    }

    /// A raw launch switch that would defeat the join's TLS verification or
    /// send its connections somewhere the egress proxy cannot pin. Checks both
    /// configured settings args and the final argv passed to launched Chrome
    /// (covering launch mutators and Chromium's single-dash `-flag` syntax).
    pub(super) fn raw_launch_bypass(&self) -> Option<String> {
        let launched = self
            .browser
            .as_ref()
            .map_or(&[][..], |mgr| mgr.launched_chrome_args());
        self.settings
            .launch_options()
            .args
            .iter()
            .chain(launched.iter())
            .find_map(|arg| {
                let arg = arg.trim();
                let name = arg.split('=').next().unwrap_or(arg);
                let normalized = name.strip_prefix("--").or_else(|| name.strip_prefix('-'))?;
                REFUSED_LAUNCH_SWITCHES
                    .iter()
                    .find(|refused| {
                        let expected = refused.strip_prefix("--").unwrap_or(refused);
                        normalized.eq_ignore_ascii_case(expected)
                    })
                    .map(|refused| (*refused).to_string())
            })
    }

    /// Fails unless this session launched and owns its browser process.
    /// External `--cdp`, `--auto-connect`, provider, and direct-page
    /// connections cannot be terminated cleanly if a join page fails to unload.
    pub(super) fn require_owned_browser(&self) -> Result<(), String> {
        // Only Chrome has a process tree the daemon can kill and confirm dead,
        // which a failed join depends on.
        let other_backend = self.bidi.is_some() || self.webdriver.is_some();
        if self.attached_target.is_some()
            || !matches!(self.settings.connection(), Connection::Local)
            || other_backend
            || self.browser.as_ref().is_some_and(|mgr| !mgr.owns_browser())
            || self
                .browser
                .as_ref()
                .is_some_and(|mgr| !mgr.launches_chrome())
        {
            return Err(
                "poppy join requires a Chrome browser launched by this session; start a dedicated session without --cdp or --auto-connect"
                    .to_string(),
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn tracked_snapshot_tabs(&self) -> usize {
        self.last_snapshots.len()
    }

    /// Keeps `snapshot` as its tab's baseline and drops those of closed tabs.
    fn remember_snapshot(&mut self, snapshot: LastSnapshot) {
        if let Some(browser) = self.browser.as_ref() {
            self.last_snapshots
                .retain(|session, _| browser.has_page_session(session));
        }
        self.last_snapshots
            .insert(snapshot.session_id.clone(), snapshot);
    }

    /// Drops the implicit `diff snapshot` baseline kept for `session_id`.
    pub(crate) fn forget_snapshot(&mut self, session_id: &str) {
        self.last_snapshots.remove(session_id);
    }

    /// Queue a warning for the current command's response.
    pub(crate) fn push_action_warning(&mut self, warning: &str) {
        self.pending_action_warning = Some(match self.pending_action_warning.take() {
            Some(existing) => format!("{}\n{}", existing, warning),
            None => warning.to_string(),
        });
    }

    #[cfg(test)]
    pub(crate) fn pending_action_warning(&self) -> Option<&str> {
        self.pending_action_warning.as_deref()
    }

    /// Takes the warning queued for the command in flight.
    pub(crate) fn take_action_warning(&mut self) -> Option<String> {
        self.pending_action_warning.take()
    }

    /// Drops failure data a nested command staged for its own reply.
    pub(crate) fn discard_error_data(&mut self) {
        self.error_data = None;
    }

    /// The option set of the delta baseline recorded for a page session, so an
    /// observation continues the same revision series.
    pub(crate) fn delta_baseline_options(&self, session_id: &str) -> Option<String> {
        self.snapshot_revisions
            .get(session_id)
            .map(|entry| entry.options.clone())
    }

    /// Captures everything an observation can change, so a failure leaves the
    /// session exactly as the successful action left it.
    pub(crate) fn checkpoint_observation(&self) -> ObservationCheckpoint {
        ObservationCheckpoint {
            ref_map: self.ref_map.clone(),
            snapshot_revisions: self.snapshot_revisions.clone(),
            last_snapshots: self.last_snapshots.clone(),
            firefox: self
                .bidi
                .as_ref()
                .map(super::bidi::snapshot::SnapshotCheckpoint::capture),
        }
    }

    pub(crate) fn restore_observation(&mut self, checkpoint: ObservationCheckpoint) {
        let ObservationCheckpoint {
            ref_map,
            snapshot_revisions,
            last_snapshots,
            firefox,
        } = checkpoint;
        self.ref_map = ref_map;
        self.snapshot_revisions = snapshot_revisions;
        self.last_snapshots = last_snapshots;
        if let (Some(session), Some(firefox)) = (self.bidi.as_mut(), firefox) {
            firefox.restore(session);
        }
    }

    /// Restores only the implicit `diff snapshot` baseline a checkpoint captured,
    /// keeping the refs and revisions an observation committed. A frame-scoped
    /// observation renders another frame's tree, which must not replace the tab's
    /// baseline.
    pub(crate) fn restore_snapshot_baseline(&mut self, checkpoint: ObservationCheckpoint) {
        self.last_snapshots = checkpoint.last_snapshots;
    }

    /// Mutates every piece of state a checkpoint covers, so a rollback test can
    /// tell a restore apart from an untouched session.
    #[cfg(test)]
    pub(crate) fn pollute_observation_state(&mut self) {
        self.ref_map = RefMap::new();
        self.snapshot_revisions.insert(
            "polluted".to_string(),
            SnapshotRevision {
                revision: 99,
                url: "https://polluted.test/".to_string(),
                options: "{}".to_string(),
                tree: "- polluted".to_string(),
                refs: serde_json::Map::new(),
            },
        );
        self.last_snapshots.insert(
            "polluted".to_string(),
            LastSnapshot {
                session_id: "polluted".to_string(),
                frame_id: None,
                scope: SnapshotScope::default(),
                text: "- polluted".to_string(),
            },
        );
    }

    /// A stable rendering of the checkpointed state, for rollback assertions.
    #[cfg(test)]
    pub(crate) fn observation_state_fingerprint(&self) -> String {
        let mut refs: Vec<String> = self.ref_map.ref_ids().into_iter().collect();
        refs.sort();
        let mut revisions: Vec<String> = self
            .snapshot_revisions
            .iter()
            .map(|(session, entry)| {
                format!(
                    "{session}:{}:{}:{}:{}",
                    entry.revision, entry.url, entry.options, entry.tree
                )
            })
            .collect();
        revisions.sort();
        let mut snapshots: Vec<String> = self
            .last_snapshots
            .iter()
            .map(|(session, entry)| format!("{session}:{:?}:{}", entry.frame_id, entry.text))
            .collect();
        snapshots.sort();
        format!("refs={refs:?}\nrevisions={revisions:?}\nsnapshots={snapshots:?}")
    }

    /// The client received the `page_wedged` response to request `id`, so it
    /// is not replayed. A newer report from another request stays pending.
    pub fn wedge_report_delivered(&mut self, id: &str) {
        if self
            .undelivered_wedge
            .as_ref()
            .is_some_and(|(wedged_id, _)| wedged_id == id)
        {
            self.undelivered_wedge = None;
        }
    }

    /// A session seeded from the environment whose security settings are kept
    /// in memory only.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_store(
            Running::from_env(),
            Arc::new(crate::session_settings::MemStore::default()),
        )
    }

    /// A session that starts with `settings` and keeps its security settings
    /// in `store`.
    pub fn with_store(mut settings: Running, store: Arc<dyn Store>) -> Self {
        let session_id =
            env::var("AGENT_BROWSER_SESSION").unwrap_or_else(|_| "default".to_string());
        let security = settings.security();
        let restore = settings.restore();
        let restore_key_set = restore.key.is_some();
        // A corrupt binding file is surfaced later, on attach; it does not
        // enable pinning here because its pinned state is unknowable.
        let pin_tab = settings.pin_tab()
            || tab_binding::load(&session_id)
                .ok()
                .flatten()
                .is_some_and(|b| b.pinned);
        if pin_tab {
            settings.set(Key::PinTab, Value::Bool(true));
        }
        let pending_teardown = TeardownQueue::default();
        Self {
            browser: None,
            maintenance_wake: pending_teardown.pending.wake.clone(),
            pending_teardown,
            webdriver: None,
            bidi: None,
            bidi_poller: None,
            #[cfg(test)]
            session_key_override: None,
            ref_map: RefMap::new(),
            snapshot_revisions: HashMap::new(),
            error_data: None,
            last_snapshots: HashMap::new(),
            screenshot_observations: HashMap::new(),
            domain_filter: Arc::new(RwLock::new(
                // A stored empty list predates rejection and restores as no
                // filter.
                security
                    .allowed_domains
                    .as_ref()
                    .filter(|domains| !domains.is_empty())
                    .map(|domains| DomainFilter::new(&domains.join(","))),
            )),
            event_tracker: EventTracker::new(),
            session_name: restore.key,
            restore_save: restore.save,
            restore_check_url: restore.check_url,
            restore_check_text: restore.check_text,
            restore_check_fn: restore.check_fn,
            restore_status: if restore_key_set {
                "pending".to_string()
            } else {
                "not_configured".to_string()
            },
            restore_status_detail: None,
            restore_skipped_origins: Vec::new(),
            restore_loaded_path: None,
            restore_load_failed: false,
            restore_validation_pending: false,
            restore_save_status: "not_attempted".to_string(),
            restore_saved_path: None,
            restore_identity_unresolved: false,
            last_command_finished: None,
            last_autosave_attempt: None,
            session_id,
            engine: settings.engine().unwrap_or_else(|| "chrome".to_string()),
            // Intentionally below the CLI's 30s IPC read timeout (see
            // `DEFAULT_TIMEOUT_MS`).
            default_timeout_ms: settings.default_timeout_ms(),
            auto_dialog: !settings.no_auto_dialog(),
            tracing_state: TracingState::new(),
            recording_state: RecordingState::new(),
            event_rx: None,
            downloads: DownloadLedger::default(),
            webmcp: webmcp::RuntimeState::default(),
            webmcp_enabled: false,
            screencasting: false,
            policy: security
                .action_policy_path
                .as_deref()
                .map(ActionPolicy::from_path),
            pending_confirmation: None,
            preloaded_flow: None,
            har_recording: false,
            har_entries: Vec::new(),
            flow_passive: false,
            passive_entries: Vec::new(),
            passive_body_bytes: 0,
            passive_overflow: false,
            session_touched_auth: false,
            session_ran_script: false,
            passive_page: None,
            flow: Default::default(),
            flow_hinted: None,
            flow_stop: None,
            har_content_mode: HarContentMode::default(),
            har_body_total_bytes: 0,
            har_progress: HashMap::new(),
            confirm_actions: security
                .confirm_actions
                .as_deref()
                .and_then(ConfirmActions::parse),
            inspect_server: None,
            routes: Arc::new(RwLock::new(Vec::new())),
            tracked_requests: RequestTracker::new(),
            request_tracking: false,
            active_frame_id: None,
            follow_opened_tabs: false,
            tab_notices: Vec::new(),
            iframe_sessions: HashMap::new(),
            frame_contexts: HashMap::new(),
            active_iframe_sessions: HashSet::new(),
            origin_headers: Arc::new(RwLock::new(HashMap::new())),
            blocked_documents: Arc::new(std::sync::Mutex::new(HashMap::new())),
            poppy_guard: Arc::new(RwLock::new(None)),
            quarantined_poppy_process: None,
            poppy_quarantine_error: None,
            poppy_proxies: Vec::new(),
            poppy_proxy_auth: Arc::new(RwLock::new(HashMap::new())),
            proxy_credentials: Arc::new(RwLock::new(None)),
            offline: Arc::new(AtomicBool::new(false)),
            fetch_handler_task: None,
            dialog_handler_task: None,
            mouse_state: MouseState::default(),
            input_mode: "instant".to_string(),
            pending_dialog: None,
            undelivered_wedge: None,
            pending_action_warning: None,
            pending_pointer_release: None,
            pending_key_releases: Vec::new(),
            target_platform: None,
            stream_client: None,
            stream_server: None,
            idle_activity: Arc::new(IdleActivity::new()),
            launch_identity: None,
            cdp_headers: None,
            attached_target: None,
            effective_ca_cert: None,
            trust: crate::tls::process_options(),
            network_auto_attach_installed: false,
            session_setup: SessionSetup::default(),
            touch_sessions: HashSet::new(),
            plugin_init_scripts: Vec::new(),
            active_provider_session: None,
            active_provider_connection: false,
            browser_security_checked: None,
            browser_product: None,
            confirmed_policy_actions: HashSet::new(),
            pin_tab,
            last_persisted_binding: None,
            active_capabilities: None,
            scroll_settle_cache: super::scroll_settle::ScrollSettleCache::default(),
            last_input_settled_frame: AtomicBool::new(false),
            settings,
            store,
        }
    }

    pub(super) fn external_browser(&self) -> Option<&BrowserManager> {
        self.browser
            .as_ref()
            .filter(|mgr| !mgr.owns_browser() && !self.active_provider_connection)
    }

    /// True when the default idle timeout must not shut down this session.
    /// WebDriver-backed sessions block it unless they run headless Ladybird
    /// (Safari and iOS are always headed), while CDP sessions delegate the
    /// decision to BrowserManager. Provider-owned CDP
    /// connections remain eligible because the daemon owns their lifecycle.
    pub(crate) fn blocks_default_idle_shutdown(&self) -> bool {
        default_idle_shutdown_is_blocked(
            self.protocol() == Some(Protocol::WebDriver)
                && !self
                    .webdriver
                    .as_ref()
                    .is_some_and(WebDriverSession::is_headless),
            self.active_provider_connection,
            self.browser
                .as_ref()
                .is_some_and(BrowserManager::blocks_default_idle_shutdown)
                || self
                    .bidi
                    .as_ref()
                    .is_some_and(bidi::session::BidiSession::blocks_default_idle_shutdown),
        )
    }

    /// Extract the timeout from a command JSON, falling back to the
    /// configured `default_timeout_ms` (from `AGENT_BROWSER_DEFAULT_TIMEOUT`).
    /// All wait-family handlers should use this instead of reading the
    /// timeout field and providing their own fallback.
    pub(crate) fn timeout_ms(&self, cmd: &Value) -> u64 {
        cmd.get("timeout")
            .and_then(|v| v.as_u64())
            .unwrap_or(self.default_timeout_ms)
    }

    fn reset_input_state(&mut self) {
        self.mouse_state = MouseState::default();
        self.pending_pointer_release = None;
        self.pending_key_releases.clear();
    }

    /// Whether a pending dialog blocks work on `session_id`. A dialog in a
    /// background tab must not stop the active tab, the same rule
    /// `dialog_block_error` applies to commands.
    pub(crate) fn has_pending_dialog_for_session(&self, session_id: &str) -> bool {
        let Some(dialog) = self.pending_dialog.as_ref() else {
            return false;
        };
        match dialog
            .owner_context
            .as_deref()
            .or(dialog.session_id.as_deref())
        {
            // No session on the event means a top-level page dialog: fail safe.
            None => true,
            Some(dialog_session) => session_matches(Some(session_id), Some(dialog_session)),
        }
    }

    /// Keeps the releases a press still owes for its own tab and dialog.
    pub(crate) fn owe_key_releases(
        &mut self,
        pending: Option<super::interaction::PendingKeyReleases>,
    ) {
        if let Some(pending) = pending {
            self.pending_key_releases.push(pending);
        }
    }

    /// Sends the releases owed to the dialog that just closed. Only debt that
    /// waits on this dialog in this tab is touched; a release that a second
    /// dialog interrupts stays owed for that dialog's close.
    pub(crate) async fn flush_key_releases_for_dialog(&mut self, dialog_session: Option<&str>) {
        let Some(client) = self
            .browser
            .as_ref()
            .map(|browser| Arc::clone(&browser.client))
        else {
            return;
        };
        // Partition first: an interrupted debt goes back only after the loop,
        // so a timeout or a second dialog returns control to the next command
        // instead of retrying the same entry inside this one.
        let mut to_flush = Vec::new();
        let mut index = 0;
        while index < self.pending_key_releases.len() {
            if self.pending_key_releases[index].dialog_matches(dialog_session) {
                to_flush.push(self.pending_key_releases.remove(index));
            } else {
                index += 1;
            }
        }
        let mut owed_again = Vec::new();
        while !to_flush.is_empty() {
            let mut pending = to_flush.remove(0);
            if let super::interaction::KeyRecovery::Interrupted(next_dialog) =
                pending.flush(&client, self.auto_dialog).await
            {
                // The rest now waits on the dialog that interrupted recovery. A
                // debt whose releases all reached the wire is settled.
                if !pending.releases.is_empty() {
                    pending.dialog_session = next_dialog;
                    owed_again.push(pending);
                }
                owed_again.append(&mut to_flush);
                break;
            }
        }
        self.pending_key_releases.append(&mut owed_again);
    }

    /// Sends the releases a dismissed dialog owes in `session_id`. Debt from
    /// another tab is left alone: its dialog was never dismissed.
    pub(crate) async fn flush_key_releases_for_owner(&mut self, session_id: &str) {
        let Some(client) = self
            .browser
            .as_ref()
            .map(|browser| Arc::clone(&browser.client))
        else {
            return;
        };
        let mut to_flush = Vec::new();
        let mut index = 0;
        while index < self.pending_key_releases.len() {
            if self.pending_key_releases[index].owner_matches(session_id) {
                to_flush.push(self.pending_key_releases.remove(index));
            } else {
                index += 1;
            }
        }
        let mut owed_again = Vec::new();
        while !to_flush.is_empty() {
            let mut pending = to_flush.remove(0);
            if let super::interaction::KeyRecovery::Interrupted(next_dialog) =
                pending.flush(&client, self.auto_dialog).await
            {
                if !pending.releases.is_empty() {
                    pending.dialog_session = next_dialog;
                    owed_again.push(pending);
                }
                owed_again.append(&mut to_flush);
                break;
            }
        }
        self.pending_key_releases.append(&mut owed_again);
    }

    /// Drops debt whose tab is gone: an explicit close, a detach, or a target
    /// that disappeared never gets its releases back.
    pub(crate) fn clear_key_releases_for(
        &mut self,
        session_id: Option<&str>,
        target_id: Option<&str>,
    ) {
        self.pending_key_releases.retain(|pending| {
            let session_gone =
                session_id.is_some_and(|sid| !sid.is_empty() && pending.session_id == sid);
            let target_gone = target_id
                .is_some_and(|tid| !tid.is_empty() && pending.target_id.as_deref() == Some(tid));
            !(session_gone || target_gone)
        });
    }

    /// Rejects a navigation to a URL outside the allowed domains; `about:blank` stays reachable.
    pub async fn ensure_navigation_allowed(&self, url: &str) -> Result<(), String> {
        network::check_navigation_allowed(self.domain_filter.read().await.as_ref(), url)
    }

    /// Create state with an optional stream client slot and server instance
    /// (for daemon startup with stream server).
    pub fn new_with_stream(
        settings: Running,
        store: Arc<dyn Store>,
        stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
        stream_server: Option<Arc<StreamServer>>,
        idle_activity: Arc<IdleActivity>,
    ) -> Self {
        let mut s = Self::with_store(settings, store);
        if stream_server.is_some() {
            s.request_tracking = true;
        }
        s.stream_client = stream_client;
        s.stream_server = stream_server;
        s.idle_activity = idle_activity;
        s
    }

    fn subscribe_to_browser_events(&mut self) {
        self.downloads.clear();
        if let Some(ref browser) = self.browser {
            self.event_rx = Some(browser.client.subscribe());
            browser
                .client
                .wake_maintenance_on_events(self.maintenance_wake.clone());
        }
        self.maintenance_wake.notify_one();
    }

    /// Start the background task that processes Fetch.requestPaused and
    /// Fetch.authRequired events in real-time (domain filtering, route
    /// interception, origin-scoped headers, proxy authentication, and
    /// downloads that bypass offline emulation).
    /// Must be called after the browser is set and events are subscribed.
    fn start_fetch_handler(&mut self) {
        // Abort any existing handler.
        if let Some(task) = self.fetch_handler_task.take() {
            task.abort();
        }

        let Some(ref browser) = self.browser else {
            return;
        };

        let client = browser.client.clone();
        let mut rx = browser.client.subscribe_methods(&[
            "Fetch.authRequired",
            "Target.attachedToTarget",
            "Fetch.requestPaused",
        ]);
        let domain_filter = self.domain_filter.clone();
        let routes = self.routes.clone();
        let origin_headers = self.origin_headers.clone();
        let blocked_documents = self.blocked_documents.clone();
        let poppy_guard = self.poppy_guard.clone();
        let proxy_credentials = self.proxy_credentials.clone();
        let poppy_proxy_auth = self.poppy_proxy_auth.clone();
        let capture_session = self.recording_state.capture_session.clone();
        let offline = self.offline.clone();

        self.fetch_handler_task = Some(tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Some(event) if event.method == "Fetch.authRequired" => {
                        let request_id = event
                            .params
                            .get("requestId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let sid = event.session_id.clone().unwrap_or_default();
                        let challenge = event.params.get("authChallenge");
                        let proxy_challenge = challenge
                            .and_then(|c| c.get("source"))
                            .and_then(Value::as_str)
                            == Some("Proxy");
                        let poppy = if proxy_challenge {
                            let origin = challenge
                                .and_then(|c| c.get("origin"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            poppy_proxy_auth.read().await.get(&origin).cloned()
                        } else {
                            None
                        };
                        // Poppy's proxy secret is only ever sent to the proxy
                        // origin that issued this challenge, never to a server
                        // authentication prompt.
                        let creds = match poppy {
                            Some(creds) => Some(creds),
                            None => proxy_credentials.read().await.clone(),
                        };
                        if let Some((ref user, ref pass)) = creds {
                            let _ = client
                                .send_command(
                                    "Fetch.continueWithAuth",
                                    Some(json!({
                                        "requestId": request_id,
                                        "authChallengeResponse": {
                                            "response": "ProvideCredentials",
                                            "username": user,
                                            "password": pass,
                                        }
                                    })),
                                    Some(&sid),
                                )
                                .await;
                        } else {
                            let _ = client
                                .send_command(
                                    "Fetch.continueWithAuth",
                                    Some(json!({
                                        "requestId": request_id,
                                        "authChallengeResponse": {
                                            "response": "CancelAuth",
                                        }
                                    })),
                                    Some(&sid),
                                )
                                .await;
                        }
                    }
                    Some(event) if event.method == "Target.attachedToTarget" => {
                        let Some(sid) = event
                            .params
                            .get("sessionId")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                        else {
                            continue;
                        };
                        let target_info = event.params.get("targetInfo").and_then(|value| {
                            serde_json::from_value::<TargetInfo>(value.clone()).ok()
                        });
                        // The recorder's screencast session shares a target
                        // with a page session that already carries the
                        // controls.
                        let is_recorder_session = target_info.as_ref().is_some_and(|target| {
                            recording::owns_attachment(&capture_session, &target.target_id, &sid)
                        });
                        if is_recorder_session {
                            continue;
                        }
                        let waiting_for_debugger = event
                            .params
                            .get("waitingForDebugger")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let is_storage_session = target_info.as_ref().is_some_and(|target| {
                            state::owns_storage_attachment(&target.target_id, waiting_for_debugger)
                        });
                        if is_storage_session {
                            continue;
                        }

                        let df = domain_filter.read().await.clone();
                        let has_proxy_creds = proxy_credentials.read().await.is_some();
                        // Decide under the guard lock, which drops before any CDP
                        // I/O so a slow setup never blocks this Fetch loop.
                        let adoption = {
                            let slot = poppy_guard.read().await;
                            slot.as_ref()
                                .map(|guard| (guard.clone(), guard.adopt(&sid)))
                        };
                        let joining_guard = match adoption {
                            None => None,
                            Some((_guard, super::poppy::AdoptOutcome::TearingDown)) => {
                                // The join is unloading and the browser is about to
                                // be killed, so leave this target paused.
                                continue;
                            }
                            Some((_guard, super::poppy::AdoptOutcome::Released)) => None,
                            Some((guard, super::poppy::AdoptOutcome::Active)) => Some(guard),
                        };
                        setup_auto_attached_session_with_offline(
                            &client,
                            &sid,
                            target_info.as_ref(),
                            waiting_for_debugger,
                            df.as_ref(),
                            has_proxy_creds,
                            joining_guard.as_ref(),
                            offline.load(Ordering::SeqCst),
                        )
                        .await;
                    }
                    Some(event)
                        if event.method == "Fetch.requestPaused"
                            && (event.params.get("responseStatusCode").is_some()
                                || event.params.get("responseErrorReason").is_some()) =>
                    {
                        let sid = event.session_id.clone().unwrap_or_default();
                        let guard = poppy_guard.read().await.clone().filter(|g| g.guards(&sid));
                        let client = client.clone();
                        tokio::spawn(async move {
                            let request_id = event.params.get("requestId").cloned();
                            let admitted = match guard.as_ref() {
                                Some(guard) => {
                                    let network_id = event
                                        .params
                                        .get("networkId")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or_default();
                                    let status = event
                                        .params
                                        .get("responseStatusCode")
                                        .and_then(|v| v.as_i64());
                                    guard.admits_response(&sid, network_id, status).await
                                }
                                None => true,
                            };
                            // The main frame's landing document runs without the
                            // join's script guard, but only once its own response
                            // was admitted; a refused one disarms the watch.
                            if let Some(guard) = guard.as_ref() {
                                if admitted {
                                    guard
                                        .maybe_unguard_landing(&client, &sid, &event.params)
                                        .await;
                                } else {
                                    guard.disarm_landing_if_candidate(&sid, &event.params);
                                }
                            }
                            let (method, params) = if admitted {
                                ("Fetch.continueRequest", json!({ "requestId": request_id }))
                            } else {
                                (
                                    "Fetch.failRequest",
                                    json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
                                )
                            };
                            let _ = client.send_command(method, Some(params), Some(&sid)).await;
                        });
                    }
                    Some(event) if event.method == "Fetch.requestPaused" => {
                        let request_id = event
                            .params
                            .get("requestId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let request_url = event
                            .params
                            .get("request")
                            .and_then(|r| r.get("url"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let resource_type = event
                            .params
                            .get("resourceType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let request_headers = event
                            .params
                            .get("request")
                            .and_then(|r| r.get("headers"))
                            .and_then(|h| h.as_object())
                            .cloned();
                        let frame_id = event
                            .params
                            .get("frameId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let sid = event.session_id.clone().unwrap_or_default();
                        if state::owns_storage_session(&sid) {
                            continue;
                        }
                        let network_id = event
                            .params
                            .get("networkId")
                            .and_then(|v| v.as_str())
                            .filter(|id| !id.is_empty())
                            .map(str::to_string);

                        let paused = FetchPausedRequest {
                            request_id,
                            url: request_url,
                            resource_type,
                            frame_id,
                            session_id: sid,
                            network_id,
                            request_headers,
                        };

                        // A browser-process download never enters the page
                        // network stack, so `set offline on` cannot stop it
                        // through network emulation (#2882). It is decided here
                        // and failed only at the end of the pause, after a
                        // custom route or the `poppy join` guard had its say.
                        let offline_download = offline.load(Ordering::SeqCst)
                            && network::offline_download_pause(
                                &paused.resource_type,
                                paused.network_id.as_deref(),
                                &paused.url,
                            );

                        let guard = poppy_guard.read().await.clone();
                        if let Some(guard) = guard {
                            if guard.is_blocked_other_session(&paused.session_id) {
                                guard.block(
                                    "The join page tried to start a background prerender during join"
                                        .to_string(),
                                );
                                let _ = client
                                    .send_command(
                                        "Fetch.failRequest",
                                        Some(json!({
                                            "requestId": paused.request_id,
                                            "errorReason": "BlockedByClient"
                                        })),
                                        Some(&paused.session_id),
                                    )
                                    .await;
                                continue;
                            }
                            if guard.guards(&paused.session_id) && !guard.admits(&paused.url).await
                            {
                                let _ = client
                                    .send_command(
                                        "Fetch.failRequest",
                                        Some(json!({
                                            "requestId": paused.request_id,
                                            "errorReason": "BlockedByClient"
                                        })),
                                        Some(&paused.session_id),
                                    )
                                    .await;
                                continue;
                            }
                        }

                        let df = domain_filter.read().await;
                        let rt = routes.read().await;
                        let oh = origin_headers.read().await;

                        resolve_fetch_paused(
                            &client,
                            df.as_ref(),
                            &rt,
                            &oh,
                            &blocked_documents,
                            offline_download,
                            &paused,
                        )
                        .await;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
        }));
    }

    /// Start the background task that auto-accepts `alert` and `beforeunload`
    /// dialogs so they never block the agent. `confirm` and `prompt` dialogs
    /// are left for the agent to handle explicitly.
    fn start_dialog_handler(&mut self) {
        if self.bidi.is_some() && self.dialog_handler_task.is_some() {
            return;
        }
        if let Some(task) = self.dialog_handler_task.take() {
            task.abort();
        }

        if let Some(ff) = self.bidi.as_ref() {
            self.dialog_handler_task = Some(ff.spawn_auto_dismiss());
            return;
        }

        if !self.auto_dialog {
            return;
        }

        let Some(ref browser) = self.browser else {
            return;
        };

        let client = browser.client.clone();
        let mut rx = browser.client.subscribe();

        self.dialog_handler_task = Some(tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) if event.method == "Page.javascriptDialogOpening" => {
                        let dialog_type = event
                            .params
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if matches!(dialog_type, "beforeunload" | "alert") {
                            let message = event
                                .params
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            eprintln!("[auto-dismiss] {} dialog: {}", dialog_type, message);
                            let sid = event.session_id.clone().unwrap_or_default();
                            if let Err(e) = client
                                .send_command(
                                    "Page.handleJavaScriptDialog",
                                    Some(json!({ "accept": true })),
                                    Some(&sid),
                                )
                                .await
                            {
                                eprintln!(
                                    "[auto-dismiss] failed to dismiss {} dialog: {}",
                                    dialog_type, e
                                );
                            }
                        }
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }));
    }

    /// Point the dashboard poller at the Firefox tabs the session has now.
    fn notify_bidi_tabs(&self) {
        let (Some(poller), Some(live)) = (self.bidi_poller.as_ref(), self.bidi_live()) else {
            return;
        };
        if poller.serves(&live.bidi) {
            poller.show(live);
        }
    }

    /// The Firefox tab the dashboard shows and the tabs the session has now.
    fn bidi_live(&self) -> Option<bidi::stream::FirefoxLive> {
        self.bidi.as_ref().map(|ff| bidi::stream::FirefoxLive {
            bidi: Arc::clone(&ff.bidi),
            context: ff.contexts.active_tab().to_string(),
            contexts: ff.contexts.clone(),
            modifiers: Default::default(),
        })
    }

    /// Update the stream server's client when a browser is set, cleared, or switched.
    pub async fn update_stream_client(&mut self) {
        if let Some(ref slot) = self.stream_client {
            let mut guard = slot.write().await;
            *guard = self.browser.as_ref().map(|m| Arc::clone(&m.client));
        }
        let Some(server) = self.stream_server.clone() else {
            return;
        };
        // Update the CDP page session ID so screencast commands target the right page
        let session_id = self
            .browser
            .as_ref()
            .and_then(|m| m.active_session_id().ok().map(|s| s.to_string()));
        let connected = self.browser.is_some() || self.bidi.is_some();
        let live = self.bidi_live();
        let (vw, vh) = server.viewport().await;
        let sc = server.is_screencasting().await;
        server
            .broadcast_status(connected, sc, vw, vh, &self.engine)
            .await;
        server.set_firefox_live(live.clone()).await;
        match (live, self.bidi_poller.as_ref()) {
            (Some(live), Some(poller)) if poller.serves(&live.bidi) => poller.show(live),
            (Some(live), _) => {
                self.bidi_poller = Some(bidi::stream::spawn_poller(live, Arc::clone(&server)));
            }
            (None, _) => self.bidi_poller = None,
        }
        if let Some(ref mgr) = self.browser {
            server
                .bind_cdp_session_and_broadcast_tabs(session_id, &mgr.tab_list())
                .await;
        } else if self.bidi.is_none() {
            server
                .bind_cdp_session_and_broadcast_tabs(session_id, &[])
                .await;
        }
    }

    /// Re-points the dashboard stream when the active Firefox session or tab differs from what
    /// the stream server and frame poller currently serve.
    pub(crate) async fn sync_firefox_live(&mut self) {
        let Some(server) = self.stream_server.as_ref() else {
            return;
        };
        let in_sync = match self.bidi.as_ref() {
            Some(ff) => {
                server
                    .firefox_live_serves(&ff.bidi, ff.contexts.active_tab())
                    .await
                    && self
                        .bidi_poller
                        .as_ref()
                        .is_some_and(|poller| poller.serves(&ff.bidi))
            }
            None => server.firefox_live_context().await.is_none(),
        };
        if !in_sync {
            self.update_stream_client().await;
        }
    }

    /// Attach the recorder's own CDP session to the page behind `session_id`
    /// and spawn the task that screencasts into ffmpeg. The caller verifies
    /// ffmpeg before any navigation or restart teardown. Failures here roll the
    /// recording state back so the next `record start` is not blocked.
    async fn start_recording_task(
        &mut self,
        client: Arc<CdpClient>,
        session_id: String,
    ) -> Result<(), String> {
        let initial_frame = match recording::capture_initial_image(&client, &session_id).await {
            Ok(frame) => frame,
            Err(error) => {
                self.rollback_failed_recording_start().await;
                return Err(error);
            }
        };
        let capture_session = match recording::attach_capture_session(
            &client,
            &session_id,
            &self.recording_state.capture_session,
        )
        .await
        {
            Ok(capture_session) => capture_session,
            Err(e) => {
                self.rollback_failed_recording_start().await;
                return Err(e);
            }
        };
        let shared_count = Arc::new(AtomicU64::new(0));
        let shared_captured = Arc::new(AtomicU64::new(0));
        let shared_late = Arc::new(AtomicU64::new(0));
        let shared_contact_sheet_count = Arc::new(AtomicU64::new(0));
        let shared_screenshot_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.recording_state.device_scale = initial_frame.device_scale;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        if self.recording_state.cursor {
            self.refresh_active_iframe_sessions().await;
            let mut sessions: Vec<_> = self.active_iframe_sessions.iter().cloned().collect();
            sessions.push(capture_session.clone());
            if let Err(error) = recording::ensure_cursor_overlays(
                &client,
                &self.recording_state.cursor_overlays,
                &sessions,
            )
            .await
            {
                recording::remove_cursor_overlays(&client, &self.recording_state.cursor_overlays)
                    .await;
                recording::detach_capture_session(&client, &capture_session).await;
                self.rollback_failed_recording_start().await;
                return Err(format!("Failed to install recording cursor: {error}"));
            }
        }
        let handle = recording::spawn_recording_task(
            client,
            capture_session,
            session_id,
            initial_frame,
            self.recording_state.output_path.clone(),
            self.recording_state.fps,
            shared_count.clone(),
            shared_captured.clone(),
            shared_late.clone(),
            self.recording_state.cursor,
            self.recording_state.shared_cursor.clone(),
            self.recording_state.cursor_overlays.clone(),
            self.active_iframe_sessions.iter().cloned().collect(),
            self.recording_state.contact_sheet_path.clone(),
            self.recording_state.contact_sheet_threshold,
            shared_contact_sheet_count.clone(),
            shared_screenshot_capture.clone(),
            cancel_rx,
        );
        self.recording_state.capture_task = Some(handle);
        self.recording_state.shared_frame_count = Some(shared_count);
        self.recording_state.shared_captured_count = Some(shared_captured);
        self.recording_state.shared_late_frame_count = Some(shared_late);
        self.recording_state.shared_contact_sheet_count = Some(shared_contact_sheet_count);
        self.recording_state.shared_screenshot_capture = Some(shared_screenshot_capture);
        self.recording_state.cancel_tx = Some(cancel_tx);
        Ok(())
    }

    /// Reconcile every externally visible recording flag after startup fails.
    async fn rollback_failed_recording_start(&mut self) {
        self.recording_state.active = false;
        if let Some(ref server) = self.stream_server {
            server.set_recording(false, &self.engine).await;
        }
    }

    async fn stop_recording_task(&mut self) -> Result<(), String> {
        recording::stop_recording_task(&mut self.recording_state).await
    }

    fn set_follow_opened_tabs(&mut self, follow: bool) {
        self.follow_opened_tabs = follow;
        if let Some(ff) = self.bidi.as_mut() {
            ff.contexts.set_follow_opened_tabs(follow);
        }
    }

    fn active_tab_id(&self) -> Option<u32> {
        self.browser
            .as_ref()
            .and_then(|mgr| mgr.active_tab_id())
            .or_else(|| {
                self.bidi
                    .as_ref()
                    .and_then(|ff| ff.contexts.active_tab_id())
            })
    }

    fn has_tab_id(&self, tab_id: u32) -> bool {
        self.browser
            .as_ref()
            .is_some_and(|mgr| mgr.target_id_for_tab(tab_id).is_some())
            || self
                .bidi
                .as_ref()
                .is_some_and(|ff| ff.contexts.has_tab_id(tab_id))
    }

    fn collect_bidi_tab_notices(&mut self, previous_tab: Option<u32>, active_tab_changed: bool) {
        let Some(ff) = self.bidi.as_mut() else {
            return;
        };
        let background = ff.contexts.take_background_tabs();
        let current = ff.contexts.active_tab_id();
        for tab_id in background {
            self.tab_notices.push(TabNotice::Background(tab_id));
        }
        if let Some(curr) = current {
            if active_tab_changed || previous_tab.is_some_and(|prev| prev != curr) {
                self.tab_notices.push(TabNotice::Active(curr));
            }
        }
    }

    pub(crate) fn drain_bidi_events(&mut self) -> bool {
        let previous_tab = self.active_tab_id();
        let held = self
            .pending_pointer_release
            .as_ref()
            .and_then(|release| release.button);
        let outcome = {
            let (bidi_session, dialog, hold) = (
                &mut self.bidi,
                &mut self.pending_dialog,
                &mut self.pending_pointer_release,
            );
            bidi_session
                .as_mut()
                .map(|ff| ff.drain_events_with(dialog, hold))
                .unwrap_or_default()
        };
        self.collect_bidi_tab_notices(previous_tab, outcome.active_tab_changed);
        if outcome.active_changed {
            self.ref_map.invalidate_all_documents();
            self.active_iframe_sessions.clear();
            self.active_frame_id = None;
            if let Some(ff) = self.bidi.as_mut() {
                ff.forget_refs();
            }
        }
        if let Some(button) = held.filter(|_| self.pending_pointer_release.is_none()) {
            self.mouse_state.buttons &= !button.mask();
        }
        outcome.active_changed
    }

    pub async fn drain_cdp_events_background(&mut self) -> Result<(), String> {
        let previous_firefox_context = self
            .bidi
            .as_ref()
            .map(|ff| ff.contexts.active_tab().to_string());
        let previous_firefox_tab = self.active_tab_id();
        let firefox_tabs_changed = bidi::network::drain(self).await;
        let held = self
            .pending_pointer_release
            .as_ref()
            .and_then(|release| release.button);
        if let Some(ff) = self.bidi.as_mut() {
            let reconciled = ff
                .reconcile_event_loss(&mut self.pending_dialog, &mut self.pending_pointer_release)
                .await?;
            ff.release_unused_user_contexts().await;
            if reconciled {
                bidi::daemon::reset_page(self);
            }
        }
        self.collect_bidi_tab_notices(previous_firefox_tab, false);
        if previous_firefox_context
            != self
                .bidi
                .as_ref()
                .map(|ff| ff.contexts.active_tab().to_string())
        {
            bidi::daemon::reset_page(self);
            self.update_stream_client().await;
        } else {
            self.sync_firefox_live().await;
            if firefox_tabs_changed {
                self.notify_bidi_tabs();
            }
        }
        if let Some(button) = held.filter(|_| self.pending_pointer_release.is_none()) {
            self.mouse_state.buttons &= !button.mask();
        }
        let drained = self.drain_cdp_events();
        let applied = self.apply_drained_events(drained).await;
        self.reconcile_pending_release().await;
        applied
    }

    /// Releases the button a Firefox dialog left held once the browser reports the prompt that
    /// opened mid-press is gone, and drops a hold whose tab is gone instead.
    pub(crate) async fn reconcile_pending_release(&mut self) {
        let (bidi_session, dialog, hold, buttons) = (
            &self.bidi,
            self.pending_dialog.as_ref(),
            &mut self.pending_pointer_release,
            &mut self.mouse_state.buttons,
        );
        if let Some(ff) = bidi_session.as_ref() {
            bidi::interact::release_pending(ff, dialog, hold, buttons).await;
        }
    }

    pub(super) fn bidi_release_pending(&self) -> bool {
        self.bidi
            .as_ref()
            .zip(self.pending_pointer_release.as_ref())
            .is_some_and(|(ff, release)| {
                bidi::interact::pending_release_ready(ff, self.pending_dialog.as_ref(), release)
            })
    }

    /// Records a HAR entry while enforcing `HAR_MAX_ENTRIES`, URL/header size caps, and the
    /// shared request/response body byte budget.
    pub(crate) fn record_har_entry(&mut self, entry: HarEntry) -> bool {
        record_har_entry_into(&mut self.har_entries, &mut self.har_body_total_bytes, entry)
    }

    /// Returns whether the latest HAR entry for `request_id` still wants its request body within budget.
    pub(crate) fn har_needs_post_data(&self, request_id: &str) -> bool {
        self.har_recording
            && self.har_body_total_bytes < HAR_MAX_TOTAL_BODY_BYTES
            && self
                .har_entries
                .iter()
                .rev()
                .find(|e| e.request_id == request_id)
                .is_some_and(|e| {
                    e.post_data.is_none() && e.request_body_size <= HAR_MAX_BODY_BYTES as i64
                })
    }

    /// Embeds a request body onto the latest HAR entry for `request_id` if within body budgets.
    pub(crate) fn attach_har_post_data(&mut self, request_id: &str, body: String) -> bool {
        if body.is_empty()
            || body.len() > HAR_MAX_BODY_BYTES
            || self.har_body_total_bytes + body.len() > HAR_MAX_TOTAL_BODY_BYTES
        {
            return false;
        }
        if let Some(entry) = self
            .har_entries
            .iter_mut()
            .rev()
            .find(|e| e.request_id == request_id && e.post_data.is_none())
        {
            self.har_body_total_bytes += body.len();
            entry.post_data = Some(body);
            return true;
        }
        false
    }

    /// Embeds a response body onto the latest HAR entry for `request_id` if within body budgets.
    pub(crate) fn attach_har_response_body(
        &mut self,
        request_id: &str,
        body: String,
        base64: bool,
    ) -> bool {
        if body.is_empty()
            || body.len() > HAR_MAX_BODY_BYTES
            || self.har_body_total_bytes + body.len() > HAR_MAX_TOTAL_BODY_BYTES
        {
            return false;
        }
        if let Some(entry) = self
            .har_entries
            .iter_mut()
            .rev()
            .find(|e| e.request_id == request_id && e.response_body.is_none())
        {
            self.har_body_total_bytes += body.len();
            entry.response_body = Some(body);
            entry.response_body_base64 = base64;
            return true;
        }
        false
    }

    /// Drain pending CDP events while discarding `Runtime.consoleAPICalled` and
    /// `Runtime.exceptionThrown` events replayed for `session_id` by a
    /// `Runtime.disable` -> `Runtime.enable` cycle. All other events (targets,
    /// network, page lifecycle, execution contexts, and console events from
    /// other sessions) are dispatched normally in order.
    async fn drain_discarding_replayed_runtime_events(
        &mut self,
        session_id: &str,
    ) -> Result<(), String> {
        let drained = self.drain_cdp_events_filtered(Some(session_id));
        self.apply_drained_events(drained).await
    }

    fn reset_active_page_scope(&mut self, previous_session: Option<&str>) {
        match previous_session {
            Some(session) => self.ref_map.on_page_leave(session),
            None => self.ref_map.begin_snapshot(),
        }
        self.active_iframe_sessions.clear();
        self.active_frame_id = None;
        self.webmcp.clear_invocations();
    }

    fn record_runtime_console_or_exception(&mut self, method: &str, params: &Value) {
        match method {
            "Runtime.consoleAPICalled" => {
                let level = params.get("type").and_then(|v| v.as_str()).unwrap_or("log");
                let raw_args: Vec<Value> = params
                    .get("args")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let text = network::format_console_args(&raw_args);
                if let Some(ref server) = self.stream_server {
                    server.broadcast_console(level, &text, &raw_args);
                }
                self.event_tracker.add_console(level, &text, &raw_args);
            }
            "Runtime.exceptionThrown" => {
                if let Ok(ex_event) = serde_json::from_value::<ExceptionThrownEvent>(params.clone())
                {
                    record_page_error(
                        &mut self.event_tracker,
                        self.stream_server.as_deref(),
                        &ex_event.page_error(),
                    );
                }
            }
            _ => {}
        }
    }

    async fn refresh_active_iframe_sessions(&mut self) {
        let Some(ref browser) = self.browser else {
            self.active_iframe_sessions.clear();
            return;
        };
        let Ok(top_session_id) = browser.active_session_id().map(ToString::to_string) else {
            self.active_iframe_sessions.clear();
            return;
        };
        if self.iframe_sessions.is_empty() {
            self.active_iframe_sessions.clear();
            return;
        }

        let client = browser.client.clone();
        let iframe_sessions = self.iframe_sessions.clone();
        self.active_iframe_sessions =
            a11y::active_iframe_session_ids(&client, &top_session_id, &iframe_sessions)
                .await
                .unwrap_or_default();
    }

    /// Applies drained events. When they moved the session to another tab,
    /// drops the previous tab's refs and frame scope and queues a warning
    /// naming the tab the session is on now.
    async fn apply_drained_events(&mut self, drained: DrainedEvents) -> Result<(), String> {
        // The page is unblocked again, so a press that stopped on a closed
        // dialog can finish releasing its keys before anything else runs.
        for dialog_session in &drained.closed_dialog_sessions {
            self.flush_key_releases_for_dialog(dialog_session.as_deref())
                .await;
        }
        let active_target = |state: &Self| {
            state
                .browser
                .as_ref()
                .and_then(|mgr| mgr.active_target_id().ok())
                .map(str::to_string)
        };
        let active_session = |state: &Self| {
            state
                .browser
                .as_ref()
                .and_then(|mgr| mgr.active_session_id().ok())
                .map(str::to_string)
        };
        let previous = active_target(self);
        let previous_session = active_session(self);
        let result = Box::pin(self.apply_drained_events_inner(drained)).await;
        let current = active_target(self);
        let current_session = active_session(self);
        if previous != current {
            self.reset_active_page_scope(previous_session.as_deref());
            if result.is_ok() {
                self.refresh_active_iframe_sessions().await;
            }
            let landed = self.browser.as_ref().and_then(|mgr| mgr.active_tab_id());
            if let (Some(_), Some(_), Some(tab_id)) = (previous, current, landed) {
                self.tab_notices.push(TabNotice::Active(tab_id));
            }
        } else if previous_session != current_session {
            self.active_frame_id = None;
            self.active_iframe_sessions.clear();
        }
        result
    }

    async fn apply_drained_events_inner(&mut self, drained: DrainedEvents) -> Result<(), String> {
        let previous_active_session = self
            .browser
            .as_ref()
            .and_then(|browser| browser.active_session_id().ok())
            .map(ToString::to_string);
        // ACK screencast frames
        if !drained.pending_acks.is_empty() {
            if let Some(ref browser) = self.browser {
                if let Ok(session_id) = browser.active_session_id() {
                    for ack_sid in &drained.pending_acks {
                        let _ = stream::ack_screencast_frame(&browser.client, session_id, *ack_sid)
                            .await;
                    }
                }
            }
        }

        // Remove destroyed targets
        let mut removed_tracked_page = false;
        for target_id in &drained.destroyed_targets {
            if let Some(ref mut mgr) = self.browser {
                removed_tracked_page |= mgr.remove_page_by_target_id(target_id);
            }
        }

        // A tab that disappeared cannot take its owed releases; drop just its
        // debt. A direct-page session has no tab id to compare, so it stays.
        if removed_tracked_page {
            self.pending_key_releases.retain(|pending| {
                pending.session_id.is_empty()
                    || self
                        .browser
                        .as_ref()
                        .is_some_and(|browser| browser.has_page_session(&pending.session_id))
            });
        }

        if removed_tracked_page {
            if let Some(ref server) = self.stream_server {
                if let Some(ref mgr) = self.browser {
                    let session_id = mgr.active_session_id().ok().map(|s| s.to_string());
                    server
                        .bind_cdp_session_and_broadcast_tabs(session_id, &mgr.tab_list())
                        .await;
                    server.notify_client_changed();
                }
            }
        }

        // Track cross-origin iframe sessions
        for (frame_id, iframe_sid) in &drained.attached_iframe_sessions {
            self.iframe_sessions
                .insert(frame_id.clone(), iframe_sid.clone());
            let filter = self.domain_filter.read().await.clone();
            let has_proxy_creds = self.proxy_credentials.read().await.is_some();
            let controls_active = filter.is_some() || has_proxy_creds;
            let setup_result = if let Some(ref mgr) = self.browser {
                bounded_auto_attached_setup("session", iframe_sid, async {
                    mgr.prepare_domains_pub(iframe_sid).await?;
                    let _ = mgr
                        .client
                        .send_command_no_params("DOM.enable", Some(iframe_sid.as_str()))
                        .await;
                    let _ = mgr
                        .client
                        .send_command_no_params("Accessibility.enable", Some(iframe_sid.as_str()))
                        .await;
                    if controls_active {
                        install_network_controls_for_session(
                            &mgr.client,
                            iframe_sid,
                            filter.as_ref(),
                            has_proxy_creds,
                            // A frame still paused before its first document
                            // takes the patch from the new document.
                            drained.waiting_for_debugger_sessions.contains(iframe_sid),
                        )
                        .await?;
                    }
                    mgr.resume_if_waiting_pub(iframe_sid).await
                })
                .await
            } else {
                Ok(())
            };
            match setup_result {
                Ok(()) => {}
                // Only this session is dropped; other frames keep theirs.
                Err(error) if is_session_detached_error(&error) => {
                    log_detached_during_setup("iframe", &error);
                    self.iframe_sessions.retain(|_, sid| sid != iframe_sid);
                    self.active_iframe_sessions.remove(iframe_sid);
                    self.frame_contexts.retain(|(s, _), _| s != iframe_sid);
                }
                Err(error) if controls_active => {
                    return close_after_network_control_failure(self, error).await;
                }
                Err(error) => {
                    eprintln!(
                        "Warning: failed to prepare iframe session controls: {}",
                        error
                    );
                    // No controls depend on the pause, so do not leave the
                    // frame stopped before its first script.
                    if let Some(ref mgr) = self.browser {
                        let _ = mgr.resume_if_waiting_pub(iframe_sid).await;
                    }
                }
            }
        }

        // Register top-level pages that browser-level auto-attach paused before
        // their first request. Controls must be installed before resuming.
        let destroyed_targets: HashSet<&str> = drained
            .destroyed_targets
            .iter()
            .map(String::as_str)
            .collect();
        for (target_info, page_sid) in &drained.attached_page_sessions {
            if destroyed_targets.contains(target_info.target_id.as_str()) {
                continue;
            }
            let filter = self.domain_filter.read().await.clone();
            let has_proxy_creds = self.proxy_credentials.read().await.is_some();
            let controls_active = filter.is_some() || has_proxy_creds;
            // A tab that opens while offline has to start offline: the browser
            // process loads its downloads without consulting the page's network
            // condition, so this tab needs its own emulation and the
            // interception that fails those downloads (#2882).
            let offline = self.offline.load(Ordering::SeqCst);
            let offline_patterns = if offline {
                build_fetch_patterns(self).await
            } else {
                Vec::new()
            };
            let follow_opener = self.follow_opened_tabs;
            let mut background_tab = None;
            let setup_result = if let Some(ref mut mgr) = self.browser {
                bounded_auto_attached_setup("session", page_sid, async {
                    mgr.prepare_domains_pub(page_sid).await?;
                    if controls_active {
                        install_network_controls_for_session(
                            &mgr.client,
                            page_sid,
                            filter.as_ref(),
                            has_proxy_creds,
                            drained.waiting_for_debugger_sessions.contains(page_sid),
                        )
                        .await?;
                    }
                    if offline && !target_is_worker_like(target_info) {
                        network::set_offline(&mgr.client, page_sid, true).await?;
                        if !controls_active {
                            mgr.client
                                .send_command(
                                    "Fetch.enable",
                                    Some(json!({ "patterns": offline_patterns })),
                                    Some(page_sid),
                                )
                                .await?;
                        }
                    }

                    let mut page_url = target_info.url.clone();
                    if let Some(ref filter) = filter {
                        if should_blank_existing_url(&page_url, filter) {
                            let _ = mgr
                                .client
                                .send_command(
                                    "Page.navigate",
                                    Some(json!({ "url": "about:blank" })),
                                    Some(page_sid),
                                )
                                .await;
                            page_url = "about:blank".to_string();
                        }
                    }

                    let pinned_by_other =
                        tab_binding::pinned_owner(&target_info.target_id, &self.session_id)
                            .is_some();
                    if pinned_by_other {
                        mgr.register_observed_page(
                            &target_info.target_id,
                            page_url,
                            target_info.title.clone(),
                            target_info.target_type.clone(),
                        );
                        if controls_active {
                            mgr.record_observed_control_session(&target_info.target_id, page_sid);
                        }
                    } else {
                        background_tab = mgr.register_discovered_page(
                            &target_info.target_id,
                            page_sid,
                            page_url,
                            target_info.title.clone(),
                            target_info.target_type.clone(),
                            target_info.opener_id.as_deref(),
                            follow_opener,
                        );
                    }

                    let resumed = mgr.resume_if_waiting_pub(page_sid).await;
                    if pinned_by_other && !controls_active {
                        let _ = mgr
                            .client
                            .send_command(
                                "Target.detachFromTarget",
                                Some(json!({ "sessionId": page_sid })),
                                None,
                            )
                            .await;
                    }
                    resumed
                })
                .await
            } else {
                Ok(())
            };
            if let Some(tab_id) = background_tab {
                if !matches!(&setup_result, Err(error) if is_session_detached_error(error)) {
                    self.tab_notices.push(TabNotice::Background(tab_id));
                }
            }
            match setup_result {
                Ok(()) => {}
                // A popup that closed right away; its target is gone.
                Err(error) if is_session_detached_error(&error) => {
                    log_detached_during_setup("page", &error);
                }
                Err(error) if controls_active || offline => {
                    return close_after_network_control_failure(self, error).await;
                }
                Err(error) => {
                    eprintln!(
                        "Warning: failed to prepare attached page session: {}",
                        error
                    );
                }
            }
        }

        for (target_info, worker_sid) in &drained.attached_worker_sessions {
            let filter = self.domain_filter.read().await.clone();
            let has_proxy_creds = self.proxy_credentials.read().await.is_some();
            let controls_active = filter.is_some() || has_proxy_creds;
            let setup_result = if let Some(ref mgr) = self.browser {
                bounded_auto_attached_setup("session", worker_sid, async {
                    prepare_network_control_target_session(&mgr.client, worker_sid, target_info)
                        .await?;
                    if controls_active {
                        install_worker_network_controls_for_session(
                            &mgr.client,
                            worker_sid,
                            filter.as_ref(),
                            has_proxy_creds,
                            target_info,
                        )
                        .await?;
                    }
                    let _ = mgr
                        .client
                        .send_command_no_wait(
                            "Runtime.runIfWaitingForDebugger",
                            None,
                            Some(worker_sid),
                        )
                        .await;
                    Ok(())
                })
                .await
            } else {
                Ok(())
            };
            match setup_result {
                Ok(()) => {}
                Err(error) if is_session_detached_error(&error) => {
                    log_detached_during_setup("worker", &error);
                }
                Err(error) if controls_active => {
                    return close_after_network_control_failure(self, error).await;
                }
                Err(error) => {
                    eprintln!(
                        "Warning: failed to prepare worker session controls: {}",
                        error
                    );
                }
            }
        }

        for sid in &drained.attached_other_sessions {
            if let Some(ref mgr) = self.browser {
                let _ = mgr.resume_if_waiting_pub(sid).await;
            }
        }

        // Only a session that belonged to the active tab's own frame scope
        // needs the scope rebuilt; a background tab or its OOPIF going away
        // must not cost the unchanged active tab a frame-tree probe.
        let mut detached_from_active_scope = false;
        for sid in &drained.detached_iframe_sessions {
            detached_from_active_scope |= self.active_iframe_sessions.remove(sid);
            self.iframe_sessions.retain(|_, v| v != sid);
            self.frame_contexts.retain(|(s, _), _| s != sid);
        }

        // Attach and register new targets
        for te in &drained.new_targets {
            if destroyed_targets.contains(te.target_info.target_id.as_str()) {
                continue;
            }
            if tab_binding::pinned_owner(&te.target_info.target_id, &self.session_id).is_some() {
                // Another live session pinned this target: keep it visible in
                // `tab list` without attaching to or controlling it.
                if let Some(ref mut mgr) = self.browser {
                    mgr.register_observed_page(
                        &te.target_info.target_id,
                        te.target_info.url.clone(),
                        te.target_info.title.clone(),
                        te.target_info.target_type.clone(),
                    );
                }
                continue;
            }
            let filter = self.domain_filter.read().await.clone();
            let has_proxy_creds = self.proxy_credentials.read().await.is_some();
            let controls_active = filter.is_some() || has_proxy_creds;
            let offline = self.offline.load(Ordering::SeqCst);
            let offline_patterns = if offline {
                build_fetch_patterns(self).await
            } else {
                Vec::new()
            };
            let follow_opener = self.follow_opened_tabs;
            let mut background_tab = None;
            let setup_result = if let Some(ref mut mgr) = self.browser {
                let target_id = te.target_info.target_id.as_str();
                bounded_auto_attached_setup("target", target_id, async {
                    let attach: AttachToTargetResult = mgr
                        .client
                        .send_command_typed(
                            "Target.attachToTarget",
                            &AttachToTargetParams {
                                target_id: te.target_info.target_id.clone(),
                                flatten: true,
                            },
                            None,
                        )
                        .await?;
                    mgr.prepare_domains_pub(&attach.session_id).await?;
                    if controls_active {
                        install_network_controls_for_session(
                            &mgr.client,
                            &attach.session_id,
                            filter.as_ref(),
                            has_proxy_creds,
                            false,
                        )
                        .await?;
                    }
                    if offline && !target_is_worker_like(&te.target_info) {
                        network::set_offline(&mgr.client, &attach.session_id, true).await?;
                        if !controls_active {
                            mgr.client
                                .send_command(
                                    "Fetch.enable",
                                    Some(json!({ "patterns": offline_patterns })),
                                    Some(&attach.session_id),
                                )
                                .await?;
                        }
                    }

                    let mut page_url = te.target_info.url.clone();
                    if let Some(ref filter) = filter {
                        if should_blank_existing_url(&page_url, filter) {
                            let _ = mgr
                                .client
                                .send_command(
                                    "Page.navigate",
                                    Some(json!({ "url": "about:blank" })),
                                    Some(&attach.session_id),
                                )
                                .await;
                            page_url = "about:blank".to_string();
                        }
                    }

                    background_tab = mgr.register_discovered_page(
                        &te.target_info.target_id,
                        &attach.session_id,
                        page_url,
                        te.target_info.title.clone(),
                        te.target_info.target_type.clone(),
                        te.target_info.opener_id.as_deref(),
                        follow_opener,
                    );
                    mgr.resume_if_waiting_pub(&attach.session_id).await
                })
                .await
            } else {
                Ok(())
            };
            if let Some(tab_id) = background_tab {
                if !matches!(&setup_result, Err(error) if is_session_detached_error(error)) {
                    self.tab_notices.push(TabNotice::Background(tab_id));
                }
            }
            match setup_result {
                Ok(()) => {}
                Err(error) if is_session_detached_error(&error) => {
                    log_detached_during_setup("page", &error);
                }
                Err(error) if controls_active || offline => {
                    return close_after_network_control_failure(self, error).await;
                }
                Err(error) => {
                    eprintln!("Warning: failed to prepare new page session: {}", error);
                }
            }
        }

        // Update changed targets
        for te in &drained.changed_targets {
            if let Some(ref mut mgr) = self.browser {
                mgr.update_page_target_info(&te.target_info);
            }
        }

        // Fetch response bodies for HAR entries that just finished loading,
        // while Chrome still has them buffered — bodies are evicted on
        // navigation, so this cannot wait until `har stop`.
        if self.har_recording && !drained.har_finished_requests.is_empty() {
            let mode = self.har_content_mode;
            let mut to_fetch: Vec<(String, Option<String>)> = Vec::new();
            for (request_id, session_id) in &drained.har_finished_requests {
                let Some(entry) = self
                    .har_entries
                    .iter()
                    .rev()
                    .find(|e| &e.request_id == request_id)
                else {
                    continue;
                };
                if entry.response_body.is_some() {
                    continue;
                }
                let wanted = match mode {
                    HarContentMode::None => false,
                    HarContentMode::Text => har_mime_is_text(&entry.mime_type),
                    HarContentMode::All => true,
                };
                if wanted {
                    to_fetch.push((request_id.clone(), session_id.clone()));
                }
            }

            let mut fetched: Vec<(String, String, bool)> = Vec::new();
            if let Some(ref mgr) = self.browser {
                let active_sid = mgr.active_session_id().ok().map(String::from);
                for (request_id, event_sid) in to_fetch {
                    let Some(sid) = event_sid.or_else(|| active_sid.clone()) else {
                        continue;
                    };
                    let Ok(result) = mgr
                        .client
                        .send_command(
                            "Network.getResponseBody",
                            Some(json!({ "requestId": &request_id })),
                            Some(&sid),
                        )
                        .await
                    else {
                        continue;
                    };
                    let base64_encoded = result
                        .get("base64Encoded")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(body) = result.get("body").and_then(|v| v.as_str()) {
                        if !body.is_empty()
                            && body.len() <= HAR_MAX_BODY_BYTES
                            && self.har_body_total_bytes + body.len() <= HAR_MAX_TOTAL_BODY_BYTES
                        {
                            self.har_body_total_bytes += body.len();
                            fetched.push((request_id, body.to_string(), base64_encoded));
                        }
                    }
                }
            }

            for (request_id, body, base64_encoded) in fetched {
                if let Some(entry) = self
                    .har_entries
                    .iter_mut()
                    .rev()
                    .find(|e| e.request_id == request_id)
                {
                    entry.response_body = Some(body);
                    entry.response_body_base64 = base64_encoded;
                }
            }
        }

        // The same for a passive recording, under its own small budget: only
        // the JSON answers a flow replay reads back are worth a round trip.
        if self.flow_passive && !drained.passive_finished_requests.is_empty() {
            fetch_passive_bodies(
                self.browser.as_ref(),
                &mut self.passive_entries,
                &mut self.passive_body_bytes,
                &mut self.passive_overflow,
                &drained.passive_finished_requests,
            )
            .await;
        }

        // Popups and externally closed pages can change the active top-level
        // target without changing iframe topology. Refresh after either kind
        // of event so network capture stays scoped to the active page, but
        // only for the tab that is active now. A background tab that closes
        // (including one `tab close` already removed) must not cost the
        // unchanged active tab a frame-tree probe.
        let active_session_changed = self
            .browser
            .as_ref()
            .and_then(|browser| browser.active_session_id().ok())
            .map(ToString::to_string)
            != previous_active_session;
        if active_frame_scope_may_have_changed(
            &drained,
            active_session_changed,
            detached_from_active_scope,
        ) {
            self.refresh_active_iframe_sessions().await;
            for (sid, method, params) in &drained.early_iframe_console_events {
                if self.active_iframe_sessions.contains(sid) {
                    self.record_runtime_console_or_exception(method, params);
                }
            }
            if self.recording_state.active && self.recording_state.cursor {
                let capture = self
                    .recording_state
                    .capture_session
                    .lock()
                    .ok()
                    .and_then(|capture| capture.as_ref().and_then(|c| c.session_id.clone()));
                if let (Some(browser), Some(capture)) = (self.browser.as_ref(), capture) {
                    if let Ok(sessions) = a11y::active_iframe_session_ids(
                        &browser.client,
                        &capture,
                        &self.iframe_sessions,
                    )
                    .await
                    {
                        let _ = recording::ensure_cursor_overlays(
                            &browser.client,
                            &self.recording_state.cursor_overlays,
                            &sessions.into_iter().collect::<Vec<_>>(),
                        )
                        .await;
                    }
                }
            }
        }

        Ok(())
    }

    fn drain_cdp_events(&mut self) -> DrainedEvents {
        self.drain_cdp_events_filtered(None)
    }

    fn drain_cdp_events_filtered(
        &mut self,
        suppress_runtime_console_session: Option<&str>,
    ) -> DrainedEvents {
        // The mode a command carried stands for the whole drain: nothing in it
        // applies a new setting.
        let flow_auto = flow_auto_mode(self);
        let rx = match self.event_rx.as_mut() {
            Some(rx) => rx,
            None => return DrainedEvents::default(),
        };

        let mut pending_acks: Vec<i64> = Vec::new();
        let mut new_targets: Vec<TargetCreatedEvent> = Vec::new();
        let mut new_target_ids: HashSet<String> = HashSet::new();
        let mut changed_targets: Vec<TargetInfoChangedEvent> = Vec::new();
        let mut destroyed_targets: Vec<String> = Vec::new();
        let mut attached_page_sessions: Vec<(TargetInfo, String)> = Vec::new();
        let mut attached_iframe_sessions: Vec<(String, String)> = Vec::new();
        let mut waiting_for_debugger_sessions = HashSet::new();
        let mut attached_worker_sessions: Vec<(TargetInfo, String)> = Vec::new();
        let mut attached_other_sessions: Vec<String> = Vec::new();
        let mut detached_iframe_sessions: Vec<String> = Vec::new();
        let mut har_finished_requests: Vec<(String, Option<String>)> = Vec::new();
        let mut passive_finished_requests: Vec<(String, Option<String>)> = Vec::new();
        let mut early_iframe_console_events: Vec<(String, String, Value)> = Vec::new();
        let mut closed_dialog_sessions: Vec<Option<String>> = Vec::new();

        loop {
            match rx.try_recv() {
                Ok(event) => {
                    if self.downloads.observe(&event.method, &event.params) {
                        continue;
                    }
                    // Target events are not session-scoped; handle them first
                    match event.method.as_str() {
                        "Target.targetCreated" => {
                            if let Ok(te) =
                                serde_json::from_value::<TargetCreatedEvent>(event.params.clone())
                            {
                                if should_track_target(&te.target_info) {
                                    let already_tracked = self
                                        .browser
                                        .as_ref()
                                        .is_none_or(|b| b.has_target(&te.target_info.target_id));
                                    if !already_tracked {
                                        new_target_ids.insert(te.target_info.target_id.clone());
                                        new_targets.push(te);
                                    }
                                }
                            }
                            continue;
                        }
                        "Target.targetInfoChanged" => {
                            if let Ok(te) = serde_json::from_value::<TargetInfoChangedEvent>(
                                event.params.clone(),
                            ) {
                                if should_track_target(&te.target_info) {
                                    // If this target is not yet tracked (e.g. it was
                                    // initially filtered because its URL was
                                    // chrome://newtab/), promote it to a new target
                                    // so it gets attached and added to `pages`.
                                    let already_tracked = self
                                        .browser
                                        .as_ref()
                                        .is_some_and(|b| b.has_target(&te.target_info.target_id));
                                    if already_tracked
                                        || new_target_ids.contains(&te.target_info.target_id)
                                    {
                                        changed_targets.push(te);
                                    } else {
                                        new_target_ids.insert(te.target_info.target_id.clone());
                                        new_targets.push(TargetCreatedEvent {
                                            target_info: te.target_info,
                                        });
                                    }
                                }
                            }
                            continue;
                        }
                        "Target.targetDestroyed" => {
                            if let Ok(te) =
                                serde_json::from_value::<TargetDestroyedEvent>(event.params.clone())
                            {
                                let destroyed_active_target = self
                                    .browser
                                    .as_ref()
                                    .and_then(|browser| browser.active_target_id().ok())
                                    == Some(te.target_id.as_str());
                                if let Some(session_id) = self
                                    .browser
                                    .as_ref()
                                    .and_then(|browser| {
                                        browser.session_id_for_target(&te.target_id)
                                    })
                                    .map(ToString::to_string)
                                {
                                    if destroyed_active_target {
                                        self.webmcp.clear_page_scope(&session_id);
                                    } else {
                                        self.webmcp.clear_page_tools(&session_id);
                                    }
                                }
                                if let Some(session) = self.browser.as_ref().and_then(|browser| {
                                    browser.session_id_for_target(&te.target_id)
                                }) {
                                    let session = session.to_string();
                                    self.ref_map.on_page_closed(&session);
                                    self.webmcp.observations.remove(&session);
                                    self.touch_sessions.remove(&session);
                                    self.frame_contexts.retain(|(s, _), _| s != &session);
                                }
                                // The destroyed tab cannot take its releases.
                                self.pending_key_releases.retain(|pending| {
                                    pending.target_id.as_deref() != Some(te.target_id.as_str())
                                });
                                new_targets
                                    .retain(|entry| entry.target_info.target_id != te.target_id);
                                new_target_ids.remove(&te.target_id);
                                attached_page_sessions.retain(|(target_info, _)| {
                                    target_info.target_id != te.target_id
                                });
                                attached_worker_sessions.retain(|(target_info, _)| {
                                    target_info.target_id != te.target_id
                                });
                                attached_iframe_sessions
                                    .retain(|(target_id, _)| target_id != &te.target_id);
                                destroyed_targets.push(te.target_id);
                            }
                            continue;
                        }
                        "Target.attachedToTarget" => {
                            let sid = event.params.get("sessionId").and_then(|v| v.as_str());
                            if event
                                .params
                                .get("waitingForDebugger")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                            {
                                if let Some(sid) = sid {
                                    waiting_for_debugger_sessions.insert(sid.to_string());
                                }
                            }
                            if let (Some(sid), Some(target_info_value)) =
                                (sid, event.params.get("targetInfo"))
                            {
                                match serde_json::from_value::<TargetInfo>(
                                    target_info_value.clone(),
                                ) {
                                    // The recorder's screencast session is
                                    // not a tab and must not have page
                                    // domains enabled on it.
                                    Ok(target_info)
                                        if recording::owns_attachment(
                                            &self.recording_state.capture_session,
                                            &target_info.target_id,
                                            sid,
                                        ) => {}
                                    Ok(target_info) if target_info.target_type == "iframe" => {
                                        // For OOPIF targets, Chrome uses the frameId as
                                        // the targetId, so we can key iframe_sessions by it.
                                        attached_iframe_sessions
                                            .push((target_info.target_id, sid.to_string()));
                                    }
                                    Ok(target_info) if should_track_target(&target_info) => {
                                        attached_page_sessions.push((target_info, sid.to_string()));
                                    }
                                    Ok(target_info) if target_is_worker_like(&target_info) => {
                                        attached_worker_sessions
                                            .push((target_info, sid.to_string()));
                                    }
                                    _ => {
                                        attached_other_sessions.push(sid.to_string());
                                    }
                                }
                            }
                            continue;
                        }
                        "Target.detachedFromTarget" => {
                            if let Some(sid) =
                                event.params.get("sessionId").and_then(|v| v.as_str())
                            {
                                waiting_for_debugger_sessions.remove(sid);
                                if let Some(ref mut browser) = self.browser {
                                    browser.forget_observed_control_session(sid);
                                }
                                if let Some(frame_id) =
                                    self.iframe_sessions
                                        .iter()
                                        .find_map(|(frame_id, known_sid)| {
                                            (known_sid == sid).then(|| frame_id.clone())
                                        })
                                {
                                    if let Some(ref browser) = self.browser {
                                        if let Ok(session_id) = browser.active_session_id() {
                                            self.webmcp.clear_frame_scope(session_id, &frame_id);
                                        }
                                    }
                                }
                                self.touch_sessions.remove(sid);
                                attached_page_sessions.retain(|(_, known_sid)| known_sid != sid);
                                attached_worker_sessions.retain(|(_, known_sid)| known_sid != sid);
                                attached_iframe_sessions.retain(|(_, known_sid)| known_sid != sid);
                                attached_other_sessions.retain(|known_sid| known_sid != sid);
                                detached_iframe_sessions.push(sid.to_string());
                                // A detached page session can no longer take its
                                // owed key releases.
                                self.pending_key_releases
                                    .retain(|pending| pending.session_id != sid);
                            }
                            continue;
                        }
                        "Page.javascriptDialogClosed" => {
                            // Recorded before the active-tab filter: a dialog
                            // that closes in a background tab still frees the
                            // releases its own press owes there.
                            closed_dialog_sessions.push(event.session_id.clone());
                        }
                        "Page.javascriptDialogOpening" => {
                            // A close that precedes a newer opening for the same
                            // session in this batch is not the dialog the debt
                            // waits on: the press behind it opened a second
                            // dialog, and replaying the first close would flush
                            // that debt against a blocked page and drop it.
                            if let Some(position) = closed_dialog_sessions
                                .iter()
                                .position(|session| session == &event.session_id)
                            {
                                closed_dialog_sessions.remove(position);
                            }
                        }
                        _ => {}
                    }

                    if let Some(suppressed_sid) = suppress_runtime_console_session {
                        if event.session_id.as_deref().unwrap_or_default() == suppressed_sid
                            && matches!(
                                event.method.as_str(),
                                "Runtime.consoleAPICalled" | "Runtime.exceptionThrown"
                            )
                        {
                            continue;
                        }
                    }

                    let session_matches = session_matches(
                        self.browser
                            .as_ref()
                            .and_then(|browser| browser.active_session_id().ok()),
                        event.session_id.as_deref(),
                    );

                    // Allow Network events from cross-origin iframe sessions
                    // when HAR recording or request tracking is active.
                    let iframe_network_event = !session_matches
                        && is_active_iframe_network_event(
                            &event.method,
                            event.session_id.as_deref(),
                            self.har_recording || self.request_tracking || self.flow_passive,
                            &self.active_iframe_sessions,
                        );

                    let iframe_console_event = !session_matches
                        && is_active_iframe_console_event(
                            &event.method,
                            event.session_id.as_deref(),
                            &self.active_iframe_sessions,
                        );

                    let webmcp_event = event.session_id.as_deref().is_some_and(|sid| {
                        (matches!(
                            event.method.as_str(),
                            "WebMCP.toolsAdded"
                                | "WebMCP.toolsRemoved"
                                | "Page.frameNavigated"
                                | "Page.frameDetached"
                        ) && self
                            .browser
                            .as_ref()
                            .is_some_and(|browser| browser.has_page_session(sid)))
                            || (event.method == "WebMCP.toolResponded"
                                && (session_matches
                                    || self.active_iframe_sessions.contains(sid)
                                    || self.iframe_sessions.values().any(|known| known == sid)))
                    });

                    match event.method.as_str() {
                        "Runtime.executionContextCreated" => {
                            let sid = event.session_id.as_deref().unwrap_or_default();
                            if let Some((frame_id, id)) =
                                super::browser::parse_default_execution_context(&event.params)
                            {
                                self.frame_contexts.insert((sid.to_string(), frame_id), id);
                            }
                        }
                        "Runtime.executionContextDestroyed" => {
                            let sid = event.session_id.as_deref().unwrap_or_default();
                            if let Some(destroyed_id) = event
                                .params
                                .get("executionContextId")
                                .and_then(Value::as_i64)
                            {
                                self.frame_contexts
                                    .retain(|(s, _), id| !(s == sid && *id == destroyed_id));
                            }
                        }
                        "Runtime.executionContextsCleared" => {
                            let sid = event.session_id.as_deref().unwrap_or_default();
                            self.frame_contexts.retain(|(s, _), _| s != sid);
                        }
                        "Page.frameDetached" => {
                            if let Some(frame_id) =
                                event.params.get("frameId").and_then(Value::as_str)
                            {
                                let sid = event.session_id.as_deref().unwrap_or_default();
                                self.frame_contexts
                                    .remove(&(sid.to_string(), frame_id.to_string()));
                            }
                        }
                        _ => {}
                    }

                    // Any tab, popup, redirect, or iframe observing Set-Cookie or
                    // credential-bearing headers means the browser holds auth state
                    // even if the request itself is excluded from `passive_entries`.
                    if !self.session_touched_auth
                        && network_event_touches_auth(&event.method, &event.params)
                    {
                        self.session_touched_auth = true;
                        if self.flow_passive && flow_auto != Some(FlowAutoMode::Always) {
                            self.flow_passive = false;
                            self.passive_entries.clear();
                            self.passive_body_bytes = 0;
                            self.passive_overflow = false;
                            self.passive_page = None;
                            self.flow.end_passive();
                            passive_finished_requests.clear();
                        }
                    }

                    if !session_matches
                        && !iframe_network_event
                        && !iframe_console_event
                        && !webmcp_event
                    {
                        if matches!(
                            event.method.as_str(),
                            "Runtime.consoleAPICalled" | "Runtime.exceptionThrown"
                        ) {
                            if let Some(sid) = event.session_id.as_deref() {
                                if attached_iframe_sessions
                                    .iter()
                                    .any(|(_, attached_sid)| attached_sid == sid)
                                {
                                    early_iframe_console_events.push((
                                        sid.to_string(),
                                        event.method.clone(),
                                        event.params.clone(),
                                    ));
                                }
                            }
                        }
                        continue;
                    }

                    match event.method.as_str() {
                        "WebMCP.toolsAdded" => {
                            let session_id = event.session_id.as_deref().unwrap_or_default();
                            self.webmcp
                                .apply_tools_added(session_id, &event.params, "null");
                        }
                        "WebMCP.toolsRemoved" => {
                            let session_id = event.session_id.as_deref().unwrap_or_default();
                            self.webmcp.apply_tools_removed(session_id, &event.params);
                        }
                        "WebMCP.toolResponded" => {
                            self.webmcp.apply_response(event.params.clone());
                        }
                        "Page.frameNavigated" => {
                            if let Some(frame) = event.params.get("frame") {
                                let session_id = event.session_id.as_deref().unwrap_or_default();
                                if frame.get("parentId").is_none() {
                                    if let (Some(frame_id), Some(loader_id)) = (
                                        frame
                                            .get("id")
                                            .and_then(Value::as_str)
                                            .filter(|id| !id.is_empty()),
                                        frame
                                            .get("loaderId")
                                            .and_then(Value::as_str)
                                            .filter(|id| !id.is_empty()),
                                    ) {
                                        if session_matches || !session_id.is_empty() {
                                            let is_bfcache_restore =
                                                event.params.get("type").and_then(Value::as_str)
                                                    == Some("BackForwardCacheRestore");
                                            if session_matches {
                                                self.ref_map.on_frame_navigated(
                                                    session_id,
                                                    frame_id,
                                                    loader_id,
                                                    is_bfcache_restore,
                                                );
                                            } else {
                                                self.ref_map.on_page_leave(session_id);
                                            }
                                        }
                                    }
                                    if session_matches {
                                        self.active_frame_id = None;
                                        self.webmcp.clear_page_scope(session_id);
                                    } else {
                                        self.webmcp.clear_page_tools(session_id);
                                    }
                                }
                                if let (Some(frame_id), Some(origin)) = (
                                    frame.get("id").and_then(Value::as_str),
                                    webmcp::frame_origin(frame),
                                ) {
                                    if frame.get("parentId").is_none() {
                                        self.webmcp
                                            .update_main_frame(session_id, frame_id, &origin);
                                    }
                                    self.webmcp
                                        .update_frame_origin(session_id, frame_id, &origin);
                                }
                            }
                        }
                        "Page.frameDetached" => {
                            if let Some(frame_id) =
                                event.params.get("frameId").and_then(Value::as_str)
                            {
                                let session_id = event.session_id.as_deref().unwrap_or_default();
                                self.webmcp.clear_frame_scope(session_id, frame_id);
                            }
                        }
                        "Runtime.consoleAPICalled" => {
                            let level = event
                                .params
                                .get("type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("log");
                            let raw_args: Vec<Value> = event
                                .params
                                .get("args")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let text = network::format_console_args(&raw_args);
                            if let Some(ref server) = self.stream_server {
                                server.broadcast_console(level, &text, &raw_args);
                            }
                            self.event_tracker.add_console(level, &text, &raw_args);
                        }
                        "Runtime.exceptionThrown" => {
                            if let Ok(ex_event) =
                                serde_json::from_value::<ExceptionThrownEvent>(event.params.clone())
                            {
                                record_page_error(
                                    &mut self.event_tracker,
                                    self.stream_server.as_deref(),
                                    &ex_event.page_error(),
                                );
                            }
                        }
                        "Network.requestWillBeSent"
                            if self.har_recording || self.request_tracking || self.flow_passive =>
                        {
                            if let Some(request) = event.params.get("request") {
                                let method = request
                                    .get("method")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("GET")
                                    .to_string();
                                let url = request
                                    .get("url")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let request_id = event
                                    .params
                                    .get("requestId")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if self.har_recording || self.flow_passive {
                                    // A redirect re-sends this request id; the hop it
                                    // answers ends here, with the redirect response.
                                    if let Some(redirect) = event.params.get("redirectResponse") {
                                        for entries in
                                            [&mut self.har_entries, &mut self.passive_entries]
                                        {
                                            if let Some(prev) = entries
                                                .iter_mut()
                                                .rev()
                                                .find(|e| e.request_id == request_id)
                                            {
                                                har_fill_response(prev, redirect);
                                                prev.loading_finished_timestamp = event
                                                    .params
                                                    .get("timestamp")
                                                    .and_then(|v| v.as_f64())
                                                    .or(Some(0.0));
                                            }
                                        }
                                    }
                                }
                                if self.har_recording {
                                    let entry =
                                        har_entry_from_request(&event.params, request, &request_id);
                                    let wall_time = entry.wall_time;
                                    // The user's recording keeps every request, as before.
                                    if record_har_entry_into(
                                        &mut self.har_entries,
                                        &mut self.har_body_total_bytes,
                                        entry,
                                    ) {
                                        self.flow.tag(&request_id, wall_time);
                                    }
                                }
                                if self.flow_passive {
                                    // Passive recording keeps only what a flow can
                                    // replay, and its own small budget, so the user's
                                    // entries and memory stay untouched.
                                    let entry =
                                        har_entry_from_request(&event.params, request, &request_id);
                                    let interactive = self.flow.has_interactive_step();
                                    record_passive_request(
                                        &mut self.flow,
                                        interactive,
                                        &mut PassiveSink {
                                            page: self.passive_page.as_deref(),
                                            entries: &mut self.passive_entries,
                                            body_bytes: &mut self.passive_body_bytes,
                                            overflow: &mut self.passive_overflow,
                                        },
                                        &request_id,
                                        entry,
                                    );
                                }
                                if self.request_tracking {
                                    if let Some(redirect) = event.params.get("redirectResponse") {
                                        tracked_fill_response(
                                            &mut self.tracked_requests,
                                            &request_id,
                                            redirect,
                                        );
                                        self.tracked_requests.mark_finished(&request_id);
                                    }
                                    let headers =
                                        network::clip_cdp_header_object(request.get("headers"));
                                    let resource_type = event
                                        .params
                                        .get("type")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("Other");
                                    let timestamp = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis() as u64)
                                        .unwrap_or(0);
                                    self.tracked_requests.record_request(
                                        &request_id,
                                        &url,
                                        &method,
                                        headers,
                                        timestamp,
                                        resource_type,
                                        request.get("postData").and_then(|v| v.as_str()),
                                    );
                                }
                            }
                        }
                        "Network.responseReceived"
                            if self.har_recording || self.request_tracking || self.flow_passive =>
                        {
                            if let Some(response) = event.params.get("response") {
                                let request_id = event
                                    .params
                                    .get("requestId")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if self.har_recording {
                                    if let Some(entry) = self
                                        .har_entries
                                        .iter_mut()
                                        .rev()
                                        .find(|e| e.request_id == request_id)
                                    {
                                        self.har_progress.insert(
                                            request_id.to_string(),
                                            std::time::Instant::now(),
                                        );
                                        har_fill_response(entry, response);
                                    }
                                }
                                if self.flow_passive {
                                    if let Some(entry) = self
                                        .passive_entries
                                        .iter_mut()
                                        .rev()
                                        .find(|e| e.request_id == request_id)
                                    {
                                        har_fill_response(entry, response);
                                    }
                                    if let (Some(url), Some(addr)) = (
                                        response.get("url").and_then(|v| v.as_str()),
                                        response_remote_addr(response),
                                    ) {
                                        if self.flow.note_peer_addr(
                                            Some(request_id),
                                            0.0,
                                            url,
                                            addr,
                                        ) {
                                            self.passive_overflow = true;
                                        }
                                    }
                                }
                                if self.request_tracking {
                                    tracked_fill_response(
                                        &mut self.tracked_requests,
                                        request_id,
                                        response,
                                    );
                                }
                            }
                        }
                        "Network.responseReceivedExtraInfo"
                            if (self.har_recording && self.flow.active()) || self.flow_passive =>
                        {
                            if let Some(request_id) =
                                event.params.get("requestId").and_then(|v| v.as_str())
                            {
                                let has_set_cookie = event
                                    .params
                                    .get("headers")
                                    .and_then(|v| v.as_object())
                                    .is_some_and(|map| {
                                        map.keys().any(|k| k.eq_ignore_ascii_case("set-cookie"))
                                    });
                                if has_set_cookie {
                                    if self.har_recording
                                        && self.flow.active()
                                        && self
                                            .har_entries
                                            .iter()
                                            .rev()
                                            .any(|e| e.request_id == request_id)
                                    {
                                        self.flow
                                            .note_set_cookie(request_id, network::HAR_MAX_ENTRIES);
                                    } else if self.flow_passive
                                        && self
                                            .passive_entries
                                            .iter()
                                            .rev()
                                            .any(|e| e.request_id == request_id)
                                    {
                                        self.flow.note_set_cookie(request_id, PASSIVE_MAX_ENTRIES);
                                    }
                                }
                            }
                        }
                        "Network.dataReceived" if self.har_recording => {
                            if let Some(id) = event.params.get("requestId").and_then(|v| v.as_str())
                            {
                                if self.har_entries.iter().rev().any(|e| e.request_id == id) {
                                    self.har_progress
                                        .insert(id.to_string(), std::time::Instant::now());
                                }
                            }
                        }
                        "Network.loadingFinished"
                            if self.har_recording || self.request_tracking || self.flow_passive =>
                        {
                            let request_id = event
                                .params
                                .get("requestId")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if self.har_recording {
                                let timestamp =
                                    event.params.get("timestamp").and_then(|v| v.as_f64());
                                let encoded_data_length = event
                                    .params
                                    .get("encodedDataLength")
                                    .and_then(|v| v.as_i64());
                                if let Some(entry) = self
                                    .har_entries
                                    .iter_mut()
                                    .rev()
                                    .find(|e| e.request_id == request_id)
                                {
                                    if let Some(ts) = timestamp {
                                        entry.loading_finished_timestamp = Some(ts);
                                    }
                                    if let Some(len) = encoded_data_length {
                                        entry.response_body_size = len;
                                    }
                                    if self.har_content_mode != HarContentMode::None {
                                        har_finished_requests.push((
                                            request_id.to_string(),
                                            event.session_id.clone(),
                                        ));
                                    }
                                }
                            }
                            if self.flow_passive {
                                let timestamp =
                                    event.params.get("timestamp").and_then(|v| v.as_f64());
                                let encoded_data_length = event
                                    .params
                                    .get("encodedDataLength")
                                    .and_then(|v| v.as_i64());
                                let mut wanted = false;
                                if let Some(entry) = self
                                    .passive_entries
                                    .iter_mut()
                                    .rev()
                                    .find(|e| e.request_id == request_id)
                                {
                                    wanted = finish_passive_entry(
                                        entry,
                                        timestamp,
                                        encoded_data_length,
                                        &mut self.passive_overflow,
                                    );
                                }
                                if wanted {
                                    passive_finished_requests
                                        .push((request_id.to_string(), event.session_id.clone()));
                                }
                            }
                            if self.request_tracking {
                                self.tracked_requests.mark_finished(request_id);
                            }
                        }
                        "Network.loadingFailed"
                            if self.har_recording || self.request_tracking || self.flow_passive =>
                        {
                            let request_id = event
                                .params
                                .get("requestId")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let timestamp = event.params.get("timestamp").and_then(|v| v.as_f64());
                            let error = loading_failure(&event.params);
                            if self.flow_passive {
                                if let Some(entry) = self
                                    .passive_entries
                                    .iter_mut()
                                    .rev()
                                    .find(|e| e.request_id == request_id)
                                {
                                    entry.error = Some(error.clone());
                                    entry.loading_finished_timestamp = timestamp;
                                }
                            }
                            let entry = if self.har_recording {
                                self.har_entries
                                    .iter_mut()
                                    .rev()
                                    .find(|e| e.request_id == request_id)
                            } else {
                                None
                            };
                            let tracked = if self.request_tracking {
                                Some(&mut self.tracked_requests)
                            } else {
                                None
                            };
                            note_request_failure(entry, tracked, request_id, &error, timestamp);
                        }
                        // Frame broadcasting and acks are handled in real-time by the
                        // stream server's background CDP event loop. Here we just
                        // collect acks as a fallback for non-streaming mode.
                        "Page.screencastFrame" if self.stream_server.is_none() => {
                            if let Some(sid) =
                                event.params.get("sessionId").and_then(|v| v.as_i64())
                            {
                                pending_acks.push(sid);
                            }
                        }
                        "Page.javascriptDialogOpening" => {
                            if let Ok(dialog_event) =
                                serde_json::from_value::<JavascriptDialogOpeningEvent>(
                                    event.params.clone(),
                                )
                            {
                                // When auto_dialog is enabled, alert and beforeunload
                                // dialogs are handled by the background dialog_handler_task.
                                // Skip tracking them to avoid a stale warning.
                                let auto_handled = self.auto_dialog
                                    && matches!(
                                        dialog_event.dialog_type.as_str(),
                                        "beforeunload" | "alert"
                                    );
                                if !auto_handled {
                                    self.pending_dialog = Some(PendingDialog {
                                        dialog_type: dialog_event.dialog_type,
                                        message: dialog_event.message,
                                        url: dialog_event.url,
                                        default_prompt: dialog_event.default_prompt,
                                        session_id: event.session_id.clone(),
                                        owner_context: None,
                                    });
                                }
                            }
                        }
                        "Page.javascriptDialogClosed" => {
                            self.pending_dialog = None;
                        }
                        // Fetch.requestPaused is handled by the background
                        // fetch_handler_task — no need to collect here.
                        _ => {}
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Lagged(n)) => {
                    eprintln!("[agent-browser] Warning: CDP event buffer overflowed, {} events dropped. Network requests may be missing from HAR output.", n);
                    self.frame_contexts.clear();
                    if self.flow_passive {
                        self.passive_overflow = true;
                    }
                    continue;
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    self.event_rx = None;
                    break;
                }
            }
        }

        let attached_page_target_ids: HashSet<&str> = attached_page_sessions
            .iter()
            .map(|(t, _)| t.target_id.as_str())
            .collect();
        if !attached_page_target_ids.is_empty() {
            new_targets
                .retain(|te| !attached_page_target_ids.contains(te.target_info.target_id.as_str()));
        }

        DrainedEvents {
            pending_acks,
            new_targets,
            changed_targets,
            destroyed_targets,
            attached_page_sessions,
            attached_iframe_sessions,
            waiting_for_debugger_sessions,
            attached_worker_sessions,
            attached_other_sessions,
            detached_iframe_sessions,
            har_finished_requests,
            passive_finished_requests,
            early_iframe_console_events,
            closed_dialog_sessions,
        }
    }
}

impl Drop for DaemonState {
    fn drop(&mut self) {
        // The background fetch handler sits in rx.recv().await indefinitely.
        // Without aborting it, the tokio runtime won't shut down (tests hang).
        if let Some(task) = self.fetch_handler_task.take() {
            task.abort();
        }
        if let Some(task) = self.dialog_handler_task.take() {
            task.abort();
        }
    }
}

fn append_launch_mutator_policy_actions_for(
    actions: &mut Vec<String>,
    plugins: &[crate::plugins::PluginConfig],
) {
    for plugin in crate::plugins::resolved_plugins_with_capability(
        plugins,
        crate::plugins::CAPABILITY_LAUNCH_MUTATE,
    ) {
        actions.push(crate::plugins::plugin_policy_action(
            &plugin.name,
            crate::plugins::CAPABILITY_LAUNCH_MUTATE,
        ));
    }
}

fn append_browser_provider_policy_action_for(
    actions: &mut Vec<String>,
    provider: &str,
    plugins: &[crate::plugins::PluginConfig],
) {
    if crate::plugins::find_plugin(plugins, provider).is_some_and(|plugin| {
        crate::plugins::plugin_has_capability(plugin, crate::plugins::CAPABILITY_BROWSER_PROVIDER)
    }) {
        actions.push(crate::plugins::plugin_policy_action(
            provider,
            crate::plugins::CAPABILITY_BROWSER_PROVIDER,
        ));
    }
}

fn append_credential_policy_action_for(
    actions: &mut Vec<String>,
    provider: &str,
    plugins: &[crate::plugins::PluginConfig],
) {
    if crate::plugins::find_plugin(plugins, provider).is_some_and(|plugin| {
        crate::plugins::plugin_has_capability(plugin, crate::plugins::CAPABILITY_CREDENTIAL_READ)
    }) {
        actions.push(crate::plugins::plugin_policy_action(
            provider,
            crate::plugins::CAPABILITY_CREDENTIAL_READ,
        ));
    }
}

fn plugins_from_command_or_env(cmd: &Value) -> Vec<crate::plugins::PluginConfig> {
    cmd.get("plugins")
        .and_then(|v| serde_json::from_value::<Vec<crate::plugins::PluginConfig>>(v.clone()).ok())
        .unwrap_or_else(crate::plugins::plugins_from_env)
}

fn reset_restore_runtime_state(state: &mut DaemonState) {
    state.restore_status = "pending".to_string();
    state.restore_status_detail = None;
    state.restore_skipped_origins.clear();
    state.restore_loaded_path = None;
    state.restore_load_failed = false;
    state.restore_validation_pending = false;
    state.restore_save_status = "not_attempted".to_string();
    state.restore_saved_path = None;
}

fn restore_checks_are_configured(
    checks: &(Option<String>, Option<String>, Option<String>),
) -> bool {
    checks.0.is_some() || checks.1.is_some() || checks.2.is_some()
}

fn reconcile_restore_check_change(
    state: &mut DaemonState,
    checks: &(Option<String>, Option<String>, Option<String>),
) {
    if restore_checks_are_configured(checks) {
        if matches!(
            state.restore_status.as_str(),
            "loaded" | "loaded_but_invalid"
        ) {
            state.restore_status = "loaded".to_string();
            state.restore_status_detail = None;
            state.restore_load_failed = false;
            state.restore_validation_pending = true;
        }
    } else {
        state.restore_validation_pending = false;
        if state.restore_status == "loaded_but_invalid" {
            state.restore_status = "loaded".to_string();
            state.restore_status_detail = None;
            state.restore_load_failed = false;
        }
    }
}

fn is_restore_key(key: Key) -> bool {
    key == Key::RestoreKey || RESTORE_LIVE_KEYS.contains(&key)
}

/// The restore rows that apply to the running session in place.
const RESTORE_LIVE_KEYS: [Key; 4] = [
    Key::RestoreSave,
    Key::RestoreCheckUrl,
    Key::RestoreCheckText,
    Key::RestoreCheckFn,
];

/// Writes the restore rows `rows` of the current settings into the daemon's
/// restore state. A new key starts a fresh restore cycle; a changed check
/// re-arms validation of what was loaded.
/// The restore status follows whether a key is set.
fn sync_restore_status_with_key(state: &mut DaemonState) {
    if state.session_name.is_none() {
        state.restore_status = "not_configured".to_string();
    } else if state.restore_status == "not_configured" {
        state.restore_status = "pending".to_string();
    }
}

fn apply_restore_settings(state: &mut DaemonState, rows: &[Key]) {
    let restore = state.settings.restore();
    if rows.contains(&Key::RestoreKey) {
        if state.session_name != restore.key {
            reset_restore_runtime_state(state);
        }
        state.session_name = restore.key.clone();
        sync_restore_status_with_key(state);
    }
    if rows.contains(&Key::RestoreSave) {
        state.restore_save = restore.save;
    }
    if rows.iter().any(|key| RESTORE_LIVE_KEYS[1..].contains(key)) {
        let old = (
            state.restore_check_url.clone(),
            state.restore_check_text.clone(),
            state.restore_check_fn.clone(),
        );
        let new = (restore.check_url, restore.check_text, restore.check_fn);
        state.restore_check_url = new.0.clone();
        state.restore_check_text = new.1.clone();
        state.restore_check_fn = new.2.clone();
        if old != new {
            reconcile_restore_check_change(state, &new);
        }
    }
}

/// Whether the session holds a browser of any backend: CDP, a provider
/// session, or a WebDriver session (Safari, iOS).
fn has_active_browser_session(state: &DaemonState) -> bool {
    state.browser.is_some()
        || state.bidi.is_some()
        || state.active_provider_session.is_some()
        || state.webdriver.is_some()
}

async fn close_before_implicit_relaunch(state: &mut DaemonState) -> Result<(), String> {
    let browser_use = state
        .active_provider_session
        .as_ref()
        .is_some_and(|active| provider_is_browser_use(&active.session.provider));
    let result = close_all_browser_backends(state).await;
    if browser_use {
        result
    } else {
        Ok(())
    }
}

const BROWSER_USE_ATTACH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(8);

fn provider_is_browser_use(provider: &str) -> bool {
    matches!(
        provider.to_lowercase().as_str(),
        "browser-use" | "browseruse"
    )
}

async fn attach_provider_cdp(
    provider: &str,
    conn: &providers::ProviderConnection,
    ws_headers: Option<Vec<(String, String)>>,
    state: &mut DaemonState,
    plugins: &[crate::plugins::PluginConfig],
) -> Result<BrowserManager, String> {
    let trust = state.trust.clone();
    remember_active_provider_session(state, conn.session.clone(), plugins, trust.clone());
    if provider_is_browser_use(provider)
        && !url::Url::parse(&conn.ws_url).is_ok_and(|url| {
            matches!(url.scheme(), "ws" | "wss" | "http" | "https") && url.host_str().is_some()
        })
    {
        return Err("Browser Use did not return a usable cdpUrl".to_string());
    }
    let ws_headers = ws_headers.or_else(|| conn.headers.clone());
    let background = state.settings.background();
    let attach = async {
        if conn.direct_page {
            BrowserManager::connect_cdp_direct_with_headers_and_tls(
                &conn.ws_url,
                ws_headers,
                &trust,
                background,
            )
            .await
        } else if ws_headers.is_some() {
            BrowserManager::connect_cdp_with_headers_and_tls(
                &conn.ws_url,
                ws_headers,
                &trust,
                background,
            )
            .await
        } else {
            BrowserManager::connect_cdp_with_tls(&conn.ws_url, &trust, background).await
        }
    };
    if provider_is_browser_use(provider) {
        match tokio::time::timeout(BROWSER_USE_ATTACH_DEADLINE, attach).await {
            Ok(result) => result.map_err(|_| "Browser Use CDP attachment failed".to_string()),
            Err(_) => Err(format!(
                "Browser Use CDP attachment timed out after {}s",
                BROWSER_USE_ATTACH_DEADLINE.as_secs()
            )),
        }
    } else {
        attach.await
    }
}

/// The backend a provider connection attached to.
#[allow(clippy::large_enum_variant)]
enum ProviderAttach {
    Cdp(BrowserManager),
    Session,
}

/// Attaches a provider connection to whichever protocol its endpoint speaks,
/// keeping its session for release on close.
async fn attach_provider_connection(
    provider: &str,
    conn: &providers::ProviderConnection,
    ws_headers: Option<Vec<(String, String)>>,
    capabilities: Option<Value>,
    state: &mut DaemonState,
    plugins: &[crate::plugins::PluginConfig],
) -> Result<ProviderAttach, String> {
    if crate::plugins::find_plugin(plugins, provider).is_none()
        || providers::is_builtin_provider(provider)
        || conn.direct_page
    {
        return attach_provider_cdp(provider, conn, ws_headers, state, plugins)
            .await
            .map(ProviderAttach::Cdp);
    }
    let trust = state.trust.clone();
    remember_active_provider_session(state, conn.session.clone(), plugins, trust);
    attach_probed_provider(provider, conn, capabilities, state).await
}

/// Attaches a plugin provider whose endpoint speaks CDP, WebDriver BiDi, or
/// WebDriver, reusing the transport the probe or the backend opened.
async fn attach_probed_provider(
    provider: &str,
    conn: &providers::ProviderConnection,
    capabilities: Option<Value>,
    state: &mut DaemonState,
) -> Result<ProviderAttach, String> {
    let endpoint = connect::Endpoint::parse(
        &conn.ws_url,
        conn.headers.clone().unwrap_or_default(),
        state.trust.clone(),
    )
    .map_err(|error| {
        format!(
            "Provider '{}' returned an invalid endpoint: {}",
            provider, error
        )
    })?;
    let requested_engine = state.settings.engine();
    let engine = requested_engine.as_deref().unwrap_or("webdriver");
    let probe = connect::probe(&endpoint).await?;
    if !matches!(&probe, Probe::Cdp(_)) && state.domain_filter.read().await.is_some() {
        return Err(format!(
            "--allowed-domains is not supported with browser provider '{}' because its endpoint is not CDP and containment cannot be enforced",
            provider
        ));
    }
    if let Some(error) = flow_capture_launch_error(
        &state.settings,
        &state.settings.connection(),
        Some(engine),
        Some(&probe),
    ) {
        probe.close().await;
        return Err(error);
    }
    match probe {
        Probe::Cdp(prepared) => {
            BrowserManager::connect_cdp_prepared(prepared, false, state.settings.background())
                .await
                .map(ProviderAttach::Cdp)
        }
        Probe::Bidi { client, bound, .. } => {
            adopt_provider_bidi(state, BidiLink::probed(client, bound), engine, provider).await?;
            Ok(ProviderAttach::Session)
        }
        Probe::WebDriver => {
            let sent = merge_capabilities(conn.capabilities.as_ref(), capabilities.as_ref())?;
            let opened = open_webdriver(
                &endpoint,
                webdriver_capabilities(requested_engine.as_deref(), Some(&sent)),
                None,
            )
            .await?;
            adopt_provider_webdriver(state, opened, engine, provider).await?;
            remember_webdriver_capabilities(state, capabilities);
            Ok(ProviderAttach::Session)
        }
    }
}

fn combine_provider_failure(context: String, cleanup_error: Option<String>) -> String {
    match cleanup_error {
        Some(cleanup_error) => format!(
            "{} (provider cleanup also failed: {})",
            context, cleanup_error
        ),
        None => context,
    }
}

fn remember_active_provider_session(
    state: &mut DaemonState,
    session: Option<providers::ProviderSession>,
    plugins: &[crate::plugins::PluginConfig],
    trust: crate::tls::TrustOptions,
) {
    state.active_provider_connection = true;
    state.active_provider_session = session.map(|session| ActiveProviderSession {
        session,
        plugins: plugins.to_vec(),
        trust,
    });
}

async fn close_active_provider_session(state: &mut DaemonState) -> Result<(), String> {
    if state
        .active_provider_session
        .as_ref()
        .is_some_and(|active| active.session.provider == "browser-use")
    {
        if let Some(active) = state.active_provider_session.as_ref() {
            providers::close_provider_session_with_plugins_and_trust(
                &active.session,
                &active.plugins,
                &active.trust,
            )
            .await?;
        }
        state.active_provider_session = None;
        state.active_provider_connection = false;
        return Ok(());
    }
    let active = state.active_provider_session.take();
    state.active_provider_connection = false;
    if let Some(active) = active {
        providers::close_provider_session_with_plugins_and_trust(
            &active.session,
            &active.plugins,
            &active.trust,
        )
        .await?;
    }
    Ok(())
}

/// Clears everything the daemon remembers about the browser it just let go, so a
/// replacement browser starts from a clean slate: its own auto-attach, WebMCP
/// state, stream client, and input state.
pub(super) async fn reset_browser_scoped_state(state: &mut DaemonState) {
    if let Some(task) = state.dialog_handler_task.take() {
        task.abort();
        let _ = task.await;
    }
    state.set_follow_opened_tabs(false);
    state.tab_notices.clear();
    state.launch_identity = None;
    state.webmcp_enabled = false;
    state.network_auto_attach_installed = false;
    state.offline.store(false, Ordering::SeqCst);
    state.active_frame_id = None;
    state.iframe_sessions.clear();
    state.active_iframe_sessions.clear();
    state.frame_contexts.clear();
    state.webmcp.clear_all();
    state.screencasting = false;
    state.pending_dialog = None;
    state.reset_input_state();
    state.update_stream_client().await;
}

/// Stops every egress proxy a join left running and forgets its credentials.
pub(super) async fn stop_poppy_proxies(state: &mut DaemonState) {
    for mut proxy in state.poppy_proxies.drain(..) {
        proxy.stop();
    }
    state.poppy_proxy_auth.write().await.clear();
}

pub(super) async fn finish_process_close(
    pending: &TeardownQueue,
    result: Result<(), String>,
    process: Option<SessionProcess>,
) -> Result<(), String> {
    let Some(process) = process else {
        return result;
    };
    let cleanup = pending.stop(PendingTeardown::Session(process)).await;
    combine_close_results(result, cleanup)
}

fn combine_close_results(
    result: Result<(), String>,
    cleanup: Result<(), String>,
) -> Result<(), String> {
    match (result, cleanup) {
        (Err(session), Err(process)) => Err(format!("{session}; {process}")),
        (result, Ok(())) | (Ok(()), result) => result,
    }
}

pub(crate) async fn close_current_browser(state: &mut DaemonState) -> Result<(), String> {
    stop_poppy_proxies(state).await;
    let bidi_error = match state.bidi.take() {
        Some(ff) => {
            state.bidi_poller = None;
            state.pending_dialog = None;
            let (result, process) = ff.close_for_teardown(Some(&state.pending_teardown)).await;
            finish_process_close(&state.pending_teardown, result, process)
                .await
                .err()
        }
        None => None,
    };
    let browser = state.browser.take();
    reset_browser_scoped_state(state).await;

    let close_error = if let Some(mut mgr) = browser {
        let error = mgr.close().await.err();
        if let Some(process) = mgr.take_browser_process() {
            state.defer_browser_teardown(process);
        }
        error
    } else {
        None
    };

    let provider_close_error = close_active_provider_session(state).await.err();
    let close_error = match (close_error, provider_close_error) {
        (Some(browser_error), Some(provider_error)) => Some(format!(
            "{} (also failed to release provider browser: {})",
            browser_error, provider_error
        )),
        (error, None) | (None, error) => error,
    };
    let close_error = match (bidi_error, close_error) {
        (Some(bidi_error), Some(close_error)) => Some(format!(
            "{} (also failed to close the BiDi session: {})",
            close_error, bidi_error
        )),
        (error, None) | (None, error) => error,
    };
    if let Some(err) = close_error {
        return Err(err);
    }
    state.restore_identity_unresolved = false;
    Ok(())
}

/// Close every browser backend owned by the daemon.
///
pub(super) async fn close_browser_for_cleanup(state: &mut DaemonState) {
    let _ = close_all_browser_backends(state).await;
    if let Some(task) = state.fetch_handler_task.take() {
        task.abort();
    }
    state.attached_target = None;
    state.ref_map.invalidate_all_documents();
}

/// Kills the launched browser process tree and returns only after it is
/// confirmed dead and reaped, then clears the daemon's browser state. A failed
/// `poppy join` uses this, because a browser that is still alive keeps its
/// unguarded page running.
pub(super) async fn close_browser_after_failed_join(state: &mut DaemonState) -> Result<(), String> {
    stop_poppy_proxies(state).await;
    let killed = match state.browser.as_mut() {
        Some(mgr) => mgr.kill_and_reap().await,
        None => Ok(()),
    };
    if let Err(kill_error) = killed {
        // Keep the un-reaped process owned so a later command can retry, and
        // keep the Fetch handler + CDP connection alive under `TearingDown` so
        // any surviving page/popup stays intercepted until death is confirmed.
        let process = state
            .browser
            .as_mut()
            .and_then(|mgr| mgr.take_browser_process());
        state.quarantined_poppy_process = process;
        state.poppy_quarantine_error = Some(kill_error.clone());
        state.browser = None;
        state.attached_target = None;
        state.ref_map.invalidate_all_documents();
        return Err(kill_error);
    }
    // The process is gone, so nothing below can race a live page.
    if let Err(error) = close_current_browser(state).await {
        eprintln!("Failed to release the browser after a failed poppy join: {error}");
    }
    if let Some(task) = state.fetch_handler_task.take() {
        task.abort();
    }
    state.attached_target = None;
    state.ref_map.invalidate_all_documents();
    Ok(())
}

fn quarantine_error(reason: &str) -> String {
    format!("Poppy failed-join browser shutdown is still unconfirmed: {reason}")
}

/// Refuses to touch the browser while a failed join's browser process could not
/// be confirmed dead. It retries the kill, and only a confirmed kill releases
/// the guard and lifts the quarantine.
pub(super) async fn resolve_poppy_quarantine(state: &mut DaemonState) -> Result<(), String> {
    let tearing_down = state
        .poppy_guard
        .read()
        .await
        .as_ref()
        .is_some_and(|guard| guard.is_tearing_down());
    if state.quarantined_poppy_process.is_none() && !tearing_down {
        return Ok(());
    }
    let Some(process) = state.quarantined_poppy_process.take() else {
        return Err(quarantine_error(
            state
                .poppy_quarantine_error
                .as_deref()
                .unwrap_or("no browser process handle was kept"),
        ));
    };
    let attempt =
        super::browser::kill_shared_process(process, |process| process.kill_and_wait()).await;
    match attempt {
        (None, Ok(())) => {
            if let Some(task) = state.fetch_handler_task.take() {
                task.abort();
            }
            state.poppy_quarantine_error = None;
            let mut slot = state.poppy_guard.write().await;
            if let Some(guard) = slot.as_ref() {
                guard.release();
            }
            *slot = None;
            drop(slot);
            // The replacement browser must install its own auto-attach and start
            // with clean browser-scoped state.
            reset_browser_scoped_state(state).await;
            state.restore_identity_unresolved = false;
            Ok(())
        }
        (leftover, result) => {
            let error = result
                .err()
                .unwrap_or_else(|| "the browser process could not be confirmed dead".to_string());
            state.quarantined_poppy_process = leftover;
            state.poppy_quarantine_error = Some(error.clone());
            Err(quarantine_error(&error))
        }
    }
}

/// Lifecycle shutdown paths use this instead of `close_current_browser`
/// because Safari and iOS sessions live outside `state.browser`. A WebDriver
/// session that already exited is released without error.
pub(crate) async fn close_all_browser_backends(state: &mut DaemonState) -> Result<(), String> {
    let webdriver_result = match state.webdriver.take() {
        Some(mut webdriver) => {
            let exited = webdriver.has_exited();
            let (result, driver) = webdriver
                .close_with_driver(Some(&state.pending_teardown))
                .await;
            finish_process_close(
                &state.pending_teardown,
                if exited { Ok(()) } else { result },
                driver.map(SessionProcess::Driver),
            )
            .await
        }
        None => Ok(()),
    };
    let close_result = close_current_browser(state).await;
    match (close_result, webdriver_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(browser), Err(webdriver)) => Err(format!(
            "{browser} (also failed to close the WebDriver session: {webdriver})"
        )),
    }
}

async fn close_after_network_control_failure(
    state: &mut DaemonState,
    error: String,
) -> Result<(), String> {
    let close_error = close_current_browser(state).await.err();
    Err(match close_error {
        Some(close_error) => format!(
            "Failed to install browser network controls: {} (also failed to close browser: {})",
            error, close_error
        ),
        None => format!("Failed to install browser network controls: {}", error),
    })
}

/// Returns whether an action can run without implicitly launching a browser.
/// `auth login --no-navigate` must never launch a browser or manufacture an
/// about:blank page to satisfy the command.
fn is_auth_login_no_navigate(cmd: &Value) -> bool {
    cmd.get("action").and_then(Value::as_str) == Some("auth_login")
        && cmd
            .get("noNavigate")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// Whether `cmd` may launch or relaunch the session's browser. Commands that
/// cannot apply only the live settings, so launch settings and a forced
/// relaunch wait for the next command that can.
pub(crate) fn command_launches_browser(cmd: &Value) -> bool {
    let action = cmd.get("action").and_then(Value::as_str).unwrap_or("");
    (!skip_launch_action(action) || action == "launch") && !is_auth_login_no_navigate(cmd)
}

fn skip_launch_action(action: &str) -> bool {
    action.is_empty()
        || action == INTERNAL_DAEMON_SHUTDOWN_ACTION
        || action == "launch"
        || !command_spec::launches_browser(action)
}

fn should_validate_restore_after_action(action: &str) -> bool {
    action != "launch"
}

/// A flow run that stopped on a site condition reports it as the failure's data.
#[inline(never)]
fn attach_flow_stop(resp: &mut Value, state: &mut DaemonState) {
    if let Some(stop) = state.flow_stop.take() {
        if resp.get("success") != Some(&json!(true)) {
            resp["code"] = stop["status"].clone();
            resp["data"] = stop;
        }
    }
}

/// A command parked for confirmation keeps its work but not its observation: the
/// reply that carries an observation is the one the client is waiting for, and a
/// replay after `confirm` must not capture one nobody rendered.
fn parked_confirmation_cmd(cmd: &Value) -> Value {
    let mut parked = cmd.clone();
    if let Some(object) = parked.as_object_mut() {
        object.remove("observe");
    }
    parked
}

/// Parks a `flow_run` whose writes the policy does not cover, for confirmation.
#[inline(never)]
fn park_unconfirmed_flow_write(
    id: &str,
    cmd: &Value,
    action: &str,
    run_flow: Option<&super::flow::Flow>,
    state: &mut DaemonState,
) -> Option<Value> {
    if action != "flow_run" {
        return None;
    }
    let flow = run_flow?;
    let policy_action = unconfirmed_flow_write(cmd, flow, state)?;
    state.pending_confirmation = Some(PendingConfirmation {
        action: policy_action.clone(),
        cmd: parked_confirmation_cmd(cmd),
        approved_actions: state.confirmed_policy_actions.iter().cloned().collect(),
        flow: Some(Box::new(flow.clone())),
    });
    Some(json!({
        "id": id,
        "success": true,
        "data": {
            "confirmation_required": true,
            "confirmation_id": id,
            "action": policy_action,
        },
    }))
}

/// Boxed here, inside the callee, so the large flow futures never sit in the
/// stack frame of `execute_command`.
fn handle_flow_command<'a>(
    action: &'a str,
    cmd: &'a Value,
    state: &'a mut DaemonState,
    run_flow: Option<Box<super::flow::Flow>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>> {
    Box::pin(async move { run_flow_command(action, cmd, state, run_flow).await })
}

/// Dispatches CDP and protocol-neutral actions in a boxed future so their stack frames stay out of `execute_command_inner`.
fn dispatch_cdp_action<'a>(
    action: &'a str,
    cmd: &'a Value,
    state: &'a mut DaemonState,
    run_flow: Option<Box<super::flow::Flow>>,
    new_tab: Option<Value>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>> {
    Box::pin(async move {
        match action {
            "navigate" => Box::pin(handle_navigate(cmd, state)).await,
            "poppy_join" => super::poppy::handle_join(cmd, state).await,
            "read" => Box::pin(handle_read(cmd, state)).await,
            "cdp_url" => handle_cdp_url(state).await,
            "inspect" => handle_inspect(state).await,
            "content" => handle_content(state).await,
            "evaluate" => handle_evaluate(cmd, state).await,
            "close" => handle_close(state).await,
            "snapshot" => Box::pin(handle_snapshot(cmd, state)).await,
            "screenshot" => handle_screenshot(cmd, state).await,
            "click" => handle_click(cmd, state, 1).await,
            "dblclick" => handle_click(cmd, state, 2).await,
            "fill" => handle_fill(cmd, state).await,
            "type" => handle_type(cmd, state).await,
            "press" => handle_press(cmd, state).await,
            "hover" => handle_hover(cmd, state).await,
            "scroll" => handle_scroll(cmd, state).await,
            "select" => handle_select(cmd, state).await,
            "check" => handle_check(cmd, state).await,
            "uncheck" => handle_uncheck(cmd, state).await,
            "back" => Box::pin(handle_history(state, -1)).await,
            "forward" => Box::pin(handle_history(state, 1)).await,
            "reload" => handle_reload(state).await,
            "cookies_get" => handle_cookies_get(cmd, state).await,
            "cookies_set" => handle_cookies_set(cmd, state).await,
            "cookies_clear" => handle_cookies_clear(state).await,
            "setcontent" => handle_setcontent(cmd, state).await,
            "headers" => handle_headers(cmd, state).await,
            "offline" => handle_offline(cmd, state).await,
            "console" => handle_console(cmd, state).await,
            "errors" => handle_errors(cmd, state).await,
            "session_info" => handle_session_info(state).await,
            "state_save" => handle_state_save(cmd, state).await,
            "state_load" => handle_state_load(cmd, state).await,
            "state_list" | "state_show" | "state_clear" | "state_clean" | "state_rename" => {
                state::dispatch_state_command(cmd)
                    .expect("dispatch_state_command must handle all state_* actions matched here")
            }
            "trace_start" => handle_trace_start(state).await,
            "trace_stop" => handle_trace_stop(cmd, state).await,
            "profiler_start" => handle_profiler_start(cmd, state).await,
            "profiler_stop" => handle_profiler_stop(cmd, state).await,
            "recording_start" => handle_recording_start(cmd, state).await,
            "recording_stop" => handle_recording_stop(state).await,
            "recording_restart" => handle_recording_restart(cmd, state).await,
            "pdf" => handle_pdf(cmd, state).await,
            "tab_list" => handle_tab_list(state).await,
            "tab_new" => Box::pin(handle_tab_new(cmd, state, new_tab)).await,
            "tab_switch" => Box::pin(handle_tab_switch(cmd, state)).await,
            "tab_close" => Box::pin(handle_tab_close(cmd, state)).await,
            "tab_keep" => handle_tab_keep(cmd, state).await,
            "viewport" => handle_viewport(cmd, state).await,
            "useragent" | "user_agent" => handle_user_agent(cmd, state).await,
            "set_media" => handle_set_media(cmd, state).await,
            "download" => handle_download(cmd, state).await,
            "diff_snapshot" => Box::pin(handle_diff_snapshot(cmd, state)).await,
            "diff_url" => Box::pin(handle_diff_url(cmd, state)).await,
            "credentials_set" => handle_credentials_set(cmd).await,
            "credentials_get" => handle_credentials_get(cmd).await,
            "credentials_delete" => handle_credentials_delete(cmd).await,
            "credentials_list" => handle_credentials_list().await,
            "mouse" => handle_mouse(cmd, state).await,
            "keyboard" => handle_keyboard(cmd, state).await,
            "tap" => handle_tap(cmd, state).await,
            "bringtofront" => handle_bringtofront(state).await,
            "timezone" => handle_timezone(cmd, state).await,
            "locale" => handle_locale(cmd, state).await,
            "geolocation" => handle_geolocation(cmd, state).await,
            "permissions" => handle_permissions(cmd, state).await,
            "dialog" => handle_dialog(cmd, state).await,
            "upload" => handle_upload(cmd, state).await,
            "addscript" => handle_addscript(cmd, state).await,
            "addinitscript" => handle_addinitscript(cmd, state).await,
            "removeinitscript" => handle_removeinitscript(cmd, state).await,
            "addstyle" => handle_addstyle(cmd, state).await,
            "react_tree" => handle_react_tree(cmd, state).await,
            "react_inspect" => handle_react_inspect(cmd, state).await,
            "react_renders_start" => handle_react_renders_start(cmd, state).await,
            "react_renders_stop" => handle_react_renders_stop(cmd, state).await,
            "react_suspense" => handle_react_suspense(cmd, state).await,
            "vitals" => handle_vitals(cmd, state).await,
            "a11y" => handle_a11y(cmd, state).await,
            "pushstate" => handle_pushstate(cmd, state).await,
            "clipboard" => handle_clipboard(cmd, state).await,
            "wheel" => handle_wheel(cmd, state).await,
            "device" => handle_device(cmd, state).await,
            "screencast_start" => handle_screencast_start(cmd, state).await,
            "screencast_stop" => handle_screencast_stop(state).await,
            "stream_enable" => handle_stream_enable(cmd, state).await,
            "stream_disable" => handle_stream_disable(state).await,
            "stream_status" => handle_stream_status(state).await,
            "webmcp_list" => handle_webmcp_list(cmd, state).await,
            "webmcp_invoke" => handle_webmcp_invoke(cmd, state).await,
            "webmcp_result" => handle_webmcp_result(cmd, state).await,
            "webmcp_cancel" => handle_webmcp_cancel(cmd, state).await,
            "frame" => handle_frame(cmd, state).await,
            "mainframe" => handle_mainframe(state).await,
            "getbyrole" => handle_getbyrole(cmd, state).await,
            "getbytext" => handle_getbytext(cmd, state).await,
            "getbylabel" => handle_getbylabel(cmd, state).await,
            "getbyplaceholder" => handle_getbyplaceholder(cmd, state).await,
            "getbyalttext" => handle_getbyalttext(cmd, state).await,
            "getbytitle" => handle_getbytitle(cmd, state).await,
            "getbytestid" => handle_getbytestid(cmd, state).await,
            "nth" => handle_nth(cmd, state).await,
            "find" => handle_find(cmd, state).await,
            "evalhandle" => handle_evalhandle(cmd, state).await,
            "drag" => handle_drag(cmd, state).await,
            "expose" => handle_expose(cmd, state).await,
            "pause" => handle_pause(state).await,
            "multiselect" => handle_multiselect(cmd, state).await,
            "responsebody" => handle_responsebody(cmd, state).await,
            "waitfordownload" => handle_waitfordownload(cmd, state).await,
            "window_new" => handle_window_new(cmd, state).await,
            "diff_screenshot" => handle_diff_screenshot(cmd, state).await,
            "video_start" => handle_video_start(cmd, state).await,
            "video_stop" => handle_video_stop(state).await,
            "flow_steps" | "flow_save" | "flow_run" | "flow_list" => {
                handle_flow_command(action, cmd, state, run_flow).await
            }
            "har_start" => handle_har_start(cmd, state).await,
            "har_stop" => handle_har_stop(cmd, state).await,
            "route" => handle_route(cmd, state).await,
            "unroute" => handle_unroute(cmd, state).await,
            "requests" => handle_requests(cmd, state).await,
            "request_detail" => handle_request_detail(cmd, state).await,
            "credentials" => handle_http_credentials(cmd, state).await,
            "emulatemedia" => handle_set_media(cmd, state).await,
            "auth_save" => handle_auth_save(cmd).await,
            "auth_login" => handle_auth_login(cmd, state).await,
            "auth_list" => handle_credentials_list().await,
            "auth_delete" => handle_credentials_delete(cmd).await,
            "auth_show" => handle_auth_show(cmd).await,
            "confirm" => Box::pin(handle_confirm(cmd, state)).await,
            "deny" => handle_deny(cmd, state).await,
            "swipe" => handle_swipe(cmd, state).await,
            "device_list" => handle_device_list().await,
            "input_mouse" => handle_input_mouse(cmd, state).await,
            "input_keyboard" => handle_input_keyboard(cmd, state).await,
            "input_touch" => handle_input_touch(cmd, state).await,
            "keydown" => handle_keydown(cmd, state).await,
            "keyup" => handle_keyup(cmd, state).await,
            "inserttext" => handle_inserttext(cmd, state).await,
            "mousemove" => handle_mousemove(cmd, state).await,
            "mousedown" => handle_mousedown(cmd, state).await,
            "mouseup" => handle_mouseup(cmd, state).await,
            _ => match command_spec::shared(action) {
                Some(command) => Box::pin(super::page_commands::run(command, cmd, state)).await,
                None => Err(format!("Not yet implemented: {}", action)),
            },
        }
    })
}

async fn run_flow_command(
    action: &str,
    cmd: &Value,
    state: &mut DaemonState,
    run_flow: Option<Box<super::flow::Flow>>,
) -> Result<Value, String> {
    match action {
        "flow_steps" => handle_flow_steps(cmd, state),
        "flow_save" => handle_flow_save(cmd, state).await,
        "flow_run" => match run_flow {
            Some(flow) => handle_flow_run(cmd, state, *flow).await,
            None => Err("flow run requires a name".to_string()),
        },
        _ => handle_flow_list(cmd),
    }
}

fn begin_flow_step<'a>(
    action: &'a str,
    cmd: &'a Value,
    state: &'a mut DaemonState,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(record_flow_step(action, cmd, state))
}

async fn record_flow_step(action: &str, cmd: &Value, state: &mut DaemonState) {
    // A passive recording begins its step once the command has passed every
    // gate, so a refused command never reaches a distilled flow.
    if state.flow.defers_step(action) {
        return;
    }
    if state.flow.wants_context(action) {
        let from_url = match state.browser.as_ref() {
            Some(mgr) => mgr.get_url().await.ok(),
            None => None,
        };
        let traits = flow_field_traits(action, cmd, state).await;
        state.flow.begin(
            action,
            cmd,
            &state.ref_map,
            from_url,
            traits.as_ref(),
            state.mouse_state.modifiers,
        );
    } else {
        state.flow.begin(
            action,
            cmd,
            &state.ref_map,
            None,
            None,
            state.mouse_state.modifiers,
        );
    }
}

/// The flow a `flow_run` command runs: the one a confirmation parked, or the
/// named file.
#[inline(never)]
fn load_run_flow(
    cmd: &Value,
    action: &str,
    state: &mut DaemonState,
) -> Result<Option<Box<super::flow::Flow>>, String> {
    if action != "flow_run" {
        return Ok(None);
    }
    if let Some(flow) = state.preloaded_flow.take() {
        return Ok(Some(flow));
    }
    let Some(name) = cmd.get("name").and_then(|v| v.as_str()) else {
        return Err("flow run requires a name".to_string());
    };
    super::flow::load_flow(name, cmd.get("origin").and_then(|v| v.as_str()))
        .map(|flow| Some(Box::new(flow)))
}

/// Whether a command loads a page before it does its own work, so the
/// `navigate` policy and confirmation gate cover it too.
fn navigates_before_running(action: &str, cmd: &Value) -> bool {
    let url = cmd.get("url").and_then(Value::as_str);
    match action {
        // `diff url` loads both pages it compares.
        "diff_url" => true,
        // `a11y <url>` navigates for any URL string, even an empty one, since
        // the handler passes every string it receives to the navigator.
        "a11y" => url.is_some(),
        // `vitals` loads the URL it carries, and without one it reloads the
        // current page, so either branch navigates.
        "vitals" => true,
        // A recording take loads the URL it carries before capturing; an empty
        // URL does not navigate.
        "recording_start" | "recording_restart" => url.is_some_and(|url| !url.is_empty()),
        // `auth login` loads the credential's sign-in page, unless it is asked
        // to bind to the page that is already open.
        "auth_login" => !cmd
            .get("noNavigate")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        _ => false,
    }
}

/// Whether a plain `wait` waits on page script. `wait` probes text, a selector,
/// a URL pattern, then a function, so only a `function` those earlier probes
/// do not shadow reaches the page, and an empty string still runs as the probe.
/// `fn` and `expression` belong to other commands and are not read here.
fn waits_for_script(cmd: &Value) -> bool {
    let field = |key: &str| cmd.get(key).and_then(Value::as_str);
    if field("text").is_some() || field("selector").is_some() || field("url").is_some() {
        return false;
    }
    field("function").is_some()
}

/// Whether a `keyboard` command types text instead of dispatching a raw key
/// event.
fn keyboard_types_text(cmd: &Value) -> bool {
    matches!(
        cmd.get("subaction").and_then(Value::as_str),
        Some("type" | "insertText")
    )
}

/// Every action a command performs, so policy and confirmation gates check each one. A command
/// that navigates first is also checked as `navigate`, a `wait` that runs page script as
/// `evaluate`, a `keyboard` command as `keyboard_type` or `keyboard_key`, and a `find` command as
/// the standalone action it runs on the match.
fn policy_actions_for_command(
    cmd: &Value,
    action: &str,
    needs_implicit_launch: bool,
    attached: Option<&AttachedTarget>,
    flow: Option<&super::flow::Flow>,
    settings: &Running,
    _protocol: Option<Protocol>,
) -> Vec<String> {
    let mut actions = vec![action.to_string()];
    // `a11y <url>` performs a real browser navigation before the audit. Keep
    // navigation deny and confirmation policies effective for the compound
    // command instead of treating it as a read-only audit.
    if navigates_before_running(action, cmd) || action == "poppy_join" {
        actions.push("navigate".to_string());
    }
    // `state_load` restores a session state file, which navigates the page it
    // was saved from.
    if action == "state_load" {
        actions.push("navigate".to_string());
    }
    // `wait --fn` and `waitforfunction` run page script until the expression is
    // true, so the eval deny and confirmation gates cover them beside the wait
    // gate. A wait on a selector, a duration, text, a URL or a load state stays
    // a plain wait.
    if matches!(action, "waitforfunction" | "addscript" | "setcontent")
        || (action == "wait" && waits_for_script(cmd))
    {
        actions.push("evaluate".to_string());
    }
    if cmd.get("locator").is_some_and(|v| !v.is_null()) {
        actions.push("getbyrole".to_string());
    }
    // `keyboard type` and `keyboard inserttext` type text, which the fill
    // category covers; every other keyboard command dispatches a raw key event,
    // which interacts with the page rather than typing into it. The two
    // variants sit in different categories, so the gates see the variant, and a
    // `keyboard` entry covers both through `ACTION_FAMILIES`.
    if action == "keyboard" {
        actions[0] = if keyboard_types_text(cmd) {
            "keyboard_type"
        } else {
            "keyboard_key"
        }
        .to_string();
    }
    if action == "tab_new"
        && cmd
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.is_empty())
    {
        actions.push("navigate".to_string());
    }
    if FIND_SUBACTION_COMMANDS.contains(&action) {
        let subaction = cmd
            .get("subaction")
            .and_then(|v| v.as_str())
            .unwrap_or("click");
        actions.push(
            if subaction == "text" {
                "gettext"
            } else {
                subaction
            }
            .to_string(),
        );
    }
    if let Some(flow) = flow.filter(|_| action == "flow_run") {
        actions.extend(flow.run_writes().iter().map(|w| w.action()));
    }
    if action == "auth_login" {
        if let Some(provider) = cmd.get("credentialProvider").and_then(|v| v.as_str()) {
            let plugins = plugins_from_command_or_env(cmd);
            append_credential_policy_action_for(&mut actions, provider, &plugins);
        }
    }
    if action == "launch" {
        let plugins = plugins_from_command_or_env(cmd);
        // A target the envelope names wins, then the external target the
        // settings name, then the browser the session is attached to.
        let mut launch = cmd.clone();
        if AttachedTarget::named_by(cmd).is_none() {
            if let Some((field, value)) = settings_launch_target(settings) {
                if let Some(obj) = launch.as_object_mut() {
                    obj.insert(field.to_string(), value);
                }
            } else if let Some(resolved) = resolve_launch_target(cmd, attached) {
                launch = resolved;
            }
        }
        append_launch_policy_actions(&mut actions, &launch, &plugins);
    } else if !skip_launch_action(action) && needs_implicit_launch {
        let plugins = plugins_from_command_or_env(cmd);
        if let Some((field, value)) = settings_launch_target(settings) {
            append_launch_policy_actions(&mut actions, &json!({ field: value }), &plugins);
            return actions;
        }
        if let Some(launch) = resolve_launch_target(&json!({ "action": "launch" }), attached) {
            append_launch_policy_actions(&mut actions, &launch, &plugins);
            return actions;
        }
        let provider_launch = settings
            .provider()
            .map(|provider| provider.to_lowercase())
            .filter(|provider| !provider.is_empty() && !is_webdriver_provider(provider));
        if let Some(provider) = provider_launch {
            append_browser_provider_policy_action_for(&mut actions, &provider, &plugins);
        } else {
            append_launch_mutator_policy_actions_for(&mut actions, &plugins);
        }
    }
    actions
}

/// Whether an observation snapshot may run. The active policy can deny it, or
/// require a confirmation the client never asked for; an observation never
/// parks one, so that reply carries no page state.
pub(crate) fn observation_skip_reason(state: &DaemonState) -> Option<&'static str> {
    let confirmed = state.confirmed_policy_actions.contains("snapshot");
    if let Some(policy) = state.policy.as_ref() {
        match policy.check("snapshot") {
            PolicyResult::Allow => {}
            PolicyResult::Deny(_) => return Some("policy"),
            PolicyResult::RequiresConfirmation if !confirmed => {
                return Some("confirmation_required");
            }
            PolicyResult::RequiresConfirmation => {}
        }
    }
    if state
        .confirm_actions
        .as_ref()
        .is_some_and(|confirm| !confirmed && confirm.requires_confirmation("snapshot"))
    {
        return Some("confirmation_required");
    }
    None
}

impl DaemonState {
    /// Whether an observation may report the requests its command started. The
    /// `network` category covers `requests`; a confirmation is honored only when
    /// the client already approved it, and an observation never parks one.
    pub(crate) fn observation_allows_network(&self) -> bool {
        self.observation_allows("requests")
    }

    /// Whether an observation may report uncaught page exceptions.
    pub(crate) fn observation_allows_errors(&self) -> bool {
        self.observation_allows("errors")
    }

    /// The sessions an observation reports on: the active page and the
    /// out-of-process frames in its own frame tree. A background tab's frames
    /// are kept for a later tab switch but never reported here, so their
    /// requests and exceptions cannot reach this reply.
    pub(crate) fn active_observation_sessions(&self) -> HashSet<String> {
        let mut sessions = self.active_iframe_sessions.clone();
        if let Some(session) = self
            .browser
            .as_ref()
            .and_then(|manager| manager.active_session_id().ok())
        {
            sessions.insert(session.to_string());
        }
        sessions
    }

    /// The same gate as [`observation_skip_reason`], without a reason: a denied
    /// or unconfirmed signal is left out while the observation still runs.
    fn observation_allows(&self, action: &str) -> bool {
        let confirmed = self.confirmed_policy_actions.contains(action);
        if let Some(policy) = self.policy.as_ref() {
            match policy.check(action) {
                PolicyResult::Allow => {}
                PolicyResult::Deny(_) => return false,
                PolicyResult::RequiresConfirmation if !confirmed => return false,
                PolicyResult::RequiresConfirmation => {}
            }
        }
        !self
            .confirm_actions
            .as_ref()
            .is_some_and(|confirm| !confirmed && confirm.requires_confirmation(action))
    }
}

/// Whether a lowercase provider name is driven over WebDriver instead of CDP.
fn is_webdriver_provider(provider: &str) -> bool {
    provider == "ios" || LocalDriver::from_provider(provider).is_some()
}

/// The external browser the session's settings connect to, as the launch field
/// that names it. Local sessions and the WebDriver providers name none.
fn settings_launch_target(settings: &Running) -> Option<(&'static str, Value)> {
    match settings.connection() {
        Connection::Provider(provider)
            if !provider.is_empty() && !is_webdriver_provider(&provider.to_lowercase()) =>
        {
            Some(("provider", json!(provider.to_lowercase())))
        }
        Connection::Cdp(cdp) => Some(("cdpUrl", json!(cdp))),
        Connection::AutoConnect => Some(("autoConnect", json!(true))),
        _ => None,
    }
}

fn append_launch_policy_actions(
    actions: &mut Vec<String>,
    launch: &Value,
    plugins: &[crate::plugins::PluginConfig],
) {
    // The same rule execution uses for what a launch connects to.
    match AttachedTarget::named_by(launch) {
        Some(AttachedTarget::Provider(provider)) => {
            append_browser_provider_policy_action_for(actions, &provider, plugins);
        }
        Some(_) => {}
        None => append_launch_mutator_policy_actions_for(actions, plugins),
    }
}

/// The error a pending dialog raises for `action`, or `None` when the command may run. A dialog
/// blocks page work, so a command that would touch the active tab fails fast instead of hanging
/// until the client read timeout. A dialog on a background tab does not block, because that tab's
/// renderer is not the one the command would use. Tab and session management stay usable either
/// way: switching or closing tabs is how an agent escapes a tab blocked by a dialog.
pub(crate) fn dialog_block_error(action: &str, cmd: &Value, state: &DaemonState) -> Option<String> {
    let dialog = state.pending_dialog.as_ref()?;
    let active = state
        .bidi
        .as_ref()
        .map(|ff| ff.contexts.active_tab())
        .or_else(|| {
            state
                .browser
                .as_ref()
                .and_then(|mgr| mgr.active_session_id().ok())
        });
    let on_active_tab = match (&dialog.session_id, active) {
        (Some(dialog_session), Some(active)) => {
            dialog.owner_context.as_deref().unwrap_or(dialog_session) == active
        }
        // No session on the event means a top-level page dialog; with no browser, fail safe.
        _ => true,
    };
    if !on_active_tab {
        return None;
    }
    let read_touches_active_tab = action == "read"
        && cmd.get("url").is_none()
        && cmd.get("llms").is_none()
        && !cmd
            .get("requireMd")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let safe_during_dialog = (skip_launch_action(action) && !read_touches_active_tab)
        || matches!(
            action,
            "dialog"
                | "screenshot"
                | "url"
                | "title"
                | "tab_list"
                | "tab_new"
                | "tab_switch"
                | "tab_close"
        );
    (!safe_during_dialog).then(|| {
        format!(
            "A JavaScript {} dialog is blocking the page: \"{}\". Resolve it with `dialog accept` or `dialog dismiss`, then retry `{}`.",
            dialog.dialog_type, dialog.message, action
        )
    })
}

/// The command future is large; boxing it keeps it off the caller's stack,
/// which a debug-build test thread would otherwise overflow.
/// Fields the CLI adds to a command for the daemon rather than for the page:
/// session configuration and per-request switches. They are not part of the
/// action, so stream broadcasts and flow recordings drop them.
pub(crate) const ENVELOPE_KEYS: &[&str] = &[
    "observe",
    "capabilities",
    "capabilitiesTarget",
    "plugins",
    "settings",
    "tls",
    "pinTab",
    "restoreKey",
    "restoreSave",
    "restoreCheckUrl",
    "restoreCheckText",
    "restoreCheckFn",
];

pub async fn execute_command(cmd: &Value, state: &mut DaemonState) -> Value {
    // A failed join whose browser could not be confirmed dead quarantines the
    // session: no command reaches the browser until the kill succeeds.
    if let Err(error) = Box::pin(resolve_poppy_quarantine(state)).await {
        let id = cmd.get("id").and_then(Value::as_str).unwrap_or("1");
        let mut resp = error_response(id, &error);
        resp["code"] = json!("browser_quarantine");
        return resp;
    }
    let response = Box::pin(execute_command_flow(cmd, state)).await;
    let action = cmd.get("action").and_then(Value::as_str).unwrap_or("");
    if !skip_launch_action(action) {
        // A failed command can still have navigated. Wait for the quiet
        // period after the whole command finishes, including its final drain.
        state.last_command_finished = Some(Instant::now());
    }
    state.maintenance_wake.notify_one();
    response
}

async fn execute_command_flow(cmd: &Value, state: &mut DaemonState) -> Value {
    let outer = state.flow.enter();
    let previous_follow = state.follow_opened_tabs;
    // Opened once, by the command itself, after any launch or relaunch has
    // produced the final browser and before the action runs. It drops with this
    // call, so the observation sees the requests the action itself started.
    let mut observe_tap = None;
    let mut resp = Box::pin(execute_command_inner(cmd, state, &mut observe_tap)).await;
    state.set_follow_opened_tabs(previous_follow);
    flush_tab_notices(state, &mut resp);
    if let Some(seq) = state.flow.exit(outer) {
        let ok = resp.get("success") == Some(&json!(true));
        let capturing = state.flow.active();
        // Only a capture asks the page where it is: a passive step is recorded
        // without a page read, so the command costs what it did before.
        let url = if capturing {
            match state.browser.as_ref() {
                Some(mgr) => mgr.get_url().await.ok(),
                None => None,
            }
        } else {
            None
        };
        let (wants_value, wants_traits) = state.flow.after_reads(seq);
        let value = if wants_value {
            flow_active_field_value(state).await
        } else {
            None
        };
        let traits = if wants_traits {
            flow_active_field_traits(state).await
        } else {
            None
        };
        state.flow.end(seq, ok, url, value, traits);
        // A passive recording keeps its steps to itself: the reply of a
        // command the agent did not ask to record says nothing extra.
        if capturing {
            resp["recorded"] = json!({ "seq": seq });
        }
    }
    // After the flow closes, so the observation is not recorded as a step, and
    // before version warnings, so the reply keeps its own top-level warning.
    Box::pin(super::observe::attach(cmd, state, &mut resp, observe_tap)).await;
    let action = cmd.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if !skip_launch_action(action) {
        warn_if_browser_outdated(state, &mut resp).await;
    }
    state.sync_firefox_live().await;
    resp
}

/// Replaces the observation tap with one on the browser the command will act on.
/// Called once, after any launch or relaunch, so a replaced client is never the
/// one the observation listens to.
fn subscribe_observation_tap(
    cmd: &Value,
    state: &DaemonState,
    slot: &mut Option<super::observe::ObserveNetworkTap>,
) {
    *slot = observe_network_tap(cmd, state);
}

/// A bounded CDP method tap for the requests an observed action starts, when the
/// command asked for an observation and runs over CDP. The receiver ends with the
/// command, so nothing outlives the reply.
fn observe_network_tap(
    cmd: &Value,
    state: &DaemonState,
) -> Option<super::observe::ObserveNetworkTap> {
    if cmd.get("observe").and_then(Value::as_bool) != Some(true)
        || !super::observe::is_observable_command(cmd)
        || state.protocol() != Some(Protocol::Cdp)
    {
        return None;
    }
    let manager = state.browser.as_ref()?;
    let (rx, dropped) = manager
        .client
        .subscribe_methods_bounded_with_loss(super::observe::OBSERVE_NET_METHODS, 2048);
    Some(super::observe::ObserveNetworkTap { rx, dropped })
}

/// Adds a warning to the response when the connected browser is outdated with known CVEs. The check never waits on the network and never fails a command.
async fn warn_if_browser_outdated(state: &mut DaemonState, response: &mut Value) {
    let disabled =
        env::var("AGENT_BROWSER_NO_VERSION_CHECK").is_ok_and(|v| v == "1" || v == "true");
    if state.active_provider_connection || disabled {
        return;
    }
    let Some(product) = current_browser_product(state).await else {
        return;
    };
    if state.browser_security_checked.as_deref() == Some(product.as_str()) {
        return;
    }
    if let crate::browser_security::OutdatedCheck::Decided(warning) =
        crate::browser_security::outdated_warning(&product).await
    {
        state.browser_security_checked = Some(product);
        if let Some(warning) = warning {
            append_warning(response, &warning);
        }
    }
}

/// The connected browser's product string, read once per browser process.
async fn current_browser_product(state: &mut DaemonState) -> Option<String> {
    if state.browser.as_ref()?.product_checked() {
        return state.browser_product.clone();
    }
    let mgr = state.browser.as_mut()?;
    let version = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        mgr.client
            .send_command_no_params("Browser.getVersion", None),
    )
    .await
    .ok()?
    .ok()?;
    mgr.mark_product_checked();
    let product = version.get("product").and_then(|v| v.as_str())?.to_string();
    state.browser_product = Some(product.clone());
    Some(product)
}

async fn execute_command_inner(
    cmd: &Value,
    state: &mut DaemonState,
    observe_tap: &mut Option<super::observe::ObserveNetworkTap>,
) -> Value {
    state.error_data = None;
    state.pending_action_warning = None;
    state
        .last_input_settled_frame
        .store(false, Ordering::Relaxed);
    let action = cmd.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let id = cmd
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // Unlike normal auth login, no-navigation mode must never launch a
    // browser or manufacture an about:blank page to satisfy the command.
    let auth_login_no_navigate = is_auth_login_no_navigate(cmd);
    // Reject malformed page headers before trust or input mode takes effect and
    // before a browser launches. The converter never coerces or drops a member.
    if let Some(headers) = cmd.get("headers") {
        if let Err(err) = crate::validation::headers_from_value(headers) {
            return error_response(&id, &err);
        }
    }
    if let Some(mode @ ("instant" | "smooth" | "human")) =
        cmd.get("defaultInputMode").and_then(Value::as_str)
    {
        // Only an explicit session setting persists. inputMode is an override
        // for this command, including --human and MCP's human argument.
        state.input_mode = mode.to_string();
    }

    if cmd.get("tls").is_some() {
        match crate::tls::from_command(cmd) {
            Ok(trust) => state.trust = trust,
            Err(e) => return error_response(&id, &e),
        }
    }

    let cmd_start = std::time::Instant::now();

    // A retry of the request that wedged the tab must not run on its blank
    // replacement: `url` would report about:blank as a success.
    if let Some((_, report)) = state
        .undelivered_wedge
        .as_ref()
        .filter(|(wedged_id, _)| *wedged_id == id)
    {
        let mut resp = error_response(&id, &report.error_message());
        resp["data"] = report.data();
        return resp;
    }

    // Invalid inputs are rejected before expensive setup: an unsupported
    // `find` action must fail here, not after a browser launch and a locator
    // resolution that can mask it with "element not found".
    if let Err(err) = validate_find_subaction(action, cmd) {
        return error_response(&id, &err);
    }

    if action == INTERNAL_DAEMON_SHUTDOWN_ACTION {
        let mut resp = match close_session(state, false).await {
            Ok(data) => success_response(&id, data),
            Err(e) => error_response(&id, &super::browser::to_ai_friendly_error(&e)),
        };
        inject_lifecycle(&mut resp, state, false, false, false);
        return resp;
    }

    if let Some(ref server) = state.stream_server {
        let mut broadcast_cmd;
        let has_internal_fields = ENVELOPE_KEYS.iter().any(|k| cmd.get(k).is_some());
        let cmd_for_broadcast = if has_internal_fields {
            broadcast_cmd = cmd.clone();
            if let Some(obj) = broadcast_cmd.as_object_mut() {
                obj.retain(|k, _| !ENVELOPE_KEYS.contains(&k.as_str()));
            }
            &broadcast_cmd
        } else {
            cmd
        };
        server.broadcast_command(action, &id, cmd_for_broadcast);
    }

    // Drain and apply pending CDP events (console, errors, screencast frames, target lifecycle)
    if let Err(e) = state.drain_cdp_events_background().await {
        return error_response(&id, &super::browser::to_ai_friendly_error(&e));
    }

    // After the drain, so late requests from the previous command keep its tag.
    begin_flow_step(action, cmd, state).await;

    // Keep element resolution in sync with the `frame` selection (see
    // element::set_active_frame for why this is mirrored).
    super::element::set_active_frame(state.active_frame_id.as_deref());

    // The settings this invocation set ride on the command. Live settings
    // apply now, before the policy checks, so a changed policy governs this
    // command too. Launch settings wait until the launch itself, and the
    // restore unit (key, save policy, checks) waits until the command has
    // passed every gate: a command that is denied or needs confirmation leaves
    // the browser and these settings alone.
    let launches = command_launches_browser(cmd);
    let mut launch_patch: Option<Patch> = None;
    let mut settings_patch: Option<Patch> = None;
    let wire_patch = match Patch::from_wire(cmd.get("settings")) {
        Ok(patch) => patch,
        Err(e) => return error_response(&id, &e.to_string()),
    };
    let (mut patch, restore_patch) = wire_patch.split_restore_unit();
    // The recording mode a close carries: the one setting a close acts on.
    let mut close_recording: Option<Patch> = None;
    // `confirm` and `deny` resolve an existing parked command; repeating
    // `--capture flow` on them must neither start capture on its own nor
    // overwrite `pending_confirmation` with `confirm`/`deny`. The parked
    // command keeps its own `capture` setting when `confirm` replays it.
    if matches!(action, "confirm" | "deny") {
        patch.remove(Key::Capture);
    }
    let mut settings_outcome = if action == "close" {
        // A close ends the session and acts on no setting it carries, apart
        // from the recording mode: the close itself decides what it discards or
        // saves. Taken here, before the wire patch is split for other actions,
        // and applied before passive recording is reconciled below.
        close_recording = close_recording_patch(&patch);
        SettingsOutcome::default()
    } else {
        if action == "launch" {
            let engine = cmd
                .get("engine")
                .and_then(Value::as_str)
                .or_else(|| patch.value(Key::Engine).and_then(Value::as_str));
            let envelope = match launch_envelope_patch(cmd, engine) {
                Ok(envelope) => envelope,
                Err(e) => return error_response(&id, &e),
            };
            patch = patch.with_envelope(&envelope);
        }
        if let Err(e) = check_capture_setting(&patch) {
            return error_response(&id, &e);
        }
        if let Err(e) = check_storage_state_setting(state, &patch) {
            return error_response(&id, &e);
        }
        let outcome = match Box::pin(apply_settings_patch(
            state,
            &patch,
            SettingsPass::BeforeGates,
        ))
        .await
        {
            Ok(outcome) => outcome,
            Err(e) => return error_response(&id, &e),
        };
        if launches {
            if let Err(e) = adjust_ca_patch(state, &mut patch) {
                return error_response(&id, &e);
            }
            launch_patch = Some(patch.clone());
        }
        settings_patch = Some(patch);
        outcome
    };
    // A new restore key replaces the running browser.
    let restore_plan = state.settings.plan(&restore_patch);
    let restore_replaces_browser = restore_plan.relaunch && has_active_browser_session(state);
    // Read from the patch: a no-navigate command never plans the launch.
    let no_navigate_key_switch = auth_login_no_navigate && restore_plan.relaunch;
    // The settings the browser will be launched with, when the patch changes them.
    let launch_plan = launch_patch
        .as_ref()
        .map(|patch| {
            state
                .settings
                .plan_live(patch, state.protocol() == Some(Protocol::Bidi))
        })
        .filter(|plan| plan.relaunch);
    let skip_launch = skip_launch_action(action);
    let needs_launch = if !skip_launch && !auth_login_no_navigate {
        // Check if existing connection is stale and needs re-launch.
        // This must happen before policy evaluation so plugin capability
        // actions are gated when recovery relaunches would invoke plugins.
        if launch_plan.is_some() || restore_replaces_browser {
            true
        } else {
            match state.protocol() {
                Some(Protocol::Bidi) => {
                    state.bidi.as_mut().is_some_and(|ff| ff.has_exited())
                        || webdriver_capabilities_changed(state, cmd)
                }
                Some(Protocol::Cdp) => {
                    let mgr = state
                        .browser
                        .as_mut()
                        .expect("CDP protocol requires a browser");
                    mgr.has_process_exited() || !mgr.is_connection_ready().await
                }
                Some(Protocol::WebDriver) => {
                    let dead = state
                        .webdriver
                        .as_mut()
                        .is_none_or(|webdriver| webdriver.has_exited());
                    dead || webdriver_capabilities_changed(state, cmd)
                }
                None => true,
            }
        }
    } else {
        false
    };
    let mut lifecycle_reused = false;
    let mut lifecycle_launched = false;
    let mut lifecycle_relaunched_browser = false;
    // The flow is read once per command: policy, confirmation and the run all
    // see the same file.
    let mut run_flow = match load_run_flow(cmd, action, state) {
        Ok(flow) => flow,
        Err(e) => return error_response(&id, &e),
    };
    // A launch that changes where the session connects no longer resumes the
    // browser it was attached to, so that attachment does not decide its policy.
    let switches_connection = launch_plan.as_ref().is_some_and(|plan| {
        plan.changes.iter().any(|change| {
            matches!(
                change.key,
                Key::Cdp | Key::AutoConnect | Key::Provider | Key::CdpHeaders
            )
        })
    });
    let effective_settings = launch_plan
        .as_ref()
        .map_or(&state.settings, |plan| &plan.next);
    let target_protocol = if needs_launch || state.protocol().is_none() {
        if effective_settings.engine().as_deref() == Some("firefox") {
            Some(Protocol::Bidi)
        } else if matches!(effective_settings.connection(), Connection::Provider(ref name) if name.eq_ignore_ascii_case("ios") || LocalDriver::from_provider(&name.to_lowercase()).is_some())
        {
            Some(Protocol::WebDriver)
        } else {
            Some(Protocol::Cdp)
        }
    } else {
        state.protocol()
    };
    let mut policy_actions = policy_actions_for_command(
        cmd,
        action,
        needs_launch,
        state
            .attached_target
            .as_ref()
            .filter(|_| !switches_connection),
        run_flow.as_deref(),
        effective_settings,
        target_protocol,
    );
    // Enabling flow capture starts a HAR recording, so the network policy and
    // confirmation gates cover it before any settings or the command run —
    // including when a launch inherits capture staged by an earlier
    // browserless command under a now-stricter policy.
    let will_start_staged_capture = (action == "launch" || (!skip_launch && needs_launch))
        && effective_settings.captures_flow();
    let enabling_capture = !state.flow.active()
        && (settings_patch
            .as_ref()
            .is_some_and(patch_enables_flow_capture)
            || will_start_staged_capture);
    if enabling_capture && !policy_actions.iter().any(|action| action == "har_start") {
        policy_actions.push("har_start".to_string());
    }
    if action == "launch" || (!skip_launch && needs_launch) {
        if let Some(("provider", value)) = settings_launch_target(effective_settings) {
            if let Some(provider) = value.as_str() {
                let plugins = plugins_from_command_or_env(cmd);
                let mut provider_actions = Vec::new();
                append_browser_provider_policy_action_for(
                    &mut provider_actions,
                    provider,
                    &plugins,
                );
                for policy_action in provider_actions {
                    if !policy_actions.contains(&policy_action) {
                        policy_actions.push(policy_action);
                    }
                }
            }
        }
    }

    // Hot-reload and check action policy
    if let Some(ref mut policy) = state.policy {
        policy.reload();
        let mut confirmation_required: Option<String> = None;
        for policy_action in &policy_actions {
            match policy.check(policy_action) {
                PolicyResult::Allow => {}
                PolicyResult::Deny(reason) => {
                    let mut resp = error_response(
                        &id,
                        &format!("Action '{}' denied by policy: {}", policy_action, reason),
                    );
                    attach_settings_outcome(&mut resp, &settings_outcome);
                    return resp;
                }
                PolicyResult::RequiresConfirmation => {
                    if !state.confirmed_policy_actions.contains(policy_action)
                        && confirmation_required.is_none()
                    {
                        confirmation_required = Some(policy_action.to_string());
                    }
                }
            }
        }
        if let Some(policy_action) = confirmation_required {
            state.pending_confirmation = Some(PendingConfirmation {
                action: policy_action.clone(),
                cmd: parked_confirmation_cmd(cmd),
                approved_actions: state.confirmed_policy_actions.iter().cloned().collect(),
                flow: run_flow.clone(),
            });
            let mut resp = json!({
                "id": id,
                "success": true,
                "data": {
                    "confirmation_required": true,
                    "confirmation_id": id,
                    "action": policy_action
                },
            });
            attach_settings_outcome(&mut resp, &settings_outcome);
            return resp;
        }
    }

    // Check AGENT_BROWSER_CONFIRM_ACTIONS (category-based, independent of
    // policy file). A `confirm`/`deny` command never asks for confirmation
    // for itself, but a side effect it carries, such as the HAR recording that
    // capture turns on, still goes through the categories.
    if let Some(ref ca) = state.confirm_actions {
        for policy_action in &policy_actions {
            if (action == "confirm" || action == "deny") && policy_action == action {
                continue;
            }
            if state.confirmed_policy_actions.contains(policy_action) {
                continue;
            }
            if ca.requires_confirmation(policy_action) {
                state.pending_confirmation = Some(PendingConfirmation {
                    action: policy_action.to_string(),
                    cmd: parked_confirmation_cmd(cmd),
                    approved_actions: state.confirmed_policy_actions.iter().cloned().collect(),
                    flow: run_flow.clone(),
                });
                let mut resp = json!({
                    "id": id,
                    "success": true,
                    "data": {
                        "confirmation_required": true,
                        "confirmation_id": id,
                        "action": policy_action,
                    },
                });
                attach_settings_outcome(&mut resp, &settings_outcome);
                return resp;
            }
        }
    }

    // A write `--allow-write` does not cover needs an explicit confirmation,
    // whatever the policy file and --confirm-actions say.
    if let Some(mut resp) =
        park_unconfirmed_flow_write(&id, cmd, action, run_flow.as_deref(), state)
    {
        attach_settings_outcome(&mut resp, &settings_outcome);
        return resp;
    }

    if let Some(protocol) = target_protocol {
        if let Some(error) = command_spec::unsupported_error(action, protocol) {
            let mut resp = error_response(&id, &error);
            attach_settings_outcome(&mut resp, &settings_outcome);
            return resp;
        }
    }

    // Enabling capture starts a HAR recording. A user's recording owns the
    // recorder, so refuse before the restore unit or a relaunch closes the
    // running browser: nothing may be torn down for a capture that cannot start.
    if !state.flow.active()
        && state.har_recording
        && settings_patch
            .as_ref()
            .is_some_and(patch_enables_flow_capture)
    {
        let mut resp = error_response(&id, HAR_IN_USE_ERROR);
        attach_settings_outcome(&mut resp, &settings_outcome);
        return resp;
    }

    if cmd.get("locator").is_some_and(|v| !v.is_null())
        && !super::flow::LOCATOR_ACTIONS.contains(&action)
    {
        let mut resp = error_response(
            &id,
            &format!("`{action}` does not accept a semantic locator"),
        );
        attach_settings_outcome(&mut resp, &settings_outcome);
        return resp;
    }

    let must_prepare = launches
        && (needs_launch
            || launch_plan.is_some()
            || restore_plan.relaunch
            || !has_active_browser_session(state));
    let (mut prepared, resolved_engine) = if must_prepare {
        match launch_patch.as_ref() {
            Some(patch) => match Box::pin(prepare_transition(state, patch, cmd)).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    let message = if action == "launch" {
                        error
                    } else {
                        let next = state.settings.plan(patch).next;
                        let context =
                            auto_launch_error_context(&next.connection(), next.engine().as_deref());
                        error_code::wrap_preserving_code(context, error)
                    };
                    let mut resp = error_response(&id, &message);
                    attach_settings_outcome(&mut resp, &settings_outcome);
                    return resp;
                }
            },
            None => (None, None),
        }
    } else {
        (None, None)
    };
    if needs_launch && resolved_engine == Some(Engine::Bidi) {
        if let Some(error) = command_spec::unsupported_error(action, Protocol::Bidi) {
            close_prepared(prepared.take()).await;
            let mut resp = error_response(&id, &error);
            attach_settings_outcome(&mut resp, &settings_outcome);
            return resp;
        }
    }

    if no_navigate_key_switch {
        close_prepared(prepared.take()).await;
        let mut resp = error_response(
            &id,
            "auth login --no-navigate cannot switch restore sessions; select the session containing the active login page",
        );
        attach_settings_outcome(&mut resp, &settings_outcome);
        return resp;
    }

    // Past every gate: the restore unit takes effect for any command, whether
    // or not it launches. Only a command that launches (or attaches) can
    // replace the browser a session attached to, so only it answers to the
    // attach record; a `close` ends the session and launches nothing (#2857).
    // A launch that also names where it connects answers with that target,
    // which the restore unit alone does not carry.
    let attach_gate = if !launches {
        AttachGate::Skipped
    } else {
        match launch_patch.as_ref() {
            Some(patch) => AttachGate::Requested(patch),
            None => AttachGate::Enforce,
        }
    };
    let restore_applied =
        match Box::pin(apply_restore_unit(state, &restore_patch, attach_gate)).await {
            Ok(applied) => applied,
            Err(e) => {
                close_prepared(prepared.take()).await;
                let mut resp = error_response(&id, &e);
                attach_settings_outcome(&mut resp, &settings_outcome);
                return resp;
            }
        };
    settings_outcome
        .changes
        .extend(restore_applied.changes.iter().cloned());

    if let Some(patch) = settings_patch.as_ref() {
        if !needs_launch && action != "launch" && !(launches && launch_plan.is_some()) {
            match Box::pin(apply_settings_patch(state, patch, SettingsPass::InPlace)).await {
                Ok(outcome) => settings_outcome.absorb_in_place(outcome),
                Err(e) => {
                    close_prepared(prepared.take()).await;
                    let mut resp = error_response(&id, &e);
                    attach_settings_outcome(&mut resp, &settings_outcome);
                    return resp;
                }
            }
        }
    }

    let mut new_tab = None;
    if !skip_launch {
        if needs_launch {
            lifecycle_relaunched_browser |= restore_applied.relaunched_browser;
            if let Some(patch) = launch_patch.as_ref() {
                match Box::pin(apply_settings_patch_with_engine(
                    state,
                    patch,
                    SettingsPass::Launch,
                    resolved_engine,
                    AttachGate::Enforce,
                    true,
                ))
                .await
                {
                    Ok(outcome) => settings_outcome.absorb(outcome),
                    Err(e) => {
                        let cleanup = Box::pin(rollback_restore_unit(
                            state,
                            &restore_applied,
                            &mut settings_outcome,
                        ))
                        .await;
                        close_prepared(prepared.take()).await;
                        let mut resp = error_response(&id, &with_rollback_error(&e, cleanup));
                        attach_settings_outcome(&mut resp, &settings_outcome);
                        return resp;
                    }
                }
            }
            lifecycle_relaunched_browser |= settings_outcome.relaunched_browser;
            lifecycle_relaunched_browser |= has_active_browser_session(state);
            if has_active_browser_session(state) {
                let _ = Box::pin(auto_save_restore_state(state)).await;
            }
            let strict_state = launch_patch
                .as_ref()
                .is_some_and(|patch| patch.value(Key::StorageState).is_some());
            let launched = Box::pin(auto_launch_with(
                state,
                plugins_from_command_or_env(cmd),
                cmd,
                strict_state,
                prepared.take(),
            ))
            .await;
            let launched = match launched {
                Ok(outcome) => {
                    new_tab = outcome.new_tab;
                    Box::pin(reconcile_flow_capture(state)).await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = launched {
                let connection = state.settings.connection();
                let context =
                    auto_launch_error_context(&connection, state.settings.engine().as_deref());
                let e = Box::pin(rollback_launch(
                    state,
                    &restore_applied,
                    &mut settings_outcome,
                    &e,
                ))
                .await;
                // An attached session's error carries the code the caller
                // matches on, so it is reported as is.
                let message = if e.starts_with(attach_record::ATTACH_REQUIRED_PREFIX) {
                    e
                } else {
                    error_code::wrap_preserving_code(context, e)
                };
                let mut resp = error_response(&id, &message);
                attach_settings_outcome(&mut resp, &settings_outcome);
                return resp;
            }
            settle_awaited_settings(state, &mut settings_outcome);
            state.webmcp_enabled = state.settings.webmcp();
            lifecycle_launched = true;
        } else {
            lifecycle_reused = true;
        }

        if !auth_login_no_navigate {
            if let Some(ref mut mgr) = state.browser {
                if !mgr.has_controlled_page() {
                    // ensure_page itself skips creation for a pinned tab_gone
                    // session, so a closed sole tab stays tab_gone instead of
                    // silently recovering onto a fresh blank page. An
                    // observed-only list (another session's pinned tabs) does
                    // not count as a page to act on.
                    let _ = mgr.ensure_page().await;
                }
            }
        }
    }

    // The action is about to run, and any implicit launch, relaunch, or page
    // creation has finished.
    subscribe_observation_tap(cmd, state, observe_tap);

    if let Some(mgr) = state.browser.as_mut() {
        let session = &state.session_id;
        let unpinned = |target: &str| tab_binding::pinned_owner(target, session).is_none();
        mgr.thaw_active_tab(unpinned).await;
    }

    // A command that turns capture on runs its own step: the recorder began
    // nothing at the top, so begin it now, before the command dispatches, and
    // the command that enabled capture is recorded and its typed secrets are
    // tracked rather than lost.
    if state.flow.active() && state.flow.begun().is_none() {
        begin_flow_step(action, cmd, state).await;
    }

    // A command that hands the session a credential turns it into a browser
    // that holds the user's account. Passive recording stops there unless the
    // environment explicitly opts in, the same as a session that carries a
    // profile or restored state.
    note_credentials(action, cmd, state);

    // A close ends the session and takes no other setting a command carries,
    // but its recording mode decides what the close itself discards or saves.
    // It lands here, once every gate has passed and before passive recording is
    // reconciled, so an explicit off drops the recording instead of saving it
    // under the mode the session started with, and `read` governs the flow the
    // close writes. Both setting and resetting the mode travel this way.
    if action == "close" {
        if let Some(recording) = close_recording.take() {
            let applied = apply_settings_patch(state, &recording, SettingsPass::InPlace);
            match Box::pin(applied).await {
                Ok(outcome) => settings_outcome.absorb_in_place(outcome),
                Err(e) => {
                    let mut resp = error_response(&id, &e);
                    attach_settings_outcome(&mut resp, &settings_outcome);
                    return resp;
                }
            }
        }
    }

    // Passive recording starts here too, once every gate of the command has
    // passed, so a refused command is never recorded and no policy or
    // confirmation is bypassed to read the traffic a flow is built from.
    if !state.flow.active() && reconcile_passive_flow(state) && state.flow.begun().is_none() {
        if action == "navigate" {
            state.passive_page = cmd.get("url").and_then(Value::as_str).map(String::from);
        }
        // A step that writes a field a selector names is read before it runs:
        // that read follows the selector into a frame and needs no focus, so a
        // password field there is recognized as one and the flow fails closed.
        // A step that writes whatever has focus keeps its read after the step,
        // which fails closed when it cannot tell.
        let traits = if passive_reads_selector_field(action) {
            flow_field_traits(action, cmd, state).await
        } else {
            None
        };
        state.flow.begin(
            action,
            cmd,
            &state.ref_map,
            None,
            traits.as_ref(),
            state.mouse_state.modifiers,
        );
    }

    let firefox_routed = state.protocol() == Some(Protocol::Bidi)
        && !matches!(action, "launch" | "confirm" | "poppy_join")
        && (!skip_launch || bidi::actions::handles(action));
    let webdriver_routed =
        state.protocol() == Some(Protocol::WebDriver) && command_spec::webdriver_dispatched(action);

    if let Some(protocol) = state.protocol() {
        if let Some(error) = command_spec::unsupported_error(action, protocol) {
            let mut resp = error_response(&id, &error);
            attach_settings_outcome(&mut resp, &settings_outcome);
            return resp;
        }
    }

    if !firefox_routed {
        if let Some(error) = dialog_block_error(action, cmd, state) {
            let mut resp = error_response(&id, &error);
            attach_settings_outcome(&mut resp, &settings_outcome);
            return resp;
        }
    }

    let mut located: Option<(Value, String)> = None;
    if cmd.get("locator").is_some_and(|v| !v.is_null()) {
        match resolve_command_locator(cmd, state).await {
            Ok(Some((selector, temp_ref))) => {
                let mut owned = cmd.clone();
                owned["selector"] = json!(selector);
                if let Some(object) = owned.as_object_mut() {
                    object.remove("locator");
                }
                located = Some((owned, temp_ref));
            }
            Ok(None) => {}
            Err(error) => {
                let mut resp = error_response(&id, &error);
                attach_settings_outcome(&mut resp, &settings_outcome);
                return resp;
            }
        }
    }

    state.set_follow_opened_tabs(!state.pin_tab && should_follow_opened_tabs(action, cmd));

    let dispatch_cmd = located.as_ref().map(|(cmd, _)| cmd).unwrap_or(cmd);
    let mut result = match action {
        _ if webdriver_routed => {
            Box::pin(super::webdriver::actions::execute(
                action,
                dispatch_cmd,
                state,
            ))
            .await
        }
        _ if firefox_routed => {
            let before = state
                .bidi
                .as_ref()
                .map(|ff| ff.contexts.active_tab().to_string());
            let result = Box::pin(bidi::actions::execute(action, dispatch_cmd, state)).await;
            if state
                .bidi
                .as_ref()
                .map(|ff| ff.contexts.active_tab().to_string())
                != before
            {
                state.update_stream_client().await;
            }
            if action == "tab_close" {
                state.reconcile_pending_release().await;
            }
            result
        }
        "launch" => {
            let applied = match launch_patch.as_ref() {
                Some(patch) => Box::pin(apply_settings_patch_with_engine(
                    state,
                    patch,
                    SettingsPass::Launch,
                    resolved_engine,
                    AttachGate::Enforce,
                    needs_launch,
                ))
                .await
                .map(|outcome| settings_outcome.absorb(outcome)),
                None => Ok(()),
            };
            lifecycle_relaunched_browser |=
                restore_applied.relaunched_browser || settings_outcome.relaunched_browser;
            let result = match applied {
                Ok(()) => {
                    Box::pin(handle_launch_prepared(
                        dispatch_cmd,
                        state,
                        LaunchRequest::Planned {
                            prepared: prepared.take(),
                            relaunched: lifecycle_relaunched_browser,
                        },
                    ))
                    .await
                }
                Err(e) => {
                    close_prepared(prepared.take()).await;
                    Err(e)
                }
            };
            match result {
                Ok(data) => {
                    settle_awaited_settings(state, &mut settings_outcome);
                    state.webmcp_enabled = state.settings.webmcp();
                    Ok(data)
                }
                Err(e) => Err(Box::pin(rollback_launch(
                    state,
                    &restore_applied,
                    &mut settings_outcome,
                    &e,
                ))
                .await),
            }
        }
        _ => dispatch_cdp_action(action, dispatch_cmd, state, run_flow.take(), new_tab).await,
    };
    if let Some((_, temp_ref)) = located {
        if action != "snapshot" || result.is_err() {
            state.ref_map.remove(&temp_ref);
        }
    }

    Box::pin(super::scroll_settle::after_input(state, action, &result)).await;

    if result.is_ok() && should_validate_restore_after_action(action) {
        validate_restore_if_pending(state).await;
    }

    // `tab close` sends a browser-level `Target.closeTarget`, and only probes
    // the successor when the closed tab owned the active slot. Its success,
    // error, or timeout says nothing about the renderer of a tab it did not
    // touch, so it must neither clear a strike nor take one.
    let probes_active_renderer = action != "tab_close";
    let mut wedge = None;
    if result.is_ok() && probes_active_renderer {
        if let Some(mgr) = state.browser.as_mut() {
            mgr.clear_wedge_suspect_if_responsive().await;
        }
    }
    if let Err(ref e) = result {
        if probes_active_renderer && e.contains("CDP command timed out") {
            // A dialog opened by this command blocks the renderer like a
            // wedge does; its event is only seen once events are drained.
            let _ = state.drain_cdp_events_background().await;
            let dialog_session = state
                .pending_dialog
                .as_ref()
                .and_then(|d| d.session_id.clone());
            let may_replace = may_replace_wedged_tab(state);
            if let Some(mgr) = state.browser.as_mut() {
                wedge = mgr
                    .handle_command_timeout(dialog_session.as_deref(), may_replace)
                    .await;
            }
            if let Some(old_session_id) = wedge
                .as_ref()
                .filter(|w| w.replacement_target_id.is_some())
                .map(|w| w.session_id.clone())
            {
                if let Err(e) = adopt_replacement_tab(state, &old_session_id).await {
                    result = Err(e);
                    wedge = None;
                }
            }
        }
    }

    // Persist the session-to-tab binding (write-on-change) so a fresh daemon
    // re-attaches to this session's tab instead of adopting the browser's
    // most recently active one.
    let persist_error = if !skip_launch {
        maybe_persist_tab_binding(state)
    } else {
        None
    };

    let mut resp = match (result, &wedge) {
        (_, Some(report)) => {
            let mut resp = error_response(&id, &report.error_message());
            resp["data"] = report.data();
            resp
        }
        (Ok(data), None) => success_response(&id, data),
        (Err(e), None) if e.starts_with(super::poppy::ERROR_PREFIX) => {
            poppy_error_response(&id, &e)
        }
        (Err(e), None) => error_response(&id, &super::browser::to_ai_friendly_error(&e)),
    };
    attach_tab_gone_data(&mut resp, state);
    if let Some(data) = state.error_data.take() {
        if resp.get("success").and_then(Value::as_bool) == Some(false) && resp.get("data").is_none()
        {
            resp["data"] = data;
        }
    }
    attach_flow_stop(&mut resp, state);
    attach_action_warning(&mut resp, state);
    if resp.get("success").and_then(Value::as_bool) == Some(false) {
        attach_settings_outcome(&mut resp, &settings_outcome);
    }
    if let Some(report) = wedge {
        state.undelivered_wedge = Some((id.clone(), report));
    } else if let Some((_, report)) = state.undelivered_wedge.take() {
        // The wedged command's response never reached the client.
        append_warning(&mut resp, &report.error_message());
    }

    // A failed binding write is retried on the next command, but a pinned
    // session must know its isolation may not survive a daemon restart.
    if let Some(err) = persist_error {
        let hint = if state.pin_tab {
            " --pin-tab isolation may not survive a daemon restart until the binding persists."
        } else {
            ""
        };
        append_warning(
            &mut resp,
            &format!(
                "Failed to persist the session tab binding: {}.{}",
                err, hint
            ),
        );
    }
    inject_lifecycle(
        &mut resp,
        state,
        lifecycle_reused,
        lifecycle_launched,
        lifecycle_relaunched_browser,
    );
    attach_settings_outcome(&mut resp, &settings_outcome);
    attach_failed_lifecycle(&mut resp, lifecycle_launched, lifecycle_relaunched_browser);

    // Re-drain so a dialog opened by THIS command is reflected in the warning
    // below; events are otherwise only drained at the start of a command.
    if let Err(e) = state.drain_cdp_events_background().await {
        resp = error_response(&id, &super::browser::to_ai_friendly_error(&e));
        attach_tab_gone_data(&mut resp, state);
        inject_lifecycle(
            &mut resp,
            state,
            lifecycle_reused,
            lifecycle_launched,
            lifecycle_relaunched_browser,
        );
        attach_settings_outcome(&mut resp, &settings_outcome);
        attach_failed_lifecycle(&mut resp, lifecycle_launched, lifecycle_relaunched_browser);
    }
    attach_webmcp_availability(&mut resp, action, state).await;
    attach_flow_availability(&mut resp, action, state).await;

    // Auto-report pending JavaScript dialog so agents know why commands may hang
    if action != "dialog" {
        if let Some(ref dialog) = state.pending_dialog {
            append_warning(
                &mut resp,
                &format!(
                    "A JavaScript {} dialog is blocking the page: \"{}\" — use `dialog accept` or `dialog dismiss` to resolve it",
                    dialog.dialog_type, dialog.message
                ),
            );
        }
    }

    if let Some(ref server) = state.stream_server {
        let duration_ms = cmd_start.elapsed().as_millis() as u64;
        let success = resp
            .get("status")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s == "success");
        let data = resp.get("data").cloned().unwrap_or(Value::Null);
        server.broadcast_result(&id, action, success, &data, duration_ms);

        if let Some(ref mgr) = state.browser {
            let tabs = mgr.tab_list();
            let session_id = mgr.active_session_id().ok().map(|s| s.to_string());
            server
                .bind_cdp_session_and_broadcast_tabs(session_id, &tabs)
                .await;
        }
    }
    state.notify_bidi_tabs();

    resp
}

/// The label a failed implicit launch reports, named for the browser it tried to reach.
fn auto_launch_error_context(connection: &Connection, engine: Option<&str>) -> &'static str {
    match connection {
        Connection::Cdp(_) if engine == Some("firefox") => "Firefox attach failed",
        Connection::Cdp(_) => "CDP connection failed",
        _ => "Auto-launch failed",
    }
}

// ---------------------------------------------------------------------------
// Session-to-tab binding
// ---------------------------------------------------------------------------

/// Persist the session's tab binding when it changed. Called after every
/// browser-touching command; skipped while the bound tab is gone so the
/// stale binding (needed to re-derive the tab_gone state after a daemon
/// restart) is not overwritten by the fallback tab.
///
/// Returns the write error, if any. `last_persisted_binding` is only updated
/// after a successful durable write, so a transient failure is retried on
/// the next command instead of being silently treated as persisted (which
/// would let a daemon restart drop the binding and, for a pinned session,
/// the strict isolation boundary with it).
fn maybe_persist_tab_binding(state: &mut DaemonState) -> Option<String> {
    let mgr = state.browser.as_ref()?;
    let (target_id, url) = mgr.binding_snapshot()?;
    let binding = tab_binding::TabBinding {
        target_id,
        url: tab_binding::sanitize_url(&url),
        pinned: state.pin_tab,
    };
    if state.last_persisted_binding.as_ref() == Some(&binding) {
        return None;
    }
    match tab_binding::save(&state.session_id, &binding) {
        Ok(()) => {
            state.last_persisted_binding = Some(binding);
            None
        }
        Err(e) => Some(e),
    }
}

/// Re-apply this session's persisted tab binding after attaching to a
/// browser over CDP, instead of keeping the default selection (the first
/// target returned by `Target.getTargets`, i.e. the browser's most recently
/// active tab, which in a shared browser is usually another session's tab).
///
/// Only a first `tab_new` can consume the tab created for a new pin. Never
/// reuse a restored tab, even if it happens to be blank.
async fn apply_tab_binding_on_attach(
    state: &mut DaemonState,
    cmd: &Value,
) -> Result<Option<Value>, String> {
    let session = state.session_id.clone();
    // A corrupt or unreadable binding file is a recovery error, not a
    // first-time session: it may have carried pinned=true, and silently
    // starting fresh would drop the strict isolation boundary.
    let binding = tab_binding::load(&session).map_err(|e| {
        format!(
            "{} — delete the file to reset the session's tab binding \
             (re-run with --pin-tab afterwards if the session was pinned)",
            e
        )
    })?;
    if binding.as_ref().is_some_and(|b| b.pinned) {
        state.pin_tab = true;
        state.settings.set(Key::PinTab, Value::Bool(true));
    }
    let pin = state.pin_tab;
    let Some(mgr) = state.browser.as_mut() else {
        return Ok(None);
    };
    mgr.set_pin_tab(pin);
    let tab_new = cmd.get("action").and_then(Value::as_str) == Some("tab_new");
    let created = match binding {
        Some(b) => {
            let restored = mgr.restore_target_binding(&b.target_id, &b.url);
            if restored && !tab_new {
                // A restored tab needs its domains enabled before use, but
                // `tab new` never needs the previous renderer. Reviving it
                // could steal focus or fail if Memory Saver discarded it.
                mgr.revive_and_enable_active().await?;
            } else if !restored && !pin {
                // Keep a stale pin so a restart re-derives tab_gone. Only
                // legacy sessions can fall back to an unbound selection.
                tab_binding::clear(&session);
                state.last_persisted_binding = None;
                return select_unbound_tab(state).await;
            }
            None
        }
        None if pin => {
            let label = if tab_new {
                cmd.get("label").and_then(Value::as_str)
            } else {
                None
            };
            Some(mgr.tab_new(None, label).await?)
        }
        None => return select_unbound_tab(state).await,
    };
    if let Some(err) = maybe_persist_tab_binding(state).filter(|_| pin) {
        let error = format!(
            "cannot persist the pinned tab binding: {} — \
             --pin-tab requires a writable socket directory",
            err
        );
        let target = created
            .as_ref()
            .and_then(|tab| tab.get("targetId"))
            .and_then(Value::as_str);
        if let (Some(mgr), Some(target)) = (&state.browser, target) {
            if let Err(cleanup) = mgr.rollback_new_target(target).await {
                return Err(format!("{error}; {cleanup}"));
            }
        }
        return Err(error);
    }
    Ok(created.filter(|_| tab_new))
}

/// Run `apply_tab_binding_on_attach`, but tear the connection down on failure.
/// The attach paths set `state.browser` before calling this; without the
/// rollback a binding-recovery error would leave a live but un-recovered
/// browser, and the next command would skip the attach path and act on the
/// wrong tab.
async fn apply_tab_binding_on_attach_or_rollback(
    state: &mut DaemonState,
    cmd: &Value,
) -> Result<Option<Value>, String> {
    match apply_tab_binding_on_attach(state, cmd).await {
        Ok(v) => Ok(v),
        Err(e) => match rollback_failed_launch(state).await {
            Ok(()) => Err(e),
            Err(cleanup) => Err(format!("{e}; {cleanup}")),
        },
    }
}

// ---------------------------------------------------------------------------
// Auto-launch
// ---------------------------------------------------------------------------

/// Open a fresh tab so auto-connect navigations don't hijack the user's
/// existing tabs. Used when no persisted binding re-established a tab.
async fn select_unbound_tab(state: &mut DaemonState) -> Result<Option<Value>, String> {
    if !matches!(state.settings.connection(), Connection::AutoConnect) {
        return Ok(None);
    }
    let Some(ref mut mgr) = state.browser else {
        return Ok(None);
    };
    mgr.tab_new(None, None).await?;
    if !mgr.background {
        let _ = mgr.bring_to_front().await;
    }
    // Best effort: a failed write is retried after the next command.
    let _ = maybe_persist_tab_binding(state);
    Ok(None)
}

async fn current_allowed_domains(state: &DaemonState) -> Vec<String> {
    state
        .domain_filter
        .read()
        .await
        .as_ref()
        .map(|filter| filter.allowed_domains.clone())
        .unwrap_or_default()
}

fn network_control_session_ids_from_pages(
    pages: &[super::browser::PageInfo],
    active_session_id: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut session_ids: Vec<String> = Vec::new();
    for page in pages {
        if !session_ids.iter().any(|sid| sid == &page.session_id) {
            session_ids.push(page.session_id.clone());
        }
    }

    if session_ids.is_empty() {
        let active = active_session_id.ok_or("No active page")?;
        session_ids.push(active.to_string());
    }

    Ok(session_ids)
}

fn network_control_session_ids(mgr: &BrowserManager) -> Result<Vec<String>, String> {
    let pages = mgr.pages_list();
    if pages.is_empty() {
        return Ok(vec![mgr.active_session_id()?.to_string()]);
    }
    // A page another live session pinned is only observed here: it has no CDP
    // session on this daemon's connection, so controls cannot be installed on
    // it without taking over the peer's tab.
    let controlled = mgr.controlled_pages();
    if controlled.is_empty() {
        return Ok(Vec::new());
    }
    network_control_session_ids_from_pages(&controlled, None)
}

fn should_blank_existing_url(url: &str, filter: &DomainFilter) -> bool {
    if url.is_empty() || url == "about:blank" {
        return false;
    }
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .host_str()
                .map(|hostname| !filter.is_allowed(hostname))
        })
        .unwrap_or(false)
}

fn network_controls_required(filter: Option<&DomainFilter>, handle_auth_requests: bool) -> bool {
    filter.is_some() || handle_auth_requests
}

fn should_defer_url_until_network_controls(
    filter: Option<&DomainFilter>,
    handle_auth_requests: bool,
    url: Option<&str>,
) -> Result<bool, String> {
    let Some(url) = url else {
        return Ok(false);
    };

    network::check_navigation_allowed(filter, url)?;
    Ok(filter.is_some() || handle_auth_requests)
}

struct AllowedDomainsLaunchSupport<'a> {
    /// A domain filter is installed.
    contained: bool,
    cdp_url: Option<&'a str>,
    cdp_port: Option<u64>,
    auto_connect: bool,
    profile: Option<&'a str>,
    provider_name: Option<&'a str>,
    args: &'a [String],
    restore_key: Option<&'a str>,
    storage_state: Option<&'a str>,
}

/// Why saved state is refused in a session attached to an existing browser
/// (#2988). That browser is not one agent-browser launched, and it usually holds
/// someone's real login, so replaying saved cookies into it silently swaps that
/// login for a different account.
const ATTACHED_SAVED_STATE_HINT: &str =
    "use a session without saved state for the attached browser, or let agent-browser launch the browser";

/// The flag that names the attach a launch performs, or `None` when
/// agent-browser launches the browser itself.
fn attach_flag(support: &AllowedDomainsLaunchSupport<'_>) -> Option<&'static str> {
    if support.auto_connect {
        Some("--auto-connect")
    } else if support.cdp_url.is_some() || support.cdp_port.is_some() {
        Some("--cdp")
    } else {
        None
    }
}

/// Refuses a restore key or a state file for a browser the launch attaches to
/// with `--cdp` or `--auto-connect`, before anything is replayed into it.
///
/// The restore key stays on the session once it is set, so an attach command
/// that never mentions `--session-name` would otherwise auto-restore into the
/// attached browser and replace its login. Save and restore in a browser
/// agent-browser launched stay as they are, and providers keep their own
/// handling of `--state`.
fn ensure_attached_browser_keeps_its_state(
    attach: Option<&'static str>,
    restore_key: Option<&str>,
    storage_state: Option<&str>,
) -> Result<(), String> {
    let Some(attach) = attach else {
        return Ok(());
    };

    if restore_key.is_some_and(|key| !key.trim().is_empty()) {
        return Err(format!(
            "{} is not supported with a restore key (--session-name/--restore) because loading saved state into a browser agent-browser attached to replaces its login; {}",
            attach, ATTACHED_SAVED_STATE_HINT
        ));
    }

    if storage_state.is_some_and(|path| !path.trim().is_empty()) {
        return Err(format!(
            "{} is not supported with --state because loading saved state into a browser agent-browser attached to replaces its login; {}",
            attach, ATTACHED_SAVED_STATE_HINT
        ));
    }

    Ok(())
}

/// Why `state load` is refused in a session attached to an existing browser
/// (#2988): the file replays cookies over that browser's own login.
const STATE_LOAD_ATTACHED_ERROR: &str =
    "state load is not supported in a session attached to a browser agent-browser did not launch because loading saved state replaces its login; use a session where agent-browser launched the browser";

pub(crate) fn ensure_state_load_target_is_owned(state: &DaemonState) -> Result<(), String> {
    // BiDi dispatch calls the same guard from `bidi::storage::state_load`, so an
    // attached Firefox keeps its login like an attached Chrome does.
    let attached = match state.browser.as_ref() {
        Some(mgr) => !mgr.owns_browser(),
        None => state.bidi.as_ref().is_some_and(BidiSession::is_attached),
    };
    if attached {
        return Err(STATE_LOAD_ATTACHED_ERROR.to_string());
    }
    Ok(())
}

fn ensure_allowed_domains_supported_for_launch(
    support: AllowedDomainsLaunchSupport<'_>,
) -> Result<(), String> {
    // Saved state stays out of an attached browser whether or not a domain
    // filter is installed, so this comes before the `contained` early return.
    // Every launch and attach path runs this preflight.
    ensure_attached_browser_keeps_its_state(
        attach_flag(&support),
        support.restore_key,
        support.storage_state,
    )?;

    if !support.contained {
        return Ok(());
    }

    if support
        .restore_key
        .is_some_and(|key| !key.trim().is_empty())
    {
        return Err(
            "--allowed-domains is not supported with --restore because saved state can replay origins before agent-browser can verify they are in the allowlist"
                .to_string(),
        );
    }

    if support
        .storage_state
        .is_some_and(|path| !path.trim().is_empty())
    {
        return Err(
            "--allowed-domains is not supported with --state/storageState because loading state replays saved origins"
                .to_string(),
        );
    }

    if support.cdp_url.is_some() || support.cdp_port.is_some() {
        return Err(
            "--allowed-domains is not supported with --cdp because WebRTC containment cannot be installed before existing page scripts run"
                .to_string(),
        );
    }

    if support.auto_connect {
        return Err(
            "--allowed-domains is not supported with --auto-connect because WebRTC containment cannot be installed before existing page scripts run"
                .to_string(),
        );
    }

    if support.profile.is_some() {
        return Err(
            "--allowed-domains is not supported with --profile because Chrome may restore existing pages before network containment is installed"
                .to_string(),
        );
    }

    if let Some(provider) = support.provider_name {
        match provider.to_lowercase().as_str() {
            "ios" => {
                return Err(
                    "--allowed-domains is not supported with the iOS provider because WebRTC containment cannot be enforced"
                        .to_string(),
                );
            }
            p => {
                if let Some(local) = LocalDriver::from_provider(p) {
                    return Err(format!(
                        "--allowed-domains is not supported with the {} provider because WebRTC containment cannot be enforced",
                        local.label()
                    ));
                }
            }
        }
    }

    if let Some(arg) = allowed_domains_disallowed_chrome_arg(support.args) {
        return Err(format!(
            "--allowed-domains is not supported with --args containing {} because Chrome may restore or open pages before network containment is installed",
            arg
        ));
    }

    Ok(())
}

fn direct_page_allowed_domains_error() -> String {
    "--allowed-domains is not supported with direct-page browser providers because worker and popup containment require browser-level Target auto-attach"
        .to_string()
}

pub(super) async fn ensure_state_replay_supported_by_active_domain_filter(
    state: &DaemonState,
    source: &str,
) -> Result<(), String> {
    let filter = state.domain_filter.read().await;
    if filter.is_some() {
        return Err(format!(
            "--allowed-domains is not supported with {} because loading state replays saved origins",
            source
        ));
    }
    Ok(())
}

/// The filter the stored allowlist describes; no list, or a legacy empty one,
/// is no filter.
fn filter_from_settings(settings: &Running) -> Option<DomainFilter> {
    settings
        .security()
        .allowed_domains
        .filter(|domains| !domains.is_empty())
        .map(|domains| DomainFilter::new(&domains.join(",")))
}

async fn restore_domain_filter(state: &mut DaemonState, filter: &Option<DomainFilter>) {
    let mut current = state.domain_filter.write().await;
    *current = filter.clone();
}

fn chrome_switch_name(arg: &str) -> Option<&str> {
    let trimmed = arg.trim();
    trimmed
        .strip_prefix("--")
        .or_else(|| trimmed.strip_prefix('/'))
        .or_else(|| trimmed.strip_prefix('-'))
        .and_then(|switch| switch.split(['=', ' ']).next())
        .filter(|name| !name.is_empty() && !name.contains(['/', '\\']))
}

fn is_startup_url_arg(arg: &str) -> bool {
    let trimmed = arg.trim().to_ascii_lowercase();
    trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("file://")
}

fn is_positional_chrome_arg(arg: &str) -> bool {
    !arg.trim().is_empty() && chrome_switch_name(arg).is_none()
}

/// Raw Chrome args can select an existing profile or open startup pages before
/// CDP interception and init scripts are installed.
fn allowed_domains_disallowed_chrome_arg(args: &[String]) -> Option<&'static str> {
    for arg in args {
        if is_startup_url_arg(arg) {
            return Some("a startup URL");
        }
        if is_positional_chrome_arg(arg) {
            return Some("a startup URL or path");
        }
        let Some(name) = chrome_switch_name(arg) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "user-data-dir" => return Some("--user-data-dir"),
            "profile-directory" => return Some("--profile-directory"),
            "restore-last-session" => return Some("--restore-last-session"),
            "restore-session" => return Some("--restore-session"),
            "app" => return Some("--app"),
            "app-id" => return Some("--app-id"),
            "app-launch-url-for-shortcuts-menu-item" => {
                return Some("--app-launch-url-for-shortcuts-menu-item")
            }
            "load-and-launch-app" => return Some("--load-and-launch-app"),
            _ => {}
        }
    }

    None
}

/// Upper bound for preparing an iframe, worker, or page session that the
/// event drain or auto-attach reported. Every command drains CDP events
/// first, so this setup runs on the command path: a session that neither
/// answers nor reports its detach would otherwise hold every queued command
/// for the 30 s CDP timeout of each command it sends.
const AUTO_ATTACHED_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `kind` and `id` name what is being prepared in the timeout error, e.g.
/// `"session"` and a session id, or `"target"` and a target id when the
/// session does not exist yet.
async fn bounded_auto_attached_setup(
    kind: &str,
    id: &str,
    setup: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    tokio::time::timeout(AUTO_ATTACHED_SETUP_TIMEOUT, setup)
        .await
        .unwrap_or_else(|_| Err(format!("Timed out preparing auto-attached {} {}", kind, id)))
}

/// What the background handler did with a session that auto-attach reported.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AutoAttachedSetup {
    /// Controls (if any) are installed and the target was resumed.
    Resumed,
    /// The target is the join tab, whose own attached session the join
    /// prepares, controls and resumes, so nothing is installed here.
    Skipped,
    /// The session detached during setup; its target is gone.
    Detached,
    /// Setup failed; the target stays paused so it cannot run uncontrolled.
    Failed,
    /// The join is being torn down, so the target stays paused and is never
    /// resumed.
    Held,
}

/// [`setup_auto_attached_session_with_offline`] for a target attached while the
/// session is online, so nothing offline-specific has to be replayed.
pub(super) async fn setup_auto_attached_session(
    client: &CdpClient,
    sid: &str,
    target_info: Option<&TargetInfo>,
    waiting_for_debugger: bool,
    domain_filter: Option<&DomainFilter>,
    has_proxy_creds: bool,
    poppy_guard: Option<&super::poppy::JoinGuard>,
) -> AutoAttachedSetup {
    setup_auto_attached_session_with_offline(
        client,
        sid,
        target_info,
        waiting_for_debugger,
        domain_filter,
        has_proxy_creds,
        poppy_guard,
        false,
    )
    .await
}

/// Installs network controls on a session that browser-level auto-attach
/// reported, then resumes it. This runs in the background handler that also
/// answers `Fetch.requestPaused` for the page, so a dead child session must
/// not stall it.
///
/// `offline` replays this session's offline state on the new target: a tab
/// opened while offline must not resume with working downloads (#2882).
#[allow(clippy::too_many_arguments)]
pub(super) async fn setup_auto_attached_session_with_offline(
    client: &CdpClient,
    sid: &str,
    target_info: Option<&TargetInfo>,
    waiting_for_debugger: bool,
    domain_filter: Option<&DomainFilter>,
    has_proxy_creds: bool,
    poppy_guard: Option<&super::poppy::JoinGuard>,
    offline: bool,
) -> AutoAttachedSetup {
    // The join tab is attached explicitly, and that session already carries
    // every control. A second auto-attach session for the same target must not
    // install them again: a duplicate Fetch interception on one request stops
    // Chrome from raising the proxy auth challenge.
    if poppy_guard.is_some_and(|guard| is_join_tab(guard, target_info)) {
        // The join controls and navigates this tab through its own canonical
        // session, so this one installs nothing. The tab has to be resumed here
        // because Chrome applies the `waitForDebuggerOnStart` pause to the
        // session that observed the attach, and it is still `about:blank`, so it
        // cannot request anything before the join navigates it under the guard.
        if waiting_for_debugger {
            let _ = client
                .send_command_no_params("Runtime.runIfWaitingForDebugger", Some(sid))
                .await;
        }
        return AutoAttachedSetup::Skipped;
    }
    let target_needs_controls = target_info.is_some_and(target_supports_network_controls);
    // A join runs behind its own loopback proxy, so every session the guard
    // covers has to answer proxy auth challenges too.
    let has_proxy_creds = has_proxy_creds || poppy_guard.is_some();
    let controls_active =
        domain_filter.is_some() || has_proxy_creds || poppy_guard.is_some() || offline;
    // Take the join gate before reading the phase and hold it through the
    // resume, so teardown either sees this setup finish or this setup sees the
    // teardown. A target that loses that race is never resumed.
    let mut gate = match poppy_guard {
        Some(guard) => Some(guard.controls_gate().await),
        None => None,
    };
    let join_controls = match poppy_guard {
        Some(guard) => match guard.phase() {
            super::poppy::GuardPhase::Active => true,
            super::poppy::GuardPhase::TearingDown => return AutoAttachedSetup::Held,
            // The join ended while this target was attaching: it is an ordinary
            // one now, so only the normal controls apply.
            super::poppy::GuardPhase::Released => {
                gate = None;
                false
            }
        },
        None => false,
    };
    // A worker the unguarded landing page starts is part of the page the join
    // just finished: it stays paused, without failing the join, and resumes once
    // the join ends. Any other worker is still unguardable and fails the join.
    if join_controls
        && waiting_for_debugger
        && poppy_guard.is_some_and(|guard| guard.landing_unguarded())
        && target_info.is_some_and(|target| {
            target.target_type == "worker" || target.target_type == "shared_worker"
        })
    {
        if let (Some(guard), Some(target)) = (poppy_guard, target_info) {
            guard.defer_worker(sid, (*target).clone());
        }
        return AutoAttachedSetup::Held;
    }
    // A dedicated or shared worker (or an attachment with no target metadata)
    // cannot be held to the join's request rules the way a page or service
    // worker can, so while a join is running it stays paused and blocks the
    // join so Chrome is killed rather than resuming it later. Ignore already-
    // running browser extension workers (`waiting_for_debugger == false` and
    // `chrome-extension://`).
    if join_controls
        && (target_info.is_none()
            || target_info.is_some_and(|target| {
                target_is_worker_like(target)
                    && !target_supports_worker_fetch_controls(target)
                    && (waiting_for_debugger || !target.url.starts_with("chrome-extension://"))
            }))
    {
        if let Some(guard) = poppy_guard {
            guard.block(
                "The join page tried to start an unguarded background target during join"
                    .to_string(),
            );
        }
        return AutoAttachedSetup::Held;
    }
    let is_join_other_target =
        join_controls && target_info.is_some_and(|target| target.target_type == "other");
    let controls_result = match target_info {
        Some(target) if is_join_other_target => {
            // `<link rel="prerender">` (NoStatePrefetch) attaches as `type:
            // "other"` and does not answer `Network.enable` while paused, but
            // browser-process `Fetch.enable` succeeds immediately and lets the
            // Fetch loop fail any request it attempts before any socket opens.
            bounded_auto_attached_setup("session", sid, async {
                if let Some(guard) = poppy_guard {
                    guard.mark_blocked_other_session(sid, &target.target_id);
                }
                client
                    .send_command(
                        "Fetch.enable",
                        Some(json!({ "patterns": [{ "urlPattern": "*" }] })),
                        Some(sid),
                    )
                    .await?;
                Ok(())
            })
            .await
        }
        Some(target) if controls_active && target_needs_controls => {
            bounded_auto_attached_setup("session", sid, async {
                if join_controls && target_supports_worker_fetch_controls(target) {
                    // The worker controls enable Fetch without the Network
                    // domain, and without it the response-stage address check
                    // sees no address space and admits a rebound response. It
                    // has to be on before the first Fetch.enable.
                    client
                        .send_command_no_params("Network.enable", Some(sid))
                        .await?;
                }
                prepare_network_control_target_session(client, sid, target).await?;
                if target_is_worker_like(target) {
                    install_worker_network_controls_for_session(
                        client,
                        sid,
                        domain_filter,
                        has_proxy_creds,
                        target,
                    )
                    .await?;
                } else {
                    install_network_controls_for_session(
                        client,
                        sid,
                        domain_filter,
                        has_proxy_creds,
                        // A target paused before its first document takes the
                        // patch from the new document instead (#2715).
                        waiting_for_debugger,
                    )
                    .await?;
                }
                // A tab that opens while offline resumes into a browser that
                // still loads its downloads itself, so replay both the
                // emulation and the interception that fails them before it is
                // resumed (#2882).
                if offline && !target_is_worker_like(target) {
                    network::set_offline(client, sid, true).await?;
                    if domain_filter.is_none() && !has_proxy_creds {
                        client
                            .send_command(
                                "Fetch.enable",
                                Some(json!({ "patterns": [{ "urlPattern": "*" }] })),
                                Some(sid),
                            )
                            .await?;
                    }
                }
                if let Some(guard) = poppy_guard.filter(|_| join_controls) {
                    guard
                        .install_session_guard(client, sid, target_is_worker_like(target))
                        .await?;
                    if !target_is_worker_like(target)
                        || target_supports_worker_fetch_controls(target)
                    {
                        client
                            .send_command(
                                "Fetch.enable",
                                Some(super::poppy::fetch_enable_params(has_proxy_creds)),
                                Some(sid),
                            )
                            .await?;
                    }
                }
                Ok(())
            })
            .await
        }
        _ => Ok(()),
    };

    let outcome = match controls_result {
        Ok(()) => {
            let _ = client
                .send_command_no_wait("Runtime.runIfWaitingForDebugger", None, Some(sid))
                .await;
            AutoAttachedSetup::Resumed
        }
        Err(error) if is_session_detached_error(&error) => {
            log_detached_during_setup("auto-attached", &error);
            AutoAttachedSetup::Detached
        }
        Err(error) => {
            if is_join_other_target {
                if let Some(guard) = poppy_guard {
                    guard.block(
                        "Failed to guard a background prerender target during join".to_string(),
                    );
                }
            }
            eprintln!(
                "Failed to apply browser network controls to auto-attached target: {}",
                error
            );
            AutoAttachedSetup::Failed
        }
    };
    drop(gate);
    outcome
}

/// An auto-attached session that detached during setup took its target with
/// it, so there is nothing left to control or resume. Short-lived iframes do
/// this routinely; it is not worth a warning.
fn log_detached_during_setup(kind: &str, error: &str) {
    if env::var_os("AGENT_BROWSER_DEBUG").is_some() {
        let _ = writeln!(
            std::io::stderr(),
            "[cdp] {} session detached during setup: {}",
            kind,
            error
        );
    }
}

async fn prepare_auto_attached_session(client: &CdpClient, session_id: &str) -> Result<(), String> {
    client
        .send_command_no_params("Page.enable", Some(session_id))
        .await?;
    client
        .send_command_no_params("Runtime.enable", Some(session_id))
        .await?;
    client
        .send_command_no_params("Network.enable", Some(session_id))
        .await?;
    let _ = client
        .send_command(
            "Target.setAutoAttach",
            Some(json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": true,
                "flatten": true
            })),
            Some(session_id),
        )
        .await;
    Ok(())
}

/// Whether an auto-attached session belongs to the join tab itself. The join
/// tab is recognized by the browser context recorded before the tab existed,
/// and claimed once so two attaches cannot both act as its canonical session.
fn is_join_tab(guard: &super::poppy::JoinGuard, target_info: Option<&TargetInfo>) -> bool {
    let Some(target) = target_info else {
        return false;
    };
    if guard.is_main_target(&target.target_id) {
        return true;
    }
    target.target_type == "page"
        && target
            .browser_context_id
            .as_deref()
            .is_some_and(|context| guard.main_context_id().as_deref() == Some(context))
        && guard.claim_main_target(&target.target_id)
}

fn target_is_worker_like(target: &TargetInfo) -> bool {
    matches!(
        target.target_type.as_str(),
        "worker" | "service_worker" | "shared_worker"
    )
}

fn target_supports_worker_fetch_controls(target: &TargetInfo) -> bool {
    target.target_type == "service_worker"
}

fn target_supports_network_controls(target: &TargetInfo) -> bool {
    target.target_type == "iframe" || should_track_target(target) || target_is_worker_like(target)
}

async fn prepare_network_control_target_session(
    client: &CdpClient,
    session_id: &str,
    target: &TargetInfo,
) -> Result<(), String> {
    if target_is_worker_like(target) {
        Ok(())
    } else {
        prepare_auto_attached_session(client, session_id).await
    }
}

async fn install_network_controls_for_session(
    client: &CdpClient,
    session_id: &str,
    filter: Option<&DomainFilter>,
    handle_auth_requests: bool,
    paused_before_document: bool,
) -> Result<(), String> {
    if let Some(filter) = filter {
        network::install_domain_filter(
            client,
            session_id,
            &filter.allowed_domains,
            handle_auth_requests,
            paused_before_document,
        )
        .await?;
    } else if handle_auth_requests {
        network::install_domain_filter_fetch(client, session_id, true).await?;
    }

    Ok(())
}

async fn install_worker_network_controls_for_session(
    client: &CdpClient,
    session_id: &str,
    filter: Option<&DomainFilter>,
    handle_auth_requests: bool,
    target: &TargetInfo,
) -> Result<(), String> {
    if filter.is_some() {
        if target_supports_worker_fetch_controls(target) {
            network::install_domain_filter_fetch(client, session_id, handle_auth_requests).await?;
        }
    } else if handle_auth_requests && target_supports_worker_fetch_controls(target) {
        network::install_domain_filter_fetch(client, session_id, true).await?;
    }

    Ok(())
}

pub(super) async fn ensure_browser_auto_attach(state: &mut DaemonState) -> Result<(), String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    if state.network_auto_attach_installed || mgr.is_direct_page_connection() {
        return Ok(());
    }
    mgr.enable_browser_auto_attach_pub().await?;
    state.network_auto_attach_installed = true;
    Ok(())
}

async fn install_active_network_controls(
    state: &mut DaemonState,
    handle_auth_requests: bool,
) -> Result<(), String> {
    let filter = state.domain_filter.read().await.clone();
    if !network_controls_required(filter.as_ref(), handle_auth_requests) {
        return Ok(());
    }

    let direct_page = {
        let mgr = state
            .browser
            .as_ref()
            .ok_or("Browser is not available for network control installation")?;
        mgr.is_direct_page_connection()
    };
    if direct_page && filter.is_some() {
        return Err(direct_page_allowed_domains_error());
    }

    if !state.network_auto_attach_installed && !direct_page {
        {
            let mgr = state
                .browser
                .as_ref()
                .ok_or("Browser is not available for network control installation")?;
            mgr.enable_browser_auto_attach_pub().await?;
        }
        state.network_auto_attach_installed = true;
    }

    let mgr = state
        .browser
        .as_ref()
        .ok_or("Browser is not available for network control installation")?;
    let session_ids = network_control_session_ids(mgr)?;

    for session_id in session_ids {
        mgr.prepare_domains_pub(&session_id).await?;
        install_network_controls_for_session(
            &mgr.client,
            &session_id,
            filter.as_ref(),
            handle_auth_requests,
            false,
        )
        .await?;
        mgr.resume_if_waiting_pub(&session_id).await?;
    }

    if let Some(ref filter) = filter {
        network::sanitize_existing_pages(&mgr.client, &mgr.controlled_pages(), filter).await;
    }

    Ok(())
}

/// The wedged tab was replaced by a blank one: drop the old tab's refs and
/// frame scope, and give the new tab the session setup and network controls
/// (headers, routes, domain filter) that `tab new` installs.
pub(super) async fn adopt_replacement_tab(
    state: &mut DaemonState,
    old_session_id: &str,
) -> Result<(), String> {
    state.webmcp.clear_page_scope(old_session_id);
    state.webmcp.observations.remove(old_session_id);
    state.frame_contexts.retain(|(s, _), _| s != old_session_id);
    state.reset_active_page_scope(None);
    let session_id = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .active_session_id()?
        .to_string();
    let has_proxy_creds = state.proxy_credentials.read().await.is_some();
    apply_session_setup(state, &session_id).await?;
    install_network_controls_or_close(state, has_proxy_creds).await?;
    state.drain_cdp_events_background().await?;
    state.refresh_active_iframe_sessions().await;
    Ok(())
}

/// Replacing a wedged tab opens one tab and closes another, so it runs only
/// when policy would let the agent do both itself without a confirmation.
fn may_replace_wedged_tab(state: &DaemonState) -> bool {
    ["tab_new", "tab_close"].iter().all(|action| {
        let confirmed = state.confirmed_policy_actions.contains(*action);
        let policy_ok = state
            .policy
            .as_ref()
            .is_none_or(|policy| match policy.check(action) {
                PolicyResult::Allow => true,
                PolicyResult::RequiresConfirmation => confirmed,
                PolicyResult::Deny(_) => false,
            });
        let category_ok = confirmed
            || !state
                .confirm_actions
                .as_ref()
                .is_some_and(|ca| ca.requires_confirmation(action));
        policy_ok && category_ok
    })
}

/// Move the handler-set warning into the response. `data` is never consulted.
fn attach_action_warning(resp: &mut Value, state: &mut DaemonState) {
    if let Some(warning) = state.pending_action_warning.take() {
        append_warning(resp, &warning);
    }
}

/// A pending warning for an unrequested background tab or active tab change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TabNotice {
    Background(u32),
    Active(u32),
}

/// Warning for a tab that opened in the background, or that became active
/// without a tab command. It carries only the daemon-assigned tab id, never
/// a URL or title, because those are page-controlled text.
fn tab_notice(notice: TabNotice) -> String {
    let tab_id = match notice {
        TabNotice::Active(tab_id) | TabNotice::Background(tab_id) => tab_id,
    };
    let tab = super::browser::format_tab_id(tab_id);
    match notice {
        TabNotice::Active(_) => {
            format!(
                "Active tab is now {tab}. Refs from the previous tab were cleared; run `snapshot`."
            )
        }
        TabNotice::Background(_) => {
            format!("New tab {tab} opened in the background. Switch to it with `tab {tab}`.")
        }
    }
}

/// Appends live deduplicated tab notices to `resp`, dropping notices for closed or superseded tabs.
fn flush_tab_notices(state: &mut DaemonState, resp: &mut Value) {
    let active_tab = state.active_tab_id();
    let mut seen = HashSet::new();
    for notice in std::mem::take(&mut state.tab_notices) {
        let live = match notice {
            TabNotice::Active(tab_id) => active_tab == Some(tab_id),
            TabNotice::Background(tab_id) => active_tab != Some(tab_id) && state.has_tab_id(tab_id),
        };
        if live && seen.insert(notice) {
            append_warning(resp, &tab_notice(notice));
        }
    }
}

/// Add to the response's warning instead of replacing one already set.
fn append_warning(resp: &mut Value, warning: &str) {
    let merged = match resp.get("warning").and_then(Value::as_str) {
        Some(existing) => format!("{}\n{}", existing, warning),
        None => warning.to_string(),
    };
    resp["warning"] = json!(merged);
}

async fn install_network_controls_or_close(
    state: &mut DaemonState,
    handle_auth_requests: bool,
) -> Result<(), String> {
    if let Err(error) = install_active_network_controls(state, handle_auth_requests).await {
        return close_after_network_control_failure(state, error).await;
    }
    Ok(())
}

async fn install_network_controls_or_resume_prepared_session(
    state: &mut DaemonState,
    handle_auth_requests: bool,
    session_id: &str,
) -> Result<(), String> {
    let filter = state.domain_filter.read().await.clone();
    if network_controls_required(filter.as_ref(), handle_auth_requests) {
        install_network_controls_or_close(state, handle_auth_requests).await
    } else {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        mgr.resume_if_waiting_pub(session_id).await
    }
}

const BROWSER_USE_SETUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(18);

async fn browser_use_setup_timeout(state: &mut DaemonState) -> String {
    let message = "Browser Use setup timed out; inspect Browser Use Cloud before retrying";
    match tokio::time::timeout(
        std::time::Duration::from_secs(4),
        close_current_browser(state),
    )
    .await
    {
        Ok(Ok(())) => message.to_string(),
        Ok(Err(error)) => combine_provider_failure(message.to_string(), Some(error)),
        Err(_) => {
            let recovery = state
                .active_provider_session
                .as_ref()
                .and_then(|active| {
                    (active.session.provider == "browser-use")
                        .then(|| uuid::Uuid::parse_str(&active.session.session_id).ok())
                        .flatten()
                })
                .map(|id| {
                    format!(
                        "; browser {} remains pending; retry close or stop it in Browser Use Cloud",
                        id
                    )
                })
                .unwrap_or_default();
            format!("{}; cleanup timed out{}", message, recovery)
        }
    }
}

/// True when [`apply_session_setup`] has anything to replay onto a new tab.
async fn session_setup_pending(state: &DaemonState) -> bool {
    !state.session_setup.is_empty()
        || !state.routes.read().await.is_empty()
        || !state.origin_headers.read().await.is_empty()
}

/// Replay the session-scoped setup the user configured on the active page
/// (see [`SessionSetup`]) onto a tab the daemon just created, plus the
/// `Fetch.enable` needed for `route` and origin-scoped `--headers` to reach
/// the shared fetch handler from that tab.
///
/// Call after `Page`/`Network` are enabled on `session_id` and before its
/// first navigation, so init scripts, UA, and headers cover the initial
/// document. Emulation failures are ignored: a call the engine rejects
/// should not abort creating the tab.
pub(super) async fn apply_session_setup(
    state: &mut DaemonState,
    session_id: &str,
) -> Result<(), String> {
    apply_session_setup_reporting(state, session_id)
        .await
        .map(|_| ())
}

/// [`apply_session_setup`], returning the emulation settings the browser
/// rejected instead of dropping them.
async fn apply_session_setup_reporting(
    state: &mut DaemonState,
    session_id: &str,
) -> Result<Vec<String>, String> {
    let mut failed: Vec<String> = Vec::new();
    let client = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .client
        .clone();
    let setup = state.session_setup.clone();

    if let Some(ref ua) = setup.user_agent {
        let result = client
            .send_command(
                "Emulation.setUserAgentOverride",
                Some(json!({ "userAgent": ua })),
                Some(session_id),
            )
            .await;
        if let Err(e) = result {
            failed.push(format!("Emulation.setUserAgentOverride: {e}"));
        }
    }

    if let Some(viewport) = setup.viewport {
        let result = client
            .send_command(
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": viewport.width,
                    "height": viewport.height,
                    "deviceScaleFactor": viewport.device_scale_factor,
                    "mobile": viewport.mobile,
                })),
                Some(session_id),
            )
            .await;
        if let Err(e) = result {
            failed.push(format!("Emulation.setDeviceMetricsOverride: {e}"));
        }
        if let Err(e) = set_touch_emulation(state, session_id, viewport.mobile).await {
            failed.push(format!("Emulation.setTouchEmulationEnabled: {e}"));
        }
    }

    if let Some(ref emulated) = setup.emulated_media {
        let mut params = json!({});
        if let Some(ref m) = emulated.media {
            params["media"] = Value::String(m.clone());
        }
        if !emulated.features.is_empty() {
            params["features"] = Value::Array(
                emulated
                    .features
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect(),
            );
        }
        let result = client
            .send_command("Emulation.setEmulatedMedia", Some(params), Some(session_id))
            .await;
        if let Err(e) = result {
            failed.push(format!("Emulation.setEmulatedMedia: {e}"));
        }
    }

    if let Some(ref tz) = setup.timezone {
        let result = client
            .send_command(
                "Emulation.setTimezoneOverride",
                Some(json!({ "timezoneId": tz })),
                Some(session_id),
            )
            .await;
        if let Err(e) = result {
            failed.push(format!("Emulation.setTimezoneOverride: {e}"));
        }
    }

    if let Some(ref locale) = setup.locale {
        let result = client
            .send_command(
                "Emulation.setLocaleOverride",
                Some(json!({ "locale": locale })),
                Some(session_id),
            )
            .await;
        if let Err(e) = result {
            failed.push(format!("Emulation.setLocaleOverride: {e}"));
        }
    }

    if let Some((lat, lon, accuracy)) = setup.geolocation {
        let result = client
            .send_command(
                "Emulation.setGeolocationOverride",
                Some(json!({
                    "latitude": lat,
                    "longitude": lon,
                    "accuracy": accuracy.unwrap_or(1.0),
                })),
                Some(session_id),
            )
            .await;
        if let Err(e) = result {
            failed.push(format!("Emulation.setGeolocationOverride: {e}"));
        }
    }

    if let Some(ref headers) = setup.extra_headers {
        network::set_extra_headers(&client, session_id, headers).await?;
    }

    if let Some(offline) = setup.offline {
        // The fetch handler reads this before it answers a pause, so set it
        // before this tab's Fetch.enable can produce the first one.
        state.offline.store(offline, Ordering::SeqCst);
        network::set_offline(&client, session_id, offline).await?;
    }

    for (index, script) in setup.init_scripts.iter().enumerate() {
        // Launch records an empty identifier on failure. Only skip scripts
        // that were registered successfully on this target during attach.
        if script
            .session_identifiers
            .get(session_id)
            .is_some_and(|id| !id.is_empty())
        {
            continue;
        }
        let result = client
            .send_command(
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": &script.source })),
                Some(session_id),
            )
            .await?;
        let identifier = result
            .get("identifier")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("Page.addScriptToEvaluateOnNewDocument returned no identifier")?;
        let tracked = state
            .session_setup
            .init_scripts
            .get_mut(index)
            .ok_or("Init script setup changed while it was being applied")?;
        tracked
            .session_identifiers
            .insert(session_id.to_string(), identifier.to_string());
    }

    // `route`, origin-scoped `--headers`, and offline downloads are resolved by
    // the background fetch handler for any session, but only sessions with
    // Fetch enabled emit requestPaused. Domain filtering and proxy auth install
    // their own Fetch.enable; this covers the case where neither is active.
    let has_routes = !state.routes.read().await.is_empty();
    let has_origin_headers = !state.origin_headers.read().await.is_empty();
    let offline = state.session_setup.offline.unwrap_or(false);
    if has_routes || has_origin_headers || offline {
        let patterns = build_fetch_patterns(state).await;
        let params = build_fetch_enable_params(state, patterns).await;
        client
            .send_command("Fetch.enable", Some(params), Some(session_id))
            .await?;
    }

    Ok(failed)
}

/// Replaces the stored proxy credentials with those of the browser being launched. They are
/// cleared when the launch names none, and for a browser this daemon does not launch itself.
async fn store_proxy_credentials(state: &DaemonState, options: &LaunchOptions, local: bool) {
    *state.proxy_credentials.write().await = options
        .proxy_username
        .clone()
        .filter(|_| local)
        .map(|user| (user, options.proxy_password.clone().unwrap_or_default()));
}

async fn auto_launch(
    state: &mut DaemonState,
    plugins: Vec<crate::plugins::PluginConfig>,
) -> Result<Value, String> {
    auto_launch_with(state, plugins, &Value::Null, false, None)
        .await
        .map(|outcome| outcome.extras)
}

struct LaunchOutcome {
    extras: Value,
    /// A fresh pinned tab created for the command that triggered the attach.
    new_tab: Option<Value>,
}

/// Launches or attaches the session's browser from its settings. `cmd` is
/// the command that triggered the launch, when there is one.
///
/// `strict_state` is set when the command named a `--state` file: a file that
/// cannot be loaded then fails the launch instead of launching without state.
async fn auto_launch_with(
    state: &mut DaemonState,
    plugins: Vec<crate::plugins::PluginConfig>,
    cmd: &Value,
    strict_state: bool,
    prepared: Option<Probe>,
) -> Result<LaunchOutcome, String> {
    let resumed = state.attached_target.is_some() && cmd.is_null();
    let result = Box::pin(auto_launch_with_settings(
        state,
        plugins,
        cmd,
        strict_state,
        prepared,
    ))
    .await;
    if result.is_ok() {
        let connection = state.settings.connection();
        let active_key = capabilities_key(state, None);
        if state
            .active_capabilities
            .as_ref()
            .is_some_and(|(opened_for, opened_host, _)| {
                active_key
                    .as_ref()
                    .is_none_or(|(key, host)| opened_for != key || opened_host != host)
            })
        {
            state.active_capabilities = None;
        }
        if !resumed {
            let engine = if state.protocol() == Some(Protocol::Bidi) {
                "firefox"
            } else {
                &state.engine
            };
            state.attached_target = attached_target_for(&connection, engine);
            record_attachment(state);
        }
    }
    result
}

/// Persists how the session is connected to the browser it drives, so a command
/// that follows a daemon restart cannot fall back to a local browser (#2780).
/// A local browser clears the record: that is the state the record exists to
/// tell apart.
fn record_attachment(state: &mut DaemonState) {
    let connection = state.settings.connection();
    if let Err(e) = attach_record::record_connection(&state.session_id, &connection) {
        state.push_action_warning(&format!(
            "Failed to record how the session attached to its browser: {}. After a daemon \
             restart the session may start a local browser instead.",
            e
        ));
    }
}

/// Ends the attachment a switch back to a local browser stops driving. The
/// record it cleared is returned so a launch the switch does not survive can
/// put it back.
fn clear_attach_for_local_switch(state: &DaemonState) -> Option<Option<attach_record::AttachVia>> {
    let previous = attach_record::load(&state.session_id).ok().flatten();
    attach_record::clear(&state.session_id);
    Some(previous)
}

/// The external browser a session's connection setting attaches to, if any.
fn attached_target_for(connection: &Connection, engine: &str) -> Option<AttachedTarget> {
    let named = match connection {
        Connection::Local => return None,
        Connection::Cdp(cdp) => json!({ "cdpUrl": cdp }),
        Connection::AutoConnect => json!({ "autoConnect": true }),
        Connection::Provider(provider) => json!({ "provider": provider }),
    };
    AttachedTarget::from_successful_launch(&named, engine == "firefox")
}

async fn auto_launch_with_settings(
    state: &mut DaemonState,
    plugins: Vec<crate::plugins::PluginConfig>,
    cmd: &Value,
    strict_state: bool,
    prepared: Option<Probe>,
) -> Result<LaunchOutcome, String> {
    if state.attached_target.is_some() && cmd.is_null() {
        let launch = json!({ "action": "launch", "plugins": plugins });
        return Box::pin(handle_launch_prepared(
            &launch,
            state,
            LaunchRequest::Planned {
                prepared,
                relaunched: false,
            },
        ))
        .await
        .map(|extras| LaunchOutcome {
            extras,
            new_tab: None,
        });
    }
    let connection = state.settings.connection();
    if matches!(connection, Connection::Cdp(_) | Connection::AutoConnect)
        || !matches!(&connection, Connection::Provider(provider) if provider_is_browser_use(provider))
    {
        return Box::pin(auto_launch_inner(
            state,
            plugins,
            cmd,
            strict_state,
            prepared,
        ))
        .await;
    }
    let credentials = state.proxy_credentials.read().await.clone();
    let scripts = state.plugin_init_scripts.clone();
    let setup = state.session_setup.clone();
    let result = match tokio::time::timeout(
        BROWSER_USE_SETUP_DEADLINE,
        Box::pin(auto_launch_inner(
            state,
            plugins,
            cmd,
            strict_state,
            prepared,
        )),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(browser_use_setup_timeout(state).await),
    };
    if result.is_err() {
        *state.proxy_credentials.write().await = credentials;
        state.plugin_init_scripts = scripts;
        state.session_setup = setup;
    }
    result
}

/// Whether the settings select a Firefox the daemon launches itself, with no
/// endpoint probe to name the protocol.
fn launch_targets_bidi(engine: Option<&str>, attached: Option<&AttachedTarget>) -> bool {
    engine == Some("firefox")
        || (engine.is_none() && matches!(attached, Some(AttachedTarget::BiDi(_))))
}

async fn auto_launch_inner(
    state: &mut DaemonState,
    plugins: Vec<crate::plugins::PluginConfig>,
    cmd: &Value,
    strict_state: bool,
    prepared: Option<Probe>,
) -> Result<LaunchOutcome, String> {
    // Only a browser agent-browser launches itself keeps its session setup
    // across a relaunch; an attached or provider browser starts without one,
    // and a failed attach leaves the previous setup in place.
    let saved = (!matches!(state.settings.connection(), Connection::Local)).then(|| {
        (
            std::mem::take(&mut state.session_setup),
            std::mem::take(&mut state.touch_sessions),
        )
    });
    let mut new_tab = None;
    let result =
        launch_browser_from_settings(state, plugins, cmd, strict_state, prepared, &mut new_tab)
            .await;
    if let (Err(_), Some((setup, touch))) = (&result, saved) {
        state.session_setup = setup;
        state.touch_sessions = touch;
    }
    result.map(|extras| LaunchOutcome { extras, new_tab })
}

async fn launch_browser_from_settings(
    state: &mut DaemonState,
    plugins: Vec<crate::plugins::PluginConfig>,
    cmd: &Value,
    strict_state: bool,
    prepared: Option<Probe>,
    new_tab: &mut Option<Value>,
) -> Result<Value, String> {
    let mut options = state.settings.launch_options();
    let effective_ca_cert = state.effective_ca_cert.clone();
    apply_effective_ca_cert(&mut options, &effective_ca_cert);
    if state.settings.engine().as_deref() == Some("firefox") {
        validate_firefox_launch(state, &options, &plugins, &state.settings.connection()).await?;
    }
    let engine = state.settings.engine();
    let connection = state.settings.connection();
    if let Some(error) =
        flow_capture_launch_error(&state.settings, &connection, engine.as_deref(), None)
    {
        close_prepared(prepared).await;
        return Err(error);
    }
    // A session attached to a browser it does not launch keeps that intent
    // across a daemon restart: without the flag that attached it, this launch
    // would silently drive a fresh local browser (#2780). The check comes
    // before the browser the session attached to is closed, so a refused
    // launch leaves it running.
    attach_record::ensure_launch_keeps_attachment(
        &state.session_id,
        &connection,
        attach_record::LocalLaunch::Fallback,
    )?;
    let attach = match &connection {
        Connection::Cdp(_) => Some("--cdp"),
        Connection::AutoConnect => Some("--auto-connect"),
        Connection::Local | Connection::Provider(_) => None,
    };
    if let Err(error) = ensure_attached_browser_keeps_its_state(
        attach,
        state.session_name.as_deref(),
        options.storage_state.as_deref(),
    ) {
        if !has_active_browser_session(state) {
            store_proxy_credentials(state, &options, false).await;
        }
        close_prepared(prepared).await;
        return Err(error);
    }
    if has_active_browser_session(state) {
        close_before_implicit_relaunch(state).await?;
    }
    state.plugin_init_scripts.clear();

    let cdp = match &connection {
        Connection::Cdp(cdp) => Some(cdp.clone()),
        _ => None,
    };
    let auto_connect = matches!(connection, Connection::AutoConnect);
    let provider = match &connection {
        Connection::Provider(provider) => Some(provider.clone()),
        _ => None,
    };
    if matches!(connection, Connection::Provider(_)) {
        if options.ca_cert.is_some() && options.ignore_https_errors {
            return Err("--ca-cert cannot be combined with --ignore-https-errors".to_string());
        }
    } else {
        validate_ca_cert_launch_mode(
            &options,
            engine.as_deref(),
            !matches!(connection, Connection::Local),
        )?;
    }
    let enable_features = state.settings.enable_features();
    let init_script_paths = state.settings.init_scripts();
    let contained = state.domain_filter.read().await.is_some();
    let local = matches!(connection, Connection::Local);
    store_proxy_credentials(state, &options, local).await;
    if let Connection::Cdp(target) = &connection {
        if let Err(error) =
            ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
                contained,
                cdp_url: Some(target.as_str()),
                cdp_port: None,
                auto_connect: false,
                profile: options.profile.as_deref(),
                provider_name: None,
                args: &options.args,
                restore_key: state.session_name.as_deref(),
                // The request is refused for an attached browser even though
                // only a launched browser would replay it (#2988).
                storage_state: options.storage_state.as_deref(),
            })
        {
            close_prepared(prepared).await;
            return Err(error);
        }
    }
    let mut prepared = prepared;
    if prepared.is_none() {
        if let Connection::Cdp(target) = &connection {
            prepared = Some(
                probe_endpoint(
                    target,
                    cdp_headers_for(state, target)
                        .or_else(|| cdp_headers_from_settings(&state.settings)),
                    state.trust.clone(),
                    engine.as_deref() == Some("firefox"),
                )
                .await?,
            );
        }
    }
    if let Some(error) = flow_capture_launch_error(
        &state.settings,
        &connection,
        engine.as_deref(),
        prepared.as_ref(),
    ) {
        close_prepared(prepared).await;
        return Err(error);
    }
    let prepared_cdp = match prepared.take() {
        Some(Probe::Bidi { client, bound, .. }) => {
            return Box::pin(launch_bidi_session(
                state,
                options,
                plugins,
                connection,
                contained,
                strict_state,
                Some(BidiAttach {
                    link: BidiLink::probed(client, bound),
                }),
            ))
            .await;
        }
        Some(Probe::WebDriver) => {
            let Some(target) = cdp.as_deref() else {
                return Err(WEBDRIVER_ATTACH_UNSUPPORTED.to_string());
            };
            let endpoint = connect::Endpoint::parse(
                target,
                cdp_headers_for(state, target)
                    .or_else(|| cdp_headers_from_settings(&state.settings))
                    .unwrap_or_default(),
                state.trust.clone(),
            )?;
            let requested_engine = state.settings.engine();
            let capabilities = requested_capabilities(state, cmd);
            let opened = open_webdriver(
                &endpoint,
                webdriver_capabilities(requested_engine.as_deref(), capabilities.as_ref()),
                None,
            )
            .await?;
            let result = match opened {
                Opened::Bidi { link, .. } => {
                    Box::pin(launch_bidi_session(
                        state,
                        options,
                        plugins,
                        connection,
                        contained,
                        strict_state,
                        Some(BidiAttach { link }),
                    ))
                    .await
                }
                Opened::Classic(session) => {
                    if requested_engine.as_deref() == Some("firefox") {
                        let _ = session.close().await;
                        return Err(format!(
                            "No WebDriver BiDi endpoint at {}",
                            endpoint.label()
                        ));
                    }
                    let engine = requested_engine.unwrap_or_else(|| "webdriver".to_string());
                    adopt_webdriver_session(state, session, &engine, None).await?;
                    Ok(json!({ "backend": "webdriver" }))
                }
            }?;
            remember_webdriver_capabilities(state, capabilities);
            return Ok(result);
        }
        Some(Probe::Cdp(cdp)) => Some(cdp),
        None => None,
    };
    if prepared_cdp.is_none()
        && launch_targets_bidi(engine.as_deref(), state.attached_target.as_ref())
    {
        return Box::pin(launch_bidi_session(
            state,
            options,
            plugins,
            connection,
            contained,
            strict_state,
            None,
        ))
        .await;
    }
    if let Some(ref server) = state.stream_server {
        options.viewport_size = Some(server.viewport().await);
    }
    options.restrict_webrtc = contained;
    // Extract storage_state before options is moved into BrowserManager::launch.
    let storage_state_path = options.storage_state.clone();
    let restore_key = state.session_name.clone();

    // Store proxy credentials for Fetch.authRequired handling
    // Only a browser agent-browser launches itself gets them: an external
    // browser is never answered proxy challenges on the session's behalf.
    let local = matches!(connection, Connection::Local);
    let has_proxy_auth = local && options.proxy_username.is_some();
    store_proxy_credentials(state, &options, local).await;
    // Nor is a state file replayed into one. The request itself is kept, so an
    // attach path can refuse it instead of silently dropping it (#2988).
    let requested_storage_state = storage_state_path.clone();
    let storage_state_path = if local { storage_state_path } else { None };
    let storage_state = storage_state_path.as_deref();

    // An attached browser is whatever it is: an inherited engine name would
    // mislabel it, so only a local launch or a provider reads the engine.
    let engine = if matches!(connection, Connection::Cdp(_) | Connection::AutoConnect) {
        None
    } else {
        engine
    };
    state.engine = engine.as_deref().unwrap_or("chrome").to_string();
    write_engine_file(&state.session_id, &state.engine);
    write_extensions_file(&state.session_id, &state.settings);

    if let Some(cdp) = cdp {
        if let Err(error) =
            ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
                contained,
                cdp_url: Some(cdp.as_str()),
                cdp_port: None,
                auto_connect: false,
                profile: options.profile.as_deref(),
                provider_name: None,
                args: &options.args,
                restore_key: restore_key.as_deref(),
                storage_state: requested_storage_state.as_deref(),
            })
        {
            // The preflight already dialed the candidate transport; close it
            // here instead of leaving the socket to the Drop fallback.
            if let Some(prepared) = prepared_cdp {
                prepared.close().await;
            }
            return Err(error);
        }
        let headers =
            cdp_headers_for(state, &cdp).or_else(|| cdp_headers_from_settings(&state.settings));
        let Some(prepared) = prepared_cdp else {
            return Err(format!("No CDP endpoint at {cdp}"));
        };
        let mgr = BrowserManager::connect_cdp_prepared(
            prepared,
            state.pin_tab,
            state.settings.background(),
        )
        .await?;
        state.cdp_headers = headers.map(|headers| (cdp.clone(), headers));
        state.reset_input_state();
        state.browser = Some(mgr);
        state.launch_identity = Some(state.settings.launch_identity());
        state.subscribe_to_browser_events();
        state.start_fetch_handler();
        state.start_dialog_handler();
        *new_tab = apply_tab_binding_on_attach_or_rollback(state, cmd).await?;
        state.update_stream_client().await;
        install_network_controls_or_close(state, has_proxy_auth).await?;
        apply_launch_init_scripts(state, &enable_features, &init_script_paths).await;
        try_auto_restore_state(state).await;
        load_storage_state_for_launch(state, &storage_state_path, strict_state).await?;
        return Ok(json!({}));
    }

    if auto_connect {
        ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
            contained,
            cdp_url: None,
            cdp_port: None,
            auto_connect: true,
            profile: options.profile.as_deref(),
            provider_name: None,
            args: &options.args,
            restore_key: restore_key.as_deref(),
            storage_state: requested_storage_state.as_deref(),
        })?;
        state.reset_input_state();
        state.browser =
            Some(BrowserManager::connect_auto(state.pin_tab, state.settings.background()).await?);
        *new_tab = apply_tab_binding_on_attach_or_rollback(state, cmd).await?;
        state.launch_identity = Some(state.settings.launch_identity());
        state.subscribe_to_browser_events();
        state.start_fetch_handler();
        state.start_dialog_handler();
        state.update_stream_client().await;
        install_network_controls_or_close(state, has_proxy_auth).await?;
        apply_launch_init_scripts(state, &enable_features, &init_script_paths).await;
        try_auto_restore_state(state).await;
        load_storage_state_for_launch(state, &storage_state_path, strict_state).await?;
        return Ok(json!({}));
    }

    // Cloud provider: when the session's settings name a provider, connect via
    // the provider API instead of launching a local Chrome instance, so a
    // command that arrives before an explicit "launch" uses it too.
    if let Some(provider) = provider {
        let p = provider.to_lowercase();
        ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
            contained,
            cdp_url: None,
            cdp_port: None,
            auto_connect: false,
            profile: options.profile.as_deref(),
            provider_name: Some(p.as_str()),
            args: &options.args,
            restore_key: restore_key.as_deref(),
            storage_state,
        })?;
        // ios, safari, and ladybird are WebDriver-backed providers.
        if p == "ios" {
            // A relaunch keeps the device the session was set up with.
            let mut ios_cmd = if cmd.is_object() {
                cmd.clone()
            } else {
                json!({})
            };
            if ios_cmd.get("deviceName").is_none() {
                if let Some(device) = state.settings.get(Key::Device).and_then(Value::as_str) {
                    ios_cmd["deviceName"] = json!(device);
                }
            }
            let result = launch_ios(&ios_cmd, state).await;
            if result.is_ok() {
                state.effective_ca_cert = effective_ca_cert;
            }
            return result;
        }
        if let Some(local) = LocalDriver::from_provider(&p) {
            let result = launch_local_driver(cmd, state, local, options.headless).await;
            if result.is_ok() {
                state.effective_ca_cert = effective_ca_cert;
            }
            return result;
        }
        if !p.is_empty() {
            let conn = providers::connect_provider_with_plugins_and_trust(
                &p,
                &plugins,
                &state.settings,
                &state.trust,
            )
            .await?;
            let provider_metadata = conn.metadata.clone();
            if conn.direct_page && contained {
                if let Some(ref ps) = conn.session {
                    let _ = providers::close_provider_session_with_plugins_and_trust(
                        ps,
                        &plugins,
                        &state.trust,
                    )
                    .await;
                }
                return Err(direct_page_allowed_domains_error());
            }
            let ws_headers = if p == "agentcore" {
                providers::take_agentcore_ws_headers()
            } else {
                None
            };
            let capabilities = requested_capabilities(state, cmd);
            match attach_provider_connection(&p, &conn, ws_headers, capabilities, state, &plugins)
                .await
            {
                Ok(ProviderAttach::Cdp(mgr)) => {
                    state.reset_input_state();
                    state.browser = Some(mgr);
                    pin_new_backend(state);
                    state.launch_identity = Some(state.settings.launch_identity());
                    state.subscribe_to_browser_events();
                    state.start_fetch_handler();
                    state.start_dialog_handler();
                    state.update_stream_client().await;
                    write_provider_file(&state.session_id, &p);
                    install_network_controls_or_close(state, has_proxy_auth).await?;
                    apply_launch_init_scripts(state, &enable_features, &init_script_paths).await;
                    try_auto_restore_state(state).await;
                    load_storage_state_for_launch(state, &storage_state_path, strict_state).await?;
                    state.effective_ca_cert = effective_ca_cert;
                    let mut extras = json!({ "provider": provider });
                    if let Some(info) = providers::get_agentcore_info() {
                        extras["agentCoreSessionId"] = json!(info.session_id);
                        extras["agentCoreLiveViewUrl"] = json!(info.live_view_url);
                    } else if let Some(metadata) = provider_metadata {
                        extras["providerMetadata"] = metadata;
                    }
                    return Ok(extras);
                }
                Ok(ProviderAttach::Session) => {
                    write_provider_file(&state.session_id, &p);
                    try_auto_restore_state(state).await;
                    state.effective_ca_cert = effective_ca_cert;
                    let mut extras = json!({ "provider": provider });
                    if let Some(metadata) = provider_metadata {
                        extras["providerMetadata"] = metadata;
                    }
                    return Ok(extras);
                }
                Err(e) => {
                    let cleanup_error = close_active_provider_session(state).await.err();
                    return Err(combine_provider_failure(
                        error_code::wrap_preserving_code(
                            &format!("Provider '{}' connection failed", p),
                            e,
                        ),
                        cleanup_error,
                    ));
                }
            }
        }
    }

    ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
        contained,
        cdp_url: None,
        cdp_port: None,
        auto_connect: false,
        profile: options.profile.as_deref(),
        provider_name: None,
        args: &options.args,
        restore_key: restore_key.as_deref(),
        storage_state,
    })?;

    apply_launch_mutator_plugins(state, &mut options, plugins).await?;
    validate_ca_cert_launch_mode(&options, engine.as_deref(), false)?;
    ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
        contained,
        cdp_url: None,
        cdp_port: None,
        auto_connect: false,
        profile: options.profile.as_deref(),
        provider_name: None,
        args: &options.args,
        restore_key: restore_key.as_deref(),
        storage_state,
    })?;
    write_extensions_file_from_paths(
        &state.session_id,
        &state.settings,
        options.extensions.as_deref(),
    );
    if let Some(ref ca) = effective_ca_cert {
        options.prepared_nss_home = Some(prepare_nss_home(&ca.bundle)?);
    }
    let launch_setup = SessionSetup::from_launch_options(&options);
    let mgr = BrowserManager::launch(
        options,
        engine.as_deref(),
        state.settings.background(),
        &state.pending_teardown,
    )
    .await?;
    let rollback_setup = state.session_setup.clone();
    let previous_setup = std::mem::take(&mut state.session_setup);
    state.session_setup = previous_setup.carried_into_relaunch(launch_setup);
    state.touch_sessions.clear();
    state.reset_input_state();
    state.browser = Some(mgr);
    // A browser this daemon launched starts with the session's pin, or the
    // session would adopt a neighbouring tab once its own closes (#2620).
    pin_new_backend(state);
    state.launch_identity = Some(state.settings.launch_identity());
    state.effective_ca_cert = effective_ca_cert;
    state.subscribe_to_browser_events();
    state.start_fetch_handler();
    state.start_dialog_handler();
    state.update_stream_client().await;

    // The carried setup is kept only when every step after the launch
    // succeeds, like the launch settings.
    let result = async {
        install_network_controls_or_close(state, has_proxy_auth).await?;

        let replay_warning = replay_session_setup_after_launch(state).await;

        apply_launch_init_scripts(state, &enable_features, &init_script_paths).await;
        try_auto_restore_state(state).await;
        load_storage_state_for_launch(state, &storage_state_path, strict_state).await?;
        Ok(with_session_setup_warning(state, json!({}), replay_warning))
    }
    .await;
    restore_setup_unless_launched(state, rollback_setup, &result);
    result
}

/// Puts the pre-relaunch session setup back when the relaunch failed.
fn restore_setup_unless_launched<T>(
    state: &mut DaemonState,
    rollback: SessionSetup,
    result: &Result<T, String>,
) {
    if result.is_err() {
        state.session_setup = rollback;
    }
}

/// Replays the carried session setup onto the relaunched browser's page, as
/// for any new tab, and returns what could not be applied.
async fn replay_session_setup_after_launch(state: &mut DaemonState) -> Option<String> {
    if !session_setup_pending(state).await {
        return None;
    }
    let session_id = state
        .browser
        .as_ref()
        .and_then(|mgr| mgr.active_session_id().ok().map(str::to_string))?;
    let mut failed = match apply_session_setup_reporting(state, &session_id).await {
        Ok(failed) => failed,
        Err(e) => vec![e],
    };
    if let (Some(viewport), Some(mgr)) = (state.session_setup.viewport, state.browser.as_ref()) {
        mgr.sync_contents_size(viewport.width, viewport.height)
            .await;
    }
    if failed.is_empty() {
        return None;
    }
    failed.dedup();
    Some(format!(
        "Session settings were not fully re-applied to the relaunched browser: {}",
        failed.join("; ")
    ))
}

/// The launch arguments that size the window themselves.
fn window_sizing_args(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| {
            arg.starts_with("--window-size=")
                || arg.starts_with("--start-maximized")
                || arg.starts_with("--start-fullscreen")
        })
        .cloned()
        .collect()
}

fn string_array_from_command(cmd: &Value, key: &str) -> Option<Vec<String>> {
    cmd.get(key).and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect()
    })
}

/// `Ok(None)` means the key is absent. A key that parses to zero domains is
/// rejected, since an empty list would otherwise disable containment.
fn allowed_domains_from_launch_command(cmd: &Value) -> Result<Option<Vec<String>>, String> {
    let Some(value) = cmd.get("allowedDomains") else {
        return Ok(None);
    };
    let raw_domains: Vec<&str> = match value {
        Value::String(domains) => domains.split(',').collect(),
        Value::Array(domains) => domains.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let domains: Vec<String> = raw_domains
        .into_iter()
        .map(|domain| domain.trim().to_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect();
    network::ensure_allowed_domains_not_empty(&domains)?;
    Ok(Some(domains))
}

async fn apply_launch_init_scripts(
    state: &mut DaemonState,
    enable_features: &[String],
    init_script_paths: &[String],
) {
    let mut sources: Vec<String> = Vec::new();

    for feature in enable_features {
        match feature.as_str() {
            "react-devtools" | "react" => {
                sources.push(react::INSTALL_HOOK_JS.to_string());
            }
            other => {
                eprintln!("warning: unknown --enable feature '{}'", other);
            }
        }
    }

    for path in init_script_paths {
        match fs::read_to_string(path) {
            Ok(source) => sources.push(source),
            Err(e) => {
                eprintln!("warning: failed to read --init-script '{}': {}", path, e);
            }
        }
    }

    sources.extend(state.plugin_init_scripts.iter().cloned());

    let Some(mgr) = state.browser.as_ref() else {
        return;
    };
    let Ok(session_id) = mgr.active_session_id().map(str::to_string) else {
        return;
    };

    let mut registered = Vec::with_capacity(sources.len());
    for source in sources {
        let session_identifier = mgr
            .add_script_to_evaluate(&source)
            .await
            .unwrap_or_default();
        registered.push((source, session_identifier));
    }
    for (source, session_identifier) in registered {
        let identifier = state.session_setup.register_init_script(
            source,
            session_id.clone(),
            session_identifier,
        );
        if let Some(script) = state
            .session_setup
            .init_scripts
            .iter_mut()
            .find(|script| script.identifier == identifier)
        {
            script.launch_owned = true;
        }
    }
}

async fn apply_launch_mutator_plugins(
    state: &mut DaemonState,
    options: &mut LaunchOptions,
    plugins: Vec<crate::plugins::PluginConfig>,
) -> Result<(), String> {
    state.plugin_init_scripts.clear();
    if plugins.is_empty() {
        return Ok(());
    }

    let request = json!({
        "session": state.session_id,
        "launchOptions": {
            "headless": options.headless,
            "engine": state.settings.engine().unwrap_or_else(|| "chrome".to_string()),
            "args": options.args.clone(),
            "extensions": options.extensions.clone(),
            "userAgent": options.user_agent.clone(),
            "colorScheme": options.color_scheme.clone(),
            "downloadPath": options.download_path.clone(),
            "hideScrollbars": options.hide_scrollbars,
            "smoothScrolling": options.smooth_scrolling,
            "allowFileAccess": options.allow_file_access,
            "webgpu": options.webgpu,
            "noXvfb": options.no_xvfb,
        }
    });

    for mutation in crate::plugins::launch_mutations_from_plugins(&plugins, request).await? {
        options.args.extend(mutation.args);
        if !mutation.extensions.is_empty() {
            options
                .extensions
                .get_or_insert_with(Vec::new)
                .extend(mutation.extensions);
        }
        if let Some(user_agent) = mutation.user_agent {
            options.user_agent = Some(user_agent);
        }
        state.plugin_init_scripts.extend(mutation.init_scripts);
    }

    Ok(())
}

async fn load_state_path_for_engine(
    state: &mut DaemonState,
    path: &str,
) -> Option<Result<Vec<String>, String>> {
    if state.bidi.is_some() {
        return Some(bidi::storage::load_state_path(state, path).await);
    }
    if let Some(mgr) = state.browser.as_mut() {
        if let Ok(session_id) = mgr.active_session_id().map(ToString::to_string) {
            return Some(
                match state::load_state_with_origins(&mgr.client, &session_id, path).await {
                    Ok((skipped, restored)) => {
                        mgr.record_visited_origins(restored);
                        Ok(skipped)
                    }
                    Err(err) => Err(err),
                },
            );
        }
    }
    None
}

async fn try_auto_restore_state(state: &mut DaemonState) {
    state.restore_skipped_origins.clear();
    let session_name = match state.session_name.as_deref() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => {
            state.restore_status = "not_configured".to_string();
            state.restore_status_detail = None;
            state.restore_loaded_path = None;
            state.restore_load_failed = false;
            state.restore_validation_pending = false;
            return;
        }
    };
    if let Some(path) = state::find_auto_state_file(&session_name) {
        if let Some(result) = load_state_path_for_engine(state, &path).await {
            match result {
                Ok(skipped) => {
                    state.restore_status = "loaded".to_string();
                    state.restore_status_detail = None;
                    state.restore_skipped_origins = skipped;
                    state.restore_loaded_path = Some(path.clone());
                    state.restore_load_failed = false;
                    state.restore_validation_pending = state.restore_check_url.is_some()
                        || state.restore_check_text.is_some()
                        || state.restore_check_fn.is_some();
                }
                Err(err) => {
                    state.restore_status = "load_failed".to_string();
                    state.restore_status_detail = Some(err);
                    state.restore_loaded_path = Some(path);
                    state.restore_load_failed = true;
                    state.restore_validation_pending = false;
                }
            }
        }
    } else if let Some(path) = state::find_ambiguous_auto_state_file(&session_name) {
        state.restore_status = "skipped_ambiguous".to_string();
        state.restore_status_detail = Some(format!(
            "Skipped legacy state file {} with ambiguous ownership; use `agent-browser state load <path>` after confirming its owner.",
            path
        ));
        state.restore_loaded_path = None;
        state.restore_load_failed = false;
        state.restore_validation_pending = false;
    } else {
        state.restore_status = "missing".to_string();
        state.restore_status_detail = None;
        state.restore_loaded_path = None;
        state.restore_load_failed = false;
        state.restore_validation_pending = false;
    }
}

async fn validate_restore_if_pending(state: &mut DaemonState) {
    if !state.restore_validation_pending {
        return;
    }
    state.drain_bidi_events();
    if state
        .bidi
        .as_ref()
        .is_some_and(|ff| ff.contexts.pinned_gone().is_some())
    {
        return;
    }
    state.restore_validation_pending = false;

    match validate_restored_state(state).await {
        Ok(()) => {
            state.restore_status = "loaded".to_string();
            state.restore_status_detail = None;
            state.restore_load_failed = false;
        }
        Err(err) => {
            state.restore_status = "loaded_but_invalid".to_string();
            state.restore_status_detail = Some(err);
            state.restore_load_failed = true;
        }
    }
}

async fn validate_restored_state(state: &DaemonState) -> Result<(), String> {
    let timeout_ms = state.default_timeout_ms.min(2_000);
    if let Some(ref ff) = state.bidi {
        return bidi::storage::validate_restore(
            ff,
            state.restore_check_url.as_deref(),
            state.restore_check_text.as_deref(),
            state.restore_check_fn.as_deref(),
            timeout_ms,
        )
        .await;
    }
    let Some(ref mgr) = state.browser else {
        return Ok(());
    };
    let session_id = mgr.active_session_id()?.to_string();

    if let Some(ref pattern) = state.restore_check_url {
        let url = mgr.get_url().await.unwrap_or_default();
        if !route_url_matches(pattern, &url) {
            return Err(format!(
                "restore URL validation failed: '{}' did not match '{}'",
                url, pattern
            ));
        }
    }

    if let Some(ref text) = state.restore_check_text {
        wait_for_text(&mgr.client, &session_id, text, timeout_ms).await?;
    }

    if let Some(ref expression) = state.restore_check_fn {
        wait_for_function(&mgr.client, &session_id, expression, timeout_ms).await?;
    }

    Ok(())
}

pub(crate) fn mark_explicit_storage_state_loaded(state: &mut DaemonState, path: &str) {
    if state.session_name.is_none() && state.restore_status == "not_configured" {
        return;
    }

    state.restore_status = "loaded".to_string();
    state.restore_status_detail = None;
    state.restore_loaded_path = Some(path.to_string());
    state.restore_load_failed = false;
    state.restore_validation_pending = false;
    state.restore_save_status = "not_attempted".to_string();
    state.restore_saved_path = None;
}

/// Quiet time required after the last command before a periodic autosave may
/// run, so a multi-second save never stalls an active command burst.
const AUTOSAVE_QUIET_PERIOD_MS: u64 = 2_000;

/// The next periodic save, if enabled. Dialogs defer saving until the reader
/// reports that the prompt closed; there is no deadline to poll in the meantime.
pub(super) fn next_autosave_deadline(state: &DaemonState, interval_ms: u64) -> Option<Instant> {
    // A JS dialog blocks the renderer's main thread, so the storage-collection
    // evaluate would hang until its CDP timeout.
    if interval_ms == 0
        || state.session_name.is_none()
        || state.restore_save == "never"
        || (state.browser.is_none() && state.bidi.is_none())
        || state.pending_dialog.is_some()
    {
        return None;
    }

    let mut deadline = Instant::now();
    if let Some(t) = state.last_command_finished {
        deadline = deadline
            .max(t.checked_add(std::time::Duration::from_millis(AUTOSAVE_QUIET_PERIOD_MS))?);
    }
    if let Some(t) = state.last_autosave_attempt {
        deadline = deadline.max(t.checked_add(std::time::Duration::from_millis(interval_ms))?);
    }
    Some(deadline)
}

/// Periodically persist session state while a browser is open with a restore
/// key configured, so a browser the user closes by hand (which kills CDP and
/// makes save-on-close impossible) loses at most roughly `interval_ms` of
/// state. Saves stay eligible even without new commands: the page itself can
/// mutate cookies and storage while idle (token refreshes, background
/// requests), so idle sessions are re-saved on every interval too.
///
/// Called after the daemon drains events. Failures are expected while a
/// page is mid-navigation; the next interval retries, and
/// `auto_save_restore_state` records the status either way.
pub(crate) async fn maybe_autosave_restore_state(state: &mut DaemonState, interval_ms: u64) {
    if next_autosave_deadline(state, interval_ms).is_none_or(|due| due > Instant::now()) {
        return;
    }
    state.last_autosave_attempt = Some(Instant::now());
    let _ = auto_save_restore_state(state).await;
}

pub(crate) async fn auto_save_restore_state(
    state: &mut DaemonState,
) -> Result<Option<String>, String> {
    validate_restore_if_pending(state).await;

    let Some(session_name) = state.session_name.clone() else {
        state.restore_save_status = "not_configured".to_string();
        state.restore_saved_path = None;
        return Ok(None);
    };

    match state.restore_save.as_str() {
        "never" => {
            state.restore_save_status = "disabled".to_string();
            state.restore_saved_path = None;
            return Ok(None);
        }
        "auto" if state.restore_load_failed => {
            state.restore_save_status = "skipped_restore_failed".to_string();
            state.restore_saved_path = None;
            return Ok(None);
        }
        "auto" | "always" => {}
        other => {
            state.restore_save_status = "invalid_policy".to_string();
            state.restore_saved_path = None;
            return Err(format!(
                "Invalid restore save policy '{}'. Use auto, always, or never.",
                other
            ));
        }
    }

    if state.restore_identity_unresolved {
        state.restore_save_status = "skipped_identity_unresolved".to_string();
        state.restore_saved_path = None;
        return Ok(None);
    }

    let session_id = state.session_id.clone();
    bidi::network::drain(state).await;
    if let Some(ff) = state.bidi.as_mut() {
        return match bidi::storage::save_auto_state(ff, &session_name, &session_id).await {
            Ok(path) => {
                state.restore_save_status = "saved".to_string();
                state.restore_saved_path = Some(path.clone());
                state.last_autosave_attempt = Some(Instant::now());
                Ok(Some(path))
            }
            Err(err) => {
                state.restore_save_status = "error".to_string();
                state.restore_saved_path = None;
                Err(err)
            }
        };
    }

    let Some(ref mgr) = state.browser else {
        state.restore_save_status = "no_browser".to_string();
        state.restore_saved_path = None;
        return Ok(None);
    };
    let active_session_id = mgr.active_session_id()?.to_string();

    let target_scope = state::StateSaveTargets {
        background: mgr.background,
        tracked_target_ids: mgr.tracked_target_ids(),
        include_unpinned_browser_targets: mgr.owns_browser() && !mgr.is_pin_tab(),
    };

    match state::save_auto_state_transactional(
        &mgr.client,
        &active_session_id,
        &session_name,
        &state.session_id,
        mgr.visited_origins(),
        &target_scope,
    )
    .await
    {
        Ok(path) => {
            state.restore_save_status = "saved".to_string();
            state.restore_saved_path = Some(path.clone());
            // Saves from any path (close, relaunch, restore-key change) reset
            // the periodic interval so maintenance doesn't immediately re-save.
            state.last_autosave_attempt = Some(Instant::now());
            Ok(Some(path))
        }
        Err(err) => {
            state.restore_save_status = "error".to_string();
            state.restore_saved_path = None;
            Err(err)
        }
    }
}

/// Load storage state if a path is configured.
///
/// Explicit launch should surface this error. Best-effort callers can ignore
/// the returned `Result` and keep their previous behavior.
async fn load_storage_state(state: &mut DaemonState, path: &Option<String>) -> Result<(), String> {
    if let Some(ref path) = path {
        ensure_state_replay_supported_by_active_domain_filter(state, "--state/storageState")
            .await?;
        let mut skipped = None;
        if let Some(result) = load_state_path_for_engine(state, path).await {
            skipped = Some(result?);
        }
        if let Some(skipped) = skipped {
            mark_explicit_storage_state_loaded(state, path);
            state.restore_skipped_origins.extend(skipped);
        }
    }

    Ok(())
}

async fn rollback_failed_launch(state: &mut DaemonState) -> Result<(), String> {
    let close_result = close_current_browser(state).await;
    state.ref_map.invalidate_all_documents();
    close_result
}

async fn load_storage_state_or_rollback(
    state: &mut DaemonState,
    path: &Option<String>,
) -> Result<(), String> {
    if let Err(err) = load_storage_state(state, path).await {
        if let Err(close_err) = rollback_failed_launch(state).await {
            return Err(format!(
                "{} (also failed to roll back browser after launch: {})",
                err, close_err
            ));
        }
        return Err(err);
    }

    Ok(())
}

/// Loads the storage state a launch was set up with. A command that named the
/// state file fails the launch when it cannot be loaded; a launch that only
/// inherits it continues without the state.
async fn load_storage_state_for_launch(
    state: &mut DaemonState,
    path: &Option<String>,
    strict: bool,
) -> Result<(), String> {
    if strict {
        load_storage_state_or_rollback(state, path).await
    } else {
        let _ = load_storage_state(state, path).await;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Phase 1 handlers
// ---------------------------------------------------------------------------

/// Optional WebSocket connect headers for generic CDP URLs (`cdpUrl` / `--cdp`).
/// Headers from the last explicit CDP launch, when it named this endpoint.
fn cdp_headers_for(state: &DaemonState, endpoint: &str) -> Option<Vec<(String, String)>> {
    state
        .cdp_headers
        .as_ref()
        .filter(|(saved, _)| saved == endpoint)
        .map(|(_, headers)| headers.clone())
}

/// Headers the session was configured with alongside its CDP target.
fn cdp_headers_from_settings(settings: &Running) -> Option<Vec<(String, String)>> {
    let raw = settings.cdp_headers()?;
    let headers: Value = serde_json::from_str(&raw).ok()?;
    cdp_headers_from_command(&json!({ "cdpHeaders": headers }))
}

/// A relaunch rewritten to the attached CDP target keeps that target's headers.
fn attach_saved_cdp_headers(launch: &mut Value, state: &DaemonState) {
    let endpoint = match (launch.get("cdpUrl"), launch.get("cdpPort")) {
        (Some(Value::String(url)), _) => url.clone(),
        (_, Some(port)) => port.to_string(),
        _ => return,
    };
    if let Some(headers) = cdp_headers_for(state, &endpoint) {
        let map: serde_json::Map<String, Value> = headers
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .collect();
        launch["cdpHeaders"] = Value::Object(map);
    }
}

/// Distinct from page/origin `--headers` (Fetch interception).
fn cdp_headers_from_command(cmd: &Value) -> Option<Vec<(String, String)>> {
    let map = cmd.get("cdpHeaders")?.as_object()?;
    if map.is_empty() {
        return None;
    }
    let headers: Vec<(String, String)> = map
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    if headers.is_empty() {
        None
    } else {
        Some(headers)
    }
}

#[cfg(test)]
async fn handle_launch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_launch_prepared(cmd, state, LaunchRequest::Unplanned).await
}

async fn handle_launch_prepared(
    cmd: &Value,
    state: &mut DaemonState,
    request: LaunchRequest,
) -> Result<Value, String> {
    handle_launch_with_deadline_prepared(cmd, state, BROWSER_USE_SETUP_DEADLINE, request).await
}

#[cfg(test)]
async fn handle_launch_with_deadline(
    cmd: &Value,
    state: &mut DaemonState,
    deadline: std::time::Duration,
) -> Result<Value, String> {
    handle_launch_with_deadline_prepared(cmd, state, deadline, LaunchRequest::Unplanned).await
}

async fn handle_launch_with_deadline_prepared(
    cmd: &Value,
    state: &mut DaemonState,
    deadline: std::time::Duration,
    request: LaunchRequest,
) -> Result<Value, String> {
    let mut resolved = resolve_launch_target(cmd, state.attached_target.as_ref());
    if let Some(launch) = resolved.as_mut() {
        attach_saved_cdp_headers(launch, state);
    }
    let cmd = resolved.as_ref().unwrap_or(cmd);
    let result = handle_launch_for_target(cmd, state, deadline, request).await;
    if result.is_ok() {
        let is_bidi = state.protocol() == Some(Protocol::Bidi);
        if let Some(target) = AttachedTarget::from_successful_launch(cmd, is_bidi) {
            state.attached_target = Some(target);
        } else if AttachedTarget::named_by(cmd).is_some() {
            state.attached_target = None;
        }
        Box::pin(reconcile_flow_capture(state)).await?;
    }
    result
}

/// Starts flow capture in the browser the session drives when `wanted` asks
/// for it. This runs on a browser that is already alive (after a launch, after
/// an attach, and when a command enables capture in place), so a non-CDP
/// session or a running HAR recording is refused before any capture state
/// changes.
async fn start_flow_capture_if(state: &mut DaemonState, wanted: bool) -> Result<(), String> {
    if !wanted || state.flow.active() {
        return Ok(());
    }
    if state.protocol() != Some(Protocol::Cdp) {
        return Err(FLOW_CAPTURE_PROTOCOL_ERROR.to_string());
    }
    if state.har_recording {
        return Err(HAR_IN_USE_ERROR.to_string());
    }
    Box::pin(handle_har_start(&json!({}), state)).await?;
    let page_url = match state.browser.as_ref() {
        Some(mgr) => mgr.get_url().await.ok(),
        None => None,
    };
    state.flow.begin_capture(page_url);
    Ok(())
}

/// Why flow capture cannot take over the recorder: a HAR recording the user
/// started owns it, and starting capture would discard those entries.
const HAR_IN_USE_ERROR: &str =
    "har_in_use: stop the HAR recording first (`network har stop`), then enable `--capture flow`";

/// Brings flow capture in line with the session settings after a browser
/// launch or attach: starts capture when the settings ask for it, and stops a
/// recording the settings no longer ask for once the replacement succeeded.
async fn reconcile_flow_capture(state: &mut DaemonState) -> Result<(), String> {
    if state.settings.captures_flow() {
        return start_flow_capture_if(state, true).await;
    }
    if state.flow.active() {
        let unsaved = stop_flow_capture(state);
        if unsaved > 0 {
            state.push_action_warning(&format!(
                "flow capture stopped with {unsaved} unsaved step(s)"
            ));
        }
    }
    Ok(())
}

/// Stops the capture this session owns, discarding its HAR recording, and
/// reports the steps no save covers.
fn stop_flow_capture(state: &mut DaemonState) -> usize {
    state.har_recording = false;
    state.har_entries.clear();
    state.har_progress.clear();
    state.har_body_total_bytes = 0;
    state.flow.end_capture()
}

/// Whether this session may record flows passively, and how. A passive
/// recording keeps a small slice of a session's traffic so a flow can be
/// distilled when it closes, so it stays off a browser the user drives, a
/// session that carries their profile or restored state, one already recording
/// a flow by hand or into a HAR, and any session whose policy would refuse a
/// HAR recording or ask a human first.
pub(crate) fn should_enable_passive_flow(state: &DaemonState) -> Option<FlowAutoMode> {
    if state.session_ran_script {
        return None;
    }
    let mode = flow_auto_mode(state)?;
    let (policy_allows, confirmation_free) = passive_clearances(state);
    let facts = PassiveFacts {
        cdp_session: state.browser.is_some() && state.protocol() == Some(Protocol::Cdp),
        local_connection: state.settings.connection() == Connection::Local,
        // A profile, a storage state, or a restore key holds a user's sessions
        // in the browser, so the session is not the anonymous throwaway a
        // passive recording assumes. A session that logged in or set cookies
        // holds one too.
        carries_user_sessions: state.settings.restore().key.is_some()
            || [Key::Profile, Key::StorageState]
                .iter()
                .any(|key| names_a_target(state.settings.get(*key)))
            || state.session_touched_auth,
        busy: state.flow.active() || state.har_recording,
        policy_allows,
        confirmation_free,
    };
    passive_gate(mode, facts)
}

/// The actions a passive recording stands in for: reading the network the way
/// a HAR recording does, and writing a flow the way `flow save` does. Passive
/// recording needs the clearances of both, so a policy that guards either one
/// guards this too.
const PASSIVE_POLICY_ACTIONS: &[&str] = &["har_start", "flow_save"];
/// The confirmations that would put a human in the loop for either.
const PASSIVE_CONFIRM_ACTIONS: &[&str] = &[
    "har_start",
    "har_stop",
    "network",
    "har",
    "flow_save",
    "flow",
];

/// Whether the session's policy and confirmations allow a passive recording:
/// no action it stands in for is denied, and none asks a human first.
pub(crate) fn passive_clearances(state: &DaemonState) -> (bool, bool) {
    let policy_allows = state.policy.as_ref().is_none_or(|policy| {
        PASSIVE_POLICY_ACTIONS
            .iter()
            .all(|action| matches!(policy.check(action), PolicyResult::Allow))
    });
    let confirmation_free = state.confirm_actions.as_ref().is_none_or(|confirm| {
        !PASSIVE_CONFIRM_ACTIONS
            .iter()
            .any(|action| confirm.requires_confirmation(action))
    });
    (policy_allows, confirmation_free)
}

/// What a passive-recording decision is made from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PassiveFacts {
    /// The session drives a CDP browser.
    pub cdp_session: bool,
    /// The browser is one this session launched, not one it attached to.
    pub local_connection: bool,
    /// A profile, a storage state, or a restore key holds a user's sessions.
    pub carries_user_sessions: bool,
    /// A manual capture or the user's HAR recording owns the recorder.
    pub busy: bool,
    pub policy_allows: bool,
    pub confirmation_free: bool,
}

/// The gate itself: passive recording needs a CDP browser the session launched,
/// an anonymous session unless the environment says otherwise, a recorder
/// nobody else holds, and the same policy and confirmation clearances a HAR
/// recording needs.
pub(crate) fn passive_gate(mode: FlowAutoMode, facts: PassiveFacts) -> Option<FlowAutoMode> {
    if !facts.cdp_session || !facts.local_connection || facts.busy {
        return None;
    }
    if facts.carries_user_sessions && mode != FlowAutoMode::Always {
        return None;
    }
    if !facts.policy_allows || !facts.confirmation_free {
        return None;
    }
    Some(mode)
}

/// Whether a setting names a target, as `-p ""` clearing it does not.
fn names_a_target(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).and_then(named).is_some()
}

/// Whether a command hands the session a credential of the user's: a login, a
/// cookie or storage write, a saved state file, a vault entry, HTTP auth, or a
/// header that carries one. The browser holds their account from then on, so it
/// is no longer the anonymous throwaway a passive recording assumes.
///
/// Every way a session becomes authenticated belongs here. The launch flags
/// (`--profile`, `--state`, `--restore`) are read by `should_enable_passive_flow`
/// instead; this list is what a command can do once the session is open.
fn command_uses_credentials(action: &str, cmd: &Value) -> bool {
    if matches!(
        action,
        "auth_login"
            | "auth_save"
            | "cookies_set"
            // A saved state file carries the cookies and storage of a signed-in
            // session, so loading one signs this session in.
            | "state_load"
            | "storage_set"
            | "credentials_set"
            | "credentials"
    ) {
        return true;
    }
    if !matches!(action, "headers" | "navigate" | "route") {
        return false;
    }
    let has_cred_or_cookie_headers = |val: Option<&Value>| match val {
        Some(Value::Object(headers)) => headers
            .keys()
            .any(|name| is_credential_header(name) || name.eq_ignore_ascii_case("set-cookie")),
        Some(Value::Array(pairs)) => pairs.iter().any(|pair| {
            pair.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    is_credential_header(name) || name.eq_ignore_ascii_case("set-cookie")
                })
        }),
        _ => false,
    };
    has_cred_or_cookie_headers(cmd.get("headers"))
        || has_cred_or_cookie_headers(cmd.get("response").and_then(|r| r.get("headers")))
}

fn url_carries_opaque_source(cmd: &Value) -> bool {
    cmd.get("url").and_then(Value::as_str).is_some_and(|raw| {
        let trimmed = raw.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        lower.starts_with("javascript:") || lower.starts_with("data:")
    })
}

/// Whether a command carries opaque script, style, response body, or inline
/// code URL that passive recording must never persist automatically (even
/// under `AGENT_BROWSER_FLOW_AUTO=1`), because embedded tokens inside opaque
/// source cannot be detected by field-oriented redaction.
pub(crate) fn command_carries_script(action: &str, cmd: &Value) -> bool {
    matches!(
        action,
        "evaluate"
            | "evalhandle"
            | "waitforfunction"
            | "addscript"
            | "addinitscript"
            | "addstyle"
            | "setcontent"
            | "expose"
    ) || (action == "wait" && (waits_for_script(cmd) || cmd.get("function").is_some()))
        || (action == "route"
            && (cmd.get("body").is_some()
                || cmd.get("response").and_then(|r| r.get("body")).is_some()))
        || url_carries_opaque_source(cmd)
}

fn header_map_has_set_cookie(headers: Option<&Value>) -> bool {
    headers
        .and_then(Value::as_object)
        .is_some_and(|map| map.keys().any(|k| k.eq_ignore_ascii_case("set-cookie")))
}

fn headers_text_has_set_cookie(headers_text: Option<&Value>) -> bool {
    headers_text.and_then(Value::as_str).is_some_and(|text| {
        text.lines().any(|line| {
            line.split_once(':')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("set-cookie"))
        })
    })
}

fn header_map_has_credentials(headers: Option<&Value>) -> bool {
    headers
        .and_then(Value::as_object)
        .is_some_and(|map| map.keys().any(|k| is_network_credential_header(k)))
}

fn associated_cookies_sent(cookies: Option<&Value>) -> bool {
    cookies.and_then(Value::as_array).is_some_and(|list| {
        list.iter().any(|entry| {
            entry
                .get("blockedReasons")
                .and_then(Value::as_array)
                .is_none_or(|reasons| reasons.is_empty())
        })
    })
}

/// Whether a browser CDP network event shows the session received a cookie or
/// sent credential-bearing request headers, including document navigations,
/// redirects, and requests excluded from `passive_entries`.
pub(crate) fn network_event_touches_auth(method: &str, params: &Value) -> bool {
    match method {
        "Network.responseReceivedExtraInfo" => {
            header_map_has_set_cookie(params.get("headers"))
                || headers_text_has_set_cookie(params.get("headersText"))
        }
        "Network.responseReceived" => {
            let response = params.get("response");
            header_map_has_set_cookie(response.and_then(|r| r.get("headers")))
                || headers_text_has_set_cookie(response.and_then(|r| r.get("headersText")))
        }
        "Network.requestWillBeSent" => {
            let redirect = params.get("redirectResponse");
            header_map_has_set_cookie(redirect.and_then(|r| r.get("headers")))
                || headers_text_has_set_cookie(redirect.and_then(|r| r.get("headersText")))
                || header_map_has_credentials(params.get("request").and_then(|r| r.get("headers")))
        }
        "Network.requestWillBeSentExtraInfo" => {
            header_map_has_credentials(params.get("headers"))
                || associated_cookies_sent(params.get("associatedCookies"))
        }
        "Network.webSocketWillSendHandshakeRequest" => {
            header_map_has_credentials(params.get("request").and_then(|r| r.get("headers")))
        }
        "Network.webSocketHandshakeResponseReceived" => {
            let response = params.get("response");
            header_map_has_set_cookie(response.and_then(|r| r.get("headers")))
                || headers_text_has_set_cookie(response.and_then(|r| r.get("headersText")))
        }
        _ => false,
    }
}

/// Marks the session as holding the user's account, and drops a passive
/// recording that can no longer stand behind a flow. The explicit
/// `AGENT_BROWSER_FLOW_AUTO=1` opt-in keeps recording a session the user chose
/// to record anyway.
fn note_session_auth(state: &mut DaemonState) {
    state.session_touched_auth = true;
    if state.flow_passive && flow_auto_mode(state) != Some(FlowAutoMode::Always) {
        disable_passive_flow(state);
    }
}

fn note_credentials(action: &str, cmd: &Value, state: &mut DaemonState) {
    if command_carries_script(action, cmd) {
        state.session_ran_script = true;
        state.session_touched_auth = true;
        if state.flow_passive {
            disable_passive_flow(state);
        }
        return;
    }
    if !command_uses_credentials(action, cmd) {
        return;
    }
    note_session_auth(state);
}

/// Whether a header name carries a credential rather than page metadata. A
/// flow drops these from a saved request for the same reason.
/// Whether a caller-supplied header name carries a credential rather than page
/// metadata. Never exempts publishable search keys, since a caller may pass a
/// private admin key via `--headers` or `headers`.
fn is_credential_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization"
        || lower == "proxy-authorization"
        || lower == "cookie"
        || lower.contains("token")
        || lower.contains("csrf")
        || lower.contains("api-key")
        || lower.contains("apikey")
}

/// Whether a browser-observed network request header carries a credential.
/// Keeps the publishable-key exception (`x-algolia-api-key`) used by page-side
/// public search requests while still treating caller-supplied keys as auth.
fn is_network_credential_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if super::flow::PUBLISHABLE_KEY_HEADERS.contains(&lower.as_str()) {
        return false;
    }
    is_credential_header(name)
}

/// Start recording passively, from an empty recording.
fn enable_passive_flow(state: &mut DaemonState) {
    state.flow_passive = true;
    state.passive_entries.clear();
    state.passive_body_bytes = 0;
    state.passive_overflow = false;
    state.passive_page = None;
    state.flow.begin_passive(None);
}

/// Stop recording passively and drop what only a distilled flow used.
fn disable_passive_flow(state: &mut DaemonState) {
    state.flow_passive = false;
    state.passive_entries.clear();
    state.passive_body_bytes = 0;
    state.passive_overflow = false;
    state.passive_page = None;
    state.flow.end_passive();
}

/// Brings passive recording in line with a command that has passed every gate,
/// and reports whether the session records passively now.
fn reconcile_passive_flow(state: &mut DaemonState) -> bool {
    if state.flow.active() {
        if state.flow_passive {
            disable_passive_flow(state);
        }
        return false;
    }
    match should_enable_passive_flow(state) {
        Some(_) => {
            if !state.flow_passive {
                enable_passive_flow(state);
            }
            true
        }
        None => {
            if state.flow_passive {
                disable_passive_flow(state);
            }
            false
        }
    }
}

/// What a passive recording keeps of the traffic it sees: the entries a flow
/// can replay, the bytes of bodies it holds, and whether it lost traffic a flow
/// needed. The pieces are borrowed apart from the state so the CDP event loop
/// can keep its receiver borrowed.
struct PassiveSink<'a> {
    page: Option<&'a str>,
    entries: &'a mut Vec<HarEntry>,
    body_bytes: &'a mut usize,
    overflow: &'a mut bool,
}

impl PassiveSink<'_> {
    /// Mark the recording as one that dropped traffic a flow would have used.
    fn lost(&mut self) {
        *self.overflow = true;
    }
}

/// Records a request while passive recording is on: only a first-party
/// `XHR`/`Fetch`, never before the user has acted on the page, and never more
/// than [`PASSIVE_MAX_ENTRIES`]. Returns whether the entry was kept, so the
/// caller can tag it to the step that made it, and flags the recording when
/// the budget refused a request a flow could have replayed. The pieces are
/// passed apart from the state so the CDP event loop can keep its receiver
/// borrowed.
fn keep_passive_request(
    recording: bool,
    interactive: bool,
    sink: &mut PassiveSink<'_>,
    entry: HarEntry,
) -> bool {
    if !recording || !interactive {
        return false;
    }
    if !matches!(entry.resource_type.as_str(), "XHR" | "Fetch") {
        return false;
    }
    let Some(page) = sink.page else {
        return false;
    };
    if !super::flow::HostPolicy::from_start(page).allows_url(&entry.url) {
        return false;
    }
    if sink.entries.len() >= PASSIVE_MAX_ENTRIES {
        sink.lost();
        return false;
    }
    // A request body is held as well as the response: a large upload must not
    // grow daemon memory, and a body the caps refuse leaves the flow without
    // the values a run would send, so the session saves nothing.
    let sent = entry.post_data.as_ref().map(String::len).unwrap_or(0);
    if sent > PASSIVE_MAX_BODY_BYTES || *sink.body_bytes + sent > PASSIVE_MAX_TOTAL_BODY_BYTES {
        sink.lost();
        return false;
    }
    *sink.body_bytes += sent;
    sink.entries.push(entry);
    true
}

/// Records one request of a passive session: the entry when a flow can replay
/// it, and the write when the request sends one no entry will stand for. A
/// native form POST is a `Document` navigation, a beacon is a `Ping`, and an
/// action on another origin is outside the flow's host policy: none of them is
/// kept, yet replaying the recorded step sends each one again. Noting the write
/// makes the flow list it, so a run has to be allowed to send it, and a
/// read-only session saves no such flow at all. Returns whether the request was
/// kept as an entry.
fn record_passive_request(
    recorder: &mut super::flow::FlowRecorder,
    interactive: bool,
    sink: &mut PassiveSink<'_>,
    request_id: &str,
    entry: HarEntry,
) -> bool {
    let wall_time = entry.wall_time;
    let method = entry.method.clone();
    let url = entry.url.clone();
    let unkept_write = super::flow::is_unkept_write(&method, &url, entry.post_data.as_deref());
    let kept = keep_passive_request(true, interactive, sink, entry);
    if kept {
        if !recorder.tag(request_id, wall_time) && unkept_write {
            sink.lost();
        }
    } else if unkept_write && recorder.note_unkept_write(wall_time, &method, &url) {
        // The page sent more writes than the recording lists, so the flow it
        // would distil no longer carries every write the session sends: the
        // recording counts as overflowing and nothing is saved from it.
        sink.lost();
    }
    kept
}

/// Applies `Network.loadingFinished` to a passive entry and returns whether its
/// response body should be fetched. A JSON answer larger than
/// [`PASSIVE_MAX_BODY_BYTES`] is not fetched, and marks `overflow` so an
/// incomplete recording is never distilled into a saved flow.
fn finish_passive_entry(
    entry: &mut HarEntry,
    timestamp: Option<f64>,
    encoded_data_length: Option<i64>,
    overflow: &mut bool,
) -> bool {
    if let Some(ts) = timestamp {
        entry.loading_finished_timestamp = Some(ts);
    }
    if let Some(len) = encoded_data_length {
        entry.response_body_size = len;
    }
    let json_answer = entry.response_body.is_none()
        && entry.status.is_some_and(|s| (200..300).contains(&s))
        && entry.mime_type.to_ascii_lowercase().contains("json");
    if !json_answer {
        return false;
    }
    if entry.response_body_size > PASSIVE_MAX_BODY_BYTES as i64 {
        *overflow = true;
        return false;
    }
    true
}

/// Fetches the response bodies a passive flow reads back, under its own small
/// budget, and keeps the recording honest: an answer the recording had to have
/// and could not read leaves the session saving nothing, because a flow whose
/// expected answer is missing would be written without the check a run makes,
/// and a failure envelope could hide in the gap. The pieces are passed apart
/// from the state so the CDP event loop can keep its receiver borrowed.
async fn fetch_passive_bodies(
    browser: Option<&super::browser::BrowserManager>,
    entries: &mut [HarEntry],
    body_bytes: &mut usize,
    overflow: &mut bool,
    requests: &[(String, Option<String>)],
) {
    let mut to_fetch: Vec<(String, Option<String>)> = Vec::new();
    for (request_id, session_id) in requests {
        let Some(entry) = entries.iter().rev().find(|e| &e.request_id == request_id) else {
            continue;
        };
        if entry.response_body.is_some() {
            continue;
        }
        let size = entry.response_body_size.max(0) as usize;
        if size > PASSIVE_MAX_BODY_BYTES || *body_bytes + size > PASSIVE_MAX_TOTAL_BODY_BYTES {
            // A body the budget cannot hold leaves the flow without the answer
            // a run checks, so the session saves nothing.
            *overflow = true;
            continue;
        }
        to_fetch.push((request_id.clone(), session_id.clone()));
    }

    let wanted = to_fetch.len();
    let mut fetched: Vec<(String, String, bool)> = Vec::new();
    let mut lost = 0usize;
    match browser {
        Some(mgr) => {
            let active_sid = mgr.active_session_id().ok().map(String::from);
            for (request_id, event_sid) in to_fetch {
                let Some(sid) = event_sid.or_else(|| active_sid.clone()) else {
                    lost += 1;
                    continue;
                };
                let Ok(result) = mgr
                    .client
                    .send_command(
                        "Network.getResponseBody",
                        Some(json!({ "requestId": &request_id })),
                        Some(&sid),
                    )
                    .await
                else {
                    lost += 1;
                    continue;
                };
                let base64_encoded = result
                    .get("base64Encoded")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match result.get("body").and_then(|v| v.as_str()) {
                    // An answer with no bytes has nothing a run can check, and
                    // no flow request either.
                    Some("") => {}
                    Some(body) => {
                        if body.len() <= PASSIVE_MAX_BODY_BYTES
                            && *body_bytes + body.len() <= PASSIVE_MAX_TOTAL_BODY_BYTES
                        {
                            *body_bytes += body.len();
                            fetched.push((request_id, body.to_string(), base64_encoded));
                        } else {
                            // The body arrived but the budget it must fit in
                            // refused it, so the traffic a flow would check is
                            // incomplete.
                            *overflow = true;
                        }
                    }
                    None => lost += 1,
                }
            }
        }
        None => lost = wanted,
    }

    // Every answer the recording asked for either landed or the session saves
    // nothing: a body the daemon could not read is not evidence of a healthy
    // task.
    if lost > 0 {
        *overflow = true;
    }

    for (request_id, body, base64_encoded) in fetched {
        if let Some(entry) = entries
            .iter_mut()
            .rev()
            .find(|e| e.request_id == request_id)
        {
            entry.response_body = Some(body);
            entry.response_body_base64 = base64_encoded;
        }
    }
}

/// Why a non-CDP backend cannot record a flow.
const FLOW_CAPTURE_PROTOCOL_ERROR: &str = "--capture flow requires a Chrome DevTools Protocol session; Firefox, Safari, Ladybird, iOS, and WebDriver sessions are not supported";

/// Why flow capture cannot run on this launch target, if it cannot.
///
/// Flow capture records through the Chrome DevTools Protocol, so every backend
/// that does not speak CDP is refused before a browser or driver starts.
fn flow_capture_launch_error(
    next: &Running,
    connection: &Connection,
    engine: Option<&str>,
    probe: Option<&Probe>,
) -> Option<String> {
    if !next.captures_flow() {
        return None;
    }
    let webdriver_provider = matches!(
        connection,
        Connection::Provider(provider) if is_webdriver_provider(&provider.to_ascii_lowercase())
    );
    let non_cdp = webdriver_provider
        || engine == Some("firefox")
        || matches!(probe, Some(Probe::Bidi { .. } | Probe::WebDriver));
    non_cdp.then(|| FLOW_CAPTURE_PROTOCOL_ERROR.to_string())
}

/// Why a non-CDP backend cannot replay a flow's recorded commands.
const FLOW_REPLAY_PROTOCOL_ERROR: &str = "flow run requires a Chrome DevTools Protocol session for its replay tier; Firefox, Safari, Ladybird, iOS, and WebDriver sessions are not supported";

/// Why this session cannot replay a flow's recorded commands, if it cannot.
fn flow_replay_launch_error(state: &DaemonState) -> Option<String> {
    match state.protocol() {
        Some(Protocol::Cdp) => None,
        Some(_) => Some(FLOW_REPLAY_PROTOCOL_ERROR.to_string()),
        None => {
            let connection = state.settings.connection();
            let webdriver_provider = matches!(
                &connection,
                Connection::Provider(provider)
                    if is_webdriver_provider(&provider.to_ascii_lowercase())
            );
            (webdriver_provider || state.settings.engine().as_deref() == Some("firefox"))
                .then(|| FLOW_REPLAY_PROTOCOL_ERROR.to_string())
        }
    }
}

/// Rejects capture modes the daemon cannot record, before they are stored or applied.
///
/// Protocol support is checked when a command actually launches or attaches, so
/// a session setting alone never blocks a non-launching command.
fn check_capture_setting(patch: &Patch) -> Result<(), String> {
    if let Some(Value::Array(modes)) = patch.value(Key::Capture) {
        let modes: Vec<String> = modes
            .iter()
            .filter_map(|m| m.as_str().map(String::from))
            .collect();
        super::flow::parse_capture(&modes)?;
    }
    Ok(())
}

/// Whether `patch` turns flow capture on, which starts a HAR recording.
fn patch_enables_flow_capture(patch: &Patch) -> bool {
    patch
        .value(Key::Capture)
        .and_then(Value::as_array)
        .is_some_and(|modes| modes.iter().any(|mode| mode.as_str() == Some("flow")))
}

/// Rejects a state file on a command that aims the session at a browser
/// agent-browser does not launch (#2988). The settings plan would drop the file
/// silently for an attached browser, and replaying it there would replace that
/// browser's login.
fn check_storage_state_setting(state: &DaemonState, patch: &Patch) -> Result<(), String> {
    let Some(path) = patch.value(Key::StorageState).and_then(Value::as_str) else {
        return Ok(());
    };
    if path.trim().is_empty() {
        return Ok(());
    }
    let attach = match state.settings.plan(patch).next.connection() {
        Connection::Cdp(_) => "--cdp",
        Connection::AutoConnect => "--auto-connect",
        Connection::Local | Connection::Provider(_) => return Ok(()),
    };
    Err(format!(
        "{} is not supported with --state because loading saved state into a browser agent-browser attached to replaces its login; {}",
        attach, ATTACHED_SAVED_STATE_HINT
    ))
}

/// Rejects an allowlist that lists no domain, before it is stored or applied.
fn check_allowed_domains_setting(patch: &Patch) -> Result<(), String> {
    match patch.value(Key::AllowedDomains) {
        Some(Value::Array(domains)) => {
            let domains: Vec<&str> = domains.iter().filter_map(Value::as_str).collect();
            network::ensure_allowed_domains_not_empty(&domains)
        }
        _ => Ok(()),
    }
}

async fn handle_launch_for_target(
    cmd: &Value,
    state: &mut DaemonState,
    deadline: std::time::Duration,
    request: LaunchRequest,
) -> Result<Value, String> {
    if cmd.get("cdpUrl").and_then(Value::as_str).is_some()
        || cmd.get("cdpPort").and_then(Value::as_u64).is_some()
        || cmd.get("autoConnect").and_then(Value::as_bool) == Some(true)
        || !cmd
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(provider_is_browser_use)
    {
        return Box::pin(handle_launch_inner_prepared(cmd, state, request)).await;
    }
    let credentials = state.proxy_credentials.read().await.clone();
    let scripts = state.plugin_init_scripts.clone();
    let setup = state.session_setup.clone();
    let result = match tokio::time::timeout(
        deadline,
        Box::pin(handle_launch_inner_prepared(cmd, state, request)),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(browser_use_setup_timeout(state).await),
    };
    if result.is_err() {
        // The stored security settings decide what survives a failed launch, so
        // the live filter follows them.
        let stored = filter_from_settings(&state.settings);
        restore_domain_filter(state, &stored).await;
        *state.proxy_credentials.write().await = credentials;
        state.plugin_init_scripts = scripts;
        state.session_setup = setup;
    }
    result
}

/// Probes a connection target with the session's CDP headers and TLS trust.
///
/// `require_bidi` makes a target the settings select for Firefox fail when it
/// answers another protocol, instead of silently driving it over that protocol.
async fn probe_endpoint(
    target: &str,
    headers: Option<Vec<(String, String)>>,
    trust: crate::tls::TrustOptions,
    require_bidi: bool,
) -> Result<Probe, String> {
    let endpoint = connect::Endpoint::parse(target, headers.unwrap_or_default(), trust)?;
    let probe = connect::probe(&endpoint).await.map_err(|reason| {
        if require_bidi {
            format!(
                "No WebDriver BiDi endpoint at {}; {reason}",
                endpoint.label()
            )
        } else {
            reason
        }
    })?;
    if require_bidi && matches!(&probe, Probe::Cdp(_)) {
        probe.close().await;
        return Err(format!(
            "No WebDriver BiDi endpoint at {}",
            endpoint.label()
        ));
    }
    if require_bidi && matches!(&probe, Probe::Bidi { bound: true, .. }) {
        probe.close().await;
        return Err("The attached BiDi endpoint is already bound to a session, so its browser cannot be verified as Firefox without session.new capabilities. End that session and attach again, or omit the Firefox engine requirement.".to_string());
    }
    Ok(probe)
}

/// Closes a probe's live socket when the command will not use it, instead of
/// leaving it to the `Drop` fallback.
async fn close_prepared(prepared: Option<Probe>) {
    if let Some(probe) = prepared {
        probe.close().await;
    }
}

enum LaunchRequest {
    Planned {
        prepared: Option<Probe>,
        relaunched: bool,
    },
    #[cfg(test)]
    Unplanned,
}

async fn prepare_transition(
    state: &DaemonState,
    patch: &Patch,
    cmd: &Value,
) -> Result<(Option<Probe>, Option<Engine>), String> {
    let provisional = state.settings.plan(patch);
    let connection = provisional.next.connection();
    let contained = state.settings.security().allowed_domains.is_some()
        || provisional.next.security().allowed_domains.is_some()
        || state.domain_filter.read().await.is_some();
    let require_bidi = provisional.next.engine().as_deref() == Some("firefox");
    if let Connection::Cdp(target) = &connection {
        if provisional.next.pin_tab() && (require_bidi || connect::is_bidi_session_url(target)) {
            return Err(ATTACH_PIN_TAB_ERROR.to_string());
        }
        ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
            contained,
            cdp_url: Some(target.as_str()),
            cdp_port: None,
            auto_connect: false,
            profile: None,
            provider_name: None,
            args: &[],
            restore_key: None,
            storage_state: None,
        })?;
        let mut options = provisional.next.launch_options();
        options.ca_cert = provisional
            .next
            .get(Key::CaCert)
            .and_then(Value::as_str)
            .map(String::from);
        validate_ca_cert_launch_mode(&options, provisional.next.engine().as_deref(), true)?;
    }
    let prepared = match &connection {
        Connection::Cdp(target) => Some(
            probe_endpoint(
                target,
                cdp_headers_from_settings(&provisional.next),
                state.trust.clone(),
                require_bidi,
            )
            .await?,
        ),
        _ => None,
    };
    let engine = match prepared.as_ref() {
        Some(Probe::Bidi { .. }) => Some(Engine::Bidi),
        Some(Probe::Cdp(_)) => Some(Engine::Other),
        Some(Probe::WebDriver) => Some(Engine::Undetected),
        None => None,
    };
    let plan = match engine {
        Some(engine) => state
            .settings
            .plan_with_transition(patch, engine, Transition::Replace),
        None => provisional,
    };
    let mut options = plan.next.launch_options();
    options.ca_cert = plan
        .next
        .get(Key::CaCert)
        .and_then(Value::as_str)
        .map(String::from);
    if matches!(&connection, Connection::Provider(_)) {
        if options.ca_cert.is_some() && options.ignore_https_errors {
            return Err("--ca-cert cannot be combined with --ignore-https-errors".to_string());
        }
    } else {
        validate_ca_cert_launch_mode(
            &options,
            plan.next.engine().as_deref(),
            !matches!(&connection, Connection::Local),
        )?;
    }
    if let Some(error) = flow_capture_launch_error(
        &plan.next,
        &connection,
        plan.next.engine().as_deref(),
        prepared.as_ref(),
    ) {
        return Err(error);
    }
    let bidi = matches!(engine, Some(Engine::Bidi))
        || engine.is_none() && plan.next.engine().as_deref() == Some("firefox");
    if bidi {
        let plugins = plan
            .next
            .get(Key::Plugins)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_else(|| plugins_from_command_or_env(cmd));
        check_firefox_launch_flags(&plan.next, &options, &plugins, &connection)?;
        if matches!(&connection, Connection::Cdp(_)) && plan.next.pin_tab() {
            return Err(ATTACH_PIN_TAB_ERROR.to_string());
        }
        let cdp = match &connection {
            Connection::Cdp(target) => Some(target.as_str()),
            _ => None,
        };
        let contained = plan.next.security().allowed_domains.is_some()
            || state.domain_filter.read().await.is_some();
        let restore = cmd
            .get("restoreKey")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .map(String::from)
            .or_else(|| plan.next.restore().key)
            .or_else(|| state.session_name.clone());
        ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
            contained,
            cdp_url: cdp,
            cdp_port: None,
            auto_connect: matches!(&connection, Connection::AutoConnect),
            profile: options.profile.as_deref(),
            provider_name: None,
            args: &options.args,
            restore_key: restore.as_deref(),
            storage_state: options.storage_state.as_deref(),
        })?;
    }
    // An attach that carries a restore key or a state file is refused once any
    // endpoint's protocol is known, before an active browser is closed for
    // relaunch (#2988).
    if !bidi {
        let attach = match &connection {
            Connection::Cdp(_) => Some("--cdp"),
            Connection::AutoConnect => Some("--auto-connect"),
            Connection::Local | Connection::Provider(_) => None,
        };
        if attach.is_some() {
            let restore = cmd
                .get("restoreKey")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .map(String::from)
                .or_else(|| plan.next.restore().key)
                .or_else(|| state.session_name.clone());
            let requested_state = patch
                .value(Key::StorageState)
                .and_then(Value::as_str)
                .or(options.storage_state.as_deref());
            ensure_attached_browser_keeps_its_state(attach, restore.as_deref(), requested_state)?;
        }
    }
    Ok((prepared, engine))
}

/// Why `--pin-tab` is refused on an attached WebDriver session or an attached BiDi browser: the
/// binding cannot be enforced there, so a closed tab would hand later commands to another tab.
const ATTACH_PIN_TAB_ERROR: &str =
    "--pin-tab is not supported on a WebDriver session or an attached BiDi browser; pass --no-pin-tab to disable it";

/// Whether the running backend cannot enforce `--pin-tab`: a WebDriver session this daemon did
/// not start, or a BiDi browser the session attached to.
fn pin_tab_unenforceable(state: &DaemonState) -> bool {
    match state.protocol() {
        Some(Protocol::WebDriver) => !state
            .webdriver
            .as_ref()
            .is_some_and(WebDriverSession::is_owned_session),
        Some(Protocol::Bidi) => state
            .bidi
            .as_ref()
            .is_some_and(bidi::session::BidiSession::is_attached),
        Some(Protocol::Cdp) | None => false,
    }
}

/// Rejects a relaunch into Firefox whose settings it cannot launch with. It runs on the planned
/// settings before the relaunch closes the running browser, so a rejected option leaves it alone.
#[cfg(test)]
fn validate_firefox_relaunch(
    next: &Running,
    plugins: &[crate::plugins::PluginConfig],
) -> Result<(), String> {
    if next.engine().as_deref() != Some("firefox") {
        return Ok(());
    }
    let mut options = next.launch_options();
    options.ca_cert = next
        .get(Key::CaCert)
        .and_then(Value::as_str)
        .map(String::from);
    check_firefox_launch_flags(next, &options, plugins, &next.connection())
}

/// Rejects the options and settings Firefox cannot start or attach with.
fn check_firefox_launch_flags(
    settings: &Running,
    options: &LaunchOptions,
    plugins: &[crate::plugins::PluginConfig],
    connection: &Connection,
) -> Result<(), String> {
    if settings.captures_flow() {
        return Err(FLOW_CAPTURE_PROTOCOL_ERROR.to_string());
    }
    bidi::firefox::validate_firefox_options(options, connection)?;
    bidi::firefox::validate_firefox_settings(
        &settings.enable_features(),
        &settings.init_scripts(),
        plugins,
    )
}

/// Rejects the launch Firefox cannot start or attach with: its flags, a pinned tab it cannot
/// enforce on an attached browser, and an allowlist it cannot enforce. It runs before a relaunch
/// closes the running browser, so a rejected option leaves that browser and its pages alone.
async fn validate_firefox_launch(
    state: &DaemonState,
    options: &LaunchOptions,
    plugins: &[crate::plugins::PluginConfig],
    connection: &Connection,
) -> Result<(), String> {
    check_firefox_launch_flags(&state.settings, options, plugins, connection)?;
    let cdp = match connection {
        Connection::Cdp(cdp) => Some(cdp.as_str()),
        _ => None,
    };
    if cdp.is_some() && state.pin_tab {
        return Err(ATTACH_PIN_TAB_ERROR.to_string());
    }
    let contained = state.domain_filter.read().await.is_some();
    ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
        contained,
        cdp_url: cdp,
        cdp_port: None,
        auto_connect: false,
        profile: options.profile.as_deref(),
        provider_name: None,
        args: &options.args,
        restore_key: state.session_name.as_deref(),
        storage_state: options.storage_state.as_deref(),
    })
}

/// A probed BiDi-capable endpoint a launch attaches to, reusing the link the
/// probe or the WebDriver backend made.
struct BidiAttach {
    link: BidiLink,
}

/// Why a WebDriver endpoint cannot carry a launch it was probed for: no
/// connection target remains on the session to open it again.
const WEBDRIVER_ATTACH_UNSUPPORTED: &str =
    "The session has no connection target for the WebDriver endpoint it probed";

/// Starts or attaches to Firefox with the session's resolved settings.
#[cfg(test)]
async fn launch_firefox(
    state: &mut DaemonState,
    options: LaunchOptions,
    plugins: Vec<crate::plugins::PluginConfig>,
    connection: Connection,
    contained: bool,
    strict_state: bool,
) -> Result<Value, String> {
    launch_bidi_session(
        state,
        options,
        plugins,
        connection,
        contained,
        strict_state,
        None,
    )
    .await
}

/// Starts Firefox itself, or opens a BiDi session on a probed endpoint. An
/// attached browser keeps the socket the probe opened instead of dialing again.
async fn launch_bidi_session(
    state: &mut DaemonState,
    mut options: LaunchOptions,
    plugins: Vec<crate::plugins::PluginConfig>,
    connection: Connection,
    contained: bool,
    strict_state: bool,
    attach: Option<BidiAttach>,
) -> Result<Value, String> {
    if let Err(error) = validate_firefox_launch(state, &options, &plugins, &connection).await {
        return Err(match attach {
            Some(BidiAttach { link }) => reject_bidi_link(link, error).await,
            None => error,
        });
    }
    let cdp = match connection {
        Connection::Cdp(cdp) => Some(cdp),
        _ => None,
    };
    let attached = cdp.is_some();
    options.restrict_webrtc = contained;
    if attached {
        options.proxy = None;
        options.proxy_bypass = None;
        options.proxy_username = None;
        options.proxy_password = None;
        options.storage_state = None;
    }
    store_proxy_credentials(state, &options, !attached).await;
    let storage_state = options.storage_state.clone();
    state.ref_map.invalidate_all_documents();
    state.reset_input_state();
    let setup = if attach.is_some() {
        SessionSetup::default()
    } else {
        state.session_setup.for_owned_firefox_launch(&options)
    };
    let net = bidi::network::NetContext::from_state(
        state,
        setup.extra_headers.clone().unwrap_or_default(),
    );
    let require_firefox = state.settings.engine().as_deref() == Some("firefox");
    let mut session = match attach {
        Some(BidiAttach { link }) => {
            match open_attached_bidi(
                link,
                &options,
                net,
                state.auto_dialog,
                require_firefox,
                &state.pending_teardown,
            )
            .await?
            {
                AttachedWebDriver::Bidi(session) => *session,
                AttachedWebDriver::Classic(classic) => {
                    let engine = state
                        .settings
                        .engine()
                        .unwrap_or_else(|| "webdriver".to_string());
                    adopt_webdriver_session(state, *classic, &engine, None).await?;
                    return Ok(json!({ "backend": "webdriver" }));
                }
            }
        }
        None => {
            BidiSession::launch(
                &options,
                net,
                state.auto_dialog,
                (&setup).into(),
                &state.pending_teardown,
            )
            .await?
        }
    };
    if contained
        || state.proxy_credentials.read().await.is_some()
        || !state.routes.read().await.is_empty()
        || !state.origin_headers.read().await.is_empty()
    {
        if let Err(error) = bidi::network::ensure_intercept(&mut session).await {
            return Err(session.rollback(&state.pending_teardown, error).await);
        }
    }
    state.engine = if attached {
        session.browser_name.to_ascii_lowercase()
    } else {
        state.settings.set(Key::Engine, Value::from("firefox"));
        "firefox".to_string()
    };
    if let Some(target) = cdp {
        state.attached_target = Some(AttachedTarget::BiDi(target));
    }
    write_engine_file(&state.session_id, &state.engine);
    state.launch_identity = Some(state.settings.launch_identity());
    session
        .bidi
        .wake_maintenance_on_events(state.maintenance_wake.clone());
    state.bidi = Some(session);
    if let Err(error) = set_session_pin(state, state.pin_tab) {
        if let Some(session) = state.bidi.take() {
            return Err(session.rollback(&state.pending_teardown, error).await);
        }
        return Err(error);
    }
    state.start_dialog_handler();
    state.update_stream_client().await;
    try_auto_restore_state(state).await;
    load_storage_state_for_launch(state, &storage_state, strict_state).await?;
    state.session_setup = setup;
    Ok(json!({}))
}

/// `alwaysMatch` capabilities for a WebDriver endpoint. Explicit capabilities
/// win over the engine name, which fills `browserName` only when they omit it.
/// A W3C wrapper gets the name inside `alwaysMatch`, and only when neither it
/// nor any `firstMatch` arm names a browser.
fn webdriver_capabilities(engine: Option<&str>, explicit: Option<&Value>) -> Value {
    let mut capabilities = explicit
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let Some(engine) = engine else {
        return capabilities;
    };
    let names_browser = |value: &Value| value.get("browserName").is_some();
    if capabilities.get("alwaysMatch").is_none() && capabilities.get("firstMatch").is_none() {
        if !names_browser(&capabilities) {
            capabilities["browserName"] = json!(engine);
        }
        return capabilities;
    }
    let first_match_names_browser = capabilities
        .get("firstMatch")
        .and_then(Value::as_array)
        .is_some_and(|arms| arms.iter().any(names_browser));
    if !first_match_names_browser && !capabilities.get("alwaysMatch").is_some_and(names_browser) {
        if let Some(always_match) = capabilities
            .as_object_mut()
            .map(|root| root.entry("alwaysMatch").or_insert_with(|| json!({})))
            .and_then(Value::as_object_mut)
        {
            always_match.insert("browserName".to_string(), json!(engine));
        }
    }
    capabilities
}

/// The endpoint a session's connection names, which keys the WebDriver
/// capabilities the session was opened with.
fn endpoint_key(connection: Connection) -> Option<Connection> {
    match connection {
        Connection::Cdp(_) | Connection::Provider(_) => Some(connection),
        Connection::Local | Connection::AutoConnect => None,
    }
}

/// Extracts the normalized lowercase `Host` override value from a header list.
fn host_header_value(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim().to_ascii_lowercase())
}

/// Effective `Host` override sent to the active endpoint, from `cmd` or session headers.
fn effective_host_header(state: &DaemonState, cmd: Option<&Value>) -> Option<String> {
    if let Some(headers) = cmd.and_then(cdp_headers_from_command) {
        return host_header_value(&headers);
    }
    let headers = match state.settings.connection() {
        Connection::Cdp(endpoint) => {
            cdp_headers_for(state, &endpoint).or_else(|| cdp_headers_from_settings(&state.settings))
        }
        _ => cmd
            .and_then(|c| c.get("cdpUrl").and_then(Value::as_str))
            .and_then(|endpoint| cdp_headers_for(state, endpoint))
            .or_else(|| cdp_headers_from_settings(&state.settings)),
    };
    headers.as_deref().and_then(host_header_value)
}

/// Destination key binding cached WebDriver capabilities to both endpoint and effective `Host`.
fn capabilities_key(
    state: &DaemonState,
    cmd: Option<&Value>,
) -> Option<(Connection, Option<String>)> {
    let key = endpoint_key(state.settings.connection())?;
    let host = effective_host_header(state, cmd);
    Some((key, host))
}

/// The `--capabilities` object a command names, when it applies to the active
/// session destination. Ambient env/config capabilities carry `capabilitiesTarget`
/// and are ignored once the session points at a different endpoint, provider, or `Host`.
fn explicit_capabilities<'a>(state: &DaemonState, cmd: &'a Value) -> Option<&'a Value> {
    let caps = cmd.get("capabilities").filter(|value| value.is_object())?;
    if let Some(target) = cmd.get("capabilitiesTarget").and_then(Value::as_str) {
        if effective_host_header(state, Some(cmd)).is_some() {
            return None;
        }
        let active = match endpoint_key(state.settings.connection())? {
            Connection::Cdp(endpoint) => format!("cdp:{}", endpoint.trim()),
            Connection::Provider(provider) => format!("provider:{}", provider.trim()),
            Connection::Local | Connection::AutoConnect => return None,
        };
        if active != target {
            return None;
        }
    }
    Some(caps)
}

/// The capabilities a WebDriver open on the session's endpoint sends: the
/// command's own object, or else the one the running session on that exact
/// `(endpoint, Host)` destination was opened with, so a relaunch keeps them.
fn requested_capabilities(state: &DaemonState, cmd: &Value) -> Option<Value> {
    if let Some(explicit) = explicit_capabilities(state, cmd) {
        return Some(explicit.clone());
    }
    let (key, host) = capabilities_key(state, Some(cmd))?;
    match &state.active_capabilities {
        Some((opened_for, opened_host, capabilities))
            if *opened_for == key && *opened_host == host && !capabilities.is_null() =>
        {
            Some(capabilities.clone())
        }
        _ => None,
    }
}

/// Whether the command names capabilities other than the ones the session's
/// WebDriver endpoint was opened with, which makes the running session stale.
fn webdriver_capabilities_changed(state: &DaemonState, cmd: &Value) -> bool {
    let Some(explicit) = explicit_capabilities(state, cmd) else {
        return false;
    };
    match (
        &state.active_capabilities,
        capabilities_key(state, Some(cmd)),
    ) {
        (Some((opened_for, opened_host, opened)), Some((key, host))) => {
            *opened_for == key && *opened_host == host && opened != explicit
        }
        _ => false,
    }
}

/// Records the capabilities a WebDriver endpoint was just opened with, bound to
/// both the connection target and any effective `Host` header override.
fn remember_webdriver_capabilities(state: &mut DaemonState, capabilities: Option<Value>) {
    if let Some((key, host)) = capabilities_key(state, None) {
        state.active_capabilities = Some((key, host, capabilities.unwrap_or(Value::Null)));
    }
}

type CapabilityMap = Map<String, Value>;

#[derive(Default)]
struct Capabilities {
    always: CapabilityMap,
    first: Option<Vec<CapabilityMap>>,
}

impl Capabilities {
    fn normalize(input: Option<&Value>) -> Result<Self, String> {
        let Some(input) = input else {
            return Ok(Self::default());
        };
        let mut always = input
            .as_object()
            .cloned()
            .ok_or("Capabilities must be an object")?;
        let first = match always.remove("firstMatch") {
            None => None,
            Some(Value::Array(arms)) => Some(
                arms.into_iter()
                    .map(|arm| match arm {
                        Value::Object(arm) => Ok(arm),
                        _ => Err("Capabilities firstMatch entries must be objects"),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(_) => return Err("Capabilities firstMatch must be an array".to_string()),
        };
        match always.remove("alwaysMatch") {
            None => {}
            Some(Value::Object(wrapped)) => always.extend(wrapped),
            Some(_) => return Err("Capabilities alwaysMatch must be an object".to_string()),
        }
        Ok(Self { always, first })
    }
}

/// Merges WebDriver capability sets without repeating a key across W3C match sections.
fn merge_capabilities(defaults: Option<&Value>, explicit: Option<&Value>) -> Result<Value, String> {
    let defaults = Capabilities::normalize(defaults)?;
    let explicit = Capabilities::normalize(explicit)?;
    let mut first = explicit.first.unwrap_or_else(|| {
        let mut arms = defaults.first.unwrap_or_else(|| vec![Map::new()]);
        for arm in &mut arms {
            arm.retain(|key, _| !explicit.always.contains_key(key));
        }
        arms
    });
    let mut always = merge_capability_maps(defaults.always, explicit.always);
    let overlapping: Vec<_> = always
        .keys()
        .filter(|key| first.iter().any(|arm| arm.contains_key(*key)))
        .cloned()
        .collect();
    for key in overlapping {
        if let Some(common) = always.remove(&key) {
            for arm in &mut first {
                let merged = match arm.remove(&key) {
                    Some(value) => merge_capability_values(common.clone(), value),
                    None => common.clone(),
                };
                arm.insert(key.clone(), merged);
            }
        }
    }
    Ok(json!({"alwaysMatch": always, "firstMatch": first}))
}

fn merge_capability_maps(mut base: CapabilityMap, overlay: CapabilityMap) -> CapabilityMap {
    for (key, value) in overlay {
        let merged = match base.remove(&key) {
            Some(existing) => merge_capability_values(existing, value),
            None => value,
        };
        base.insert(key, merged);
    }
    base
}

fn merge_capability_values(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            Value::Object(merge_capability_maps(base, overlay))
        }
        (_, overlay) => overlay,
    }
}

/// Closes a BiDi link an attach will not use and returns `error`, with any
/// close failure added to it.
async fn reject_bidi_link(link: BidiLink, error: String) -> String {
    match link.close().await {
        Ok(()) => error,
        Err(close_error) => format!(
            "{} (also failed to close the BiDi session: {})",
            error, close_error
        ),
    }
}

/// Closes a WebDriver session an attach will not adopt and returns `error`,
/// with any close failure added to it.
async fn reject_webdriver_session(
    pending: &TeardownQueue,
    session: WebDriverSession,
    error: &str,
) -> String {
    let (result, driver) = session.close_with_driver(Some(pending)).await;
    match finish_process_close(pending, result, driver.map(SessionProcess::Driver)).await {
        Ok(()) => error.to_string(),
        Err(close_error) => format!(
            "{} (also failed to close the WebDriver session: {})",
            error, close_error
        ),
    }
}

enum AttachedWebDriver {
    Bidi(Box<BidiSession>),
    Classic(Box<WebDriverSession>),
}

async fn open_attached_bidi(
    link: BidiLink,
    options: &LaunchOptions,
    net: bidi::network::NetContext,
    auto_dialog: bool,
    require_firefox: bool,
    pending: &TeardownQueue,
) -> Result<AttachedWebDriver, String> {
    let needs_interception = net.needs_request_intercept().await;
    match BidiSession::open_with_fallback(
        link,
        options,
        net,
        auto_dialog,
        bidi::emulation::Settings::default(),
        require_firefox,
        pending,
    )
    .await
    {
        Ok(session) => Ok(AttachedWebDriver::Bidi(Box::new(session))),
        Err(OpenFallbackError::Failed(message)) => Err(message),
        Err(OpenFallbackError::Fallback { message, classic }) => {
            let classic = *classic;
            let session = WebDriverSession::with_driver(classic.client, classic.owned_driver);
            if require_firefox || needs_interception {
                Err(reject_webdriver_session(pending, session, &message).await)
            } else {
                Ok(AttachedWebDriver::Classic(Box::new(session)))
            }
        }
    }
}

/// Adopts a classic WebDriver session the backend opened, for an attach or a
/// driver provider, and records the engine the session reports. A pinned tab
/// cannot be enforced on a session the daemon did not start, so that session is
/// closed and the attach refused.
async fn adopt_webdriver_session(
    state: &mut DaemonState,
    session: WebDriverSession,
    engine: &str,
    provider: Option<&str>,
) -> Result<(), String> {
    if state.settings.pin_tab() && !session.is_owned_session() {
        return Err(reject_webdriver_session(
            &state.pending_teardown,
            session,
            ATTACH_PIN_TAB_ERROR,
        )
        .await);
    }
    if state.domain_filter.read().await.is_some() {
        return Err(reject_webdriver_session(
            &state.pending_teardown,
            session,
            "--allowed-domains is not supported with WebDriver Classic because containment cannot be enforced",
        )
        .await);
    }
    if !state.routes.read().await.is_empty() {
        return Err(reject_webdriver_session(
            &state.pending_teardown,
            session,
            "Active network routes are not supported with WebDriver Classic because request interception cannot be enforced",
        )
        .await);
    }
    state.reset_input_state();
    state.webdriver = Some(session);
    state.engine = engine.to_string();
    write_engine_file(&state.session_id, &state.engine);
    write_extensions_file(&state.session_id, &state.settings);
    if let Some(provider) = provider {
        write_provider_file(&state.session_id, provider);
    }
    state.launch_identity = Some(state.settings.launch_identity());
    state.update_stream_client().await;
    Ok(())
}

async fn adopt_provider_webdriver(
    state: &mut DaemonState,
    opened: Opened,
    engine: &str,
    provider: &str,
) -> Result<&'static str, String> {
    match opened {
        Opened::Bidi { link, .. } => adopt_provider_bidi(state, link, engine, provider).await,
        Opened::Classic(session) => {
            if state.settings.engine().as_deref() == Some("firefox") {
                return Err(reject_webdriver_session(
                    &state.pending_teardown,
                    session,
                    "Provider did not offer WebDriver BiDi for Firefox",
                )
                .await);
            }
            adopt_webdriver_session(state, session, engine, Some(provider)).await?;
            Ok("webdriver")
        }
    }
}

/// Adopts the BiDi session a driver provider's endpoint negotiated. A pinned
/// tab cannot be enforced on a session the daemon did not start, so that link
/// is closed and the attach refused.
async fn adopt_provider_bidi(
    state: &mut DaemonState,
    link: BidiLink,
    engine: &str,
    provider: &str,
) -> Result<&'static str, String> {
    if (state.pin_tab || state.settings.pin_tab())
        && !matches!(link.end, bidi::session::SessionEnd::HttpDelete(_, Some(_)))
    {
        return Err(reject_bidi_link(link, ATTACH_PIN_TAB_ERROR.to_string()).await);
    }
    let options = state.settings.launch_options();
    let headers = state
        .session_setup
        .extra_headers
        .clone()
        .unwrap_or_default();
    let net = bidi::network::NetContext::from_state(state, headers);
    let require_firefox = state.settings.engine().as_deref() == Some("firefox");
    let mut session = match open_attached_bidi(
        link,
        &options,
        net,
        state.auto_dialog,
        require_firefox,
        &state.pending_teardown,
    )
    .await?
    {
        AttachedWebDriver::Bidi(session) => *session,
        AttachedWebDriver::Classic(classic) => {
            adopt_webdriver_session(state, *classic, engine, Some(provider)).await?;
            return Ok("webdriver");
        }
    };
    if state.proxy_credentials.read().await.is_some()
        || !state.routes.read().await.is_empty()
        || !state.origin_headers.read().await.is_empty()
    {
        if let Err(error) = bidi::network::ensure_intercept(&mut session).await {
            return Err(session.rollback(&state.pending_teardown, error).await);
        }
    }
    state.engine = engine.to_string();
    write_engine_file(&state.session_id, &state.engine);
    write_extensions_file(&state.session_id, &state.settings);
    write_provider_file(&state.session_id, provider);
    state.launch_identity = Some(state.settings.launch_identity());
    session
        .bidi
        .wake_maintenance_on_events(state.maintenance_wake.clone());
    state.bidi = Some(session);
    if let Err(error) = set_session_pin(state, state.pin_tab || state.settings.pin_tab()) {
        if let Some(session) = state.bidi.take() {
            return Err(session.rollback(&state.pending_teardown, error).await);
        }
        return Err(error);
    }
    state.start_dialog_handler();
    state.update_stream_client().await;
    Ok("bidi")
}

/// The settings a `launch` command names, as a patch. A client that speaks
/// the launch protocol directly (rather than through the CLI) sets session
/// settings this way; the CLI sends the same settings as a patch on every
/// command.
fn launch_envelope_patch(cmd: &Value, engine: Option<&str>) -> Result<Patch, String> {
    let mut entries: Vec<(Key, Requested)> = Vec::new();
    let mut set = |key: Key, value: Value| entries.push((key, Requested::Set(value)));
    let string = |field: &str| cmd.get(field).and_then(Value::as_str).map(Value::from);
    let flag = |field: &str| cmd.get(field).and_then(Value::as_bool).map(Value::Bool);
    let list = |field: &str| string_array_from_command(cmd, field).map(Value::from);

    match AttachedTarget::named_by(cmd) {
        Some(AttachedTarget::CdpUrl(url) | AttachedTarget::BiDi(url)) => {
            set(Key::Cdp, Value::from(url))
        }
        Some(AttachedTarget::CdpPort(port)) => set(Key::Cdp, Value::from(port.to_string())),
        Some(AttachedTarget::AutoConnect) => set(Key::AutoConnect, Value::Bool(true)),
        Some(AttachedTarget::Provider(provider)) => set(Key::Provider, Value::from(provider)),
        None => {}
    }
    if let Some(headers) = cmd.get("cdpHeaders").filter(|h| h.is_object()) {
        set(Key::CdpHeaders, Value::from(headers.to_string()));
    }
    if let Some(headless) = cmd.get("headless").and_then(Value::as_bool) {
        set(Key::Headed, Value::Bool(!headless));
    }
    for (field, key) in [
        ("profile", Key::Profile),
        ("storageState", Key::StorageState),
        ("executablePath", Key::ExecutablePath),
        ("userAgent", Key::UserAgent),
        ("colorScheme", Key::ColorScheme),
        ("downloadPath", Key::DownloadPath),
        ("caCert", Key::CaCert),
    ] {
        if let Some(value) = string(field) {
            set(key, value);
        }
    }
    let settings_engine = Patch::from_wire(cmd.get("settings"))
        .ok()
        .and_then(|settings| settings.value(Key::Engine).cloned());
    if let Some(engine) = string("engine").or(settings_engine) {
        set(Key::Engine, engine);
    }
    for (field, key) in [
        ("ignoreHTTPSErrors", Key::IgnoreHttpsErrors),
        ("allowFileAccess", Key::AllowFileAccess),
        ("hideScrollbars", Key::HideScrollbars),
        ("smoothScrolling", Key::SmoothScrolling),
        ("webgpu", Key::Webgpu),
        ("webmcp", Key::Webmcp),
        ("noXvfb", Key::NoXvfb),
        ("clearCaCert", Key::ClearCaCert),
    ] {
        if let Some(value) = flag(field) {
            set(key, value);
        }
    }
    for (field, key) in [
        ("args", Key::Args),
        ("extensions", Key::Extensions),
        ("initScripts", Key::InitScripts),
        ("enable", Key::Enable),
        ("capture", Key::Capture),
    ] {
        if let Some(value) = list(field) {
            set(key, value);
        }
    }
    if let Some(proxy) = cmd.get("proxy") {
        let (server, username, password, bypass) = match proxy {
            Value::String(raw) => {
                let parsed = crate::session_settings::parse_proxy(raw);
                (Some(parsed.server), parsed.username, parsed.password, None)
            }
            other => {
                let field = |name: &str| other.get(name).and_then(Value::as_str).map(String::from);
                (
                    field("server"),
                    field("username"),
                    field("password"),
                    field("bypass"),
                )
            }
        };
        for (key, value) in [
            (Key::Proxy, server),
            (Key::ProxyUsername, username),
            (Key::ProxyPassword, password),
            (Key::ProxyBypass, bypass),
        ] {
            if let Some(value) = value {
                set(key, Value::from(value));
            }
        }
    }
    drop(set);
    // Obscura takes its proxy bypass from every launch, so an explicit null
    // clears it.
    if engine == Some("obscura") {
        match cmd.get("proxyBypass") {
            Some(Value::String(bypass)) => {
                entries.retain(|(key, _)| *key != Key::ProxyBypass);
                entries.push((
                    Key::ProxyBypass,
                    Requested::Set(Value::from(bypass.as_str())),
                ));
            }
            Some(Value::Null) => {
                entries.retain(|(key, _)| *key != Key::ProxyBypass);
                entries.push((Key::ProxyBypass, Requested::Default));
            }
            _ => {}
        }
    }
    if let Some(domains) = allowed_domains_from_launch_command(cmd)? {
        entries.push((Key::AllowedDomains, Requested::Set(Value::from(domains))));
    }
    Ok(Patch::from_entries(entries))
}

/// What applying a settings patch did to the session.
#[derive(Default)]
struct SettingsOutcome {
    /// Each change, as reported in `lifecycle.settings.changes`.
    changes: Vec<Value>,
    /// Changes the plan carried into an attach whose engine was not known yet.
    awaiting_engine: Vec<Change>,
    /// The patch asked for a relaunch whether or not anything changed.
    forced: bool,
    /// A running browser was closed so the next launch uses the new settings.
    relaunched_browser: bool,
    /// What to put back if the launch that follows fails.
    pending: Option<PendingSettings>,
    /// The attach record a switch back to a local browser cleared, kept so a
    /// launch the switch does not survive can put it back (#2857).
    cleared_attach: Option<Option<attach_record::AttachVia>>,
}

/// The launch settings in force before a patch, kept until the launch that
/// uses the new ones succeeds.
struct PendingSettings {
    keys: Vec<Key>,
    before: Running,
    proxy_credentials: Option<(String, String)>,
    filter: Option<DomainFilter>,
    ca_cert: Option<EffectiveCaCert>,
    attached: Option<AttachedTarget>,
    cdp_headers: Option<(String, Vec<(String, String)>)>,
    pin: Option<PendingPin>,
}

struct PendingPin {
    pinned: bool,
    binding: Option<tab_binding::TabBinding>,
}

impl PendingPin {
    fn restore(self, state: &mut DaemonState) -> Result<(), String> {
        let running = set_session_pin(state, self.pinned);
        let disk = restore_pin_binding(&state.session_id, self.binding.as_ref());
        state.last_persisted_binding = if disk.is_ok() { self.binding } else { None };
        running.and(disk)
    }
}

impl SettingsOutcome {
    /// Takes the launch half of a patch that was planned before the live half
    /// was applied. The launch changes were reported as pending; they are
    /// replaced by what the launch actually did.
    fn absorb(&mut self, launch: SettingsOutcome) {
        self.changes.retain(|change| {
            change["effect"] == "live" && change["applied"] == true
                || RESTORE_UNIT
                    .iter()
                    .any(|key| change["option"] == spec(*key).name)
        });
        self.changes.extend(launch.changes);
        self.forced = launch.forced;
        self.relaunched_browser = launch.relaunched_browser;
        self.pending = launch.pending;
        self.cleared_attach = self.cleared_attach.take().or(launch.cleared_attach);
        self.awaiting_engine = launch.awaiting_engine;
    }

    /// Takes the in-place changes a pass applied after the gates. They replace
    /// the not-applied report the pre-gate pass made for the same options.
    fn absorb_in_place(&mut self, applied: SettingsOutcome) {
        self.changes.retain(|change| {
            !applied
                .changes
                .iter()
                .any(|in_place| in_place["option"] == change["option"])
        });
        self.changes.extend(applied.changes);
    }

    /// Called when the launch failed and the launch settings were put back.
    fn mark_rolled_back(&mut self, keys: &[Key]) {
        self.relaunched_browser = false;
        self.awaiting_engine.clear();
        let names: Vec<&str> = keys.iter().map(|key| spec(*key).name).collect();
        for change in &mut self.changes {
            if change["option"]
                .as_str()
                .is_some_and(|o| names.contains(&o))
            {
                change["applied"] = json!(false);
            }
        }
    }
}

/// True for the errors that reject a launch because `--allowed-domains` cannot
/// be enforced for it (a profile, a provider, an attach, a replayed state).
fn is_containment_rejection(error: &str) -> bool {
    error.contains("--allowed-domains is not supported")
}

/// Puts back the attach record a switch back to a local browser cleared, once
/// the launch that switch started has failed. A switch the launch does not
/// survive did not happen, so the session keeps the attachment it had.
fn restore_cleared_attachment(
    state: &DaemonState,
    outcome: &mut SettingsOutcome,
) -> Option<String> {
    let failure = |e: String| format!("the attach record could not be restored: {}", e);
    match outcome.cleared_attach.take() {
        Some(Some(via)) => attach_record::save(&state.session_id, &via)
            .err()
            .map(failure),
        Some(None) => {
            // The record was already gone. Keep the attachment the settings
            // roll back to, when they still name one.
            let connection = outcome
                .pending
                .as_ref()
                .map(|pending| pending.before.connection());
            match connection {
                Some(connection) if !matches!(connection, Connection::Local) => {
                    attach_record::record_connection(&state.session_id, &connection)
                        .err()
                        .map(failure)
                }
                _ => None,
            }
        }
        None => None,
    }
}

/// Puts back the launch settings a failed launch tried to use, so later
/// commands launch with what worked before. Live settings stay applied.
///
/// A launch that fails after the filter was installed (the browser would not
/// start) never widens containment: the allowed domains the command asked for
/// stay installed. A launch rejected because the allowed domains cannot be
/// enforced for it is rejected whole, so they are put back too.
///
/// Returns why the stored security settings could not be put back, if so.
async fn rollback_launch_settings(
    state: &mut DaemonState,
    outcome: &mut SettingsOutcome,
    error: &str,
) -> Option<String> {
    let record_error = restore_cleared_attachment(state, outcome);
    let Some(pending) = outcome.pending.take() else {
        return record_error;
    };
    let rejected = is_containment_rejection(error);
    let restored: Vec<Key> = pending
        .keys
        .iter()
        .copied()
        .filter(|key| rejected || spec(*key).persist != Persist::Secured)
        .collect();
    for key in &restored {
        state
            .settings
            .put_back(*key, pending.before.get(*key).cloned());
    }
    if rejected {
        *state.domain_filter.write().await = pending.filter;
    }
    state.effective_ca_cert = pending.ca_cert;
    state.attached_target = pending.attached;
    state.cdp_headers = pending.cdp_headers;
    *state.proxy_credentials.write().await = pending.proxy_credentials;
    outcome.mark_rolled_back(&restored);
    let pin_error = pending
        .pin
        .and_then(|pin| pin.restore(state).err())
        .map(|error| format!("the pin-tab setting could not be restored: {error}"));
    let security_error = rejected
        .then(|| state.store.save(&state.settings.security()).err())
        .flatten()
        .map(|e| format!("the stored security settings could not be restored: {e}"));
    let parts: Vec<String> = [pin_error, security_error, record_error]
        .into_iter()
        .flatten()
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Settles the settings a plan carried into an attach before the engine was known. An attached
/// Firefox took them; for any other browser they are put back and reported as ignored.
fn settle_awaited_settings(state: &mut DaemonState, outcome: &mut SettingsOutcome) {
    let awaited = std::mem::take(&mut outcome.awaiting_engine);
    if awaited.is_empty() || state.bidi.is_some() {
        return;
    }
    for change in awaited {
        state.settings.put_back(change.key, change.running.clone());
        let name = spec(change.key).name;
        outcome
            .changes
            .retain(|reported| reported["option"] != name);
        outcome.changes.push(change.to_ignored_json());
    }
    if state.launch_identity.is_some() {
        state.launch_identity = Some(state.settings.launch_identity());
    }
}

/// What applying the restore unit changed, kept to put it back if the launch
/// that follows fails.
struct RestoreUnitApplied {
    before: Running,
    attached: Option<AttachedTarget>,
    changes: Vec<Value>,
    relaunched_browser: bool,
}

/// Applies the restore key, save policy and checks together. A new key saves
/// and closes the running browser first, under the key and policy it ran with.
/// `gate` says whether the attach record may refuse the transition: a command
/// that launches no browser (a `close`) still applies the whole unit, because
/// it ends the session rather than falling back into a local browser (#2857),
/// and a command that names its own target is judged by that connection (#2857).
async fn apply_restore_unit(
    state: &mut DaemonState,
    unit: &Patch,
    gate: AttachGate<'_>,
) -> Result<RestoreUnitApplied, String> {
    let before = state.settings.clone();
    let attached = state.attached_target.clone();
    let outcome =
        apply_settings_patch_with_engine(state, unit, SettingsPass::Launch, None, gate, false)
            .await?;
    Ok(RestoreUnitApplied {
        before,
        attached,
        changes: outcome.changes,
        relaunched_browser: outcome.relaunched_browser,
    })
}

/// Puts the whole restore unit back and re-derives the restore state from it.
async fn rollback_restore_unit(
    state: &mut DaemonState,
    applied: &RestoreUnitApplied,
    outcome: &mut SettingsOutcome,
) -> Option<String> {
    let cleanup = if state.session_name != applied.before.restore().key
        && has_active_browser_session(state)
    {
        let closed = Box::pin(close_all_browser_backends(state)).await;
        state.ref_map.invalidate_all_documents();
        state.attached_target = applied.attached.clone();
        closed.err().map(|e| {
            state.restore_identity_unresolved = true;
            format!(
                "the browser attached under the new restore key could not be closed, so saving is blocked until a close succeeds: {}",
                e
            )
        })
    } else {
        None
    };
    for key in RESTORE_UNIT {
        state
            .settings
            .put_back(key, applied.before.get(key).cloned());
    }
    apply_restore_settings(state, &RESTORE_UNIT);
    outcome.mark_rolled_back(&RESTORE_UNIT);
    cleanup
}

async fn rollback_launch(
    state: &mut DaemonState,
    applied: &RestoreUnitApplied,
    outcome: &mut SettingsOutcome,
    error: &str,
) -> String {
    let rollback = rollback_launch_settings(state, outcome, error).await;
    let cleanup = rollback_restore_unit(state, applied, outcome).await;
    with_rollback_error(&with_rollback_error(error, rollback), cleanup)
}

/// The launch error with the rollback problem, if any, appended.
fn with_rollback_error(error: &str, rollback: Option<String>) -> String {
    match rollback {
        Some(why) => format!("{} ({})", error, why),
        None => error.to_string(),
    }
}

/// CA trust is compared by content, not by path: the same certificates from
/// another path change nothing, and an edited file at the same path is a
/// change.
fn adjust_ca_patch(state: &mut DaemonState, patch: &mut Patch) -> Result<(), String> {
    let Some(path) = patch
        .value(Key::CaCert)
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return Ok(());
    };
    let requested = resolve_effective_ca_cert(&json!({ "caCert": path }), state)?;
    let digest = |ca: &Option<EffectiveCaCert>| ca.as_ref().map(|ca| *ca.bundle.digest());
    let running_path = state.settings.get(Key::CaCert).and_then(Value::as_str);
    match ca_trust_change(
        running_path,
        digest(&state.effective_ca_cert),
        &path,
        digest(&requested),
    ) {
        CaTrustChange::Unchanged => {
            patch.remove(Key::CaCert);
            state.settings.set(Key::CaCert, Value::from(path));
        }
        CaTrustChange::EditedInPlace => patch.mark_changed_in_place(Key::CaCert),
        CaTrustChange::Replaced => {}
    }
    Ok(())
}

/// Persists the pin when a binding exists and returns the previous binding.
fn persist_pin_tab(session_id: &str, pin: bool) -> Result<Option<tab_binding::TabBinding>, String> {
    let before = tab_binding::load(session_id).map_err(|error| {
        format!("cannot read the session tab binding to update the pin state: {error}; delete the binding file to reset the session")
    })?;
    if let Some(binding) = before.as_ref().filter(|binding| binding.pinned != pin) {
        let mut updated = binding.clone();
        updated.pinned = pin;
        tab_binding::save(session_id, &updated).map_err(|error| {
            format!("cannot persist the pin-tab setting: {error}; the change was not applied")
        })?;
    }
    Ok(before)
}

fn restore_pin_binding(
    session_id: &str,
    binding: Option<&tab_binding::TabBinding>,
) -> Result<(), String> {
    if tab_binding::load(session_id)
        .as_ref()
        .is_ok_and(|current| current.as_ref() == binding)
    {
        return Ok(());
    }
    match binding {
        Some(binding) => tab_binding::save(session_id, binding),
        None => match fs::remove_file(tab_binding::binding_path(session_id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        },
    }
}

/// Whether a patch may replace the browser a session attached to with a local
/// one. The attach record exists to stop a fallback launch, so a command that
/// launches no browser has nothing for it to refuse: its restore unit still
/// takes effect as a whole, closing the browser that carried the old key.
#[derive(Clone, Copy)]
enum AttachGate<'a> {
    /// A fallback into a local browser is refused with `attach_required`.
    Enforce,
    /// The command launches no browser, so no fallback replaces anything.
    Skipped,
    /// The command names where it connects, so the record judges that
    /// connection instead of the one the running settings carry: the restore
    /// unit this gate guards never names a target itself, and a reconnect that
    /// also changes the restore key is not a fallback (#2857).
    Requested(&'a Patch),
}

/// Which part of a settings patch a call applies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPass {
    /// Session-level settings, applied before the policy and confirmation gates so they govern the command.
    BeforeGates,
    /// Changes an attached browser takes in place, applied only once the gates have passed.
    InPlace,
    /// The whole plan, applied by a command that launches or attaches.
    Launch,
}

/// Plans `patch` against the session's settings and applies `pass` of the plan.
/// Launch settings are kept only once the launch succeeds (`rollback_launch_settings`
/// puts them back), and a `BeforeGates` pass leaves the attached browser alone.
async fn apply_settings_patch(
    state: &mut DaemonState,
    patch: &Patch,
    pass: SettingsPass,
) -> Result<SettingsOutcome, String> {
    apply_settings_patch_with_engine(state, patch, pass, None, AttachGate::Enforce, false).await
}

async fn apply_settings_patch_with_engine(
    state: &mut DaemonState,
    patch: &Patch,
    pass: SettingsPass,
    engine: Option<crate::session_settings::Engine>,
    gate: AttachGate<'_>,
    needs_launch: bool,
) -> Result<SettingsOutcome, String> {
    let launches = pass == SettingsPass::Launch;
    check_allowed_domains_setting(patch)?;
    let mut patch = patch.clone();
    if launches {
        adjust_ca_patch(state, &mut patch)?;
    }

    let live_bidi = state.protocol() == Some(Protocol::Bidi);
    let full = match engine {
        Some(engine) => state
            .settings
            .plan_with_transition(&patch, engine, Transition::Replace),
        None => state.settings.plan_live(&patch, live_bidi),
    };
    if full.is_empty() && full.ignored.is_empty() {
        // After a daemon restart the stored settings are already local, so an
        // explicit switch back to a local browser (`--no-auto-connect`,
        // `--cdp ""`, `-p ""`) changes nothing. It is still the caller ending
        // the attachment the record remembers, and the launch that follows
        // must not be refused as a fallback (#2857).
        let clears_local = launches
            && patch.clears_connection_targets()
            && matches!(full.next.connection(), Connection::Local);
        let cleared_attach = if clears_local {
            clear_attach_for_local_switch(state)
        } else {
            None
        };
        return Ok(SettingsOutcome {
            cleared_attach,
            ..SettingsOutcome::default()
        });
    }
    let changes_destination = full.next.connection() != state.settings.connection()
        || full.next.engine() != state.settings.engine();
    let stages_pin = changes_destination
        && (has_active_browser_session(state) || matches!(pass, SettingsPass::Launch))
        && full.changes.iter().any(|change| change.key == Key::PinTab);
    let (plan, deferred) = match pass {
        SettingsPass::Launch => (full, Vec::new()),
        SettingsPass::BeforeGates => {
            let deferred: Vec<Value> = full
                .changes
                .iter()
                .filter(|change| {
                    change.effect == Effect::Launch
                        || change.in_place
                        || (stages_pin && change.key == Key::PinTab)
                })
                .map(|change| change.to_json(false))
                .collect();
            let mut live_patch = patch.without_launch_settings_for(state.session_name.as_deref());
            if stages_pin {
                live_patch.remove(Key::PinTab);
            }
            let live = full.live_only(&state.settings);
            let plan = if live
                .changes
                .iter()
                .all(|change| live_patch.get(change.key).is_some())
            {
                live
            } else {
                state
                    .settings
                    .plan_live(&live_patch, live_bidi)
                    .live_only(&state.settings)
            };
            (plan, deferred)
        }
        SettingsPass::InPlace => (full.in_place_only(&state.settings), Vec::new()),
    };
    let ignored: Vec<Value> = plan.ignored.iter().map(|c| c.to_ignored_json()).collect();
    let changed = |key: Key| plan.changes.iter().any(|change| change.key == key);

    let had_browser = has_active_browser_session(state);
    let browser_is_live = state.bidi.as_mut().is_some_and(|ff| !ff.has_exited())
        || state
            .browser
            .as_mut()
            .is_some_and(|mgr| !mgr.has_process_exited() && mgr.client.is_transport_open())
        || state
            .webdriver
            .as_mut()
            .is_some_and(|webdriver| !webdriver.has_exited());
    // `needs_launch` is the dispatcher's decision, which also counts a closed
    // CDP socket as needing a reconnect. Capture must not be stopped before
    // that reconnect succeeds.
    let will_launch = launches && (plan.relaunch || !browser_is_live || needs_launch);
    let connection = plan.next.connection();
    let switch_to_local =
        launches && patch.clears_connection_targets() && matches!(connection, Connection::Local);
    if will_launch && !matches!(gate, AttachGate::Skipped) {
        let (connection, asked_for_local) = match gate {
            AttachGate::Requested(requested_patch) => {
                let connection = state.settings.plan(requested_patch).next.connection();
                let asked_for_local = requested_patch.clears_connection_targets()
                    && matches!(connection, Connection::Local);
                (connection, asked_for_local)
            }
            _ => (connection, switch_to_local),
        };
        let local = if asked_for_local {
            attach_record::LocalLaunch::Requested
        } else {
            attach_record::LocalLaunch::Fallback
        };
        attach_record::ensure_launch_keeps_attachment(&state.session_id, &connection, local)?;
    }

    if plan.next.pin_tab() && !changes_destination && pin_tab_unenforceable(state) {
        return Err(ATTACH_PIN_TAB_ERROR.to_string());
    }

    // Load the CA trust first: a bad bundle fails before anything changes.
    let ca_cert = if changed(Key::CaCert) || changed(Key::ClearCaCert) {
        let request = match plan.next.get(Key::CaCert).and_then(Value::as_str) {
            Some(path) => json!({ "caCert": path }),
            None => json!({ "clearCaCert": true }),
        };
        Some(resolve_effective_ca_cert(&request, state)?)
    } else {
        None
    };

    // The pin binding and the security settings are stored before anything is
    // applied, so a failed write leaves the session as it was and a stored
    // setting never lags the running one. The two writes are not atomic: when
    // the second fails, a pin binding this patch changed is put back.
    let pin = if changed(Key::PinTab) {
        Some(PendingPin {
            pinned: state.pin_tab,
            binding: persist_pin_tab(&state.session_id, plan.next.pin_tab())?,
        })
    } else {
        None
    };
    let next_security = plan.next.security();
    if next_security != state.settings.security() {
        if let Err(e) = state.store.save(&next_security) {
            let mut message = e.to_string();
            if let Some(pin) = &pin {
                if let Err(undo) = restore_pin_binding(&state.session_id, pin.binding.as_ref()) {
                    message.push_str(&format!(
                        "; the pin-tab binding could not be restored: {}",
                        undo
                    ));
                }
            }
            return Err(message);
        }
    }

    let relaunched_browser = plan.relaunch && had_browser;
    let mut changes: Vec<Value> = plan
        .changes
        .iter()
        .map(|change| {
            let applied = match change.effect {
                Effect::Live => true,
                // The domain filter is installed at once, browser or not.
                Effect::Launch => had_browser || change.key == Key::AllowedDomains,
            };
            change.to_json(applied)
        })
        .collect();
    changes.extend(deferred);
    changes.extend(ignored);
    let connection_changed = [Key::Cdp, Key::AutoConnect, Key::Provider, Key::CdpHeaders]
        .into_iter()
        .any(changed);
    let touched: Vec<Key> = plan.changes.iter().map(|change| change.key).collect();
    let was = |key: Key| touched.contains(&key);

    let pending = if will_launch {
        let mut keys: Vec<Key> = plan
            .changes
            .iter()
            .filter(|change| {
                change.effect == Effect::Launch
                    || change.in_place
                    || (stages_pin && change.key == Key::PinTab)
            })
            .map(|change| change.key)
            .collect();
        if keys.contains(&Key::ClearCaCert) {
            keys.push(Key::CaCert);
        }
        if plan.relaunch {
            keys.extend(plan.ignored.iter().map(|change| change.key));
        }
        if !keys.is_empty() || plan.relaunch {
            Some(PendingSettings {
                keys,
                before: state.settings.clone(),
                proxy_credentials: state.proxy_credentials.read().await.clone(),
                filter: state.domain_filter.read().await.clone(),
                ca_cert: state.effective_ca_cert.clone(),
                attached: state.attached_target.clone(),
                cdp_headers: state.cdp_headers.clone(),
                pin: pin.filter(|_| stages_pin),
            })
        } else {
            None
        }
    } else {
        None
    };
    let awaiting_engine = plan.awaiting_engine.clone();
    let (next, relaunch) = (plan.next, plan.relaunch);

    if !will_launch {
        if let Some(ff) = state.bidi.as_mut() {
            if !ff.has_exited() {
                ff.apply_attached_settings(&next.launch_options(), &touched)
                    .await?;
            }
        }
    }

    if was(Key::DefaultTimeout) {
        state.default_timeout_ms = next.default_timeout_ms();
        // Later commands that omit the flag size their wait from the stored
        // config, so keep it in step.
        crate::connection::record_daemon_default_timeout(
            &state.session_id,
            next.get(Key::DefaultTimeout).and_then(Value::as_u64),
        );
    }
    if was(Key::IdleTimeout) {
        state.idle_activity.set_timeout(next.idle_timeout());
        state.idle_activity.mark();
    }
    if was(Key::Background) {
        if let Some(browser) = state.browser.as_mut() {
            browser.background = next.background();
        }
    }
    if was(Key::NoAutoDialog) {
        state.auto_dialog = !next.no_auto_dialog();
        if let Some(ff) = state.bidi.as_mut() {
            ff.auto_dialog
                .store(state.auto_dialog, std::sync::atomic::Ordering::Release);
            ff.auto_dialog_changed.notify_one();
        } else {
            state.start_dialog_handler();
        }
    }
    if was(Key::ActionPolicy) || was(Key::ConfirmActions) || was(Key::AllowedDomains) {
        // An approval asked for under the old rules no longer stands.
        state.pending_confirmation = None;
    }
    if was(Key::ActionPolicy) {
        state.policy = next
            .security()
            .action_policy_path
            .as_deref()
            .map(ActionPolicy::from_path);
    }
    if was(Key::ConfirmActions) {
        state.confirm_actions = next
            .security()
            .confirm_actions
            .as_deref()
            .and_then(ConfirmActions::parse);
    }
    if was(Key::AllowedDomains) {
        *state.domain_filter.write().await = next
            .security()
            .allowed_domains
            .map(|domains| DomainFilter::new(&domains.join(",")));
    }
    if let Some(ca_cert) = ca_cert {
        state.effective_ca_cert = ca_cert;
    }
    if was(Key::PinTab) {
        let pin = next.pin_tab();
        if stages_pin && matches!(pass, SettingsPass::Launch) {
            state.pin_tab = pin;
        } else {
            set_session_pin(state, pin)?;
        }
        // Force a re-persist from the snapshot next time.
        state.last_persisted_binding = None;
    }
    if was(Key::Cdp) || was(Key::CdpHeaders) {
        state.cdp_headers = match (
            next.get(Key::Cdp).and_then(Value::as_str),
            cdp_headers_from_settings(&next),
        ) {
            (Some(endpoint), Some(headers)) => Some((endpoint.to_string(), headers)),
            _ => None,
        };
        let next_key = endpoint_key(next.connection());
        let next_host = state
            .cdp_headers
            .as_ref()
            .and_then(|(_, headers)| host_header_value(headers));
        if state
            .active_capabilities
            .as_ref()
            .is_some_and(|(opened_for, opened_host, _)| {
                next_key
                    .as_ref()
                    .is_none_or(|key| opened_for != key || *opened_host != next_host)
            })
        {
            state.active_capabilities = None;
        }
    }
    if connection_changed {
        state.attached_target = None;
    } else if changed(Key::Engine) {
        if let Some(AttachedTarget::BiDi(target)) = state.attached_target.as_ref() {
            state.attached_target = Some(AttachedTarget::CdpUrl(target.clone()));
        }
    }
    let mut cleared_attach = None;
    if switch_to_local {
        // The caller asked for a local browser, so the session stops driving
        // the browser it attached to. The transition below closes it; a launch
        // that then fails puts the record back.
        cleared_attach = clear_attach_for_local_switch(state);
    }
    // Capture changes take effect once every gate has passed and before
    // `state.settings` is stored, so a refusal leaves the session as it was.
    let capture_change = plan.changes.iter().any(|change| change.key == Key::Capture);
    let capture_on = capture_change && next.captures_flow();
    // Enabling capture starts a HAR recording. A user's recording owns the
    // recorder until they stop it, which must refuse before a relaunch closes
    // the browser as well as before an in-place start.
    if capture_on && !state.flow.active() && state.har_recording {
        return Err(HAR_IN_USE_ERROR.to_string());
    }
    if !will_launch && capture_on && had_browser {
        // A browser the session already drives takes it in place: no relaunch,
        // no reconnect, and a failure leaves the setting unstored. A
        // browserless command on a fresh daemon (such as `flow list`) only
        // stores the setting so the next launch starts capture.
        start_flow_capture_if(state, true).await?;
    }
    if capture_change && !next.captures_flow() && state.flow.active() && !will_launch {
        // Turning capture off in place ends the recording it started, and
        // recorded steps are never dropped silently. On a relaunch the launch
        // that follows can still fail and roll the setting back, so the
        // recorder keeps its steps until that launch succeeds.
        let unsaved = stop_flow_capture(state);
        if unsaved > 0 {
            state.push_action_warning(&format!(
                "flow capture stopped with {unsaved} unsaved step(s)"
            ));
        }
    }
    state.settings = next;
    let mut outcome = SettingsOutcome {
        changes,
        awaiting_engine,
        forced: launches && patch.forces_relaunch(),
        relaunched_browser,
        pending,
        cleared_attach,
    };

    if relaunch && had_browser {
        let _ = auto_save_restore_state(state).await;
        if let Err(e) = close_all_browser_backends(state).await {
            // The old browser may still run under its key: the restore rows
            // keep their old values.
            if let Some(pending) = outcome.pending.as_ref() {
                for key in touched.iter().filter(|key| is_restore_key(**key)) {
                    state
                        .settings
                        .put_back(*key, pending.before.get(*key).cloned());
                }
            }
            let rollback = rollback_launch_settings(state, &mut outcome, &e).await;
            return Err(with_rollback_error(&e, rollback));
        }
        state.ref_map.invalidate_all_documents();
    }
    let restore_rows: Vec<Key> = touched
        .iter()
        .copied()
        .filter(|key| is_restore_key(*key))
        .collect();
    apply_restore_settings(state, &restore_rows);

    Ok(outcome)
}

/// How a requested CA file compares to the trust in effect.
#[derive(Debug, PartialEq)]
enum CaTrustChange {
    /// The same certificates, whichever path they come from.
    Unchanged,
    /// The same path, different certificates.
    EditedInPlace,
    Replaced,
}

fn ca_trust_change(
    running_path: Option<&str>,
    running_digest: Option<[u8; 32]>,
    requested_path: &str,
    requested_digest: Option<[u8; 32]>,
) -> CaTrustChange {
    let same_content = running_digest.is_some() && running_digest == requested_digest;
    let same_path = running_path == Some(requested_path);
    match (same_content, same_path) {
        (true, _) => CaTrustChange::Unchanged,
        (false, true) => CaTrustChange::EditedInPlace,
        (false, false) => CaTrustChange::Replaced,
    }
}

/// Reports what a settings patch did in `lifecycle.settings`. A failed
/// response carries it too, so the caller can see what was applied before the
/// failure.
fn attach_settings_outcome(resp: &mut Value, outcome: &SettingsOutcome) {
    if outcome.changes.is_empty() && !outcome.forced {
        return;
    }
    let report = json!({ "changes": outcome.changes, "forcedRelaunch": outcome.forced });
    if resp.get("success").and_then(Value::as_bool) == Some(false) {
        let data = resp
            .as_object_mut()
            .map(|obj| obj.entry("data").or_insert_with(|| json!({})));
        if let Some(data) = data.and_then(Value::as_object_mut) {
            let lifecycle = data.entry("lifecycle").or_insert_with(|| json!({}));
            if let Some(lifecycle) = lifecycle.as_object_mut() {
                lifecycle.insert("settings".to_string(), report);
            }
        }
        return;
    }
    let Some(data) = resp.get_mut("data").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(lifecycle) = data
        .entry("lifecycle")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    {
        lifecycle.insert("settings".to_string(), report);
    }
}

#[cfg(test)]
async fn handle_launch_inner(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_launch_inner_prepared(cmd, state, LaunchRequest::Unplanned).await
}

async fn handle_launch_inner_prepared(
    cmd: &Value,
    state: &mut DaemonState,
    request: LaunchRequest,
) -> Result<Value, String> {
    let engine = cmd
        .get("engine")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| state.settings.engine());
    let patch = launch_envelope_patch(cmd, engine.as_deref())?;
    let had_browser_before_launch = has_active_browser_session(state);
    let (mut prepared, mut outcome, planned_relaunched) = match request {
        LaunchRequest::Planned {
            prepared,
            relaunched,
        } => (prepared, SettingsOutcome::default(), relaunched),
        #[cfg(test)]
        LaunchRequest::Unplanned => {
            check_capture_setting(&patch)?;
            validate_firefox_relaunch(
                &state.settings.plan(&patch).next,
                &plugins_from_command_or_env(cmd),
            )?;
            let outcome = apply_settings_patch(state, &patch, SettingsPass::Launch).await?;
            (None, outcome, false)
        }
    };
    let had_browser_before_launch = had_browser_before_launch || planned_relaunched;
    let reusable = !outcome.relaunched_browser
        && !planned_relaunched
        && !webdriver_capabilities_changed(state, cmd)
        && match (state.browser.as_mut(), state.webdriver.as_mut()) {
            (Some(mgr), _) => !mgr.has_process_exited() && mgr.is_connection_alive().await,
            (None, Some(webdriver)) => {
                !webdriver.has_exited() && webdriver.is_connection_alive().await
            }
            (None, None) => match state.bidi.as_mut() {
                Some(ff) => !ff.has_exited(),
                None => false,
            },
        };
    if reusable {
        // The running session keeps its socket; the probe this launch prepared
        // has nothing left to attach to.
        close_prepared(prepared.take()).await;
        return Ok(json!({ "launched": true, "reused": true, "relaunchedBrowser": false }));
    }

    // The command's own settings can name the file too (bare `open`).
    let strict_state = patch.value(Key::StorageState).is_some()
        || Patch::from_wire(cmd.get("settings"))
            .is_ok_and(|settings| settings.value(Key::StorageState).is_some());
    match auto_launch_with(
        state,
        plugins_from_command_or_env(cmd),
        cmd,
        strict_state,
        prepared,
    )
    .await
    {
        Ok(LaunchOutcome { extras, .. }) => {
            settle_awaited_settings(state, &mut outcome);
            let mut result = json!({
                "launched": true,
                "relaunchedBrowser": had_browser_before_launch,
            });
            if let (Some(result), Some(extras)) = (result.as_object_mut(), extras.as_object()) {
                result.extend(extras.clone());
            }
            Ok(result)
        }
        Err(e) => {
            let rollback = rollback_launch_settings(state, &mut outcome, &e).await;
            Err(with_rollback_error(&e, rollback))
        }
    }
}

async fn launch_ios(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let device_name = cmd.get("deviceName").and_then(|v| v.as_str());
    let device_udid = cmd.get("udid").and_then(|v| v.as_str());
    let platform_version = cmd.get("platformVersion").and_then(|v| v.as_str());

    // Select device (or use default)
    let device = ios::select_device(device_name, device_udid)?;

    // Boot simulator if it's not real and not already booted
    if !device.is_real && device.state != "Booted" {
        ios::boot_simulator(&device.udid)?;
    }

    let defaults = AppiumManager::build_ios_capabilities(
        Some(&device.udid),
        Some(&device.name),
        platform_version,
    );
    let capabilities = requested_capabilities(state, cmd);
    let merged = merge_capabilities(Some(&defaults), capabilities.as_ref())?;
    let (appium, endpoint) =
        AppiumManager::connect_or_launch(Some(&device.udid), &state.pending_teardown).await?;
    let opened = open_webdriver(
        &endpoint,
        merged,
        Some((OwnedDriver::Appium(appium), &state.pending_teardown)),
    )
    .await?;
    let backend = adopt_provider_webdriver(state, opened, "safari", "ios").await?;
    remember_webdriver_capabilities(state, capabilities);

    Ok(json!({
        "launched": true,
        "provider": "ios",
        "device": device.name,
        "udid": device.udid,
        "backend": backend,
    }))
}

/// The port a caller asked a local driver to use, when it asked for a usable one.
fn requested_driver_port(cmd: &Value) -> Result<Option<u16>, String> {
    let Some(value) = cmd.get("port") else {
        return Ok(None);
    };
    match value.as_u64().and_then(|raw| u16::try_from(raw).ok()) {
        Some(0) => Ok(None),
        Some(port) => Ok(Some(port)),
        None => Err(format!(
            "Invalid port '{value}': expected an integer between 0 and 65535"
        )),
    }
}

async fn launch_local_driver(
    cmd: &Value,
    state: &mut DaemonState,
    local: LocalDriver,
    headless: bool,
) -> Result<Value, String> {
    let ((driver, endpoint), actual_port) =
        browser_process::launch_with_fresh_port(requested_driver_port(cmd)?, |port| {
            local.launch(port, headless, &state.pending_teardown)
        })
        .await?;
    let capabilities = requested_capabilities(state, cmd);
    let opened = open_webdriver(
        &endpoint,
        webdriver_capabilities(Some(local.name()), capabilities.as_ref()),
        Some((OwnedDriver::Local(driver), &state.pending_teardown)),
    )
    .await?;
    let backend = adopt_provider_webdriver(state, opened, local.name(), local.name()).await?;
    remember_webdriver_capabilities(state, capabilities);

    Ok(json!({
        "launched": true,
        "provider": local.name(),
        "port": actual_port,
        "backend": backend,
    }))
}

pub(super) async fn handle_navigate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url' parameter")?;

    state.ensure_navigation_allowed(url).await?;

    let mgr = state.browser.as_mut().ok_or("Browser not launched")?;

    let wait_until = cmd
        .get("waitUntil")
        .and_then(|v| v.as_str())
        .map(WaitUntil::from_str)
        .unwrap_or(WaitUntil::Load);

    // If --headers was passed, store them keyed by origin and enable Fetch
    // interception. The background fetch_handler_task (started on launch)
    // injects them into matching requests in real-time.
    let scoped_headers = match cmd.get("headers") {
        Some(value) => {
            let headers = crate::validation::headers_from_value(value)?;
            (!headers.is_empty()).then_some(headers)
        }
        None => None,
    };

    if let Some(headers) = scoped_headers {
        if let Some(origin) = url::Url::parse(url)
            .ok()
            .map(|u| u.origin().ascii_serialization())
        {
            let first_origin_header = {
                let mut map = state.origin_headers.write().await;
                let first = map.is_empty();
                map.insert(origin, headers);
                first
            };

            // Enable Fetch interception the first time --headers is used.
            // Fetch.enable is idempotent — safe even if domain filter or
            // routes already enabled it. Wildcard ensures we see all requests.
            if first_origin_header {
                let session_id = mgr.active_session_id()?.to_string();
                let has_proxy_creds = state.proxy_credentials.read().await.is_some();
                let mut params = json!({ "patterns": [{ "urlPattern": "*" }] });
                if has_proxy_creds {
                    params["handleAuthRequests"] = json!(true);
                }
                mgr.client
                    .send_command("Fetch.enable", Some(params), Some(&session_id))
                    .await?;
            }
        }
    }

    navigate_active_page(state, url, wait_until).await
}

/// Navigate the active page and drop element refs and frame scope. Every
/// command that replaces the active document must go through here, or a
/// stale `@e3` from the previous page keeps resolving. WebMCP page state is
/// invalidated by `Page.frameNavigated` only when the document is replaced.
async fn navigate_active_page(
    state: &mut DaemonState,
    url: &str,
    wait_until: WaitUntil,
) -> Result<Value, String> {
    // Same-document navigation retains registered tools and pending calls.
    // Subscribe before navigating, then let the ordered frameNavigated and
    // toolsAdded events invalidate and repopulate state for a new document.
    let page_session = state
        .browser
        .as_ref()
        .and_then(|browser| browser.active_session_id().ok())
        .map(ToString::to_string);
    let _ = enable_webmcp_events(state).await;

    // With one tab, every tracked iframe belongs to the page being replaced.
    // With multiple tabs, retain the other tabs' sessions so switching back to
    // an already-attached OOPIF does not lose its execution context.
    let has_background_tabs = state
        .browser
        .as_ref()
        .is_some_and(|browser| browser.page_count() > 1);
    if !has_background_tabs {
        state.iframe_sessions.clear();
    }

    if let Some(session_id) = page_session.as_deref() {
        state.ref_map.on_page_leave(session_id);
    } else {
        state.ref_map.begin_snapshot();
    }
    state.active_iframe_sessions.clear();
    state.active_frame_id = None;
    state
        .blocked_documents
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let timeout_ms = state.default_timeout_ms;
    let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
    let result = mgr.navigate(url, wait_until, timeout_ms).await?;
    state.refresh_active_iframe_sessions().await;

    // The domain filter answers a blocked document with a 403 page, so a
    // redirect to a disallowed host still completes as a navigation.
    // The main frame shares its ID with the target.
    let blocked = result
        .get("targetId")
        .and_then(|v| v.as_str())
        .and_then(|target_id| {
            state
                .blocked_documents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(target_id)
        });
    if let Some(blocked_url) = blocked {
        return Err(format!(
            "Navigation to {} was blocked by the domain filter",
            blocked_url
        ));
    }
    Ok(result)
}

async fn handle_read(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mut options = crate::read::options_from_command(cmd)?;
    if let Some(allowed_domains) = {
        let df = state.domain_filter.read().await;
        df.as_ref().map(|filter| filter.allowed_domains.clone())
    } {
        options.enforced_allowed_domains.push(allowed_domains);
    }

    if let Some(url) = cmd.get("url").and_then(|v| v.as_str()) {
        return crate::read::run_read(url, options).await;
    }

    let url_data = if state.protocol() == Some(Protocol::WebDriver) {
        Box::pin(super::webdriver::actions::execute("url", cmd, state)).await?
    } else {
        Box::pin(super::page_commands::run(
            command_spec::PageCommand::Url,
            cmd,
            state,
        ))
        .await?
    };
    let active_url = url_data
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|url| !url.is_empty())
        .ok_or_else(|| "Active tab has no URL".to_string())?;
    crate::read::check_allowed_active_url_for_options(active_url, &options)?;

    if options.llms.is_some() || options.require_md {
        return crate::read::run_read(active_url, options).await;
    }

    let content_data = if state.protocol() == Some(Protocol::WebDriver) {
        super::webdriver::actions::execute("content", cmd, state).await?
    } else {
        handle_content(state).await?
    };
    let html = content_data
        .get("html")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Active tab content is unavailable".to_string())?;
    let origin = content_data
        .get("origin")
        .and_then(|v| v.as_str())
        .filter(|origin| !origin.is_empty())
        .unwrap_or(active_url);
    Ok(crate::read::read_json_from_active_html(
        origin,
        html.to_string(),
        &options,
    ))
}

async fn handle_cdp_url(state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    if !mgr.is_connection_alive().await {
        return Err("Browser not launched".to_string());
    }
    Ok(json!({ "cdpUrl": mgr.get_cdp_url() }))
}

async fn handle_inspect(state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;

    // Shut down any existing inspect server so we always target the current page
    if let Some(server) = state.inspect_server.take() {
        server.shutdown();
    }

    let target_id = mgr.active_target_id()?.to_string();
    let chrome_hp = mgr.chrome_host_port().to_string();
    let proxy_handle = mgr.client.inspect_handle();

    let server = InspectServer::start(proxy_handle, target_id, chrome_hp).await?;
    let url = format!("http://127.0.0.1:{}", server.port());
    open_url_in_browser(&url);

    state.inspect_server = Some(server);
    Ok(json!({ "opened": true, "url": url }))
}

fn open_url_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let result = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("cmd")
        .args(["/c", "start", "", url])
        .spawn();
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let result: Result<std::process::Child, std::io::Error> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported platform",
    ));
    if let Err(e) = result {
        let _ = writeln!(std::io::stderr(), "[inspect] Failed to open browser: {}", e);
    }
}

async fn handle_content(state: &mut DaemonState) -> Result<Value, String> {
    if state.bidi.is_some() {
        return bidi::page::content(state).await;
    }
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let html = mgr.get_content().await?;
    let url = mgr.get_url().await.unwrap_or_default();
    Ok(json!({ "html": html, "origin": url }))
}

async fn handle_evaluate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let script = cmd
        .get("script")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'script' parameter")?;

    let frame_id = state
        .active_frame_id
        .clone()
        .filter(|_| state.supports_frame_scope());
    let (result, origin) = match frame_id {
        Some(frame_id) => {
            let (session_id, host) = {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                let session_id = mgr.active_session_id()?.to_string();
                let host = super::a11y::frame_host_info(
                    &mgr.client,
                    &session_id,
                    &state.iframe_sessions,
                    &frame_id,
                )
                .await?
                .ok_or_else(|| "Could not locate the selected frame".to_string())?;
                (session_id, host)
            };
            let result = if host.is_dedicated_session {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                mgr.evaluate_remote_object_in(script, &host.session_id)
                    .await?
            } else {
                let known = state
                    .frame_contexts
                    .get(&(host.session_id.clone(), frame_id.clone()))
                    .copied();
                let fast = match known {
                    Some(id) => {
                        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                        match mgr
                            .eval_remote_object_in_context(&host.session_id, script, id)
                            .await
                        {
                            Ok(obj) => Some(obj),
                            Err(err) if err.contains("Cannot find context") => None,
                            Err(err) => return Err(err),
                        }
                    }
                    None => None,
                };
                match fast {
                    Some(obj) => obj,
                    None => {
                        // Drain pending events before cycling Runtime so legitimate
                        // prior console/error logs are kept, then discard only the
                        // replayed console/exception burst emitted by Runtime.enable.
                        let _ = state.drain_cdp_events_background().await;
                        let fresh_id = {
                            let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                            mgr.frame_execution_context(&host.session_id, &frame_id)
                                .await?
                        };
                        let _ = state
                            .drain_discarding_replayed_runtime_events(&host.session_id)
                            .await;
                        state
                            .frame_contexts
                            .insert((host.session_id.clone(), frame_id.clone()), fresh_id);
                        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                        mgr.eval_remote_object_in_context(&host.session_id, script, fresh_id)
                            .await?
                    }
                }
            };
            // Refresh the frame URL after eval so in-frame pushState/navigations
            // are reflected, and omit `origin` when empty so content boundaries
            // fail closed to `origin=unknown`.
            let post_url = {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                super::a11y::frame_host_info(
                    &mgr.client,
                    &session_id,
                    &state.iframe_sessions,
                    &frame_id,
                )
                .await
                .ok()
                .flatten()
                .map(|h| h.url)
                .unwrap_or(host.url)
            };
            let origin = (!post_url.is_empty()).then_some(post_url);
            (result, origin)
        }
        None => {
            let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
            let result = mgr.evaluate_remote_object(script).await?;
            let url = mgr.get_url().await.unwrap_or_default();
            (result, Some(url))
        }
    };
    let unserializable = result
        .unserializable_value
        .clone()
        .or_else(|| (result.object_type == "undefined").then(|| "undefined".to_string()));
    let value = result.value.unwrap_or(Value::Null);
    let data = match origin {
        Some(url) => eval_data(value, url, unserializable),
        None => {
            let mut data = json!({ "result": value });
            if let Some(token) = unserializable {
                data["unserializable"] = json!(token);
            }
            data
        }
    };
    Ok(data)
}

/// Builds the `evaluate` reply, carrying the JavaScript token for a value JSON cannot represent.
pub(crate) fn eval_data(result: Value, origin: String, unserializable: Option<String>) -> Value {
    let mut data = json!({ "result": result, "origin": origin });
    if let Some(token) = unserializable {
        data["unserializable"] = json!(token);
    }
    data
}

/// A user `close`: the session is over, so its stored security settings go.
pub(crate) async fn handle_close(state: &mut DaemonState) -> Result<Value, String> {
    close_session(state, true).await
}

/// The recording mode a `close` carries, if it carries one. Every other setting
/// a close command names is ignored: the command ends the session, so there is
/// no browser left for them to reach. The recording mode is the exception
/// because the close itself decides what it discards or saves.
fn close_recording_patch(patch: &Patch) -> Option<Patch> {
    let mut recording = Patch::from_entries(
        patch
            .iter()
            .filter(|(key, _)| *key == Key::FlowAuto)
            .map(|(key, requested)| (key, requested.clone())),
    );
    recording.clear_relaunch();
    (!recording.is_noop()).then_some(recording)
}

/// Daemon restarts keep the session's tab pin, attach record, and security
/// settings. Only a successful explicit close releases them.
async fn close_session(state: &mut DaemonState, session_ended: bool) -> Result<Value, String> {
    // A failed join that could not confirm its browser died keeps this session
    // quarantined, so close must not clear the guard while the process may live.
    resolve_poppy_quarantine(state).await?;
    let save_result = auto_save_restore_state(state).await;
    let unfreeze_error = match state.browser.as_mut() {
        Some(mgr) => mgr.thaw_frozen_tabs().await.err(),
        None => None,
    };
    // Only an interaction can become a flow. Skip the final network drain
    // and login-wall probe for sessions that only opened or read a page.
    let auto_saved = if state.flow_passive && state.flow.has_interactive_step() {
        let _ = state.drain_cdp_events_background().await;
        auto_compile_flow(state).await
    } else {
        None
    };
    if state.flow_passive {
        disable_passive_flow(state);
    }
    close_all_browser_backends(state).await?;
    // A second close must not report success and stop maintenance while a
    // previous browser still has an unconfirmed teardown.
    state.pending_teardown.retry().await?;
    *state.poppy_guard.write().await = None;
    state.attached_target = None;
    state.active_capabilities = None;

    // Stop background Fetch handler
    if let Some(task) = state.fetch_handler_task.take() {
        task.abort();
    }
    {
        let mut map = state.origin_headers.write().await;
        map.clear();
    }
    state.session_setup = SessionSetup::default();
    state.touch_sessions.clear();

    if let Some(server) = state.inspect_server.take() {
        server.shutdown();
    }

    state.ref_map.invalidate_all_documents();
    let unsaved = if state.flow.active() {
        state.har_recording = false;
        state.har_entries.clear();
        state.har_progress.clear();
        state.har_body_total_bytes = 0;
        state.flow.end_capture()
    } else {
        0
    };
    let mut reply = match save_result {
        Ok(Some(path)) => json!({
            "closed": true,
            "restoreStatus": state.restore_status,
            "saveStatus": state.restore_save_status,
            "statePath": path
        }),
        Ok(None) => json!({
            "closed": true,
            "restoreStatus": state.restore_status,
            "saveStatus": state.restore_save_status
        }),
        Err(err) => json!({
            "closed": true,
            "restoreStatus": state.restore_status,
            "saveStatus": state.restore_save_status,
            "saveError": err
        }),
    };
    if unsaved > 0 {
        reply["unsaved"] = json!({ "steps": unsaved });
    }
    if let Some(name) = auto_saved {
        reply["autoSavedFlow"] = json!(name);
    }
    if let Some(err) = unfreeze_error {
        reply["unfreezeError"] = json!(err);
    }
    if session_ended {
        match tab_binding::release_pin(&state.session_id) {
            Ok(Some(binding)) => state.last_persisted_binding = Some(binding),
            Ok(None) => {}
            Err(err) => {
                if let Some(obj) = reply.as_object_mut() {
                    obj.insert("pinReleaseError".to_string(), json!(err));
                }
            }
        }
        attach_record::clear(&state.session_id);
        if let Err(err) = state.store.clear() {
            if let Some(obj) = reply.as_object_mut() {
                obj.insert("settingsClearError".to_string(), json!(err.to_string()));
            }
        }
    }
    Ok(reply)
}

// ---------------------------------------------------------------------------
// Phase 2 handlers
// ---------------------------------------------------------------------------

/// Reads the snapshot flags (`selector`, `interactive`, `compact`, `maxDepth`, `urls`) from a command.
pub(crate) fn snapshot_options(cmd: &Value) -> SnapshotOptions {
    SnapshotOptions {
        selector: cmd
            .get("selector")
            .and_then(|v| v.as_str())
            .map(String::from),
        interactive: cmd
            .get("interactive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        compact: cmd
            .get("compact")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        depth: cmd
            .get("maxDepth")
            .and_then(|v| v.as_u64())
            .map(|d| d as usize),
        urls: cmd.get("urls").and_then(|v| v.as_bool()).unwrap_or(false),
    }
}

pub(crate) async fn handle_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let options = snapshot_options(cmd);

    let previous_refs = state.ref_map.ref_ids();
    let (output, refs) = snapshot::stage_snapshot(
        &mgr.client,
        &session_id,
        &options,
        &state.ref_map,
        state.active_frame_id.as_deref(),
        &state.iframe_sessions,
    )
    .await?;
    state.ref_map.commit_snapshot(refs, &session_id);
    let url = mgr.get_url().await.unwrap_or_default();
    snapshot_response(cmd, state, session_id, &options, previous_refs, output, url)
}

/// Builds the `snapshot` reply (refs, removed refs and the optional delta) from a rendered tree.
/// Only refs the rendered text shows are reported; the ref map keeps every page-wide assignment
/// so refs first issued outside the current scope keep resolving.
pub(crate) fn snapshot_response(
    cmd: &Value,
    state: &mut DaemonState,
    session_id: String,
    options: &SnapshotOptions,
    previous_refs: std::collections::HashSet<String>,
    output: SnapshotOutput,
    url: String,
) -> Result<Value, String> {
    let SnapshotOutput {
        tree,
        refs: visible,
    } = output;
    state.remember_snapshot(LastSnapshot {
        session_id: session_id.clone(),
        frame_id: state.active_frame_id.clone(),
        scope: SnapshotScope::of(options),
        text: tree.clone(),
    });
    let visible: std::collections::HashSet<String> = visible.into_iter().collect();
    let refs: serde_json::Map<String, Value> = state
        .ref_map
        .entries_sorted()
        .into_iter()
        .filter(|(ref_id, _)| visible.contains(ref_id))
        .map(|(ref_id, entry)| {
            let mut obj = serde_json::Map::new();
            obj.insert("role".into(), Value::String(entry.role));
            obj.insert("name".into(), Value::String(entry.name));
            (ref_id, Value::Object(obj))
        })
        .collect();

    // Removed refs come from the page-wide table, not the scoped view: a ref that this view
    // filtered out is still live and must not be reported as removed.
    let current_refs = state.ref_map.ref_ids();
    let mut removed_refs = previous_refs
        .difference(&current_refs)
        .map(|ref_id| format!("@{}", ref_id))
        .collect::<Vec<_>>();
    removed_refs.sort_by_key(|ref_id| {
        ref_id
            .trim_start_matches("@e")
            .parse::<usize>()
            .unwrap_or(usize::MAX)
    });

    if !cmd.get("delta").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(
            json!({ "snapshot": tree, "origin": url, "refs": refs, "removedRefs": removed_refs }),
        );
    }

    let options_key = serde_json::to_string(&json!({
        "selector": options.selector,
        "interactive": options.interactive,
        "compact": options.compact,
        "depth": options.depth,
        "urls": options.urls,
    }))
    .unwrap_or_default();
    let previous = state.snapshot_revisions.get(&session_id).cloned();
    let revision = previous.as_ref().map_or(1, |entry| entry.revision + 1);
    let force_full = cmd.get("full").and_then(Value::as_bool).unwrap_or(false)
        || previous
            .as_ref()
            .is_none_or(|entry| entry.url != url || entry.options != options_key);
    let response = if force_full {
        json!({
            "snapshot": { "kind": "full", "revision": revision, "tree": tree, "refs": refs },
            "origin": url,
        })
    } else {
        snapshot_delta_response(previous.as_ref().unwrap(), revision, &tree, &refs, &url)
    };

    if state.snapshot_revisions.len() >= 32 && !state.snapshot_revisions.contains_key(&session_id) {
        if let Some(oldest_key) = state
            .snapshot_revisions
            .iter()
            .min_by_key(|(_, entry)| entry.revision)
            .map(|(key, _)| key.clone())
        {
            state.snapshot_revisions.remove(&oldest_key);
        }
    }
    state.snapshot_revisions.insert(
        session_id,
        SnapshotRevision {
            revision,
            url,
            options: options_key,
            tree,
            refs,
        },
    );
    Ok(response)
}

fn snapshot_delta_response(
    previous: &SnapshotRevision,
    revision: u64,
    tree: &str,
    refs: &serde_json::Map<String, Value>,
    origin: &str,
) -> Value {
    if previous.tree == tree && previous.refs == *refs {
        return json!({
            "snapshot": { "kind": "unchanged", "baseRevision": previous.revision, "revision": revision },
            "origin": origin,
        });
    }

    let mut changes = Vec::new();
    for (ref_id, old_node) in &previous.refs {
        match refs.get(ref_id) {
            None => changes.push(json!({ "op": "remove", "ref": format!("@{}", ref_id) })),
            Some(new_node) => {
                for field in ["role", "name"] {
                    if old_node.get(field) != new_node.get(field) {
                        changes.push(json!({
                            "op": "replace",
                            "ref": format!("@{}", ref_id),
                            "field": field,
                            "value": new_node.get(field).cloned().unwrap_or(Value::Null),
                        }));
                    }
                }
            }
        }
    }
    for (ref_id, node) in refs {
        if !previous.refs.contains_key(ref_id) {
            changes.push(json!({ "op": "add", "ref": format!("@{}", ref_id), "node": node }));
        }
    }

    // Ref metadata contains only role/name, so it cannot describe checkbox
    // state, text, values, hierarchy, or ordering. Include an exact tree splice
    // alongside ref operations so every accepted revision can be reconstructed.
    let before_lines: Vec<&str> = previous.tree.split('\n').collect();
    let after_lines: Vec<&str> = tree.split('\n').collect();
    let prefix = before_lines
        .iter()
        .zip(&after_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before_lines[prefix..]
        .iter()
        .rev()
        .zip(after_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let tree_change = json!({
        "startLine": prefix,
        "deleteCount": before_lines.len() - prefix - suffix,
        "lines": after_lines[prefix..after_lines.len() - suffix],
    });
    // The bounded hunk diff is optional: it is skipped for very large trees, and
    // the splice alone still reconstructs them, so a large tree with one changed
    // row stays a tiny `treeChange` delta. `hunks` duplicate the splice for
    // readability, so measure each payload that could actually be emitted: the
    // readable delta, then the splice-only delta, and only then `full`.
    let hunks = super::diff::line_hunks_bounded(&previous.tree, tree);
    let mut candidates = Vec::with_capacity(2);
    if let Some(hunks) = &hunks {
        candidates.push(json!({
            "kind": "delta",
            "baseRevision": previous.revision,
            "revision": revision,
            "changes": &changes,
            "treeChange": &tree_change,
            "hunks": hunks,
        }));
    }
    candidates.push(json!({
        "kind": "delta",
        "baseRevision": previous.revision,
        "revision": revision,
        "changes": &changes,
        "treeChange": &tree_change,
    }));
    // Exact 70% comparison in u128: no overflow and no integer-division
    // rounding. An empty new tree still falls back to `full`.
    let delta = candidates.into_iter().find(|candidate| {
        let size = serde_json::to_vec(candidate).map_or(usize::MAX, |bytes| bytes.len());
        (size as u128) * 10 < (tree.len() as u128) * 7
    });
    match delta {
        Some(delta) => json!({ "snapshot": delta, "origin": origin }),
        None => json!({
            "snapshot": { "kind": "full", "revision": revision, "tree": tree, "refs": refs },
            "origin": origin,
        }),
    }
}

fn decode_screenshot_pixels(base64_data: &str) -> Result<(u32, u32, Vec<u8>, u64), String> {
    let encoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, base64_data)
        .map_err(|e| format!("Base64 decode error: {}", e))?;
    let image = image::load_from_memory(&encoded)
        .map_err(|e| format!("Failed to decode screenshot pixels: {}", e))?
        .to_rgba8();
    let (width, height) = image.dimensions();
    let rgba = image.into_raw();
    let mut hasher = DefaultHasher::new();
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    rgba.hash(&mut hasher);
    Ok((width, height, rgba, hasher.finish()))
}

fn changed_pixel_ratio(
    previous: &ScreenshotObservation,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> f64 {
    if previous.width != width || previous.height != height || previous.rgba.len() != rgba.len() {
        return 1.0;
    }
    if rgba.is_empty() {
        return 0.0;
    }
    let changed = previous
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgba.as_chunks::<4>().0)
        .filter(|(before, after)| before != after)
        .count();
    changed as f64 / (rgba.len() / 4) as f64
}

/// Compares decoded pixels with the last returned conditional screenshot.
/// Suppressed captures retain that baseline so small changes can accumulate.
/// Encoded image metadata therefore cannot create a false positive.
pub(super) fn observe_screenshot(
    state: &mut DaemonState,
    key: String,
    signature: String,
    base64_data: &str,
    threshold: f64,
    options: &ScreenshotOptions,
) -> Result<Value, String> {
    let (width, height, rgba, decoded_hash) = decode_screenshot_pixels(base64_data)?;
    // Retain an independent baseline and revision when alternating capture
    // scopes in one tab. The shared cap also bounds retained pixel buffers.
    let key = (key, signature.clone());
    // Evict stale tab history before admitting another capture scope so decoded
    // image buffers remain bounded even during long multi-tab sessions.
    if !state.screenshot_observations.contains_key(&key)
        && state.screenshot_observations.len() >= 32
    {
        if let Some(eviction_key) = state.screenshot_observations.keys().next().cloned() {
            state.screenshot_observations.remove(&eviction_key);
        }
    }
    let previous = state.screenshot_observations.get(&key);
    let revision = previous.map_or(1, |item| item.revision.saturating_add(1));
    let pixel_change_ratio = match previous {
        Some(item) if item.signature == signature && item.decoded_hash == decoded_hash => 0.0,
        Some(item) if item.signature == signature => {
            changed_pixel_ratio(item, width, height, &rgba)
        }
        _ => 1.0,
    };
    let changed = previous.is_none()
        || previous.is_some_and(|item| item.signature != signature)
        || pixel_change_ratio > threshold;

    let path = if changed {
        Some(screenshot::save_screenshot(base64_data, options)?)
    } else {
        None
    };
    if changed {
        state.screenshot_observations.insert(
            key,
            ScreenshotObservation {
                revision,
                signature,
                decoded_hash,
                width,
                height,
                rgba,
            },
        );
    } else if let Some(previous) = state.screenshot_observations.get_mut(&key) {
        previous.revision = revision;
    }
    let mut response = json!({
        "changed": changed,
        "revision": revision,
        "pixelChangeRatio": pixel_change_ratio,
        "threshold": threshold
    });
    if let Some(path) = path {
        response["path"] = json!(path);
    }
    Ok(response)
}

async fn handle_screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let annotate = cmd
        .get("annotate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let if_changed = cmd
        .get("ifChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let threshold = cmd.get("threshold").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let signature = format!(
        "selector={:?};fullPage={};annotate={}",
        cmd.get("selector").and_then(|v| v.as_str()),
        cmd.get("fullPage")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        annotate
    );

    let mut options = screenshot_options(cmd)?;
    let format_warning = options.format_warning.take();

    let (session_id, result, staged_refs) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let staged_refs = if annotate {
            let (_, refs) = snapshot::stage_snapshot(
                &mgr.client,
                &session_id,
                &SnapshotOptions {
                    interactive: true,
                    ..SnapshotOptions::default()
                },
                &state.ref_map,
                state.active_frame_id.as_deref(),
                &state.iframe_sessions,
            )
            .await?;
            Some(refs)
        } else {
            None
        };

        let result = screenshot::take_screenshot(
            &mgr.client,
            &session_id,
            staged_refs.as_ref().unwrap_or(&state.ref_map),
            &options,
            &state.iframe_sessions,
        )
        .await?;

        (session_id, result, staged_refs)
    };

    let mut response = if if_changed {
        observe_screenshot(
            state,
            session_id.clone(),
            signature,
            &result.base64,
            threshold,
            &options,
        )?
    } else {
        json!({ "path": screenshot::save_screenshot(&result.base64, &options)? })
    };
    if !result.annotations.is_empty() {
        response["annotations"] = serde_json::to_value(&result.annotations)
            .map_err(|e| format!("Failed to serialize annotations: {}", e))?;
    }
    if let Some(refs) = staged_refs {
        state.ref_map.commit_snapshot(refs, &session_id);
    }
    if let Some(warning) = format_warning {
        state.push_action_warning(&warning);
    }

    Ok(response)
}

fn record_click_animation(
    result: &interaction::ClickResult,
    mouse: &mut MouseState,
    history: &recording::SharedRecordingCursor,
) {
    mouse.x = result.x;
    mouse.y = result.y;
    mouse.buttons = i32::from(result.pending_release.is_some());
    if let Ok(mut cursor) = history.lock() {
        cursor.record(result.x, result.y, 0);
        if result.button_pressed {
            cursor.record(result.x, result.y, 1);
            if result.pending_release.is_none() {
                cursor.record(result.x, result.y, 0);
            }
        }
    }
}

async fn handle_click(
    cmd: &Value,
    state: &mut DaemonState,
    default_count: u8,
) -> Result<Value, String> {
    let plan = ClickPlan::from_command(cmd, default_count)?;
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let spec = match plan {
        ClickPlan::NewTab => {
            use super::element::resolve_element_object_id;
            let (object_id, effective_session_id) = resolve_element_object_id(
                &mgr.client,
                &session_id,
                &state.ref_map,
                selector,
                &state.iframe_sessions,
            )
            .await?;
            let call_params = json!({
                "objectId": object_id,
                "functionDeclaration": interaction::CLICK_HREF_JS,
                "returnByValue": true
            });
            let call_result = mgr
                .client
                .send_command(
                    "Runtime.callFunctionOn",
                    Some(call_params),
                    Some(&effective_session_id),
                )
                .await?;
            let href = call_result
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    format!(
                    "Element '{}' does not have an href attribute. --new-tab only works on links.",
                    selector
                )
                })?
                .to_string();

            let domain_filter = state.domain_filter.read().await.clone();
            let has_proxy_creds = state.proxy_credentials.read().await.is_some();
            let defer_url_until_controls = should_defer_url_until_network_controls(
                domain_filter.as_ref(),
                has_proxy_creds,
                Some(&href),
            )?;
            // `click --new-tab` creates the same kind of daemon-owned tab as
            // `tab new`, so it must use the same pre-navigation setup path.
            let defer_url = defer_url_until_controls || session_setup_pending(state).await;

            state.ref_map.begin_snapshot();
            state.active_iframe_sessions.clear();
            state.active_frame_id = None;
            state.webmcp.clear_invocations();
            let new_session_id = {
                let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
                mgr.tab_new(if defer_url { None } else { Some(&href) }, None)
                    .await?;
                mgr.active_session_id()?.to_string()
            };

            apply_session_setup(state, &new_session_id).await?;
            install_network_controls_or_close(state, has_proxy_creds).await?;
            state.drain_cdp_events_background().await?;

            if defer_url {
                let timeout_ms = state.default_timeout_ms;
                let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
                mgr.navigate(&href, WaitUntil::Load, timeout_ms).await?;
            }

            state.refresh_active_iframe_sessions().await;

            return Ok(json!({ "clicked": selector, "newTab": true, "url": href }));
        }
        ClickPlan::Pointer(spec) => spec,
    };

    let options = PointerMoveOptions::from_cmd(cmd, state);
    if options.mode != "instant" {
        let (x, y, target_session_id) = super::element::resolve_element_center(
            &mgr.client,
            &session_id,
            &state.ref_map,
            selector,
            &state.iframe_sessions,
            true,
        )
        .await?;
        let offset = super::element::session_viewport_offset(
            &mgr.client,
            &session_id,
            &target_session_id,
            &state.iframe_sessions,
        )
        .await?;
        let options = PointerMoveOptions {
            duration_ms: if options.mode == "smooth" { 200 } else { 0 },
            steps: None,
            ..options
        };
        move_mouse_interpolated(
            &mgr.client,
            &target_session_id,
            &mut state.mouse_state,
            x,
            y,
            &options,
            0,
            offset,
            &state.recording_state.shared_cursor,
        )
        .await?;
    }

    let result = interaction::click(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        spec,
        &state.iframe_sessions,
    )
    .await?;
    record_click_animation(
        &result,
        &mut state.mouse_state,
        &state.recording_state.shared_cursor,
    );
    if let Some(ref server) = state.stream_server {
        server.broadcast_pointer("click", result.x, result.y);
    }

    if result.dialog_opened {
        state.pending_pointer_release = result.pending_release;
        return Ok(json!({ "clicked": selector, "dialogOpened": true }));
    }
    Ok(json!({ "clicked": selector }))
}

async fn handle_fill(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let value = cmd
        .get("value")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'value' parameter")?;

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let mut control = interaction::CdpControl::resolve(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await?;
    let outcome = Box::pin(forms::fill(&mut control, value)).await?;
    Ok(form_response(state, json!({ "filled": selector }), outcome))
}

/// Response of a text action: a dialog that opened is reported in the data,
/// and a warning is queued on the out-of-band channel.
pub(crate) fn form_response(
    state: &mut DaemonState,
    mut data: Value,
    outcome: forms::FormOutcome,
) -> Value {
    if outcome.dialog_opened {
        data["dialogOpened"] = json!(true);
    }
    if let Some(warning) = outcome.warning {
        state.push_action_warning(&warning);
    }
    data
}

async fn handle_type(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let text = cmd
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'text' parameter")?;
    let clear = cmd.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    let delay = cmd.get("delay").and_then(|v| v.as_u64());

    let mut control = interaction::CdpControl::resolve(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await?;
    let outcome = Box::pin(forms::type_text(&mut control, text, clear, delay)).await?;
    Ok(form_response(state, json!({ "typed": text }), outcome))
}

async fn handle_press(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let key = cmd
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'key' parameter")?;

    // Parse modifier+key chords like "Control+a", "Shift+Enter", "Control+Shift+a"
    let (actual_key, modifiers) = parse_key_chord(key);

    let (client, session_id, target_id) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        (
            Arc::clone(&mgr.client),
            mgr.active_session_id()?.to_string(),
            mgr.active_target_id().ok().map(str::to_string),
        )
    };
    let held_modifiers = state.mouse_state.modifiers;
    let auto_dialog = state.auto_dialog;
    // Only a Meta-only Cmd+A depends on the target being macOS, so every other
    // press avoids the platform probe entirely.
    let target_macos =
        meta_select_all_target_macos(state, &actual_key, modifiers.unwrap_or(0), held_modifiers)
            .await;
    // Subscribe before the input: a dialog that opens between the key's ack and
    // the settle barrier then ends the barrier at once instead of stalling it.
    let mut events = client.subscribe();

    let outcome = interaction::press_key_with_chord_and_held(
        &client,
        &session_id,
        &actual_key,
        modifiers.unwrap_or(0),
        held_modifiers,
        target_id,
        interaction::PressOptions {
            target_macos,
            auto_dialog,
        },
    )
    .await?;
    if outcome.dialog_opened {
        state.owe_key_releases(outcome.pending_releases);
        return Ok(json!({ "pressed": key, "dialogOpened": true }));
    }
    // The next frame's work belongs to this press; a page that blocks on one
    // must not hold the command open. A dialog in another tab does not block
    // this one, so its settle still runs.
    if !state.has_pending_dialog_for_session(&session_id)
        && settle_after_input(&client, &session_id, auto_dialog, &mut events).await
    {
        state
            .last_input_settled_frame
            .store(true, Ordering::Relaxed);
    }
    Ok(json!({ "pressed": key }))
}

/// The target's macOS answer, asked only for the one press that needs it.
async fn meta_select_all_target_macos(
    state: &mut DaemonState,
    key: &str,
    chord_modifiers: i32,
    held_modifiers: i32,
) -> bool {
    if !interaction::is_meta_only_select_all(key, chord_modifiers, held_modifiers) {
        return false;
    }
    target_is_macos(state).await
}

/// Longest a platform probe may take; it never blocks an ordinary press.
const PLATFORM_PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_millis(300);

/// Whether the attached Chromium runs on macOS, cached per connection so a
/// reconnect or relaunch to another browser is never answered from stale state.
async fn target_is_macos(state: &mut DaemonState) -> bool {
    let Some(client) = state.browser.as_ref().map(|mgr| Arc::clone(&mgr.client)) else {
        return false;
    };
    if let Some((cached, macos)) = state.target_platform.as_ref() {
        if cached.strong_count() > 0 && std::ptr::eq(cached.as_ptr(), Arc::as_ptr(&client)) {
            return *macos;
        }
    }
    let probed = tokio::time::timeout(
        PLATFORM_PROBE_DEADLINE,
        client.send_command_no_params("Browser.getVersion", None),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|version| {
        version
            .get("userAgent")
            .and_then(Value::as_str)
            .map(interaction::user_agent_is_macos)
    });
    // Only a real answer is cached; a timeout must not pin the wrong platform.
    let Some(macos) = probed else {
        return false;
    };
    state.target_platform = Some((Arc::downgrade(&client), macos));
    macos
}

/// Longest a finished input waits for the page to run the work it scheduled.
const INPUT_SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_millis(400);

/// Waits for one animation frame plus a macrotask, the point by which the work
/// an input scheduled has run, so the next command sees its result. Best-effort
/// and strictly bounded: a dialog, a closed event stream, or the deadline ends
/// it, and an input that already succeeded is never failed by it.
async fn settle_after_input(
    client: &CdpClient,
    session_id: &str,
    auto_dialog: bool,
    events: &mut broadcast::Receiver<CdpEvent>,
) -> bool {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    const SETTLE_JS: &str =
        "new Promise((resolve) => requestAnimationFrame(() => setTimeout(resolve, 0)))";

    // The subscription predates the input, so a dialog queued right after its
    // ack is already here and ends the wait before the eval is even sent.
    loop {
        match events.try_recv() {
            Ok(event) if event.method == "Page.javascriptDialogOpening" => {
                if interaction::owned_dialog_needs_agent(&event, session_id, auto_dialog) {
                    return false;
                }
            }
            Ok(_) => {}
            Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Closed) => return false,
        }
    }

    let eval = client.send_command(
        "Runtime.evaluate",
        Some(json!({
            "expression": SETTLE_JS,
            "awaitPromise": true,
            "returnByValue": true,
        })),
        Some(session_id),
    );
    tokio::pin!(eval);
    let deadline = tokio::time::sleep(INPUT_SETTLE_DEADLINE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            res = &mut eval => return res.is_ok_and(|value| value.get("exceptionDetails").is_none()),
            _ = &mut deadline => return false,
            event = events.recv() => match event {
                Ok(event) if event.method == "Page.javascriptDialogOpening" => {
                    if interaction::owned_dialog_needs_agent(&event, session_id, auto_dialog) {
                        return false;
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return false,
            },
        }
    }
}

/// Parse a key chord string like "Control+a" or "Control+Shift+Enter" into
/// the actual key name and an optional CDP modifier bitmask.
///
/// CDP modifier values: 1 = Alt, 2 = Control, 4 = Meta (Cmd), 8 = Shift.
fn parse_key_chord(input: &str) -> (String, Option<i32>) {
    interaction::parse_key_chord(input)
}

async fn handle_hover(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let position = interaction::hover(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await?;
    (state.mouse_state.x, state.mouse_state.y) = position;
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(position.0, position.1, state.mouse_state.buttons);
    }
    Ok(json!({ "hovered": selector }))
}

async fn handle_scroll(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let selector = cmd.get("selector").and_then(|v| v.as_str());
    let delta = interaction::scroll_delta(cmd);

    let outcome = interaction::scroll(
        &mgr.client,
        &session_id,
        &state.ref_map,
        &state.iframe_sessions,
        selector,
        delta,
        state.settings.smooth_scrolling(),
    )
    .await?;
    Ok(json!({ "scrolled": outcome.scrolled, "x": outcome.x, "y": outcome.y }))
}

/// The values a `select` names: `values` as a list or one string, or `value`.
pub(crate) fn select_values(cmd: &Value) -> Vec<String> {
    match cmd.get("values") {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(Value::String(value)) => vec![value.clone()],
        _ => cmd
            .get("value")
            .and_then(Value::as_str)
            .map(|value| vec![value.to_string()])
            .unwrap_or_default(),
    }
}

/// The optional `by` field restricts `select` matching to option values or
/// visible labels.
pub(crate) fn select_by(cmd: &Value) -> Result<Option<&str>, String> {
    match cmd.get("by") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(by)) if by == "value" || by == "label" => Ok(Some(by.as_str())),
        Some(_) => Err("'by' must be 'value' or 'label'".to_string()),
    }
}

async fn handle_select(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let values = select_values(cmd);
    let by = select_by(cmd)?;

    let mut control = interaction::CdpControl::resolve(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await?;
    let outcome = forms::select(&mut control, &values, by).await;
    select_response(state, values, outcome)
}

/// Response of a select: a refusal carries the options the page offered as
/// error data.
pub(crate) fn select_response(
    state: &mut DaemonState,
    values: Vec<String>,
    outcome: Result<(), forms::SelectError>,
) -> Result<Value, String> {
    if let Err(e) = outcome {
        state.error_data = e.options.map(|options| json!({ "options": options }));
        return Err(e.message);
    }
    Ok(json!({ "selected": values }))
}

/// Response of a check or uncheck; an unverified or unchanged toggle queues a
/// warning.
pub(crate) fn toggle_response(
    state: &mut DaemonState,
    key: &str,
    selector: &str,
    outcome: &forms::ToggleOutcome,
) -> Value {
    if let Some(position) = outcome.position {
        (state.mouse_state.x, state.mouse_state.y) = position;
        if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
            cursor.record(position.0, position.1, state.mouse_state.buttons);
        }
    }
    let mut notes = Vec::new();
    if !outcome.verified {
        notes.push(super::element::STATE_NOT_VERIFIED.to_string());
    }
    if let Some(warning) = &outcome.warning {
        notes.push(warning.clone());
    }
    form_response(
        state,
        json!({ key: selector }),
        forms::FormOutcome {
            warning: (!notes.is_empty()).then(|| notes.join("\n")),
            dialog_opened: false,
        },
    )
}

async fn handle_check(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let mut control = interaction::CdpControl::resolve(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await?;
    let outcome = Box::pin(forms::set_checked(&mut control, true)).await?;
    Ok(toggle_response(state, "checked", selector, &outcome))
}

async fn handle_uncheck(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let mut control = interaction::CdpControl::resolve(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await?;
    let outcome = Box::pin(forms::set_checked(&mut control, false)).await?;
    Ok(toggle_response(state, "unchecked", selector, &outcome))
}

enum HistoryOutcome {
    BfcacheRestored { frame_id: String, loader_id: String },
    Navigated { frame_id: String, loader_id: String },
    SameDocument,
    DialogBlocked { committed: Option<(String, String)> },
    TimedOut,
}

async fn handle_history(state: &mut DaemonState, delta: i64) -> Result<Value, String> {
    state.drain_cdp_events_background().await?;
    let session_id = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .active_session_id()?
        .to_string();
    let main_frame_id = match state.ref_map.main_frame(&session_id) {
        Some(id) => Some(id.to_string()),
        None => {
            let fetched = {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                mgr.client
                    .send_command_no_params("Page.getFrameTree", Some(&session_id))
                    .await
                    .ok()
                    .and_then(|tree| {
                        tree.pointer("/frameTree/frame/id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .map(str::to_string)
                    })
            };
            if let Some(ref id) = fetched {
                state.ref_map.set_main_frame(&session_id, id);
            }
            fetched
        }
    };
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let auto_dismiss_dialogs = state.dialog_handler_task.is_some();
    let mut rx = mgr.client.subscribe();
    let history = mgr
        .client
        .send_command_no_params("Page.getNavigationHistory", Some(&session_id))
        .await;
    let used_cdp_history = match history {
        Ok(history) => {
            let current_index = history
                .get("currentIndex")
                .and_then(Value::as_i64)
                .ok_or("Page.getNavigationHistory returned no currentIndex")?;
            let entries = history
                .get("entries")
                .and_then(Value::as_array)
                .ok_or("Page.getNavigationHistory returned no entries")?;
            let target_idx = current_index + delta;
            if target_idx < 0 || target_idx >= entries.len() as i64 {
                let url = mgr.get_url().await.unwrap_or_default();
                let refs_valid = state.ref_map.has_active_refs(&session_id);
                return Ok(json!({ "url": url, "refsValid": refs_valid }));
            }
            let entry_id = entries[target_idx as usize]
                .get("id")
                .and_then(Value::as_i64)
                .ok_or("Page.getNavigationHistory returned an entry without an id")?;
            match mgr
                .client
                .send_command(
                    "Page.navigateToHistoryEntry",
                    Some(json!({ "entryId": entry_id })),
                    Some(&session_id),
                )
                .await
            {
                Ok(_) => true,
                Err(error) => {
                    let lower = error.to_ascii_lowercase();
                    if lower.contains("method not found")
                        || lower.contains("unknown method")
                        || lower.contains("wasn't found")
                        || lower.contains("was not found")
                        || lower.contains("not supported")
                        || lower.contains("unsupported")
                    {
                        false
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        Err(_) => false,
    };
    if !used_cdp_history {
        let expression = if delta < 0 {
            "history.back()"
        } else {
            "history.forward()"
        };
        if let Err(error) = mgr.evaluate(expression, None).await {
            if !error.contains("Inspected target navigated or closed") {
                return Err(error);
            }
        }
    }

    let timeout = if used_cdp_history {
        tokio::time::Duration::from_secs(10)
    } else {
        tokio::time::Duration::from_millis(500)
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let mut committed: Option<(String, String)> = None;
    let outcome = loop {
        let event = match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(event)) => event,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            _ => {
                break match committed {
                    Some((frame_id, loader_id)) => HistoryOutcome::Navigated {
                        frame_id,
                        loader_id,
                    },
                    None => HistoryOutcome::TimedOut,
                };
            }
        };
        if !session_matches(Some(&session_id), event.session_id.as_deref()) {
            continue;
        }
        match event.method.as_str() {
            "Page.javascriptDialogOpening" => {
                let dialog_type = event
                    .params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if auto_dismiss_dialogs && matches!(dialog_type, "beforeunload" | "alert") {
                    continue;
                }
                break HistoryOutcome::DialogBlocked {
                    committed: committed.take(),
                };
            }
            "Page.frameNavigated" => {
                if let Some(frame) = event
                    .params
                    .get("frame")
                    .filter(|frame| frame.get("parentId").is_none())
                {
                    if let (Some(frame_id), Some(loader_id)) = (
                        frame
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty()),
                        frame
                            .get("loaderId")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty()),
                    ) {
                        let frame_id = frame_id.to_string();
                        let loader_id = loader_id.to_string();
                        if event.params.get("type").and_then(Value::as_str)
                            == Some("BackForwardCacheRestore")
                        {
                            break HistoryOutcome::BfcacheRestored {
                                frame_id,
                                loader_id,
                            };
                        }
                        committed = Some((frame_id, loader_id));
                    }
                }
            }
            "Page.navigatedWithinDocument" => {
                let event_frame_id = event.params.get("frameId").and_then(Value::as_str);
                if main_frame_id
                    .as_deref()
                    .is_none_or(|id| event_frame_id == Some(id))
                {
                    break HistoryOutcome::SameDocument;
                }
            }
            "Page.loadEventFired" => {
                if let Some((frame_id, loader_id)) = committed.take() {
                    break HistoryOutcome::Navigated {
                        frame_id,
                        loader_id,
                    };
                }
            }
            "Page.frameStoppedLoading"
                if committed.as_ref().is_some_and(|(frame_id, _)| {
                    event.params.get("frameId").and_then(Value::as_str) == Some(frame_id.as_str())
                }) =>
            {
                let (frame_id, loader_id) = committed.take().unwrap();
                break HistoryOutcome::Navigated {
                    frame_id,
                    loader_id,
                };
            }
            _ => {}
        }
    };

    let dialog_blocked = matches!(outcome, HistoryOutcome::DialogBlocked { .. });
    match outcome {
        HistoryOutcome::BfcacheRestored {
            frame_id,
            loader_id,
        } => {
            state
                .ref_map
                .on_frame_navigated(&session_id, &frame_id, &loader_id, true);
            state.active_frame_id = None;
            state.drain_cdp_events_background().await?;
            state.refresh_active_iframe_sessions().await;
        }
        HistoryOutcome::Navigated {
            frame_id,
            loader_id,
        } => {
            state
                .ref_map
                .on_frame_navigated(&session_id, &frame_id, &loader_id, false);
            state.active_frame_id = None;
            state.drain_cdp_events_background().await?;
            state.refresh_active_iframe_sessions().await;
        }
        HistoryOutcome::SameDocument => {
            state.drain_cdp_events_background().await?;
        }
        HistoryOutcome::DialogBlocked { committed } => {
            if let Some((frame_id, loader_id)) = committed {
                state
                    .ref_map
                    .on_frame_navigated(&session_id, &frame_id, &loader_id, false);
                state.active_frame_id = None;
            }
            state.drain_cdp_events_background().await?;
        }
        HistoryOutcome::TimedOut => {
            let current_loader = {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                mgr.client
                    .send_command_no_params("Page.getFrameTree", Some(&session_id))
                    .await
                    .ok()
                    .and_then(|tree| {
                        tree.get("frameTree")?
                            .get("frame")?
                            .get("loaderId")?
                            .as_str()
                            .map(str::to_string)
                    })
            };
            if !current_loader
                .as_deref()
                .is_some_and(|loader| state.ref_map.is_active_document(&session_id, loader))
            {
                state.ref_map.on_page_leave(&session_id);
            }
        }
    };
    let refs_valid = state.ref_map.has_active_refs(&session_id);
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let url = if dialog_blocked {
        mgr.client
            .send_command_no_params("Page.getNavigationHistory", Some(&session_id))
            .await
            .ok()
            .and_then(|history| {
                let idx = history.get("currentIndex")?.as_u64()? as usize;
                history
                    .get("entries")?
                    .as_array()?
                    .get(idx)?
                    .get("url")?
                    .as_str()
                    .map(str::to_string)
            })
            .unwrap_or_else(|| {
                mgr.pages_list()
                    .iter()
                    .find(|p| p.session_id == session_id)
                    .map(|p| p.url.clone())
                    .unwrap_or_default()
            })
    } else {
        mgr.get_url().await.unwrap_or_default()
    };
    Ok(json!({ "url": url, "refsValid": refs_valid }))
}

async fn handle_reload(state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    mgr.client
        .send_command_no_params("Page.reload", Some(&session_id))
        .await?;

    let mut rx = mgr.client.subscribe();
    let _ = tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if event.method == "Page.loadEventFired"
                        && session_matches(Some(&session_id), event.session_id.as_deref())
                    {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    })
    .await;

    let url = mgr.get_url().await.unwrap_or_default();
    state.ref_map.invalidate_page(&session_id);
    Ok(json!({ "url": url }))
}

// ---------------------------------------------------------------------------
// Wait helpers
// ---------------------------------------------------------------------------

/// The predicate over one element for a `wait --state` value. `el` is any
/// expression that yields the element, such as a lookup or `this`.
fn element_state_expression(el: &str, state: &str) -> String {
    match state {
        "attached" => format!("!!({el})"),
        "detached" => format!("!({el})"),
        "hidden" => format!(
            r#"(() => {{
                const el = {el};
                if (!el) return true;
                const s = (el.ownerDocument.defaultView || window).getComputedStyle(el);
                return s.display === 'none' || s.visibility === 'hidden' || parseFloat(s.opacity) === 0;
            }})()"#
        ),
        _ => format!(
            r#"(() => {{
                const el = {el};
                if (!el) return false;
                const r = el.getBoundingClientRect();
                const s = (el.ownerDocument.defaultView || window).getComputedStyle(el);
                return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none';
            }})()"#
        ),
    }
}

/// The expression that looks a `wait` selector up in the current document:
/// CSS, `xpath=` or the documented `text=` form.
fn wait_selector_lookup_expression(selector: &str) -> String {
    super::element::build_find_element_js(selector)
}

/// The expression a browser polls for a selector in one of its `wait` states.
/// CSS selectors are unchanged; a documented `text=` selector matches the same
/// leaf elements as lookup and count, and `xpath=` uses XPath.
#[cfg(test)]
pub(crate) fn selector_state_expression(selector: &str, state: &str) -> String {
    element_state_expression(&wait_selector_lookup_expression(selector), state)
}

/// A poll expression that reports `{matched}` and turns a throw into a miss, so
/// a document that is mid-navigation cannot fail a text or function wait.
#[cfg(test)]
fn guarded_match_expression(predicate: &str) -> String {
    format!(
        "(() => {{ try {{ return {{ matched: !!({predicate}) }}; }} catch (e) {{ return {{ matched: false }}; }} }})()"
    )
}

/// The key a selector probe uses to report a lookup the browser rejected.
pub(crate) const INVALID_SELECTOR_KEY: &str = "__invalidSelector";

/// The JavaScript error names a CSS or XPath syntax error carries:
/// `SyntaxError` in Chrome and for Firefox CSS, and `InvalidExpressionError`
/// for Firefox XPath.
const INVALID_SELECTOR_NAMES: &str =
    "e.name === 'SyntaxError' || e.name === 'InvalidExpressionError'";

/// A poll expression that looks the selector up apart from the state
/// predicate, so only a CSS or XPath syntax error fails a wait at once. A
/// predicate that throws is a miss for that poll, because the element can be
/// temporarily unreadable while the document is loading or changing.
pub(crate) fn selector_probe_expression(selector: &str, state: &str) -> String {
    let lookup = wait_selector_lookup_expression(selector);
    // The predicate binds the lookup to its own `el`, so the probe keeps the
    // looked-up element in a differently named local.
    let predicate = element_state_expression("waitElement", state);
    format!(
        "(() => {{\n                let waitElement;\n                try {{ waitElement = {lookup}; }} catch (e) {{\n                    if (e && ({names})) return {{ {key}: String((e && e.message) || e) }};\n                    return {{ matched: false }};\n                }}\n                try {{ return {{ matched: !!({predicate}) }}; }} catch (e) {{ return {{ matched: false }}; }}\n            }})()",
        names = INVALID_SELECTOR_NAMES,
        key = INVALID_SELECTOR_KEY,
    )
}

fn text_present_expression(text: &str) -> String {
    format!(
        "(document.body.innerText || '').includes({})",
        serde_json::to_string(text).unwrap_or_default()
    )
}

/// Whether a CDP error comes from a frame or context torn down by a navigation, so a wait can retry.
pub(crate) fn is_transient_frame_nav_error(err: &str) -> bool {
    err.contains("No frame for given id found")
        || err.contains("Cannot find context with specified id")
        || err.contains("Execution context was destroyed")
        || err.contains("Inspected target navigated or closed")
}

/// Whether a poll failed because the document or the session hosting it went
/// away, which a wait may recover from by re-resolving the frame.
pub(crate) fn is_transient_wait_error(err: &str) -> bool {
    is_transient_frame_nav_error(err)
        || is_session_detached_error(err)
        // A frame that is still loading or has just navigated has no default
        // context yet; the next poll resolves the context it has by then.
        || err.contains("Could not resolve the selected frame's execution context")
}

/// Where a `wait` predicate runs. A frame selected with `frame <sel>` is a
/// dedicated session when it is out-of-process, and otherwise the host session
/// plus the frame's own default execution context, so page globals stay visible
/// the way `eval` sees them.
///
/// The logical frame id is kept for the whole wait: a navigation can move a
/// frame between the page's process and its own out-of-process target, so the
/// session and execution context that host it are re-resolved instead of
/// polling the session the wait started with.
pub(crate) enum WaitScope {
    Page {
        session_id: String,
    },
    Frame {
        /// The page session the frame tree is resolved from.
        top_session_id: String,
        /// The frame the `frame <sel>` selection points at.
        frame_id: String,
        /// The session that currently hosts the frame.
        host_session_id: String,
        /// Whether the host is the frame's own out-of-process target, where the
        /// frame is that session's top document and needs no context id.
        dedicated: bool,
        /// The frame's default execution context while the host is in-process.
        context_id: Option<i64>,
    },
}

/// One poll: a result, a frame/document that went away, or an evaluation that exceeded the deadline.
pub(crate) enum Poll {
    Value(Value),
    Gone,
    TimedOut,
}

impl WaitScope {
    pub(crate) async fn resolve(
        state: &DaemonState,
        session_id: &str,
        frame_id: Option<&str>,
    ) -> Result<Self, String> {
        let Some(frame_id) = frame_id else {
            return Ok(Self::Page {
                session_id: session_id.to_string(),
            });
        };
        let host = Self::frame_host(state, session_id, frame_id)
            .await?
            .ok_or_else(|| "Could not locate the selected frame".to_string())?;
        Ok(Self::from_host(state, session_id, frame_id, host))
    }

    /// The session hosting `frame_id`, resolved fresh from the page's frame
    /// tree, or `None` when the frame is not attached to the page.
    async fn frame_host(
        state: &DaemonState,
        top_session_id: &str,
        frame_id: &str,
    ) -> Result<Option<super::a11y::FrameHost>, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        super::a11y::frame_host_info(
            &mgr.client,
            top_session_id,
            &state.iframe_sessions,
            frame_id,
        )
        .await
    }

    /// A frame scope over the host that was just resolved. An in-process host
    /// reuses the execution context already found for the frame, if any.
    fn from_host(
        state: &DaemonState,
        top_session_id: &str,
        frame_id: &str,
        host: super::a11y::FrameHost,
    ) -> Self {
        let context_id = if host.is_dedicated_session {
            None
        } else {
            state
                .frame_contexts
                .get(&(host.session_id.clone(), frame_id.to_string()))
                .copied()
        };
        Self::Frame {
            top_session_id: top_session_id.to_string(),
            frame_id: frame_id.to_string(),
            host_session_id: host.session_id,
            dedicated: host.is_dedicated_session,
            context_id,
        }
    }

    /// Re-resolves the session and context now hosting the selected frame after
    /// the ones it was polling went away, as when a cross-process navigation
    /// moves the frame to or from its own target. Returns false when the frame
    /// is gone from the page, so the caller can keep polling to its deadline.
    async fn rebind(&mut self, state: &mut DaemonState) -> bool {
        let Self::Frame {
            top_session_id,
            frame_id,
            ..
        } = self
        else {
            return false;
        };
        let (top_session_id, frame_id) = (top_session_id.clone(), frame_id.clone());
        // Attachment changes for the frame arrive as events, so the tree a
        // re-resolve reads is only current once they are applied.
        let _ = state.drain_cdp_events_background().await;
        let host = match Self::frame_host(state, &top_session_id, &frame_id).await {
            Ok(Some(host)) => host,
            _ => return false,
        };
        *self = Self::from_host(state, &top_session_id, &frame_id, host);
        true
    }

    /// Evaluate `expression` once in the scope, bounding only read-only `Runtime.evaluate` calls
    /// to `deadline` so CDP event draining is never canceled mid-attach.
    async fn evaluate(
        &mut self,
        state: &mut DaemonState,
        expression: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Poll, String> {
        async fn bounded<T>(
            fut: impl std::future::Future<Output = Result<T, String>>,
            deadline: Option<tokio::time::Instant>,
        ) -> Result<Option<T>, String> {
            match deadline {
                Some(dl) => match tokio::time::timeout_at(dl, fut).await {
                    Ok(res) => res.map(Some),
                    Err(_) => Ok(None),
                },
                None => fut.await.map(Some),
            }
        }
        match self {
            Self::Page { session_id } => {
                let evaluated = {
                    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                    bounded(
                        mgr.evaluate_remote_object_in(expression, session_id),
                        deadline,
                    )
                    .await
                };
                match evaluated {
                    Ok(Some(object)) => Ok(Poll::Value(object.value.unwrap_or(Value::Null))),
                    Ok(None) => Ok(Poll::TimedOut),
                    Err(err) if is_transient_wait_error(&err) => Ok(Poll::Gone),
                    Err(err) => Err(err),
                }
            }
            Self::Frame {
                host_session_id,
                frame_id,
                dedicated,
                context_id,
                ..
            } => {
                if *dedicated {
                    let evaluated = {
                        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                        bounded(
                            mgr.evaluate_remote_object_in(expression, host_session_id),
                            deadline,
                        )
                        .await
                    };
                    return match evaluated {
                        Ok(Some(object)) => Ok(Poll::Value(object.value.unwrap_or(Value::Null))),
                        Ok(None) => Ok(Poll::TimedOut),
                        Err(err) if is_transient_wait_error(&err) => Ok(Poll::Gone),
                        Err(err) => Err(err),
                    };
                }
                if let Some(context) = *context_id {
                    let evaluated = {
                        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                        bounded(
                            mgr.eval_remote_object_in_context(host_session_id, expression, context),
                            deadline,
                        )
                        .await
                    };
                    match evaluated {
                        Ok(Some(object)) => {
                            return Ok(Poll::Value(object.value.unwrap_or(Value::Null)))
                        }
                        Ok(None) => return Ok(Poll::TimedOut),
                        Err(err) if err.contains("Cannot find context") => *context_id = None,
                        Err(err) if is_transient_wait_error(&err) => *context_id = None,
                        Err(err) => return Err(err),
                    }
                }
                let _ = state.drain_cdp_events_background().await;
                let resolved = {
                    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                    mgr.frame_execution_context(host_session_id, frame_id).await
                };
                let fresh = match resolved {
                    Ok(id) => id,
                    Err(err) if is_transient_wait_error(&err) => return Ok(Poll::Gone),
                    Err(err) => return Err(err),
                };
                let _ = state
                    .drain_discarding_replayed_runtime_events(host_session_id)
                    .await;
                *context_id = Some(fresh);
                let evaluated = {
                    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                    bounded(
                        mgr.eval_remote_object_in_context(host_session_id, expression, fresh),
                        deadline,
                    )
                    .await
                };
                match evaluated {
                    Ok(Some(object)) => Ok(Poll::Value(object.value.unwrap_or(Value::Null))),
                    Ok(None) => Ok(Poll::TimedOut),
                    Err(err) if err.contains("Cannot find context") => {
                        *context_id = None;
                        Ok(Poll::Gone)
                    }
                    Err(err) if is_transient_wait_error(&err) => {
                        *context_id = None;
                        Ok(Poll::Gone)
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }
}

/// One poll that re-resolves the selected frame when the session or document
/// hosting it went away, so a wait survives a frame that moved between
/// processes mid-wait.
pub(crate) async fn poll_scope_once(
    state: &mut DaemonState,
    scope: &mut WaitScope,
    expression: &str,
    deadline: Option<tokio::time::Instant>,
) -> Result<Poll, String> {
    match scope.evaluate(state, expression, deadline).await? {
        Poll::Gone => {
            if scope.rebind(state).await {
                scope.evaluate(state, expression, deadline).await
            } else {
                Ok(Poll::Gone)
            }
        }
        polled => Ok(polled),
    }
}

/// Whether a failed ref resolution means the element is gone, which is the
/// state `detached` and `hidden` wait for.
pub(crate) fn ref_is_gone(error: &str) -> bool {
    super::element::document_gone(error)
        || is_session_detached_error(error)
        || error.contains("Element not found")
        || error.contains("is stale")
        || error.contains("No objectId for ref")
        || error.contains("not found in active tab")
        || error.contains("Could not locate element")
        || error.contains("cannot be recovered")
}

/// The function a ref state poll runs with `this` bound to the resolved
/// element.
pub(crate) fn ref_state_function(state: &str) -> String {
    match state {
        "attached" => "function() { return true; }".to_string(),
        "detached" => "function() { return false; }".to_string(),
        _ => format!(
            "function() {{ return {}; }}",
            element_state_expression("this", state)
        ),
    }
}

async fn wait_for_text(
    client: &super::cdp::client::CdpClient,
    session_id: &str,
    text: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    poll_until_true(
        client,
        session_id,
        &text_present_expression(text),
        timeout_ms,
    )
    .await
}

async fn wait_for_function(
    client: &super::cdp::client::CdpClient,
    session_id: &str,
    fn_str: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let check_fn = format!("!!({})", fn_str);
    poll_until_true(client, session_id, &check_fn, timeout_ms).await
}

async fn poll_until_true(
    client: &super::cdp::client::CdpClient,
    session_id: &str,
    expression: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);

    loop {
        let result: super::cdp::types::EvaluateResult = client
            .send_command_typed(
                "Runtime.evaluate",
                &super::cdp::types::EvaluateParams {
                    expression: expression.to_string(),
                    return_by_value: Some(true),
                    await_promise: Some(true),
                },
                Some(session_id),
            )
            .await?;

        if result
            .result
            .value
            .as_ref()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            return Err(format!("Wait timed out after {}ms", timeout_ms));
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// Phase 3 handlers
// ---------------------------------------------------------------------------

async fn handle_cookies_get(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let urls = cmd.get("urls").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    });

    let cookies_list = cookies::get_cookies(&mgr.client, &session_id, urls).await?;
    Ok(json!({ "cookies": cookies_list }))
}

async fn handle_cookies_set(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let url = mgr.get_url().await.ok();

    let cookie_values = if let Some(arr) = cmd.get("cookies").and_then(|v| v.as_array()) {
        arr.clone()
    } else {
        let mut cookie = serde_json::Map::new();
        for key in &[
            "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite", "url",
        ] {
            if let Some(v) = cmd.get(*key) {
                if !v.is_null() {
                    cookie.insert(key.to_string(), v.clone());
                }
            }
        }
        vec![Value::Object(cookie)]
    };

    cookies::set_cookies(&mgr.client, &session_id, cookie_values, url.as_deref()).await?;
    Ok(json!({ "set": true }))
}

async fn handle_cookies_clear(state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    cookies::clear_cookies(&mgr.client, &session_id).await?;
    Ok(json!({ "cleared": true }))
}

async fn handle_setcontent(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let html = cmd
        .get("html")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'html' parameter")?;
    network::set_content(&mgr.client, &session_id, html).await?;
    Ok(json!({ "set": true }))
}

async fn handle_headers(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let headers_value = cmd.get("headers").ok_or("Missing 'headers' parameter")?;

    let headers: HashMap<String, String> = crate::validation::headers_from_value(headers_value)?;

    network::set_extra_headers(&mgr.client, &session_id, &headers).await?;
    // A fresh target already has no extra headers, so an empty map clears the
    // inherited setup instead of forcing later tabs through deferred loading.
    state.session_setup.extra_headers = (!headers.is_empty()).then_some(headers);
    Ok(json!({ "set": true }))
}

async fn handle_offline(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let offline = cmd.get("offline").and_then(|v| v.as_bool()).unwrap_or(true);
    let (client, page_sessions) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let mut page_sessions: Vec<String> = mgr
            .controlled_pages()
            .into_iter()
            .map(|page| page.session_id)
            .collect();
        if !page_sessions.iter().any(|id| id == &session_id) {
            page_sessions.push(session_id.clone());
        }
        (mgr.client.clone(), page_sessions)
    };
    // A cross-origin iframe runs in its own CDP session, so it keeps its own
    // copy of both controls and a page that went offline with its iframes has
    // to come back online with them. Frame ids are retained across tab changes
    // and can map to the same session, so each session is applied once and a
    // session a tab already covers is skipped.
    let mut iframe_sessions: Vec<String> = Vec::new();
    let mut covered: HashSet<String> = page_sessions.iter().cloned().collect();
    for iframe_session in state.iframe_sessions.values() {
        if covered.insert(iframe_session.clone()) {
            iframe_sessions.push(iframe_session.clone());
        }
    }
    // Online is the default for a fresh target and needs no replay.
    state.session_setup.offline = offline.then_some(true);
    // The fetch handler reads this before it answers a pause, so set it before
    // the interception below can produce the first one.
    state.offline.store(offline, Ordering::SeqCst);
    // Every tab this session controls goes offline and comes back online
    // together: the browser process loads a download without consulting the
    // page's network condition, so emulating the active tab alone leaves the
    // other tabs' downloads working and their `fetch` calls succeeding. The
    // active tab is always in this list.
    for page_session in &page_sessions {
        network::set_offline(&client, page_session, offline).await?;
    }
    // Interception is what fails a download in any of those tabs.
    for page_session in &page_sessions {
        sync_fetch_interception(state, page_session).await?;
    }
    // The iframes are reached through the tab that attached them, so one that
    // detached since its attach event cannot be updated; its entry is dropped
    // with the detach event, and it must not keep the rest of the page from
    // going offline or coming back online.
    for iframe_session in &iframe_sessions {
        let _ = network::set_offline(&client, iframe_session, offline).await;
        let _ = sync_fetch_interception(state, iframe_session).await;
    }
    Ok(json!({ "offline": offline }))
}

pub(crate) async fn handle_console(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let clear = cmd.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    if clear {
        state.event_tracker.clear_console();
        Ok(json!({ "cleared": true }))
    } else {
        let result = state.event_tracker.get_console_json();
        Ok(result)
    }
}

/// Reads captured page errors or clears them when requested.
pub(crate) async fn handle_errors(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let clear = cmd.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    if clear {
        state.event_tracker.clear_errors();
        Ok(json!({ "cleared": true }))
    } else {
        Ok(state.event_tracker.get_errors_json())
    }
}

async fn handle_session_info(state: &DaemonState) -> Result<Value, String> {
    let page_count = if let Some(browser) = state.browser.as_ref() {
        browser.page_count()
    } else if let Some(ff) = state.bidi.as_ref() {
        bidi::tabs::tab_count(ff).await?
    } else {
        0
    };
    Ok(json!({
        "session": state.session_id,
        "namespace": env::var("AGENT_BROWSER_NAMESPACE").ok(),
        "socketDir": get_socket_dir().to_string_lossy(),
        "backgroundPid": std::process::id(),
        "browserLaunched": has_active_browser_session(state),
        "pageCount": page_count,
        "engine": state.engine,
        "launchHash": state.launch_identity,
        "compatibilityStatus": "current",
        "effectiveLaunch": {
            "browserLaunched": has_active_browser_session(state),
            "engine": state.engine,
            "launchHash": state.launch_identity,
        },
        "restoreKey": state.session_name,
        "restoreStatus": state.restore_status,
        "restoreStatusDetail": state.restore_status_detail,
        "restoreSkippedOrigins": state.restore_skipped_origins,
        "restoreLoadedPath": state.restore_loaded_path,
        "restoreValidationPending": state.restore_validation_pending,
        "restoreSave": state.restore_save,
        "saveStatus": state.restore_save_status,
        "restoreSavedPath": state.restore_saved_path,
        "restoreCheckUrl": state.restore_check_url,
        "restoreCheckText": state.restore_check_text,
        "restoreCheckFn": state.restore_check_fn,
    }))
}

async fn handle_state_save(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let path = cmd.get("path").and_then(|v| v.as_str());

    let target_scope = state::StateSaveTargets {
        background: mgr.background,
        tracked_target_ids: mgr.tracked_target_ids(),
        include_unpinned_browser_targets: mgr.owns_browser() && !mgr.is_pin_tab(),
    };

    let saved_path = state::save_state(
        &mgr.client,
        &session_id,
        path,
        state.session_name.as_deref(),
        &state.session_id,
        mgr.visited_origins(),
        &target_scope,
    )
    .await?;

    Ok(json!({ "saved": true, "path": saved_path }))
}

async fn handle_state_load(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let path = cmd
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'path' parameter")?;

    ensure_state_load_target_is_owned(state)?;
    ensure_state_replay_supported_by_active_domain_filter(state, "state load").await?;
    let skipped = {
        let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let (skipped, restored) =
            state::load_state_with_origins(&mgr.client, &session_id, path).await?;
        mgr.record_visited_origins(restored);
        skipped
    };
    mark_explicit_storage_state_loaded(state, path);
    Ok(json!({ "loaded": true, "path": path, "skippedOrigins": skipped }))
}

// ---------------------------------------------------------------------------
// Phase 6 handlers
// ---------------------------------------------------------------------------

/// The options a snapshot was taken with.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SnapshotScope {
    selector: Option<String>,
    interactive: bool,
    compact: bool,
    depth: Option<usize>,
    urls: bool,
}

impl SnapshotScope {
    fn of(options: &SnapshotOptions) -> Self {
        Self {
            selector: options.selector.clone(),
            interactive: options.interactive,
            compact: options.compact,
            depth: options.depth,
            urls: options.urls,
        }
    }

    pub(crate) fn options(&self) -> SnapshotOptions {
        SnapshotOptions {
            selector: self.selector.clone(),
            interactive: self.interactive,
            compact: self.compact,
            depth: self.depth,
            urls: self.urls,
        }
    }
}

/// A snapshot kept as the implicit baseline of `diff snapshot`.
#[derive(Clone, Debug)]
struct LastSnapshot {
    session_id: String,
    frame_id: Option<String>,
    scope: SnapshotScope,
    text: String,
}

/// Options a bare `diff snapshot` captures with: those the command names, which
/// must agree with the baseline's, otherwise the baseline's.
fn implicit_baseline_scope(cmd: &Value, stored: &SnapshotScope) -> Result<SnapshotScope, String> {
    let flag = |key: &str| cmd.get(key).and_then(Value::as_bool).filter(|set| *set);
    let mut scope = stored.clone();
    let mut differing = Vec::new();
    if let Some(selector) = cmd.get("selector").and_then(Value::as_str) {
        if stored.selector.as_deref() != Some(selector) {
            differing.push(format!(
                "--selector {selector:?} (last snapshot: {})",
                stored
                    .selector
                    .as_deref()
                    .map_or("no selector".to_string(), |s| format!("{s:?}"))
            ));
        }
        scope.selector = Some(selector.to_string());
    }
    if let Some(depth) = cmd.get("maxDepth").and_then(Value::as_u64) {
        if stored.depth != Some(depth as usize) {
            differing.push(format!(
                "--depth {depth} (last snapshot: {})",
                stored
                    .depth
                    .map_or("no depth".to_string(), |d| d.to_string())
            ));
        }
        scope.depth = Some(depth as usize);
    }
    for (key, name, stored_set, field) in [
        (
            "interactive",
            "--interactive",
            stored.interactive,
            &mut scope.interactive,
        ),
        ("compact", "--compact", stored.compact, &mut scope.compact),
        ("urls", "--urls", stored.urls, &mut scope.urls),
    ] {
        if flag(key).is_some() {
            if !stored_set {
                differing.push(format!("{name} (last snapshot: without)"));
            }
            *field = true;
        }
    }
    if differing.is_empty() {
        Ok(scope)
    } else {
        Err(format!(
            "baseline_mismatch: the last snapshot used different options: {}; run `snapshot` with the same options or pass --baseline <file>",
            differing.join(", ")
        ))
    }
}

/// Resolves the snapshot scope for `diff snapshot`, verifying implicit baseline preconditions.
pub(crate) fn diff_snapshot_scope(
    cmd: &Value,
    state: &DaemonState,
    session_id: &str,
) -> Result<SnapshotScope, String> {
    let baseline = cmd.get("baseline").and_then(|v| v.as_str());
    match baseline {
        Some(_) => Ok(SnapshotScope {
            selector: cmd
                .get("selector")
                .and_then(|v| v.as_str())
                .map(String::from),
            interactive: cmd.get("interactive").and_then(Value::as_bool) == Some(true),
            compact: cmd.get("compact").and_then(Value::as_bool) == Some(true),
            depth: cmd
                .get("maxDepth")
                .and_then(|v| v.as_u64())
                .map(|d| d as usize),
            urls: cmd.get("urls").and_then(Value::as_bool) == Some(true),
        }),
        None => match state.last_snapshots.get(session_id) {
            Some(last) => {
                if last.frame_id != state.active_frame_id {
                    return Err("baseline_mismatch: the last snapshot was taken in a different frame; select that frame or run `snapshot` again, or pass --baseline <file>".to_string());
                }
                implicit_baseline_scope(cmd, &last.scope)
            }
            None => Err(
                "no_baseline: no earlier snapshot on this tab; run `snapshot` first or pass --baseline <file>"
                    .to_string(),
            ),
        },
    }
}

async fn handle_diff_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let scope = diff_snapshot_scope(cmd, state, &session_id)?;
    let options = scope.options();
    let (current, current_ref_map) = snapshot::stage_snapshot(
        &mgr.client,
        &session_id,
        &options,
        &state.ref_map,
        state.active_frame_id.as_deref(),
        &state.iframe_sessions,
    )
    .await?;

    diff_snapshot_response(cmd, state, session_id, scope, current, current_ref_map)
}

/// Diffs a freshly rendered snapshot against the command's baseline and commits its ref map.
pub(crate) fn diff_snapshot_response(
    cmd: &Value,
    state: &mut DaemonState,
    session_id: String,
    scope: SnapshotScope,
    current: SnapshotOutput,
    current_ref_map: RefMap,
) -> Result<Value, String> {
    let baseline = cmd.get("baseline").and_then(|v| v.as_str());
    let baseline_text = match baseline {
        Some(b) => {
            if !std::path::Path::new(b).exists() {
                return Err(format!("file_not_found: baseline {b} does not exist"));
            }
            let mut contents = std::fs::read_to_string(b)
                .map_err(|e| format!("Failed to read baseline: {}", e))?;
            // Plain CLI output ends with one newline when redirected to a baseline file.
            if contents.ends_with('\n') {
                contents.pop();
                if contents.ends_with('\r') {
                    contents.pop();
                }
            }
            contents
        }
        None => state
            .last_snapshots
            .get(&session_id)
            .map(|last| last.text.clone())
            .unwrap_or_default(),
    };

    let current = current.tree;
    let result = diff::diff_snapshots(
        &diff::snapshot_comparison_text(&baseline_text),
        &diff::snapshot_comparison_text(&current),
    );
    state.ref_map.commit_snapshot(current_ref_map, &session_id);
    state.remember_snapshot(LastSnapshot {
        session_id,
        frame_id: state.active_frame_id.clone(),
        scope,
        text: current,
    });
    Ok(json!({
        "diff": result.diff,
        "additions": result.additions,
        "removals": result.removals,
        "unchanged": result.unchanged,
        "changed": result.changed,
    }))
}

/// Ensures the browser is still focused on the same page target and session.
fn ensure_same_active_target(
    state: &DaemonState,
    expected_target_id: &str,
    expected_session_id: &str,
) -> Result<(), String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let current_target = mgr.active_target_id().ok();
    let current_session = mgr.active_session_id().ok();
    if current_target != Some(expected_target_id) || current_session != Some(expected_session_id) {
        return Err("Active tab closed or changed during diff url".to_string());
    }
    Ok(())
}

async fn handle_diff_url(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if state.browser.is_none() {
        return Err("Browser not launched".to_string());
    }

    let url1 = cmd
        .get("url1")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url1' parameter")?;
    let url2 = cmd
        .get("url2")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url2' parameter")?;

    let wait_until = cmd
        .get("waitUntil")
        .and_then(|v| v.as_str())
        .map(WaitUntil::from_str)
        .unwrap_or(WaitUntil::Load);

    let options = SnapshotOptions {
        selector: cmd
            .get("selector")
            .and_then(|v| v.as_str())
            .map(String::from),
        compact: cmd
            .get("compact")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        depth: cmd
            .get("maxDepth")
            .and_then(|v| v.as_u64())
            .map(|d| d as usize),
        ..SnapshotOptions::default()
    };
    let screenshot_options = cmd
        .get("screenshot")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        .then(|| ScreenshotOptions {
            full_page: cmd
                .get("fullPage")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            ..ScreenshotOptions::default()
        });

    let (target_id, session_id) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        (
            mgr.active_target_id()?.to_string(),
            mgr.active_session_id()?.to_string(),
        )
    };
    state.ref_map.invalidate_page(&session_id);

    let timeout_ms = state.default_timeout_ms;
    state
        .browser
        .as_mut()
        .ok_or("Browser not launched")?
        .navigate(url1, wait_until, timeout_ms)
        .await?;
    state.drain_cdp_events_background().await?;
    ensure_same_active_target(state, &target_id, &session_id)?;
    let (snap1, shot1, mut snap1_ref_map) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let mut snap1_ref_map = state.ref_map.clone();
        let snap1 = snapshot::take_snapshot(
            &mgr.client,
            &session_id,
            &options,
            &mut snap1_ref_map,
            None,
            &state.iframe_sessions,
        )
        .await?;
        let shot1 = capture_diff_url_screenshot(
            mgr,
            &session_id,
            &snap1_ref_map,
            screenshot_options.as_ref(),
            &state.iframe_sessions,
        )
        .await?;
        (snap1, shot1, snap1_ref_map)
    };

    state.drain_cdp_events_background().await?;
    ensure_same_active_target(state, &target_id, &session_id)?;
    snap1_ref_map.invalidate_page(&session_id);
    state
        .browser
        .as_mut()
        .ok_or("Browser not launched")?
        .navigate(url2, wait_until, timeout_ms)
        .await?;
    state.drain_cdp_events_background().await?;
    ensure_same_active_target(state, &target_id, &session_id)?;
    let (snap2, shot2, snap2_ref_map) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let mut snap2_ref_map = snap1_ref_map;
        let snap2 = snapshot::take_snapshot(
            &mgr.client,
            &session_id,
            &options,
            &mut snap2_ref_map,
            None,
            &state.iframe_sessions,
        )
        .await?;
        let shot2 = capture_diff_url_screenshot(
            mgr,
            &session_id,
            &snap2_ref_map,
            screenshot_options.as_ref(),
            &state.iframe_sessions,
        )
        .await?;
        (snap2, shot2, snap2_ref_map)
    };

    state.ref_map.commit_snapshot(snap2_ref_map, &session_id);
    diff_url_response(url1, url2, &snap1.tree, &snap2.tree, shot1, shot2)
}

/// PNG bytes of the current page for `diff url --screenshot`, or `None` when
/// no screenshot was requested.
async fn capture_diff_url_screenshot(
    mgr: &BrowserManager,
    session_id: &str,
    ref_map: &RefMap,
    options: Option<&ScreenshotOptions>,
    iframe_sessions: &std::collections::HashMap<String, String>,
) -> Result<Option<Vec<u8>>, String> {
    let Some(options) = options else {
        return Ok(None);
    };
    let shot =
        screenshot::take_screenshot(&mgr.client, session_id, ref_map, options, iframe_sessions)
            .await?;
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &shot.base64)
        .map(Some)
        .map_err(|e| format!("Failed to decode screenshot: {}", e))
}

/// Builds the `diff url` response from two snapshots and optional screenshots.
pub(crate) fn diff_url_response(
    url1: &str,
    url2: &str,
    snapshot1: &str,
    snapshot2: &str,
    shot1: Option<Vec<u8>>,
    shot2: Option<Vec<u8>>,
) -> Result<Value, String> {
    let before = diff::snapshot_comparison_text(snapshot1);
    let after = diff::snapshot_comparison_text(snapshot2);
    let result = diff::diff_text(&before, &after);
    let snapshot_diff = diff::diff_snapshots(&before, &after);
    let mut data = json!({
        "diff": result,
        "snapshot": {
            "diff": snapshot_diff.diff,
            "additions": snapshot_diff.additions,
            "removals": snapshot_diff.removals,
            "unchanged": snapshot_diff.unchanged,
            "changed": snapshot_diff.changed,
        },
        "url1": url1,
        "url2": url2,
        "snapshot1": snapshot1,
        "snapshot2": snapshot2,
    });
    if let (Some(a), Some(b)) = (shot1, shot2) {
        let shot_diff = diff::diff_screenshot(&a, &b, 0.1)?;
        data["screenshot"] = screenshot_diff_json(&shot_diff, None);
    }
    Ok(data)
}

pub(crate) fn screenshot_diff_json(
    d: &diff::ScreenshotDiffResult,
    diff_path: Option<&str>,
) -> Value {
    json!({
        "match": d.matched,
        "mismatchPercentage": d.mismatch_percentage,
        "totalPixels": d.total_pixels,
        "differentPixels": d.different_pixels,
        "diffPath": diff_path,
        "dimensionMismatch": d.dimension_mismatch,
    })
}

async fn handle_credentials_set(cmd: &Value) -> Result<Value, String> {
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name'")?;
    let username = cmd
        .get("username")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'username'")?;
    let password = cmd
        .get("password")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'password'")?;
    let url = cmd.get("url").and_then(|v| v.as_str());
    auth::credentials_set(name, username, password, url)
}

async fn handle_credentials_get(cmd: &Value) -> Result<Value, String> {
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name'")?;
    auth::credentials_get(name)
}

async fn handle_credentials_delete(cmd: &Value) -> Result<Value, String> {
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name'")?;
    auth::credentials_delete(name)
}

async fn handle_credentials_list() -> Result<Value, String> {
    auth::credentials_list()
}

async fn handle_auth_show(cmd: &Value) -> Result<Value, String> {
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name'")?;
    auth::auth_show(name)
}

async fn handle_mouse(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let event_type = cmd
        .get("eventType")
        .and_then(|v| v.as_str())
        .unwrap_or("mouseMoved");
    let x = cmd.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y = cmd.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let button = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("none");
    let click_count = cmd.get("clickCount").and_then(|v| v.as_i64()).unwrap_or(0);

    mgr.client
        .send_command(
            "Input.dispatchMouseEvent",
            Some(json!({
                "type": event_type,
                "x": x,
                "y": y,
                "button": button,
                "clickCount": click_count,
            })),
            Some(&session_id),
        )
        .await?;
    state.mouse_state.x = x;
    state.mouse_state.y = y;
    match event_type {
        "mousePressed" => {
            state.mouse_state.buttons |= MouseButton::parse(button).map_or(0, MouseButton::mask)
        }
        "mouseReleased" => {
            state.mouse_state.buttons &= !MouseButton::parse(button).map_or(0, MouseButton::mask)
        }
        _ => {}
    }
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(x, y, i32::from(event_type == "mousePressed"));
    }

    Ok(json!({ "dispatched": event_type }))
}

async fn handle_keyboard(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    match cmd.get("subaction").and_then(|v| v.as_str()) {
        Some("type") => {
            let text = cmd
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'text' parameter")?;
            // Subscribed before the input so a dialog that opens right after
            // the ack ends the settle barrier instead of stalling it.
            let mut events = mgr.client.subscribe();
            interaction::type_text_into_active_context(&mgr.client, &session_id, text, None)
                .await?;
            if !state.has_pending_dialog_for_session(&session_id)
                && settle_after_input(&mgr.client, &session_id, state.auto_dialog, &mut events)
                    .await
            {
                state
                    .last_input_settled_frame
                    .store(true, Ordering::Relaxed);
            }
            return Ok(json!({ "typed": text }));
        }
        Some("insertText") => {
            let text = cmd
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'text' parameter")?;
            let mut events = mgr.client.subscribe();
            mgr.client
                .send_command(
                    "Input.insertText",
                    Some(json!({ "text": text })),
                    Some(&session_id),
                )
                .await?;
            if !state.has_pending_dialog_for_session(&session_id)
                && settle_after_input(&mgr.client, &session_id, state.auto_dialog, &mut events)
                    .await
            {
                state
                    .last_input_settled_frame
                    .store(true, Ordering::Relaxed);
            }
            return Ok(json!({ "inserted": true }));
        }
        _ => {}
    }

    let event_type = cmd
        .get("eventType")
        .and_then(|v| v.as_str())
        .unwrap_or("keyDown");

    let mut params = json!({ "type": event_type });
    raw_key(cmd).apply(&mut params);

    mgr.client
        .send_command("Input.dispatchKeyEvent", Some(params), Some(&session_id))
        .await?;

    Ok(json!({ "dispatched": event_type }))
}

// ---------------------------------------------------------------------------
// Phase 5 handlers
// ---------------------------------------------------------------------------

async fn handle_tab_list(state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let tabs = mgr.tab_list();
    Ok(json!({ "tabs": tabs }))
}

/// Refuses a tab that another session pinned with `--pin-tab`. `None` checks
/// the active tab.
fn check_tab_unlocked(state: &DaemonState, tab_id: Option<u32>) -> Result<(), String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let target_id = match tab_id {
        Some(id) => mgr.target_id_for_tab(id),
        None => Some(mgr.active_target_id()?),
    };
    if let Some(target_id) = target_id {
        if let Some(owner) = super::tab_binding::pinned_owner(target_id, &state.session_id) {
            return Err(format!(
                "tab_locked: tab {} is pinned by session '{}' (--pin-tab); close that session or use another tab",
                target_id, owner
            ));
        }
    }
    Ok(())
}

async fn handle_tab_new(
    cmd: &Value,
    state: &mut DaemonState,
    new_tab: Option<Value>,
) -> Result<Value, String> {
    let url = cmd.get("url").and_then(|v| v.as_str());
    let label = cmd.get("label").and_then(|v| v.as_str());
    let domain_filter = state.domain_filter.read().await.clone();
    let has_proxy_creds = state.proxy_credentials.read().await.is_some();
    let defer_url_until_controls =
        should_defer_url_until_network_controls(domain_filter.as_ref(), has_proxy_creds, url)?;
    // UA, init scripts, headers, and routes are per-session in CDP, so when
    // any are configured the tab is created blank and navigated only after
    // they are replayed onto it; otherwise the first document would miss them.
    let defer_url = new_tab.is_some()
        || defer_url_until_controls
        || (url.is_some() && session_setup_pending(state).await);

    let previous_session = state
        .browser
        .as_ref()
        .and_then(|mgr| mgr.active_session_id().ok())
        .map(str::to_string);
    let (mut result, new_session_id) = {
        let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
        let result = match new_tab {
            Some(tab) => tab,
            None => {
                mgr.tab_new(if defer_url { None } else { url }, label)
                    .await?
            }
        };
        (result, mgr.active_session_id()?.to_string())
    };

    state.reset_active_page_scope(previous_session.as_deref());

    apply_session_setup(state, &new_session_id).await?;
    install_network_controls_or_close(state, has_proxy_creds).await?;
    state.drain_cdp_events_background().await?;

    if defer_url {
        if let Some(url) = url {
            let nav = {
                let timeout_ms = state.default_timeout_ms;
                let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
                mgr.navigate(url, WaitUntil::Load, timeout_ms).await?
            };
            if let Some(obj) = result.as_object_mut() {
                if let Some(value) = nav.get("url") {
                    obj.insert("url".to_string(), value.clone());
                }
                if let Some(value) = nav.get("title") {
                    obj.insert("title".to_string(), value.clone());
                }
            }
        }
    }

    state.refresh_active_iframe_sessions().await;

    Ok(result)
}

async fn handle_tab_switch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let tab_ref_str = cmd
        .get("tabId")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'tabId' parameter (expected `t<N>` or a label)")?;
    let tab_ref = super::browser::TabRef::parse(tab_ref_str)?;
    let tab_id = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        mgr.resolve_tab_ref(&tab_ref)?
    };
    check_tab_unlocked(state, Some(tab_id))?;
    let dialog_session = state
        .pending_dialog
        .as_ref()
        .and_then(|d| d.session_id.clone());
    let previous_session = state
        .browser
        .as_ref()
        .and_then(|mgr| mgr.active_session_id().ok())
        .map(str::to_string);
    let result = {
        let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
        mgr.tab_switch_by_id(tab_id, dialog_session.as_deref())
            .await?
    };
    // Clear only after the switch commits, so a failed switch does not strand
    // the user on the old tab with dead refs and frame scope.
    state.reset_active_page_scope(previous_session.as_deref());

    let has_proxy_creds = state.proxy_credentials.read().await.is_some();
    install_network_controls_or_close(state, has_proxy_creds).await?;
    state.refresh_active_iframe_sessions().await;

    // A dialog-blocked tab's renderer is paused and cannot answer an eval, so
    // skip the viewport sync; it would otherwise stall on the CDP timeout. The
    // sync resumes on the next command once the dialog is resolved.
    let dialog_blocked = result.get("dialogBlocked").and_then(|v| v.as_bool()) == Some(true);
    if let Some(ref server) = state.stream_server {
        if let Some(mgr) = state.browser.as_ref().filter(|_| !dialog_blocked) {
            if let Ok(dims) = mgr
                .evaluate(
                    "JSON.stringify([window.innerWidth,window.innerHeight])",
                    None,
                )
                .await
            {
                if let Some(s) = dims.get("result").and_then(|v| v.as_str()) {
                    if let Ok(arr) = serde_json::from_str::<Vec<u32>>(s) {
                        if arr.len() == 2 && arr[0] > 0 && arr[1] > 0 {
                            server.set_viewport(arr[0], arr[1]).await;
                        }
                    }
                }
            }
        }
    }

    Ok(result)
}

async fn handle_tab_close(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let (tab_id, prev_active_target, prev_bound_gone) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let tab_id = match cmd.get("tabId").and_then(|v| v.as_str()) {
            Some(s) => {
                let tab_ref = super::browser::TabRef::parse(s)?;
                Some(mgr.resolve_tab_ref(&tab_ref)?)
            }
            None => None,
        };
        (
            tab_id,
            mgr.raw_active_target_id().map(str::to_string),
            mgr.bound_target_is_gone(),
        )
    };
    // A tab another live session pinned is only observable here: closing it
    // would destroy that session's tab, so close enforces the same live-pin
    // check as switch and keep.
    check_tab_unlocked(state, tab_id)?;
    let dialog_session = state
        .pending_dialog
        .as_ref()
        .and_then(|d| d.session_id.clone());
    let (closed_session, closed_target, closing_active) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let active_target = mgr.active_target_id().ok();
        let target = match tab_id {
            Some(id) => mgr.target_id_for_tab(id),
            None => active_target,
        };
        (
            target
                .and_then(|id| mgr.session_id_for_target(id))
                .map(str::to_string),
            target.map(str::to_string),
            target.is_some() && target == active_target,
        )
    };
    let result = {
        let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
        mgr.tab_close_by_id(tab_id, dialog_session.as_deref())
            .await?
    };
    // The close committed, so `Target.targetDestroyed` can no longer attribute
    // this session. Retire it here, mirroring that handler. A rejected close
    // returns before this point and keeps every entry, and an observed
    // (peer-pinned) tab has no session of its own to retire.
    state.clear_key_releases_for(closed_session.as_deref(), closed_target.as_deref());
    if let Some(closed_session) = closed_session.as_deref() {
        state.ref_map.forget_page(closed_session);
        if closing_active {
            state.webmcp.clear_page_scope(closed_session);
        } else {
            state.webmcp.clear_page_tools(closed_session);
        }
        state.webmcp.observations.remove(closed_session);
        state.touch_sessions.remove(closed_session);
        state.frame_contexts.retain(|(s, _), _| s != closed_session);
        state.iframe_sessions.retain(|_, s| s != closed_session);
        if state
            .pending_dialog
            .as_ref()
            .is_some_and(|d| d.session_id.as_deref() == Some(closed_session))
        {
            state.pending_dialog = None;
        }
    }
    let new_active_target = state
        .browser
        .as_ref()
        .and_then(|mgr| mgr.raw_active_target_id().map(str::to_string));
    let new_bound_gone = state
        .browser
        .as_ref()
        .is_some_and(BrowserManager::bound_target_is_gone);
    let active_changed =
        prev_active_target != new_active_target || prev_bound_gone != new_bound_gone;
    // Closing a background tab leaves the active tab's refs, frame scope,
    // iframe sessions and WebMCP tools valid, so only rebuild them when the
    // active tab actually changed.
    if active_changed {
        state.ref_map.begin_snapshot();
        state.active_iframe_sessions.clear();
        state.webmcp.clear_invocations();
        state.active_frame_id = None;
        state.refresh_active_iframe_sessions().await;
    }
    Ok(result)
}

async fn handle_tab_keep(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let keep = TabKeep::parse(cmd.get("keep").and_then(Value::as_str).unwrap_or_default())?;
    let tab_id = match cmd.get("tabId").and_then(Value::as_str) {
        Some(tab_ref) => {
            let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
            Some(mgr.resolve_tab_ref(&super::browser::TabRef::parse(tab_ref)?)?)
        }
        None => None,
    };
    check_tab_unlocked(state, tab_id)?;
    let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
    mgr.set_tab_keep(tab_id, keep).await
}

/// Enables touch emulation on a target session, or disables it where it was
/// enabled. A target that never had it is left alone, since disabling also
/// resets the hover and pointer types the browser was launched with.
async fn set_touch_emulation(
    state: &mut DaemonState,
    session_id: &str,
    enabled: bool,
) -> Result<(), String> {
    if !enabled && !state.touch_sessions.contains(session_id) {
        return Ok(());
    }
    let client = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .client
        .clone();
    let params = if enabled {
        json!({ "enabled": true, "maxTouchPoints": super::browser::TOUCH_POINTS })
    } else {
        json!({ "enabled": false })
    };
    client
        .send_command(
            "Emulation.setTouchEmulationEnabled",
            Some(params),
            Some(session_id),
        )
        .await?;
    if enabled {
        state.touch_sessions.insert(session_id.to_string());
    } else {
        state.touch_sessions.remove(session_id);
    }
    Ok(())
}

/// Installs `viewport` on the active page and syncs the stream server. With
/// `record`, it is also kept in the session setup for relaunches and new tabs.
/// Touch emulation is best effort: an engine that rejects it keeps the
/// viewport, and the rejection is returned as a warning.
async fn apply_viewport(
    state: &mut DaemonState,
    viewport: ViewportSetup,
    record: bool,
) -> Result<Option<String>, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    mgr.set_viewport(
        viewport.width,
        viewport.height,
        viewport.device_scale_factor,
        viewport.mobile,
    )
    .await?;
    let warning = set_touch_emulation(state, &session_id, viewport.mobile)
        .await
        .err()
        .map(|e| format!("Touch emulation was not applied: {e}"));

    if record {
        state.session_setup.viewport = Some(viewport);
    }

    // Update stream server viewport so status messages and screencast use the new dimensions
    if let Some(ref server) = state.stream_server {
        server
            .set_viewport(viewport.width as u32, viewport.height as u32)
            .await;
    }
    Ok(warning)
}

/// Queue a warning about session setup that could not be fully applied; the
/// command response reports it as `warning`.
fn with_session_setup_warning(
    state: &mut DaemonState,
    data: Value,
    warning: Option<String>,
) -> Value {
    if let Some(warning) = warning {
        state.push_action_warning(&warning);
    }
    data
}

async fn handle_viewport(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let width = cmd.get("width").and_then(|v| v.as_i64()).unwrap_or(1280) as i32;
    let height = cmd.get("height").and_then(|v| v.as_i64()).unwrap_or(720) as i32;
    let scale = cmd
        .get("deviceScaleFactor")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let mobile = cmd.get("mobile").and_then(|v| v.as_bool()).unwrap_or(false);

    let warning = apply_viewport(
        state,
        ViewportSetup {
            width,
            height,
            device_scale_factor: scale,
            mobile,
        },
        true,
    )
    .await?;

    Ok(with_session_setup_warning(
        state,
        json!({ "width": width, "height": height, "deviceScaleFactor": scale, "mobile": mobile }),
        warning,
    ))
}

async fn handle_user_agent(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let ua = cmd
        .get("userAgent")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'userAgent' parameter")?;
    mgr.set_user_agent(ua).await?;
    state.session_setup.user_agent = Some(ua.to_string());
    Ok(json!({ "userAgent": ua }))
}

async fn handle_set_media(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let media = cmd.get("media").and_then(|v| v.as_str());

    let mut feat_list: Vec<(String, String)> = Vec::new();

    if let Some(scheme) = cmd.get("colorScheme").and_then(|v| v.as_str()) {
        feat_list.push(("prefers-color-scheme".to_string(), scheme.to_string()));
    }
    if let Some(motion) = cmd.get("reducedMotion").and_then(|v| v.as_str()) {
        feat_list.push(("prefers-reduced-motion".to_string(), motion.to_string()));
    }

    if let Some(obj) = cmd.get("features").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            feat_list.push((k.clone(), v.as_str().unwrap_or("").to_string()));
        }
    }

    let features = if feat_list.is_empty() {
        None
    } else {
        Some(feat_list.clone())
    };

    mgr.set_emulated_media(media, features).await?;
    state.session_setup.emulated_media = Some(EmulatedMedia {
        media: media.map(String::from),
        features: feat_list,
    });
    Ok(json!({ "set": true }))
}

/// A browser may still be flushing a download to disk after signalling
/// completion; wait briefly for the file to appear.
pub(crate) async fn wait_for_downloaded_file(path: &std::path::Path) -> bool {
    for _ in 0..10 {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    path.exists()
}

/// `download`: clicks the selector and saves the resulting file at `path`.
/// Only a browser this daemon launched may name files on the local filesystem.
async fn handle_download(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if state
        .browser
        .as_ref()
        .is_some_and(|mgr| mgr.is_cdp_connection())
    {
        return Err(
            "download is not supported over --cdp, --auto-connect, or a provider: the remote endpoint names the saved file, so only a browser agent-browser launched can save to a local path"
                .to_string(),
        );
    }
    let result = download_to_path(cmd, state).await;
    // `download` points the browser at the destination's directory; restore the
    // configured one so later downloads land where `wait --download` expects.
    if let Some(mgr) = state.browser.as_ref() {
        if !mgr.is_cdp_connection() {
            mgr.enable_download_events().await;
        }
    }
    result
}

/// Resolves a download target to an absolute `(directory, file)` pair, creating the directory.
pub(crate) fn resolve_download_dest(path_str: &str) -> Result<(PathBuf, PathBuf), String> {
    // Resolve to absolute path and canonicalize to prevent path traversal
    let raw_dest = if std::path::Path::new(path_str).is_absolute() {
        PathBuf::from(path_str)
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Failed to get current directory: {}", e))?
            .join(path_str)
    };

    // Extract directory and desired filename
    let download_dir = raw_dest
        .parent()
        .ok_or("Invalid download path: no parent directory")?
        .to_path_buf();

    // Create the directory if it doesn't exist
    std::fs::create_dir_all(&download_dir)
        .map_err(|e| format!("Failed to create download directory: {}", e))?;

    // Canonicalize after mkdir so the path actually exists for resolution
    let download_dir = download_dir
        .canonicalize()
        .map_err(|e| format!("Failed to resolve download directory: {}", e))?;
    let dest = download_dir.join(
        raw_dest
            .file_name()
            .ok_or("Invalid download path: no filename")?,
    );
    Ok((download_dir, dest))
}

async fn download_to_path(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let path_str = cmd
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'path' parameter")?;

    let (download_dir, dest) = resolve_download_dest(path_str)?;
    let download_dir_str = download_dir
        .to_str()
        .ok_or("Download directory path is not valid UTF-8")?;

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    // Set download behavior to save to the parent directory
    mgr.set_download_behavior(download_dir_str).await?;

    // Subscribe to CDP events before clicking so we don't miss the download event
    let mut rx = mgr.client.subscribe();

    // Click the element to trigger the download
    let result = interaction::click(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        ClickSpec::default(),
        &state.iframe_sessions,
    )
    .await?;
    record_click_animation(
        &result,
        &mut state.mouse_state,
        &state.recording_state.shared_cursor,
    );

    // Wait for download to complete
    const DOWNLOAD_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(30);
    let deadline = tokio::time::Instant::now() + DOWNLOAD_TIMEOUT;
    let mut downloaded_guid: Option<String> = None;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("Timeout waiting for download to complete".to_string());
        }

        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(event)) => {
                // Browser-domain download events may arrive without a sessionId
                // or with a different sessionId than the page session, so we
                // accept them regardless. Page-domain events are matched by
                // session to avoid cross-tab confusion.
                let is_page_session =
                    session_matches(Some(&session_id), event.session_id.as_deref());
                let is_download_event = |method: &str, browser_method: &str, page_method: &str| {
                    method == browser_method || (method == page_method && is_page_session)
                };

                // Capture the GUID from downloadWillBegin
                if is_download_event(
                    &event.method,
                    "Browser.downloadWillBegin",
                    "Page.downloadWillBegin",
                ) {
                    if let Some(guid) = event.params.get("guid").and_then(|v| v.as_str()) {
                        downloaded_guid = Some(guid.to_string());
                    }
                }
                // Check for download completion or cancellation
                if is_download_event(
                    &event.method,
                    "Browser.downloadProgress",
                    "Page.downloadProgress",
                ) {
                    match event.params.get("state").and_then(|v| v.as_str()) {
                        Some("completed") => break,
                        Some("canceled") => {
                            return Err("Download was canceled".to_string());
                        }
                        _ => {}
                    }
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => return Err("Event stream closed".to_string()),
            Err(_) => return Err("Timeout waiting for download to complete".to_string()),
        }
    }

    if let Some(ref guid) = downloaded_guid {
        state.downloads.mark_claimed(guid);
    }

    // With "allowAndName" behavior, Chrome saves the file using the GUID as filename.
    // Rename it to the user-requested filename.
    if let Some(guid) = downloaded_guid {
        let guid_path = guid_download_path(&download_dir, &guid)?;
        if wait_for_downloaded_file(&guid_path).await {
            if !may_move_download(&guid_path, true, Some(download_dir_str)) {
                return Err(format!(
                    "Refusing to move {}: it resolves outside {}",
                    guid_path.display(),
                    download_dir.display()
                ));
            }
            std::fs::rename(&guid_path, &dest)
                .map_err(|e| format!("Failed to rename downloaded file: {}", e))?;
        } else {
            // The file might have been saved under its original name instead
            // of the GUID (e.g. when Chrome falls back to "allow" behavior).
            if !dest.exists() {
                return Err(format!(
                    "Downloaded file not found at expected path (GUID: {})",
                    guid
                ));
            }
        }
    } else {
        // GUID capture failed -- the file may have been saved under its original name
        // by Chrome. Only return success if dest already exists (avoid touching
        // unrelated files in the directory).
        if !dest.exists() {
            return Err(
                "Download completed but could not determine the downloaded file name".to_string(),
            );
        }
    }

    let dest_str = dest.to_string_lossy().to_string();
    Ok(json!({ "path": dest_str }))
}

// ---------------------------------------------------------------------------
// Phase 4 handlers
// ---------------------------------------------------------------------------

async fn handle_trace_start(state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    native_tracing::trace_start(&mgr.client, &session_id, &mut state.tracing_state).await
}

async fn handle_trace_stop(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let path = cmd.get("path").and_then(|v| v.as_str());
    native_tracing::trace_stop(&mgr.client, &session_id, &mut state.tracing_state, path).await
}

async fn handle_profiler_start(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let categories = cmd.get("categories").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    });
    native_tracing::profiler_start(
        &mgr.client,
        &session_id,
        &mut state.tracing_state,
        categories,
    )
    .await
}

async fn handle_profiler_stop(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let path = cmd.get("path").and_then(|v| v.as_str());
    native_tracing::profiler_stop(&mgr.client, &session_id, &mut state.tracing_state, path).await
}

/// Read an optional `fps` field from a recording command, rejecting rates the
/// recorder cannot honor before any browser work happens.
fn recording_fps_from_command(cmd: &Value) -> Result<Option<u32>, String> {
    match cmd.get("fps") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let raw = value
                .as_u64()
                .filter(|v| *v <= u32::MAX as u64)
                .ok_or_else(|| format!("Invalid fps: {} is not a positive integer", value))?;
            recording::validate_fps(raw as u32).map(Some)
        }
    }
}

fn recording_options_from_command(cmd: &Value) -> Result<recording::RecordingOptions, String> {
    let contact_sheet_threshold = match cmd.get("contactSheetThreshold") {
        Some(value) => value
            .as_f64()
            .ok_or_else(|| format!("Invalid contact sheet threshold: {} is not a number", value))?,
        None => recording::DEFAULT_CONTACT_SHEET_THRESHOLD,
    };
    recording::validate_contact_sheet_threshold(contact_sheet_threshold)?;
    Ok(recording::RecordingOptions {
        fps: recording_fps_from_command(cmd)?,
        cursor: cmd.get("cursor").and_then(Value::as_bool).unwrap_or(false),
        contact_sheet: cmd
            .get("contactSheet")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || cmd.get("contactSheetThreshold").is_some(),
        contact_sheet_threshold,
    })
}

/// Start recording the current active page. The recorder attaches to the
/// active session as-is: no new browser context, no new tab, and no
/// navigation unless a URL is given (in which case the active tab navigates
/// there first). Capture therefore starts on an already-hydrated page instead
/// of at `load` on a cold navigation. Use `tab new` first to record in a
/// separate tab.
async fn handle_recording_start(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    // Reject before creating a context or changing the active page.
    if state.recording_state.active {
        return Err("Recording already active".to_string());
    }

    let path = cmd
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'path' parameter")?;

    let recording_url = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    // Validate the rate and output path before any browser work so a bad value
    // costs nothing.
    let options = recording_options_from_command(cmd)?;
    recording::validate_output_path(path)?;

    {
        let domain_filter = state.domain_filter.read().await;
        if let Some(url) = recording_url {
            network::check_navigation_allowed(domain_filter.as_ref(), url)?;
        }
    }

    if state.recording_state.active {
        return Err("Recording already active".to_string());
    }
    if state.browser.is_none() {
        return Err("Browser not launched".to_string());
    }

    // Check the external dependency before an optional navigation mutates the
    // active page. State is still inactive, so a failure needs no rollback.
    recording::check_ffmpeg_available().await?;

    if let Some(url) = recording_url {
        navigate_active_page(state, url, WaitUntil::Load).await?;
    }
    let (client, session_id) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        (mgr.client.clone(), mgr.active_session_id()?.to_string())
    };

    let result = recording::recording_start(&mut state.recording_state, path, options)?;
    state.start_recording_task(client, session_id).await?;

    if let Some(ref server) = state.stream_server {
        server.set_recording(true, &state.engine).await;
    }

    Ok(result)
}

async fn handle_recording_stop(state: &mut DaemonState) -> Result<Value, String> {
    // Clear the recording state even when the capture task failed, so a
    // broken take does not block the next `record start`.
    let task_result = state.stop_recording_task().await;
    let result = recording::recording_stop(&mut state.recording_state);
    task_result?;

    if let Some(ref server) = state.stream_server {
        server.set_recording(false, &state.engine).await;
    }

    result
}

async fn handle_recording_restart(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let path = cmd
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'path' parameter")?;
    let recording_url = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);

    // Validate the path and rate before stopping the in-flight take.
    recording::validate_output_path(path)?;
    let options = recording_options_from_command(cmd)?;

    {
        let domain_filter = state.domain_filter.read().await;
        if let Some(ref url) = recording_url {
            network::check_navigation_allowed(domain_filter.as_ref(), url)?;
        }
    }

    // Preserve the in-flight take when the replacement cannot start. A
    // restart without a browser keeps its existing state-only behavior.
    if state.browser.is_some() {
        recording::check_ffmpeg_available().await?;
    }

    let _ = state.stop_recording_task().await;
    let previous_path = if state.recording_state.active {
        recording::recording_stop(&mut state.recording_state)
            .ok()
            .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(String::from))
    } else {
        None
    };

    let recording_target = if state.browser.is_some() {
        if let Some(ref url) = recording_url {
            navigate_active_page(state, url, WaitUntil::Load).await?;
        }
        let browser = state.browser.as_ref().ok_or("Browser not launched")?;
        Some((
            browser.client.clone(),
            browser.active_session_id()?.to_string(),
        ))
    } else {
        None
    };

    recording::recording_start(&mut state.recording_state, path, options)?;

    if let Some((client, session_id)) = recording_target {
        state.start_recording_task(client, session_id).await?;
    }

    Ok(json!({
        "restarted": true,
        "previousPath": previous_path,
        "path": path,
        "fps": state.recording_state.fps,
        "cursor": state.recording_state.cursor,
        "contactSheet": state.recording_state.contact_sheet,
        "contactSheetPath": state.recording_state.contact_sheet_path,
    }))
}

/// Returns the explicit PDF path or a timestamped file under the default PDF directory, creating the directory.
pub(crate) fn pdf_save_path(cmd: &Value) -> String {
    match cmd.get("path").and_then(Value::as_str) {
        Some(path) => path.to_string(),
        None => {
            let dir = std::env::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(".agent-browser")
                .join("tmp")
                .join("pdfs");
            let _ = std::fs::create_dir_all(&dir);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            dir.join(format!("page-{}.pdf", timestamp))
                .to_string_lossy()
                .to_string()
        }
    }
}

async fn handle_pdf(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let params = json!({
        "printBackground": cmd.get("printBackground").and_then(|v| v.as_bool()).unwrap_or(true),
        "landscape": cmd.get("landscape").and_then(|v| v.as_bool()).unwrap_or(false),
        "preferCSSPageSize": cmd.get("preferCSSPageSize").and_then(|v| v.as_bool()).unwrap_or(false),
    });

    let result = mgr
        .client
        .send_command("Page.printToPDF", Some(params), Some(&session_id))
        .await?;

    let data = result
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or("No PDF data returned")?;

    let save_path = pdf_save_path(cmd);

    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
        .map_err(|e| format!("Failed to decode PDF: {}", e))?;
    std::fs::write(&save_path, &bytes).map_err(|e| format!("Failed to save PDF: {}", e))?;

    Ok(json!({ "path": save_path }))
}

// ---------------------------------------------------------------------------
// Phase 8 handlers
// ---------------------------------------------------------------------------

async fn handle_tap(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd.get("selector").and_then(|v| v.as_str());

    let sel = selector.ok_or("Missing 'selector' parameter")?;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    interaction::tap_touch(
        &mgr.client,
        &session_id,
        &state.ref_map,
        sel,
        &state.iframe_sessions,
    )
    .await?;
    Ok(json!({ "tapped": sel }))
}

async fn handle_bringtofront(state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    mgr.bring_to_front().await?;
    Ok(json!({ "broughtToFront": true }))
}

async fn handle_timezone(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let timezone = cmd
        .get("timezoneId")
        .or_else(|| cmd.get("timezone"))
        .and_then(|v| v.as_str())
        .ok_or("Missing 'timezoneId' parameter")?;
    mgr.set_timezone(timezone).await?;
    state.session_setup.timezone = Some(timezone.to_string());
    Ok(json!({ "timezoneId": timezone }))
}

async fn handle_locale(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let locale = cmd
        .get("locale")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'locale' parameter")?;
    mgr.set_locale(locale).await?;
    state.session_setup.locale = Some(locale.to_string());
    Ok(json!({ "locale": locale }))
}

async fn handle_geolocation(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let latitude = cmd
        .get("latitude")
        .and_then(|v| v.as_f64())
        .ok_or("Missing 'latitude' parameter")?;
    let longitude = cmd
        .get("longitude")
        .and_then(|v| v.as_f64())
        .ok_or("Missing 'longitude' parameter")?;
    let accuracy = cmd.get("accuracy").and_then(|v| v.as_f64());

    mgr.set_geolocation(latitude, longitude, accuracy).await?;
    state.session_setup.geolocation = Some((latitude, longitude, accuracy));
    Ok(json!({ "latitude": latitude, "longitude": longitude }))
}

async fn handle_permissions(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let permissions: Vec<String> = cmd
        .get("permissions")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    mgr.grant_permissions(&permissions).await?;
    Ok(json!({ "granted": permissions }))
}

async fn handle_dialog(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let response = cmd.get("response").and_then(|v| v.as_str());

    // dialog status — return pending dialog info
    if response == Some("status") {
        return Ok(match &state.pending_dialog {
            Some(dialog) => {
                let mut obj = json!({
                    "hasDialog": true,
                    "type": dialog.dialog_type,
                    "message": dialog.message,
                });
                if let Some(ref prompt) = dialog.default_prompt {
                    obj["defaultPrompt"] = json!(prompt);
                }
                obj
            }
            None => json!({ "hasDialog": false }),
        });
    }

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let accept = response
        .map(|r| r == "accept")
        .or_else(|| cmd.get("accept").and_then(|v| v.as_bool()))
        .unwrap_or(true);
    let prompt_text = cmd.get("promptText").and_then(|v| v.as_str());

    // Clear tracked state even if Chrome reports no dialog (e.g. it was
    // already resolved and the closed event was missed); otherwise a stale
    // pending_dialog would make every page command fail fast forever.
    let dialog_session = mgr.active_session_id()?.to_string();
    let result = mgr.handle_dialog(accept, prompt_text).await;
    state.pending_dialog = None;
    result?;

    // If a click's mousedown opened this dialog, the button is still logically
    // down. Release it now that the page is unblocked so the next click does
    // not register as a drag or double-click.
    if let Some(release) = state.pending_pointer_release.take() {
        if let Some(ref mgr) = state.browser {
            let _ = interaction::dispatch_pending_release(&mgr.client, &release).await;
        }
        state.mouse_state.buttons = 0;
        if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
            cursor.record(state.mouse_state.x, state.mouse_state.y, 0);
        }
    }
    // A `press` that stopped on this dialog in this tab still owes key ups.
    // Debt from another tab waits for its own dialog, never this dismissal.
    state.flush_key_releases_for_owner(&dialog_session).await;
    Ok(json!({ "handled": true, "accepted": accept }))
}

/// Reads the upload file list from `files`, falling back to a single `file`.
pub(crate) fn upload_files(cmd: &Value) -> Vec<String> {
    cmd.get("files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .or_else(|| {
            cmd.get("file")
                .and_then(Value::as_str)
                .map(|file| vec![file.to_string()])
        })
        .unwrap_or_default()
}

async fn handle_upload(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let files = upload_files(cmd);

    let warning = check_upload_files(&files, upload_browser_is_remote(state))?;
    mgr.upload_files(selector, &files, &state.ref_map, &state.iframe_sessions)
        .await?;
    if let Some(warning) = warning {
        state.push_action_warning(&warning);
    }
    Ok(json!({ "uploaded": files.len(), "selector": selector }))
}

/// Whether the active browser reads upload paths on a host other than the daemon's.
pub(crate) fn upload_browser_is_remote(state: &DaemonState) -> bool {
    state.active_provider_connection
        || state
            .attached_target
            .as_ref()
            .is_some_and(AttachedTarget::is_remote)
}

/// Rejects upload paths that do not exist on this host. A browser on another
/// machine reads the paths on its own host, so there a local miss only warns.
/// Directories pass through for `webkitdirectory` inputs.
pub(crate) fn check_upload_files(
    files: &[String],
    remote_browser: bool,
) -> Result<Option<String>, String> {
    let mut unverified = Vec::new();
    for file in files {
        if std::fs::metadata(file).is_ok() {
            continue;
        }
        if remote_browser {
            unverified.push(file.as_str());
        } else {
            return Err(format!("file_not_found: {file} does not exist"));
        }
    }
    if unverified.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "Not found on this host: {}. A browser on another machine reads upload paths on its own host.",
        unverified.join(", ")
    )))
}

async fn handle_addscript(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let content = cmd
        .get("content")
        .or_else(|| cmd.get("source"))
        .or_else(|| cmd.get("script"))
        .and_then(|v| v.as_str());
    let url = cmd.get("url").and_then(|v| v.as_str());

    if content.is_none() && url.is_none() {
        return Err("At least one of 'content' or 'url' is required".to_string());
    }

    if let Some(src_url) = url {
        let js = format!(
            r#"new Promise((resolve, reject) => {{
                const s = document.createElement('script');
                s.src = {};
                s.onload = () => resolve(true);
                s.onerror = () => reject(new Error('Failed to load script'));
                document.head.appendChild(s);
            }})"#,
            serde_json::to_string(src_url).unwrap_or_default()
        );
        mgr.evaluate(&js, None).await?;
    } else if let Some(source) = content {
        let js = format!(
            r#"(() => {{
                const s = document.createElement('script');
                s.textContent = {};
                document.head.appendChild(s);
            }})()"#,
            serde_json::to_string(source).unwrap_or_default()
        );
        mgr.evaluate(&js, None).await?;
    }

    Ok(json!({ "added": true }))
}

async fn handle_addinitscript(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let source = cmd
        .get("script")
        .or_else(|| cmd.get("source"))
        .or_else(|| cmd.get("content"))
        .and_then(|v| v.as_str())
        .ok_or("Missing 'script' parameter")?;

    let session_identifier = mgr.add_script_to_evaluate(source).await?;
    let identifier = state.session_setup.register_init_script(
        source.to_string(),
        session_id,
        session_identifier,
    );
    Ok(json!({ "added": true, "identifier": identifier }))
}

async fn handle_removeinitscript(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let identifier = cmd
        .get("identifier")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'identifier' parameter")?;
    let (client, active_session_id, live_session_ids) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        (
            mgr.client.clone(),
            mgr.active_session_id()?.to_string(),
            mgr.controlled_pages()
                .into_iter()
                .map(|page| page.session_id)
                .collect::<HashSet<_>>(),
        )
    };
    let tracked_index = state
        .session_setup
        .init_scripts
        .iter()
        .position(|script| script.identifier == identifier);

    // Daemon-owned handles are session-wide. Remove each target-local CDP
    // registration before dropping the source that would reach future tabs.
    if let Some(index) = tracked_index {
        let session_identifiers = state.session_setup.init_scripts[index]
            .session_identifiers
            .clone();
        for (session_id, session_identifier) in session_identifiers {
            if !live_session_ids.contains(&session_id) {
                continue;
            }
            client
                .send_command(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    Some(json!({ "identifier": session_identifier })),
                    Some(&session_id),
                )
                .await?;
            state.session_setup.init_scripts[index]
                .session_identifiers
                .remove(&session_id);
        }
        state.session_setup.init_scripts.remove(index);
    } else {
        client
            .send_command(
                "Page.removeScriptToEvaluateOnNewDocument",
                Some(json!({ "identifier": identifier })),
                Some(&active_session_id),
            )
            .await?;
    }
    Ok(json!({ "removed": true, "identifier": identifier }))
}

// === React / Web primitives ===

/// Parse a `Runtime.evaluate` result whose expression returned a JSON string.
/// Returns a helpful error if parsing fails.
fn parse_json_string(value: Value, what: &str) -> Result<Value, String> {
    let s = value
        .as_str()
        .ok_or_else(|| format!("{} returned non-string value", what))?;
    serde_json::from_str(s).map_err(|e| format!("{} returned invalid JSON: {}", what, e))
}

async fn handle_react_tree(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let script =
        react::scripts::TREE_SNAPSHOT.replace("{{PICK_RI}}", react::scripts::PICK_REACT_RENDERER);
    let result = mgr.evaluate(&script, None).await?;
    let nodes_json = parse_json_string(result, "react tree")?;
    let nodes: Vec<react::TreeNode> = serde_json::from_value(nodes_json)
        .map_err(|e| format!("Failed to parse tree nodes: {}", e))?;

    let return_json = cmd.get("json").and_then(|v| v.as_bool()).unwrap_or(false);
    if return_json {
        let nodes_value: Vec<Value> = nodes
            .iter()
            .map(|n| {
                json!({
                    "id": n.id,
                    "type": n.node_type,
                    "name": n.name,
                    "key": n.key,
                    "parent": n.parent,
                })
            })
            .collect();
        Ok(json!({ "nodes": nodes_value }))
    } else {
        Ok(json!({ "tree": react::format_tree(&nodes) }))
    }
}

async fn handle_react_inspect(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let fiber_id = cmd
        .get("fiberId")
        .and_then(|v| v.as_i64())
        .ok_or("Missing 'fiberId' parameter (numeric React fiber id)")?;

    let script = react::scripts::TREE_INSPECT
        .replace("{{ID}}", &fiber_id.to_string())
        .replace("{{PICK_RI}}", react::scripts::PICK_REACT_RENDERER);
    let result = mgr.evaluate(&script, None).await?;
    let parsed = parse_json_string(result, "react inspect")?;
    Ok(parsed)
}

async fn handle_react_renders_start(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    // Install for future navigations, then evaluate immediately so the
    // current page starts recording without a reload.
    let identifier = mgr
        .add_script_to_evaluate(react::scripts::RENDERS_INIT)
        .await?;
    mgr.evaluate(react::scripts::RENDERS_INIT, None).await?;
    let _ = cmd;
    Ok(json!({
        "recording": true,
        "identifier": identifier,
        "message": "recording renders - interact with the page, then run `react renders stop`"
    }))
}

async fn handle_react_renders_stop(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let result = mgr.evaluate(react::scripts::RENDERS_STOP, None).await?;
    let data_json = parse_json_string(result, "react renders stop")?;
    let data: react::RendersData = serde_json::from_value(data_json.clone())
        .map_err(|e| format!("Failed to parse renders data: {}", e))?;

    let return_json = cmd.get("json").and_then(|v| v.as_bool()).unwrap_or(false);
    if return_json {
        Ok(data_json)
    } else {
        Ok(json!({ "report": react::format_renders_report(&data) }))
    }
}

async fn handle_react_suspense(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let script =
        react::scripts::SUSPENSE_WALK.replace("{{PICK_RI}}", react::scripts::PICK_REACT_RENDERER);
    let result = mgr.evaluate(&script, None).await?;
    let boundaries_json = parse_json_string(result, "react suspense")?;
    let boundaries: Vec<react::Boundary> = serde_json::from_value(boundaries_json.clone())
        .map_err(|e| format!("Failed to parse suspense boundaries: {}", e))?;

    let return_json = cmd.get("json").and_then(|v| v.as_bool()).unwrap_or(false);
    let only_dynamic = cmd
        .get("onlyDynamic")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if return_json {
        // When only-dynamic is set, filter the JSON payload too so callers
        // get consistent output regardless of format choice.
        if only_dynamic {
            let filtered: Vec<&react::Boundary> =
                boundaries.iter().filter(|b| b.is_dynamic_hole()).collect();
            Ok(json!({ "boundaries": filtered }))
        } else {
            Ok(json!({ "boundaries": boundaries_json }))
        }
    } else {
        Ok(json!({ "report": react::format_suspense_report(&boundaries, only_dynamic) }))
    }
}

async fn handle_vitals(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    // Install observers BEFORE the navigation/reload that we want to measure.
    // The script is idempotent — a no-op if already installed on the current page.
    {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let _ = mgr.evaluate(react::scripts::VITALS_INIT, None).await?;
    }

    // Register as an init script too, so navigations done via `vitals --url`
    // start observing from the first paint.
    {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let _ = mgr
            .add_script_to_evaluate(react::scripts::VITALS_INIT)
            .await;
    }

    // Navigate to the target URL (or reload the current page) to trigger a
    // full page load the observers can capture.
    let target = cmd.get("url").and_then(|v| v.as_str()).map(String::from);
    if let Some(url) = target {
        let timeout_ms = state.default_timeout_ms;
        let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
        let _ = mgr.navigate(&url, WaitUntil::Load, timeout_ms).await?;
    } else {
        handle_reload(state).await?;
    }

    // Give layout shifts and React effects a chance to settle.
    tokio::time::sleep(std::time::Duration::from_millis(3000)).await;

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let url = mgr.get_url().await.unwrap_or_default();
    let result = mgr.evaluate(react::scripts::VITALS_READ, None).await?;
    let raw = parse_json_string(result, "vitals")?;

    // The raw payload has { cwv, timing, ttfb }. Merge with URL and process
    // timing into React hydration phases + per-component durations.
    let cwv = raw.get("cwv").cloned().unwrap_or(json!({}));
    let timing = raw
        .get("timing")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let ttfb = raw.get("ttfb").and_then(|v| v.as_f64());
    let lcp = cwv.get("lcp").cloned().unwrap_or(Value::Null);
    let cls_score = cwv.get("cls").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cls_entries = cwv.get("clsEntries").cloned().unwrap_or(json!([]));
    let fcp = cwv.get("fcp").and_then(|v| v.as_f64());
    let inp = cwv.get("inp").and_then(|v| v.as_f64());

    let round = |n: f64| (n * 100.0).round() / 100.0;

    let mut hydration_phases: Vec<Value> = Vec::new();
    let mut hydration_start = f64::INFINITY;
    let mut hydration_end = 0.0f64;
    let mut hydrated_components: Vec<Value> = Vec::new();
    // React's profiling build emits `console.timeStamp(label, start, end,
    // track, trackGroup, color)` entries whose `track` / `trackGroup`
    // fields are literal strings containing the atom glyph (e.g.
    // "Scheduler ⚛", "Components ⚛"). The comparisons below match those
    // exact strings — don't "clean up" the glyphs.
    for e in &timing {
        let label = e.get("label").and_then(|v| v.as_str()).unwrap_or("");
        let track = e.get("track").and_then(|v| v.as_str()).unwrap_or("");
        let track_group = e.get("trackGroup").and_then(|v| v.as_str()).unwrap_or("");
        let color = e.get("color").and_then(|v| v.as_str()).unwrap_or("");
        let start = e.get("startTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let end = e.get("endTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if end <= start {
            continue;
        }
        if track_group == "Scheduler ⚛" {
            hydration_phases.push(json!({
                "label": label,
                "startTime": round(start),
                "endTime": round(end),
                "duration": round(end - start),
            }));
            if label == "Hydrated" {
                if start < hydration_start {
                    hydration_start = start;
                }
                if end > hydration_end {
                    hydration_end = end;
                }
            }
        } else if track == "Components ⚛" && color.starts_with("tertiary") {
            hydrated_components.push(json!({
                "name": label,
                "startTime": round(start),
                "endTime": round(end),
                "duration": round(end - start),
            }));
        }
    }
    hydrated_components.sort_by(|a, b| {
        let da = a.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let db = b.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
    });

    let hydration = if hydration_start.is_finite() && hydration_end > 0.0 {
        json!({
            "startTime": round(hydration_start),
            "endTime": round(hydration_end),
            "duration": round(hydration_end - hydration_start),
        })
    } else {
        Value::Null
    };

    let data_value = json!({
        "url": url,
        "ttfb": ttfb,
        "lcp": lcp,
        "cls": { "score": round(cls_score), "entries": cls_entries },
        "fcp": fcp,
        "inp": inp,
        "hydration": hydration,
        "phases": hydration_phases,
        "hydratedComponents": hydrated_components,
    });

    // Always return the structured payload. The CLI output layer renders a
    // compact text summary in normal mode, while `--json` exposes these exact
    // fields for automation.
    Ok(data_value)
}

async fn handle_a11y(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    // Navigate first if a target URL was given, so `a11y <url>` audits a
    // fresh load rather than whatever page is currently active.
    if cmd.get("url").and_then(|v| v.as_str()).is_some() {
        // Reuse canonical navigation so element refs, selected frames, domain
        // filtering, and backend-specific behavior stay consistent.
        let _ = handle_navigate(cmd, state).await?;
        // Navigation can attach new out-of-process iframe sessions. Apply
        // those events before installing axe into the complete frame tree.
        state.drain_cdp_events_background().await?;
    }

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;

    let tags = cmd.get("tags").and_then(|v| v.as_str());
    let selector = cmd.get("selector").and_then(|v| v.as_str());
    // Run private partial audits throughout the frame tree, then merge their
    // serialized results through the vendored top-frame engine.
    let session_id = mgr.active_session_id()?;
    let raw = a11y::run_audit(
        &mgr.client,
        session_id,
        &state.iframe_sessions,
        tags,
        selector,
    )
    .await?;
    if let Some(err) = raw.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    Ok(raw)
}

async fn handle_pushstate(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let url = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url' parameter")?;
    let script = react::scripts::PUSHSTATE.replace(
        "{{URL}}",
        &serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_string()),
    );
    let result = mgr.evaluate(&script, None).await?;
    let after = result.as_str().map(String::from).unwrap_or_default();
    Ok(json!({ "url": after }))
}

async fn handle_addstyle(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let content = cmd
        .get("content")
        .or_else(|| cmd.get("css"))
        .and_then(|v| v.as_str());
    let url = cmd.get("url").and_then(|v| v.as_str());

    if content.is_none() && url.is_none() {
        return Err("At least one of 'content' or 'url' is required".to_string());
    }

    if let Some(href) = url {
        let js = format!(
            r#"new Promise((resolve, reject) => {{
                const link = document.createElement('link');
                link.rel = 'stylesheet';
                link.href = {};
                link.onload = () => resolve(true);
                link.onerror = () => reject(new Error('Failed to load stylesheet'));
                document.head.appendChild(link);
            }})"#,
            serde_json::to_string(href).unwrap_or_default()
        );
        mgr.evaluate(&js, None).await?;
    } else if let Some(css) = content {
        let js = format!(
            r#"(() => {{
                const style = document.createElement('style');
                style.textContent = {};
                document.head.appendChild(style);
            }})()"#,
            serde_json::to_string(css).unwrap_or_default()
        );
        mgr.evaluate(&js, None).await?;
    }

    Ok(json!({ "added": true }))
}

async fn handle_clipboard(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let action = cmd
        .get("subAction")
        .or_else(|| cmd.get("operation"))
        .and_then(|v| v.as_str())
        .unwrap_or("read");
    let (client, session_id, target_id, auto_dialog) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        (
            Arc::clone(&mgr.client),
            mgr.active_session_id()?.to_string(),
            mgr.active_target_id().ok().map(str::to_string),
            state.auto_dialog,
        )
    };

    // cfg! is compile-time; assumes the browser runs on the same OS as the CLI binary.
    let modifier: i32 = if cfg!(target_os = "macos") { 4 } else { 2 };

    match action {
        "write" => {
            let text = cmd
                .get("text")
                .or_else(|| cmd.get("value"))
                .and_then(|v| v.as_str())
                .ok_or("Missing 'text' parameter")?;
            let js = format!(
                "navigator.clipboard.writeText({})",
                serde_json::to_string(text).unwrap_or_default()
            );
            state
                .browser
                .as_ref()
                .ok_or("Browser not launched")?
                .evaluate(&js, None)
                .await?;
            Ok(json!({ "written": text }))
        }
        "copy" | "paste" => {
            let (key, field) = if action == "copy" {
                ("c", "copied")
            } else {
                ("v", "pasted")
            };
            // The shortcut goes through the same dialog race as `press`; its
            // outcome is kept, never dropped, so the daemon knows what it owes.
            let outcome = interaction::press_key_with_chord_and_held(
                &client,
                &session_id,
                key,
                modifier,
                0,
                target_id,
                interaction::PressOptions {
                    target_macos: false,
                    auto_dialog,
                },
            )
            .await?;
            let mut data = json!({});
            data[field] = json!(true);
            if outcome.dialog_opened {
                state.owe_key_releases(outcome.pending_releases);
                data["dialogOpened"] = json!(true);
            }
            Ok(data)
        }
        _ => {
            let result = state
                .browser
                .as_ref()
                .ok_or("Browser not launched")?
                .evaluate("navigator.clipboard.readText()", None)
                .await?;
            Ok(json!({ "text": result }))
        }
    }
}

/// Dispatches a wheel event and updates the tracked pointer only after CDP accepts it.
async fn handle_wheel(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let delta_x = cmd.get("deltaX").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let delta_y = cmd.get("deltaY").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let mut mouse_state = state.mouse_state;
    let params = build_mouse_event_params(
        &mut mouse_state,
        "mouseWheel",
        cmd.get("x").and_then(|v| v.as_f64()),
        cmd.get("y").and_then(|v| v.as_f64()),
        None,
        None,
        None,
        Some(delta_x),
        Some(delta_y),
        None,
    );

    mgr.client
        .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
        .await?;
    state.mouse_state = mouse_state;

    Ok(json!({ "scrolled": true, "deltaX": delta_x, "deltaY": delta_y }))
}

/// Viewport, scale, touch and user agent for a named device preset.
pub(crate) struct DevicePreset {
    pub width: i32,
    pub height: i32,
    pub device_scale_factor: f64,
    pub mobile: bool,
    pub user_agent: &'static str,
}

pub(crate) fn device_preset(name: &str) -> Result<DevicePreset, String> {
    let (width, height, device_scale_factor, mobile, user_agent) =
        match name.to_lowercase().as_str() {
            "iphone 15" | "iphone15" => (393, 852, 3.0, true, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1"),
            "iphone 16" | "iphone16" => (393, 852, 3.0, true, "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"),
            "iphone 16 pro" | "iphone16pro" => (402, 874, 3.0, true, "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"),
            "iphone 17" | "iphone17" => (402, 874, 3.0, true, "Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/19.0 Mobile/15E148 Safari/604.1"),
            "ipad" | "ipad air" => (820, 1180, 2.0, true, "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/604.1"),
            "ipad pro" => (1024, 1366, 2.0, true, "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/604.1"),
            "pixel 9" | "pixel9" => (412, 923, 2.625, true, "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36"),
            "galaxy s25" | "galaxys25" => (360, 800, 3.0, true, "Mozilla/5.0 (Linux; Android 15; SM-S931B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36"),
            "iphone 12" | "iphone12" => (390, 844, 3.0, true, "Mozilla/5.0 (iPhone; CPU iPhone OS 14_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/14.0 Mobile/15E148 Safari/604.1"),
            "iphone 14" | "iphone14" => (390, 844, 3.0, true, "Mozilla/5.0 (iPhone; CPU iPhone OS 16_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.0 Mobile/15E148 Safari/604.1"),
            "pixel 5" | "pixel5" => (393, 851, 2.75, true, "Mozilla/5.0 (Linux; Android 11; Pixel 5) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/90.0.4430.91 Mobile Safari/537.36"),
            "pixel 7" | "pixel7" => (412, 915, 2.625, true, "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/116.0.0.0 Mobile Safari/537.36"),
            "galaxy s21" | "galaxys21" => (360, 800, 3.0, true, "Mozilla/5.0 (Linux; Android 11; SM-G991B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/90.0.4430.91 Mobile Safari/537.36"),
            _ => return Err(format!("Unknown device: {}. Supported: iPhone 15, iPhone 16, iPhone 16 Pro, iPhone 17, iPad, iPad Pro, Pixel 9, Galaxy S25", name)),
        };
    Ok(DevicePreset {
        width,
        height,
        device_scale_factor,
        mobile,
        user_agent,
    })
}

async fn handle_device(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    state.browser.as_ref().ok_or("Browser not launched")?;
    let name = cmd
        .get("name")
        .or_else(|| cmd.get("device"))
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name' parameter")?;

    let preset = device_preset(name)?;
    let (width, height, scale, mobile, ua) = (
        preset.width,
        preset.height,
        preset.device_scale_factor,
        preset.mobile,
        preset.user_agent,
    );

    let warning = apply_viewport(
        state,
        ViewportSetup {
            width,
            height,
            device_scale_factor: scale,
            mobile,
        },
        true,
    )
    .await?;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    mgr.set_user_agent(ua).await?;
    state.session_setup.user_agent = Some(ua.to_string());

    Ok(with_session_setup_warning(
        state,
        json!({
            "device": name,
            "width": width,
            "height": height,
            "deviceScaleFactor": scale,
            "mobile": mobile,
        }),
        warning,
    ))
}

// ---------------------------------------------------------------------------
// Stream handlers
// ---------------------------------------------------------------------------

fn stream_file_path(session_id: &str) -> PathBuf {
    SessionFile::Stream.path(session_id)
}

fn write_stream_file(session_id: &str, port: u16) -> Result<(), String> {
    let path = stream_file_path(session_id);
    fs::write(&path, port.to_string()).map_err(|e| {
        format!(
            "Failed to write stream metadata '{}': {}",
            path.display(),
            e
        )
    })
}

fn remove_stream_file(session_id: &str) -> Result<(), String> {
    let path = stream_file_path(session_id);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "Failed to remove stream metadata '{}': {}",
            path.display(),
            err
        )),
    }
}

fn engine_file_path(session_id: &str) -> PathBuf {
    SessionFile::Engine.path(session_id)
}

fn write_engine_file(session_id: &str, engine: &str) {
    let _ = fs::write(engine_file_path(session_id), engine);
}

fn remove_engine_file(session_id: &str) {
    let _ = fs::remove_file(engine_file_path(session_id));
}

fn provider_file_path(session_id: &str) -> PathBuf {
    SessionFile::Provider.path(session_id)
}

fn write_provider_file(session_id: &str, provider: &str) {
    let _ = fs::write(provider_file_path(session_id), provider);
}

fn remove_provider_file(session_id: &str) {
    let _ = fs::remove_file(provider_file_path(session_id));
}

fn extensions_file_path(session_id: &str) -> PathBuf {
    SessionFile::Extensions.path(session_id)
}

fn write_extensions_file(session_id: &str, settings: &Running) {
    if let Some(contents) = settings.extensions_file_contents() {
        let _ = fs::write(extensions_file_path(session_id), contents);
        return;
    }
    let _ = fs::remove_file(extensions_file_path(session_id));
}

fn write_extensions_file_from_paths(
    session_id: &str,
    settings: &Running,
    extensions: Option<&[String]>,
) {
    let Some(paths) = extensions else {
        write_extensions_file(session_id, settings);
        return;
    };

    let joined = paths
        .iter()
        .map(|path| path.trim())
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    if joined.is_empty() {
        let _ = fs::remove_file(extensions_file_path(session_id));
    } else {
        let _ = fs::write(extensions_file_path(session_id), joined);
    }
}

fn remove_extensions_file(session_id: &str) {
    let _ = fs::remove_file(extensions_file_path(session_id));
}

async fn current_stream_status(state: &DaemonState) -> Value {
    debug_assert_eq!(
        state.stream_server.is_some(),
        state.stream_client.is_some(),
        "stream server and stream client slot should be set together"
    );

    let connected = match state.browser.as_ref() {
        Some(mgr) => mgr.is_connection_alive().await,
        None => state.bidi.is_some(),
    };
    let runtime_screencasting = match state.stream_server.as_ref() {
        Some(server) => server.is_screencasting().await,
        None => false,
    };

    json!({
        "enabled": state.stream_server.is_some(),
        "port": state
            .stream_server
            .as_ref()
            .map(|server| Value::from(server.port()))
            .unwrap_or(Value::Null),
        "connected": connected,
        "screencasting": connected && (state.screencasting || runtime_screencasting),
    })
}

async fn handle_stream_enable(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested_port = match cmd.get("port") {
        None => None,
        Some(value) => match value.as_u64().and_then(|raw| u16::try_from(raw).ok()) {
            Some(port) => Some(port),
            None => {
                return Err(format!(
                    "Invalid stream port '{}': expected an integer between 0 and 65535",
                    value
                ))
            }
        },
    };

    if let Some(server) = state.stream_server.as_ref() {
        let active_port = server.port();
        if let Some(port) = requested_port {
            if port != 0 && port != active_port {
                return Err(format!(
                    "Streaming is already running on port {}; disable first to change port",
                    active_port
                ));
            }
        }
        return Ok(current_stream_status(state).await);
    }

    let requested_port = requested_port.unwrap_or(0);
    let (server, client_slot) = StreamServer::start_without_client(
        requested_port,
        state.session_id.clone(),
        false,
        state.idle_activity.clone(),
    )
    .await?;
    let port = server.port();
    if let Err(err) = write_stream_file(&state.session_id, port) {
        server.shutdown().await;
        return Err(err);
    }

    state.stream_client = Some(client_slot);
    state.stream_server = Some(Arc::new(server));
    state.request_tracking = true;
    state.refresh_active_iframe_sessions().await;
    if state.screencasting {
        if let Some(ref server) = state.stream_server {
            server.set_screencasting(true).await;
        }
    }
    state.update_stream_client().await;

    Ok(current_stream_status(state).await)
}

async fn handle_stream_disable(state: &mut DaemonState) -> Result<Value, String> {
    let Some(server) = state.stream_server.clone() else {
        return Err("Streaming is not enabled for this session".to_string());
    };

    server.shutdown().await;
    state.stream_server = None;
    state.stream_client = None;
    state.bidi_poller = None;
    remove_stream_file(&state.session_id)?;
    remove_engine_file(&state.session_id);
    remove_provider_file(&state.session_id);

    Ok(json!({ "disabled": true }))
}

async fn handle_stream_status(state: &DaemonState) -> Result<Value, String> {
    Ok(current_stream_status(state).await)
}

async fn webmcp_page_context(
    state: &DaemonState,
) -> Result<(Arc<CdpClient>, String, String), String> {
    if !state.supports_webmcp() {
        return Err(webmcp::unsupported_error(&format!(
            "active backend is {}",
            state.engine
        )));
    }
    let browser = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = browser.active_session_id()?.to_string();
    let url = browser.get_url().await?;
    {
        let filter = state.domain_filter.read().await;
        if let Some(filter) = filter.as_ref() {
            filter.check_url(&url)?;
        }
    }
    let origin = url::Url::parse(&url)
        .map(|parsed| parsed.origin().ascii_serialization())
        .unwrap_or(url);
    Ok((browser.client.clone(), session_id, origin))
}

async fn collect_webmcp_tools(state: &mut DaemonState) -> Result<Vec<webmcp::ToolRecord>, String> {
    state.drain_cdp_events_background().await?;
    let (client, session_id, origin) = webmcp_page_context(state).await?;
    let mut rx = client.subscribe();
    fn collect_origins(tree: &Value, origins: &mut HashMap<String, String>) {
        if let Some(frame) = tree.get("frame") {
            if let (Some(frame_id), Some(origin)) = (
                frame.get("id").and_then(Value::as_str),
                webmcp::frame_origin(frame),
            ) {
                origins.insert(frame_id.to_string(), origin);
            }
        }
        if let Some(children) = tree.get("childFrames").and_then(Value::as_array) {
            for child in children {
                collect_origins(child, origins);
            }
        }
    }
    // WebMCP is optional setup: a backend without the domain never answers it.
    // Once the session is observed as enabled, re-running that short probe on
    // every list or invocation would cap calls that are no longer optional.
    // The first probe here backs an explicit `webmcp list` or `webmcp invoke`,
    // so it gets the command window instead of the init cap: a busy renderer
    // that answers `WebMCP.enable` late still exposes the domain.
    let observed = matches!(state.webmcp.observations.get(&session_id), Some(Ok(())));
    let frame_tree = if observed {
        client
            .send_command_no_params("Page.getFrameTree", Some(&session_id))
            .await
            .unwrap_or_else(|_| json!({}))
    } else {
        let probe = webmcp::probe_page(
            client.as_ref(),
            Some(&session_id),
            true,
            webmcp::discovery_probe_window(),
        )
        .await;
        probe
            .enabled
            .map_err(|error| webmcp::unsupported_error(&error))?;
        probe.frame_tree.unwrap_or_else(|| json!({}))
    };
    let mut frame_origins = HashMap::new();
    match frame_tree.get("frameTree") {
        Some(tree) => {
            collect_origins(tree, &mut frame_origins);
            if let (Some(frame_id), Some(origin)) = (
                tree["frame"]["id"].as_str(),
                webmcp::frame_origin(&tree["frame"]),
            ) {
                state
                    .webmcp
                    .update_main_frame(&session_id, frame_id, &origin);
            }
            // A fresh tree replaces the cached one: a frame it dropped no longer
            // vouches for its tools.
            state
                .webmcp
                .replace_frame_origins(&session_id, frame_origins);
        }
        // No fresh tree, so nothing confirms a cached frame origin. Fail closed:
        // with `--allowed-domains` a frame that changed origin in between must
        // not keep answering as verified.
        None => state
            .webmcp
            .replace_frame_origins(&session_id, HashMap::new()),
    }

    state.webmcp.observations.insert(session_id.clone(), Ok(()));

    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(webmcp::DISCOVERY_WINDOW_MS);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(event))
                if event.method == "WebMCP.toolsAdded"
                    && session_matches(Some(session_id.as_str()), event.session_id.as_deref()) =>
            {
                state
                    .webmcp
                    .apply_tools_added(&session_id, &event.params, &origin);
            }
            Ok(Ok(event))
                if event.method == "WebMCP.toolsRemoved"
                    && session_matches(Some(session_id.as_str()), event.session_id.as_deref()) =>
            {
                state.webmcp.apply_tools_removed(&session_id, &event.params);
            }
            Ok(Ok(_)) => continue,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
        }
    }
    let tools = state.webmcp.tools(&session_id)?;
    let domain_filter = state.domain_filter.read().await.clone();
    let Some(filter) = domain_filter else {
        return Ok(tools);
    };
    let mut checked = Vec::with_capacity(tools.len());
    for tool in tools {
        // An allowlist needs the origin of that exact frame: a tool whose frame
        // never appeared in a frame tree must not pass as the top document.
        if !state
            .webmcp
            .has_verified_origin(&session_id, &tool.frame_id, &tool.name)
        {
            continue;
        }
        filter.check_url(&tool.origin)?;
        checked.push(tool);
    }
    Ok(checked)
}

/// Subscribe once per CDP page session. Ordinary actions then read the event
/// cache without renderer evaluation, repeated CDP requests, or discovery waits.
async fn enable_webmcp_events(state: &mut DaemonState) -> Result<(), String> {
    if !state.webmcp_enabled || !state.supports_webmcp() {
        return Err("WebMCP observation disabled".to_string());
    }
    let browser = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = browser.active_session_id()?.to_string();
    if let Some(result) = state.webmcp.observations.get(&session_id) {
        return result.clone();
    }
    let client = browser.client.clone();
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        let tree = client
            .send_command_no_params("Page.getFrameTree", Some(&session_id))
            .await?;
        client
            .send_command_no_params("WebMCP.enable", Some(&session_id))
            .await?;
        fn collect_origins(tree: &Value, origins: &mut HashMap<String, String>) {
            if let (Some(id), Some(origin)) = (
                tree["frame"]["id"].as_str(),
                webmcp::frame_origin(&tree["frame"]),
            ) {
                origins.insert(id.to_string(), origin);
            }
            if let Some(children) = tree["childFrames"].as_array() {
                for child in children {
                    collect_origins(child, origins);
                }
            }
        }
        let mut frame_origins = HashMap::new();
        collect_origins(&tree["frameTree"], &mut frame_origins);
        if let (Some(frame_id), Some(origin)) = (
            tree["frameTree"]["frame"]["id"].as_str(),
            webmcp::frame_origin(&tree["frameTree"]["frame"]),
        ) {
            state
                .webmcp
                .update_main_frame(&session_id, frame_id, &origin);
        }
        // The observation's tree replaces whatever was cached.
        state
            .webmcp
            .replace_frame_origins(&session_id, frame_origins);
        Ok::<(), String>(())
    })
    .await
    .unwrap_or_else(|_| Err("WebMCP observation timed out".to_string()));
    // Unsupported sessions are not probed again on every action. An explicit
    // list request can retry setup; fresh browser sessions start with no cache.
    state.webmcp.observations.insert(session_id, result.clone());
    result
}

async fn handle_webmcp_list(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mut tools = collect_webmcp_tools(state).await?;
    if let Some(name) = cmd.get("tool").and_then(Value::as_str) {
        tools =
            vec![
                webmcp::resolve_tool(&tools, name, cmd.get("frameId").and_then(Value::as_str))?
                    .clone(),
            ];
    } else if let Some(frame) = cmd.get("frameId").and_then(Value::as_str) {
        tools.retain(|tool| tool.frame_id == frame);
    }
    let mut resp = json!({"experimental": true, "untrusted": true, "tools": tools});
    // Saved flows are tools the agent observed on this site, next to the ones
    // the page declares.
    if cmd.get("tool").is_none() {
        let host = match state.browser.as_ref() {
            Some(mgr) => mgr.get_url().await.ok(),
            None => None,
        }
        .and_then(|u| url::Url::parse(&u).ok())
        .and_then(|u| u.host_str().map(String::from));
        if let Some(host) = host {
            resp["observed"] = json!(super::flow::list_flows(Some(&host)));
        }
    }
    Ok(resp)
}

async fn wait_for_webmcp_invocation(
    state: &mut DaemonState,
    invocation_id: &str,
    timeout_ms: u64,
) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + webmcp::timeout_duration(timeout_ms);
    loop {
        state.drain_cdp_events_background().await?;
        if let Some(record) = state.webmcp.invocations.get(invocation_id) {
            if record.is_terminal() {
                return Ok(record.to_json());
            }
        } else {
            return Err(format!(
                "{}: Unknown WebMCP invocation '{}'",
                webmcp::ERR_INVOCATION_NOT_FOUND,
                invocation_id
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            if let Ok((client, session_id, _)) = webmcp_page_context(state).await {
                let _ = client
                    .send_command(
                        "WebMCP.cancelInvocation",
                        Some(json!({ "invocationId": invocation_id })),
                        Some(&session_id),
                    )
                    .await;
            }
            if let Some(record) = state.webmcp.invocations.get_mut(invocation_id) {
                record.mark_timed_out();
                return Ok(record.to_json());
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn handle_webmcp_invoke(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let tool_name = cmd
        .get("tool")
        .and_then(Value::as_str)
        .ok_or("Missing 'tool' parameter")?;
    let input = cmd.get("params").cloned().unwrap_or_else(|| json!({}));
    webmcp::validate_input(&input)?;
    state.webmcp.ensure_capacity()?;
    let frame_id = cmd.get("frameId").and_then(Value::as_str);
    let tools = collect_webmcp_tools(state).await?;
    let tool = webmcp::resolve_tool(&tools, tool_name, frame_id)?;
    let (client, session_id, _) = webmcp_page_context(state).await?;
    let result = client
        .send_command(
            "WebMCP.invokeTool",
            Some(json!({
                "frameId": tool.frame_id,
                "toolName": tool.name,
                "input": input,
            })),
            Some(&session_id),
        )
        .await
        .map_err(|error| webmcp::invoke_error(&error))?;
    let invocation_id = result
        .get("invocationId")
        .and_then(Value::as_str)
        .ok_or("WebMCP.invokeTool response is missing invocationId")?
        .to_string();
    state.webmcp.insert(webmcp::InvocationRecord::pending(
        invocation_id.clone(),
        tool.name,
        tool.frame_id,
        tool.origin,
    ))?;

    if cmd.get("detach").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(state.webmcp.invocations[&invocation_id].to_json());
    }
    wait_for_webmcp_invocation(state, &invocation_id, state.timeout_ms(cmd)).await
}

async fn handle_webmcp_result(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let invocation_id = cmd
        .get("invocationId")
        .and_then(Value::as_str)
        .ok_or("Missing 'invocationId' parameter")?;
    wait_for_webmcp_invocation(state, invocation_id, state.timeout_ms(cmd)).await
}

async fn handle_webmcp_cancel(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let invocation_id = cmd
        .get("invocationId")
        .and_then(Value::as_str)
        .ok_or("Missing 'invocationId' parameter")?;
    state.drain_cdp_events_background().await?;
    let record = state.webmcp.invocations.get(invocation_id).ok_or_else(|| {
        format!(
            "{}: Unknown WebMCP invocation '{}'",
            webmcp::ERR_INVOCATION_NOT_FOUND,
            invocation_id
        )
    })?;
    if record.is_terminal() {
        return Err(format!(
            "{}: WebMCP invocation '{}' is already {}",
            webmcp::ERR_INVOCATION_NOT_ACTIVE,
            invocation_id,
            record.status
        ));
    }
    let (client, session_id, _) = webmcp_page_context(state).await?;
    if let Err(error) = client
        .send_command(
            "WebMCP.cancelInvocation",
            Some(json!({ "invocationId": invocation_id })),
            Some(&session_id),
        )
        .await
    {
        state.drain_cdp_events_background().await?;
        if let Some(record) = state.webmcp.invocations.get(invocation_id) {
            if record.is_terminal() {
                return Ok(record.to_json());
            }
        }
        return Err(webmcp::cancel_error(&error));
    }
    wait_for_webmcp_invocation(state, invocation_id, state.timeout_ms(cmd)).await
}

// ---------------------------------------------------------------------------
// Screencast handlers
// ---------------------------------------------------------------------------

async fn handle_screencast_start(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    if !state.supports_screencast() {
        return Err(format!(
            "Screencast is not supported on the {} backend",
            state.engine
        ));
    }
    if state.screencasting {
        return Err("Screencast already active".to_string());
    }

    // Use stored viewport as default for screencast dimensions
    // Quality only. The frame-size env vars are deliberately not applied here:
    // this command reports its dimensions as the viewport in the status
    // broadcast, and clients scale pointer coordinates by that, so a smaller
    // encode would move every click.
    let env_cfg = stream::ScreencastConfig::from_env();
    let (default_w, default_h) = if let Some(ref server) = state.stream_server {
        server.viewport().await
    } else {
        (1280, 720)
    };
    let format = cmd.get("format").and_then(|v| v.as_str()).unwrap_or("jpeg");
    let quality = cmd
        .get("quality")
        .and_then(|v| v.as_i64())
        .map(|q| q as i32)
        .unwrap_or(env_cfg.quality);
    let max_width = cmd
        .get("maxWidth")
        .and_then(|v| v.as_i64())
        .unwrap_or(default_w as i64) as i32;
    let max_height = cmd
        .get("maxHeight")
        .and_then(|v| v.as_i64())
        .unwrap_or(default_h as i64) as i32;

    stream::start_screencast(
        &mgr.client,
        &session_id,
        format,
        quality,
        max_width,
        max_height,
    )
    .await?;
    state.screencasting = true;

    if let Some(ref server) = state.stream_server {
        server.set_screencasting(true).await;
        server
            .broadcast_status(
                true,
                true,
                max_width as u32,
                max_height as u32,
                &state.engine,
            )
            .await;
    }

    Ok(json!({ "started": true }))
}

async fn handle_screencast_stop(state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?;

    if !state.screencasting {
        return Err("No screencast active".to_string());
    }

    stream::stop_screencast(&mgr.client, session_id).await?;
    state.screencasting = false;

    if let Some(ref server) = state.stream_server {
        server.set_screencasting(false).await;
        let (vw, vh) = server.viewport().await;
        server
            .broadcast_status(true, false, vw, vh, &state.engine)
            .await;
    }

    Ok(json!({ "stopped": true }))
}

// ---------------------------------------------------------------------------
// Frame handlers
// ---------------------------------------------------------------------------

fn iframe_frame_id(describe: &Value, not_iframe: &str) -> Result<String, String> {
    let node = describe.get("node");
    let node_name = node
        .and_then(|n| n.get("nodeName"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if node_name != "IFRAME" && node_name != "FRAME" {
        return Err(not_iframe.to_string());
    }
    node.and_then(|n| n.get("contentDocument"))
        .and_then(|cd| cd.get("frameId"))
        .and_then(|v| v.as_str())
        .or_else(|| node.and_then(|n| n.get("frameId")).and_then(|v| v.as_str()))
        .map(str::to_string)
        .ok_or_else(|| "Could not resolve frame ID for iframe element".to_string())
}

fn iframe_attribute<'a>(describe: &'a Value, name: &str) -> Option<&'a str> {
    let attrs = describe.get("node")?.get("attributes")?.as_array()?;
    attrs
        .chunks(2)
        .find(|pair| pair.first().and_then(|v| v.as_str()) == Some(name))
        .and_then(|pair| pair.get(1))
        .and_then(|v| v.as_str())
}

async fn handle_frame(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let selector = cmd.get("selector").and_then(|v| v.as_str());
    let name = cmd.get("name").and_then(|v| v.as_str());
    let url = cmd.get("url").and_then(|v| v.as_str());

    if selector.is_none() && name.is_none() && url.is_none() {
        return Err("At least one of 'selector', 'name', or 'url' is required".to_string());
    }

    // If selector is a ref (@e1) or CSS/XPath selector, resolve directly without
    // fetching Page.getFrameTree up front.
    if let Some(sel) = selector {
        if let Some(ref_id) = super::element::parse_ref(sel) {
            let entry = state.ref_map.resolve_entry(&session_id, &ref_id)?;
            super::element::ensure_ref_document_current(
                &mgr.client,
                &session_id,
                &ref_id,
                entry,
                &state.iframe_sessions,
            )
            .await?;
            let backend_node_id = entry
                .backend_node_id
                .ok_or_else(|| format!("Ref {} has no backend node id", ref_id))?;
            let ref_session = match entry.frame_id.as_deref() {
                Some(fid) => {
                    super::element::find_frame_host_session(
                        &mgr.client,
                        &session_id,
                        fid,
                        &state.iframe_sessions,
                    )
                    .await?
                }
                None => session_id.clone(),
            };

            let describe: Value = mgr
                .client
                .send_command(
                    "DOM.describeNode",
                    Some(json!({ "backendNodeId": backend_node_id, "depth": 1 })),
                    Some(&ref_session),
                )
                .await?;

            let frame_id = iframe_frame_id(&describe, "Ref does not point to an iframe element")?;
            super::element::find_frame_host_session(
                &mgr.client,
                &session_id,
                &frame_id,
                &state.iframe_sessions,
            )
            .await?;
            let label = iframe_attribute(&describe, "name").unwrap_or(&ref_id);

            state.active_frame_id = Some(frame_id);
            return Ok(json!({ "frame": label }));
        }

        let found = super::element::query_selector_object_in_frame(
            &mgr.client,
            &session_id,
            state.active_frame_id.as_deref(),
            sel,
            &state.iframe_sessions,
        )
        .await?;
        let (object_id, elem_session) = match found {
            Some(hit) => hit,
            None if state.active_frame_id.is_some() => {
                super::element::query_selector_object_in_frame(
                    &mgr.client,
                    &session_id,
                    None,
                    sel,
                    &state.iframe_sessions,
                )
                .await?
                .ok_or("Could not find frame for selector")?
            }
            None => return Err("Could not find frame for selector".to_string()),
        };

        let describe = mgr
            .client
            .send_command(
                "DOM.describeNode",
                Some(json!({ "objectId": object_id, "depth": 1 })),
                Some(&elem_session),
            )
            .await;
        let _ = mgr
            .client
            .send_command(
                "Runtime.releaseObject",
                Some(json!({ "objectId": object_id })),
                Some(&elem_session),
            )
            .await;
        let describe = describe?;
        let frame_id = iframe_frame_id(&describe, "Could not find frame for selector")?;
        super::element::find_frame_host_session(
            &mgr.client,
            &session_id,
            &frame_id,
            &state.iframe_sessions,
        )
        .await?;
        let label = ["name", "id", "src"]
            .iter()
            .find_map(|attr| iframe_attribute(&describe, attr).filter(|v| !v.is_empty()))
            .unwrap_or(sel)
            .to_string();
        state.active_frame_id = Some(frame_id);
        return Ok(json!({ "frame": label }));
    }

    fn find_frame(tree: &Value, name: Option<&str>, url: Option<&str>) -> Option<String> {
        let frame = tree.get("frame")?;
        let frame_name = frame.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let frame_url = frame.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let frame_id = frame.get("id").and_then(|v| v.as_str())?;

        if let Some(n) = name {
            if frame_name == n {
                return Some(frame_id.to_string());
            }
        }
        if let Some(u) = url {
            if frame_url.contains(u) {
                return Some(frame_id.to_string());
            }
        }

        if let Some(children) = tree.get("childFrames").and_then(|v| v.as_array()) {
            for child in children {
                if let Some(id) = find_frame(child, name, url) {
                    return Some(id);
                }
            }
        }
        None
    }

    let mut active_iframe_sids: Vec<String> =
        a11y::active_iframe_session_ids(&mgr.client, &session_id, &state.iframe_sessions)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    active_iframe_sids.sort_unstable();
    for sid in
        std::iter::once(session_id.as_str()).chain(active_iframe_sids.iter().map(String::as_str))
    {
        if let Ok(tree_result) = mgr
            .client
            .send_command_no_params("Page.getFrameTree", Some(sid))
            .await
        {
            if let Some(frame_id) = find_frame(&tree_result["frameTree"], name, url) {
                let label = name.or(url).unwrap_or("frame");
                state.active_frame_id = Some(frame_id);
                return Ok(json!({ "frame": label }));
            }
        }
    }

    Err("Frame not found".to_string())
}

async fn handle_mainframe(state: &mut DaemonState) -> Result<Value, String> {
    state.active_frame_id = None;
    Ok(json!({ "frame": "main" }))
}

// ---------------------------------------------------------------------------
// Semantic locator handlers
// ---------------------------------------------------------------------------

/// The exact set of `find` actions `execute_subaction` dispatches. Shared by
/// the validation guard, the error message, and the accepted-actions test,
/// so drift between the guard and the match arms fails a test instead of
/// silently reopening the "Unknown subaction: type" bug this fixes.
pub(crate) const FIND_ACTIONS: &[&str] = &["click", "fill", "check", "hover", "text"];

/// The daemon commands that dispatch a `find` subaction through
/// `execute_subaction` after resolving their locator.
const FIND_SUBACTION_COMMANDS: &[&str] = &[
    "getbyrole",
    "getbytext",
    "getbylabel",
    "getbyplaceholder",
    "getbyalttext",
    "getbytitle",
    "getbytestid",
    "nth",
];

/// Reject an unsupported `find` action before any browser launch or locator
/// resolution. The guard inside `execute_subaction` only runs after both, so
/// on a missing element it never runs at all: the caller fails first with an
/// "element not found" error that names the wrong fault, after paying for a
/// browser launch to say it. Validation order follows the input, not the
/// setup cost.
fn validate_find_subaction(action: &str, cmd: &Value) -> Result<(), String> {
    if !FIND_SUBACTION_COMMANDS.contains(&action) {
        return Ok(());
    }
    let subaction = cmd
        .get("subaction")
        .and_then(|v| v.as_str())
        .unwrap_or("click");
    if !FIND_ACTIONS.contains(&subaction) {
        return Err(format!(
            "Unknown action '{}' for find. Valid actions: {}.",
            subaction,
            FIND_ACTIONS.join(", ")
        ));
    }
    Ok(())
}

/// Whether the command activates a control, sends a key press, or runs script.
/// A tab the active tab opens while one of these commands runs is followed.
fn should_follow_opened_tabs(action: &str, cmd: &Value) -> bool {
    match action {
        "click" | "dblclick" | "tap" | "press" | "keydown" | "keyup" | "mousedown" | "mouseup"
        | "dispatch" | "evaluate" | "evalhandle" | "input_keyboard" => true,
        "mouse" => matches!(
            cmd.get("eventType").and_then(Value::as_str),
            Some("mousePressed" | "mouseReleased")
        ),
        "input_mouse" => matches!(
            cmd.get("type").and_then(Value::as_str),
            Some("mousePressed" | "mouseReleased")
        ),
        "input_touch" => matches!(
            cmd.get("type")
                .and_then(Value::as_str)
                .unwrap_or("touchStart"),
            "touchStart" | "touchEnd"
        ),
        "keyboard" => !keyboard_types_text(cmd),
        _ if FIND_SUBACTION_COMMANDS.contains(&action) => {
            cmd.get("subaction")
                .and_then(Value::as_str)
                .unwrap_or("click")
                == "click"
        }
        _ => false,
    }
}

async fn execute_subaction(
    cmd: &Value,
    state: &mut DaemonState,
    selector: &str,
) -> Result<Value, String> {
    let subaction = cmd
        .get("subaction")
        .and_then(|v| v.as_str())
        .unwrap_or("click");

    // Validate before dispatching: an unsupported action (e.g. "type",
    // "focus", "uncheck", all real standalone commands, just not `find`
    // actions) gets a message naming the valid set here.
    if !FIND_ACTIONS.contains(&subaction) {
        return Err(format!(
            "Unknown action '{}' for find. Valid actions: {}.",
            subaction,
            FIND_ACTIONS.join(", ")
        ));
    }

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    match subaction {
        "click" => {
            let result = interaction::click(
                &mgr.client,
                &session_id,
                &state.ref_map,
                selector,
                ClickSpec::default(),
                &state.iframe_sessions,
            )
            .await?;
            record_click_animation(
                &result,
                &mut state.mouse_state,
                &state.recording_state.shared_cursor,
            );
            if result.dialog_opened {
                state.pending_pointer_release = result.pending_release;
                return Ok(json!({ "clicked": selector, "dialogOpened": true }));
            }
            Ok(json!({ "clicked": selector }))
        }
        "fill" => {
            let value = cmd
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'value' for fill subaction")?;
            let mut control = interaction::CdpControl::resolve(
                &mgr.client,
                &session_id,
                &state.ref_map,
                selector,
                &state.iframe_sessions,
            )
            .await?;
            let outcome = Box::pin(forms::fill(&mut control, value)).await?;
            Ok(form_response(state, json!({ "filled": selector }), outcome))
        }
        "check" => {
            let mut control = interaction::CdpControl::resolve(
                &mgr.client,
                &session_id,
                &state.ref_map,
                selector,
                &state.iframe_sessions,
            )
            .await?;
            let outcome = Box::pin(forms::set_checked(&mut control, true)).await?;
            Ok(toggle_response(state, "checked", selector, &outcome))
        }
        "hover" => {
            let position = interaction::hover(
                &mgr.client,
                &session_id,
                &state.ref_map,
                selector,
                &state.iframe_sessions,
            )
            .await?;
            (state.mouse_state.x, state.mouse_state.y) = position;
            if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
                cursor.record(position.0, position.1, state.mouse_state.buttons);
            }
            Ok(json!({ "hovered": selector }))
        }
        "text" => {
            let text = super::element::get_element_text(
                &mgr.client,
                &session_id,
                &state.ref_map,
                selector,
                &state.iframe_sessions,
            )
            .await?;
            Ok(json!({ "text": text }))
        }
        // Unreachable today; a real Err rather than unreachable!() in case
        // this ever drifts out of sync with the guard above.
        _ => Err(format!(
            "Internal error: action '{}' passed validation but has no handler.",
            subaction
        )),
    }
}

pub(crate) fn build_role_selector(role: &str, name: Option<&str>, exact: bool) -> String {
    match name {
        Some(n) => {
            let exact_str = if exact { ", exact: true" } else { "" };
            format!("getByRole('{}', {{ name: '{}'{} }})", role, n, exact_str)
        }
        None => format!("getByRole('{}')", role),
    }
}

/// role="none" and role="presentation" (ARIA synonyms) exist to strip an
/// element's semantics, so Chrome prunes such elements from the AX tree
/// entirely (divs, lists, imgs) or keeps them only as ignored nodes
/// (tables). The accessibility tree can never answer a query for them.
pub(crate) fn is_presentational_role(role: &str) -> bool {
    role.eq_ignore_ascii_case("none") || role.eq_ignore_ascii_case("presentation")
}

/// Match presentational roles against the explicit `role` attribute in the
/// DOM, the only place the author's intent survives (see
/// `is_presentational_role`). ARIA treats the role attribute as an ordered
/// fallback list whose first supported token is the operative role, so
/// `role="button none"` is a button and must not answer a query for "none",
/// while `role="none button"` must. Matching is literal per synonym: a query
/// for "none" only matches an operative "none", mirroring Playwright's
/// literal role comparison. Name matching approximates accessible-name
/// precedence (aria-labelledby, then aria-label, then text content) with
/// whitespace normalized; non-exact is a case-insensitive substring check,
/// exact is a case-sensitive whole-name comparison.
pub(crate) fn build_presentational_role_locator_js(
    role: &str,
    name: Option<&str>,
    exact: bool,
    index: Option<i64>,
) -> String {
    let name_check = match name {
        Some(n) => {
            let name_json = serde_json::to_string(n).unwrap_or_default();
            if exact {
                format!("if (norm(nameOf(el)) !== norm({name_json})) continue;")
            } else {
                format!(
                    "if (!norm(nameOf(el)).toLowerCase().includes(norm({name_json}).toLowerCase())) continue;"
                )
            }
        }
        None => String::new(),
    };

    let role_json = serde_json::to_string(&role.to_ascii_lowercase()).unwrap_or_default();
    // ARIA roles Playwright recognizes (WAI-ARIA 1.2). The operative role is the
    // first token that is a defined role, so omitting one (e.g. `mark`) lets a
    // later presentational token wrongly win.
    // A function of `root` (the document to search), so it can run against the
    // top document or a selected frame's document, not just the global one.
    format!(
        r#"(root) => {{
{DOM_ACCESS_JS}
            const VALID_ROLES = new Set(['alert','alertdialog','application','article','banner','blockquote','button','caption','cell','checkbox','code','columnheader','combobox','complementary','contentinfo','definition','deletion','dialog','directory','document','emphasis','feed','figure','form','generic','grid','gridcell','group','heading','img','insertion','link','list','listbox','listitem','log','main','mark','marquee','math','meter','menu','menubar','menuitem','menuitemcheckbox','menuitemradio','navigation','none','note','option','paragraph','presentation','progressbar','radio','radiogroup','region','row','rowgroup','rowheader','scrollbar','search','searchbox','separator','slider','spinbutton','status','strong','subscript','superscript','switch','tab','table','tablist','tabpanel','term','textbox','time','timer','toolbar','tooltip','tree','treegrid','treeitem']);
            const norm = s => (s || '').replace(/\s+/g, ' ').trim();
            const nameOf = el => {{
                const lb = call(el, 'getAttribute', 'aria-labelledby');
                if (lb) {{
                    const t = lb.trim().split(/\s+/)
                        .map(id => {{ const r = call(root, 'getElementById', id); return r ? get(r, 'textContent') : ''; }})
                        .join(' ');
                    if (norm(t)) return t;
                }}
                const al = call(el, 'getAttribute', 'aria-label');
                if (al !== null && norm(al)) return al;
                return get(el, 'textContent') || '';
            }};
            const role = {role_json};
            const isPresentational = role === 'none' || role === 'presentation';
            // Global ARIA states/properties (WAI-ARIA 1.2); their presence, not any
            // aria-* attribute, triggers presentational-roles conflict resolution.
            const GLOBAL_ARIA = new Set(['aria-atomic','aria-busy','aria-controls','aria-current','aria-describedby','aria-description','aria-details','aria-disabled','aria-dropeffect','aria-errormessage','aria-flowto','aria-grabbed','aria-haspopup','aria-hidden','aria-invalid','aria-keyshortcuts','aria-label','aria-labelledby','aria-live','aria-owns','aria-relevant','aria-roledescription']);
            const isFocusable = el => get(el, 'tabIndex') >= 0 || call(el, 'hasAttribute', 'tabindex');
            const matches = [];
            for (const el of call(root, 'querySelectorAll', '[role]')) {{
                const tokens = (call(el, 'getAttribute', 'role') || '').trim().toLowerCase().split(/\s+/);
                const operative = tokens.find(t => VALID_ROLES.has(t));
                if (operative !== role) continue;
                // ARIA presentational-roles conflict resolution: none/presentation
                // is ignored on a focusable element or one carrying global ARIA
                // states/properties, so it keeps its implicit role and must not
                // answer a query for none/presentation.
                if (isPresentational && (isFocusable(el) || call(el, 'getAttributeNames').some(a => GLOBAL_ARIA.has(a)))) continue;
                {name_check}
                matches.push(el);
            }}
            const index = {index};
            const resolved = index < 0 ? matches.length + index : index;
            return resolved >= 0 && resolved < matches.length ? matches[resolved] : null;
        }}"#,
        index = index.unwrap_or(0),
    )
}

async fn handle_presentational_getbyrole(
    cmd: &Value,
    state: &mut DaemonState,
    role: &str,
    name: Option<&str>,
    exact: bool,
    index: Option<i64>,
) -> Result<Value, String> {
    let locator = build_presentational_role_locator_js(role, name, exact, index);
    let locate_body = format!(
        "(root) => {{ const el = ({locator})(root); if (!el) return false; el.setAttribute('data-agent-browser-located', 'true'); return true; }}"
    );

    run_marked_locator_subaction(
        cmd,
        state,
        &locate_body,
        format!(
            "No element found: {}",
            build_role_selector(role, name, exact)
        ),
    )
    .await
}

const CLEAR_LOCATED_MARKERS_JS: &str = "(root) => { root.querySelectorAll('[data-agent-browser-located]').forEach(el => el.removeAttribute('data-agent-browser-located')); }";

async fn run_marked_locator_subaction(
    cmd: &Value,
    state: &mut DaemonState,
    locate_body: &str,
    not_found_err: String,
) -> Result<Value, String> {
    let wrapped_locate = format!(
        "(root) => {{ root.querySelectorAll('[data-agent-browser-located]').forEach(el => el.removeAttribute('data-agent-browser-located')); return ({locate_body})(root); }}"
    );
    let located = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let top_session = mgr.active_session_id()?.to_string();
        let (located, _) = eval_in_active_frame(
            mgr,
            state.active_frame_id.as_deref(),
            &top_session,
            &state.iframe_sessions,
            &wrapped_locate,
            true,
        )
        .await?;
        located
    };

    if located.get("value").and_then(Value::as_bool) != Some(true) {
        return Err(not_found_err);
    }

    let selector = "[data-agent-browser-located='true']";
    let action_result = execute_subaction(cmd, state, selector).await;

    let dialog_opened = action_result
        .as_ref()
        .is_ok_and(|v| v.get("dialogOpened") == Some(&Value::Bool(true)));
    if !dialog_opened {
        if let Some(mgr) = state.browser.as_ref() {
            if let Ok(top_session) = mgr.active_session_id() {
                let top_session = top_session.to_string();
                let _ = eval_in_active_frame(
                    mgr,
                    state.active_frame_id.as_deref(),
                    &top_session,
                    &state.iframe_sessions,
                    CLEAR_LOCATED_MARKERS_JS,
                    true,
                )
                .await;
            }
        }
    }

    action_result
}

/// Resolves a role, name, and duplicate ordinal to its backend node id in the active frame.
async fn resolve_ax_role_target(
    state: &DaemonState,
    role: &str,
    name: Option<&str>,
    exact: bool,
    index: Option<i64>,
) -> Result<(i64, String, Option<String>), String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let host_session = match state.active_frame_id.as_deref() {
        Some(fid) => {
            super::element::find_frame_host_session(
                &mgr.client,
                &session_id,
                fid,
                &state.iframe_sessions,
            )
            .await?
        }
        None => session_id.clone(),
    };
    let (ax_params, effective_session_id) = super::element::resolve_ax_session(
        state.active_frame_id.as_deref(),
        &host_session,
        &state.iframe_sessions,
    );

    // Read before the tree: a navigation in between is caught when the ref resolves.
    let current_loader = super::element::current_document(
        &mgr.client,
        &session_id,
        state.active_frame_id.as_deref(),
        &state.iframe_sessions,
    )
    .await;

    let ax_tree: GetFullAXTreeResult = mgr
        .client
        .send_command_typed_raw(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await?;

    let (backend_node_id, actual_name) =
        find_ax_node_by_role(&ax_tree.nodes, role, name, exact, index)?;
    Ok((backend_node_id, actual_name, current_loader))
}

/// Resolves a recorded semantic locator into a temporary ref on the active page.
async fn resolve_command_locator(
    cmd: &Value,
    state: &mut DaemonState,
) -> Result<Option<(String, String)>, String> {
    let Some(locator) = cmd.get("locator") else {
        return Ok(None);
    };
    if state.protocol() != Some(Protocol::Cdp) {
        return Err(
            "Recorded element locators require a Chrome DevTools Protocol session".to_string(),
        );
    }
    let role = locator
        .get("role")
        .and_then(Value::as_str)
        .ok_or("Missing 'role' in locator")?;
    let name = locator
        .get("name")
        .and_then(Value::as_str)
        .ok_or("Missing 'name' in locator")?;
    let exact = locator
        .get("exact")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let index = locator.get("index").and_then(Value::as_i64);

    let (backend_node_id, actual_name, current_loader) =
        resolve_ax_role_target(state, role, Some(name), exact, index).await?;
    let ref_num = state.ref_map.next_ref_num();
    let temp_ref = format!("e{}", ref_num);
    state.ref_map.add_with_frame(
        temp_ref.clone(),
        Some(backend_node_id),
        role,
        &actual_name,
        None,
        state.active_frame_id.as_deref(),
    );
    if let Some(loader) = current_loader.as_deref() {
        state.ref_map.bind_document(&temp_ref, loader);
    }
    state.ref_map.set_next_ref_num(ref_num + 1);
    Ok(Some((format!("@{temp_ref}"), temp_ref)))
}

async fn handle_getbyrole(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let role = cmd
        .get("role")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'role' parameter")?;
    let name = cmd.get("name").and_then(|v| v.as_str());
    let exact = cmd.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let index = cmd.get("index").and_then(Value::as_i64);

    // The AX tree cannot answer these, so they fall back to a DOM match on the
    // explicit `role` attribute: none/presentation are pruned from the tree, and
    // Chrome collapses `directory` into `list` (only the attribute tells them apart).
    if is_presentational_role(role) || role.eq_ignore_ascii_case("directory") {
        return handle_presentational_getbyrole(cmd, state, role, name, exact, index).await;
    }

    let (backend_node_id, actual_name, current_loader) =
        resolve_ax_role_target(state, role, name, exact, index).await?;

    let ref_num = state.ref_map.next_ref_num();
    let temp_ref = format!("e{}", ref_num);
    state.ref_map.add_with_frame(
        temp_ref.clone(),
        Some(backend_node_id),
        role,
        &actual_name,
        None,
        state.active_frame_id.as_deref(),
    );
    if let Some(loader) = current_loader.as_deref() {
        state.ref_map.bind_document(&temp_ref, loader);
    }
    state.ref_map.set_next_ref_num(ref_num + 1);

    let result = execute_subaction(cmd, state, &format!("@{}", temp_ref)).await;
    state.ref_map.remove(&temp_ref);
    result
}

/// Map a Chrome AX tree role to its ARIA name. Divergences: `image` -> `img`
/// and `RootWebArea` -> `document` (Chrome's names for what ARIA/Playwright call
/// `img` and `document`); queries pass through the same table so both spellings
/// match. `directory` is not mapped here (Chrome collapses it into `list`); it is
/// matched on the DOM attribute instead, see handle_getbyrole.
pub(crate) fn normalize_ax_role(role: &str) -> String {
    let lower = role.to_ascii_lowercase();
    match lower.as_str() {
        "image" => "img".to_string(),
        "rootwebarea" => "document".to_string(),
        "iframepresentational" => "iframe".to_string(),
        _ => lower,
    }
}

/// Collapse internal whitespace runs to single spaces and trim, mirroring
/// Playwright's accessible-name normalization: `"Save   changes"` and
/// `"Save changes"` are the same accessible name.
pub(crate) fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Match a role and (optional) accessible name against the AX tree, mirroring
/// Playwright's getByRole semantics: role values are compared case-insensitively
/// after AX-to-ARIA normalization; accessible names are whitespace-normalized on
/// both sides, then non-exact matching is a case-insensitive substring check and
/// exact matching is a case-sensitive whole-name comparison. Continues past AX
/// nodes without a backendDOMNodeId (virtual nodes) so a later actionable match
/// still wins.
pub(crate) fn find_ax_node_by_role(
    nodes: &[super::cdp::types::AXNode],
    role: &str,
    name: Option<&str>,
    exact: bool,
    index: Option<i64>,
) -> Result<(i64, String), String> {
    let mut matched_without_backend_id = false;
    // `names_seen` keeps first-seen order for the error message; `names_set` makes
    // the dedup check O(1) so a failed name query is linear, not quadratic, in the
    // number of role matches.
    let mut names_seen: Vec<String> = Vec::new();
    let mut names_set: HashSet<String> = HashSet::new();
    let mut role_match_count: usize = 0;
    let target_role = normalize_ax_role(role);
    let mut matches: Vec<Option<(i64, String)>> = Vec::new();

    for node in nodes {
        if node.ignored.unwrap_or(false) {
            continue;
        }

        let node_role = super::element::extract_ax_string(&node.role);
        if normalize_ax_role(&node_role) != target_role {
            continue;
        }

        let node_name = super::element::extract_ax_string(&node.name);
        let name_matches = match name {
            Some(target_name) if exact => normalize_ws(&node_name) == normalize_ws(target_name),
            Some(target_name) => normalize_ws(&node_name)
                .to_lowercase()
                .contains(&normalize_ws(target_name).to_lowercase()),
            None => true,
        };

        if !name_matches {
            if name.is_some() {
                role_match_count += 1;
                if names_set.insert(node_name.clone()) {
                    names_seen.push(node_name);
                }
            }
            continue;
        }

        matches.push(node.backend_d_o_m_node_id.map(|id| (id, node_name)));
        if node.backend_d_o_m_node_id.is_none() {
            matched_without_backend_id = true;
        }
    }

    if !matches.is_empty() {
        if let Some(requested) = index {
            let resolved = if requested < 0 {
                matches.len() as i64 + requested
            } else {
                requested
            };
            if resolved < 0 || resolved as usize >= matches.len() {
                return Err(format!(
                    "No element at index {requested} for {}",
                    build_role_selector(role, name, exact)
                ));
            }
            if let Some(found) = matches[resolved as usize].as_ref() {
                return Ok(found.clone());
            }
        } else if let Some(found) = matches.iter().flatten().next() {
            return Ok(found.clone());
        }
    }

    if matched_without_backend_id {
        return Err(match name {
            Some(target_name) => format!(
                "Found role \"{}\" matching name \"{}\" in the accessibility tree, but it has no live DOM element to act on.",
                role, target_name
            ),
            None => format!(
                "Found role \"{}\" in the accessibility tree, but it has no live DOM element to act on.",
                role
            ),
        });
    }

    // A role match with no name match is more actionable than a blanket
    // "not found": show what the query actually saw, so an agent can fix a
    // typo'd name without a blind retry.
    if let Some(target_name) = name {
        if !names_seen.is_empty() {
            let shown: Vec<String> = names_seen
                .iter()
                .take(5)
                .map(|n| format!("\"{}\"", n))
                .collect();
            let more = if names_seen.len() > 5 { ", ..." } else { "" };
            let (plural, verb) = if role_match_count == 1 {
                ("", "has")
            } else {
                ("s", "have")
            };
            return Err(format!(
                "{count} element{plural} {verb} role \"{role}\", but none match name \"{target_name}\". Names seen: {shown}{more}",
                count = role_match_count,
                plural = plural,
                verb = verb,
                role = role,
                target_name = target_name,
                shown = shown.join(", "),
                more = more,
            ));
        }
    }

    let desc = build_role_selector(role, name, exact);
    Err(format!("No element found: {}", desc))
}

/// The CDP semantic locators: `label`, `placeholder`, `text`, `alt`, `title`
/// and `testid` walk the selected document and every nested open shadow root in
/// shadow-including document order. The match is handed back as a DOM node and
/// passed to the subaction by ref, so nothing is marked in the page.
fn semantic_locator_body(strategy: &str, value: &str, exact: bool) -> String {
    let value_json = serde_json::to_string(value).unwrap_or_default();
    let matches = if exact {
        format!("(s) => !!s && s.trim() === {value_json}")
    } else {
        format!("(s) => !!s && s.includes({value_json})")
    };
    let check = match strategy {
        "label" => r#"
            for (const el of all) {
                if (el.localName !== 'label') continue;
                if (!matches(get(el, 'textContent'))) continue;
                const own = call(el, 'getRootNode') || root;
                const target = get(el, 'control') || (get(el, 'htmlFor') && own
                    ? call(own, 'getElementById', get(el, 'htmlFor'))
                    : null);
                if (target) return target;
            }
            for (const el of all) {
                if (matches(call(el, 'getAttribute', 'aria-label'))) return el;
            }
            for (const el of all) {
                const ids = call(el, 'getAttribute', 'aria-labelledby');
                if (!ids) continue;
                const own = call(el, 'getRootNode') || get(el, 'ownerDocument');
                const text = ids.split(/\s+/).map((id) => {
                    const referenced = call(own, 'getElementById', id);
                    return referenced ? get(referenced, 'textContent') : '';
                }).join(' ');
                if (matches(text)) return el;
            }
            return null;
            "#
        .to_string(),
        "placeholder" => format!(
            r#"
            for (const el of all) {{
                const tag = get(el, 'localName');
                if (tag !== 'input' && tag !== 'textarea') continue;
                if (call(el, 'getAttribute', 'placeholder') === {value_json}) return el;
            }}
            return null;
            "#
        ),
        "alttext" => format!(
            r#"
            for (const el of all) {{
                if (call(el, 'getAttribute', 'alt') === {value_json}) return el;
            }}
            return null;
            "#
        ),
        "title" => format!(
            r#"
            for (const el of all) {{
                if (call(el, 'getAttribute', 'title') === {value_json}) return el;
            }}
            return null;
            "#
        ),
        "testid" => format!(
            r#"
            for (const el of all) {{
                if (call(el, 'getAttribute', 'data-testid') === {value_json}) return el;
            }}
            return null;
            "#
        ),
        _ => r#"
            for (const el of all) {
                if (get(el, 'children').length !== 0) continue;
                if (matches(get(el, 'textContent'))) return el;
            }
            return null;
            "#
        .to_string(),
    };
    format!(
        r#"(root) => {{
{DOM_ACCESS_JS}
            const matches = {matches};
            const all = [];
            const stack = [root];
            while (stack.length) {{
                const node = stack.pop();
                if (get(node, 'nodeType') === 1) all.push(node);
                const children = get(node, 'children') || [];
                for (let i = children.length - 1; i >= 0; i--) stack.push(children[i]);
                if (get(node, 'nodeType') === 1 && get(node, 'shadowRoot')) stack.push(get(node, 'shadowRoot'));
            }}
            {check}
        }}"#
    )
}

async fn handle_semantic_locator(
    cmd: &Value,
    state: &mut DaemonState,
    strategy: &str,
    param_name: &str,
) -> Result<Value, String> {
    let value = cmd
        .get(param_name)
        .and_then(|v| v.as_str())
        .ok_or(format!("Missing '{}' parameter", param_name))?;
    let exact = cmd.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let locate_body = semantic_locator_body(strategy, value, exact);

    run_semantic_locator_subaction(
        cmd,
        state,
        &locate_body,
        format!("No element found by {} '{}'", strategy, value),
    )
    .await
}

/// Runs the subaction on the exact node the locator matched. The node is bound
/// to a temporary ref that carries its frame and document, so the subaction
/// resolves that node and no other; the remote object is released as soon as
/// its node id is read, and the temporary ref is removed on both success and
/// error.
async fn run_semantic_locator_subaction(
    cmd: &Value,
    state: &mut DaemonState,
    locate_body: &str,
    not_found_err: String,
) -> Result<Value, String> {
    let (object_id, host_session, current_loader) = {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let top_session = mgr.active_session_id()?.to_string();
        let current_loader = super::element::current_document(
            &mgr.client,
            &top_session,
            state.active_frame_id.as_deref(),
            &state.iframe_sessions,
        )
        .await;
        let (found, host_session) = eval_in_active_frame(
            mgr,
            state.active_frame_id.as_deref(),
            &top_session,
            &state.iframe_sessions,
            locate_body,
            false,
        )
        .await?;
        let Some(object_id) = found
            .get("objectId")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            return Err(not_found_err);
        };
        (object_id, host_session, current_loader)
    };

    // Release before any subaction runs: a subaction that opens a dialog pauses
    // the renderer, so a later Runtime call would sit until the command timeout.
    let backend_node_id = match locator_backend_node(state, &host_session, &object_id).await {
        Ok(backend_node_id) => backend_node_id,
        Err(_) => return Err(not_found_err),
    };

    // The temporary ref must be bound to the document the match was found in.
    // Without a verified loader it could resolve a same-node-id element after a
    // navigation, so the action is refused instead.
    let Some(loader) = current_loader else {
        return Err(
            "Cannot confirm the document the matched element lives in, so the action was refused"
                .to_string(),
        );
    };

    let ref_num = state.ref_map.next_ref_num();
    let temp_ref = format!("e{}", ref_num);
    state.ref_map.add_exact_backend_node_in_frame(
        temp_ref.clone(),
        backend_node_id,
        state.active_frame_id.as_deref(),
    );
    state.ref_map.bind_document(&temp_ref, &loader);
    state.ref_map.set_next_ref_num(ref_num + 1);

    let result = execute_subaction(cmd, state, &format!("@{}", temp_ref)).await;
    state.ref_map.remove(&temp_ref);
    result
}

/// The backend node id of a locator's matched object. The remote object is
/// dropped as soon as the id is read, because the subaction that follows may
/// open a dialog and pause the renderer.
async fn locator_backend_node(
    state: &DaemonState,
    session: &str,
    object_id: &str,
) -> Result<i64, String> {
    let node = match state.browser.as_ref() {
        Some(mgr) => super::element::object_backend_node(&mgr.client, session, object_id).await,
        None => Err("Browser not launched".to_string()),
    };
    release_locator_object(state, session, object_id).await;
    node
}

/// Drops the remote object a locator evaluation produced.
async fn release_locator_object(state: &DaemonState, session: &str, object_id: &str) {
    if let Some(mgr) = state.browser.as_ref() {
        let _ = mgr
            .client
            .send_command(
                "Runtime.releaseObject",
                Some(serde_json::json!({ "objectId": object_id })),
                Some(session),
            )
            .await;
    }
}

/// Evaluates a `(root) => ...` body against the active frame's document and
/// returns its `Runtime.evaluate` result object with the session that ran it.
/// Same-origin child frames run the body against the frame owner's
/// contentDocument in an isolated world; an OOPIF has its own session where
/// `document` is already the frame document. A script exception is an error
/// rather than an empty result, so a broken locator never reads as "not found".
async fn eval_in_active_frame(
    mgr: &BrowserManager,
    frame_id: Option<&str>,
    top_session: &str,
    iframe_sessions: &HashMap<String, String>,
    body: &str,
    return_by_value: bool,
) -> Result<(Value, String), String> {
    let expression = format!("({body})(document)");
    let (value, session) = match frame_id {
        Some(fid) => {
            let host_session = super::element::find_frame_host_session(
                &mgr.client,
                top_session,
                fid,
                iframe_sessions,
            )
            .await?;
            let mut params = serde_json::json!({
                "expression": expression,
                "returnByValue": return_by_value,
                "awaitPromise": false,
            });
            if iframe_sessions.get(fid).map(String::as_str) != Some(host_session.as_str()) {
                let context_id =
                    super::element::create_frame_isolated_world(&mgr.client, &host_session, fid)
                        .await?;
                params["contextId"] = serde_json::json!(context_id);
            }
            let res = mgr
                .client
                .send_command("Runtime.evaluate", Some(params), Some(&host_session))
                .await?;
            (res, host_session)
        }
        None => {
            let res = mgr
                .client
                .send_command(
                    "Runtime.evaluate",
                    Some(serde_json::json!({
                        "expression": expression,
                        "returnByValue": return_by_value,
                        "awaitPromise": false,
                    })),
                    Some(top_session),
                )
                .await?;
            (res, top_session.to_string())
        }
    };
    if value.get("exceptionDetails").is_some() {
        return Err("The locator script could not run on this page".to_string());
    }
    Ok((value.get("result").cloned().unwrap_or(Value::Null), session))
}

async fn handle_getbytext(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_semantic_locator(cmd, state, "text", "text").await
}

async fn handle_getbylabel(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_semantic_locator(cmd, state, "label", "label").await
}

async fn handle_getbyplaceholder(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_semantic_locator(cmd, state, "placeholder", "placeholder").await
}

async fn handle_getbyalttext(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_semantic_locator(cmd, state, "alttext", "text").await
}

async fn handle_getbytitle(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_semantic_locator(cmd, state, "title", "text").await
}

async fn handle_getbytestid(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    handle_semantic_locator(cmd, state, "testid", "testId").await
}

async fn handle_nth(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let index = cmd
        .get("index")
        .and_then(|v| v.as_i64())
        .ok_or("Missing 'index' parameter")?;

    let js = format!(
        r#"(() => {{
            const els = document.querySelectorAll({sel});
            const idx = {idx} < 0 ? els.length + {idx} : {idx};
            if (idx < 0 || idx >= els.length) return false;
            els[idx].setAttribute('data-agent-browser-located', 'true');
            return true;
        }})()"#,
        sel = serde_json::to_string(selector).unwrap_or_default(),
        idx = index,
    );

    let result: super::cdp::types::EvaluateResult = mgr
        .client
        .send_command_typed(
            "Runtime.evaluate",
            &super::cdp::types::EvaluateParams {
                expression: js,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&session_id),
        )
        .await?;

    if !result
        .result
        .value
        .as_ref()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(format!(
            "No element at index {} for selector '{}'",
            index, selector
        ));
    }

    let located = "[data-agent-browser-located='true']";
    let action_result = execute_subaction(cmd, state, located).await;

    if let Some(ref browser) = state.browser {
        let _ = browser
            .evaluate(
                "document.querySelector('[data-agent-browser-located]')?.removeAttribute('data-agent-browser-located')",
                None,
            )
            .await;
    }

    action_result
}

async fn handle_find(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let js = format!(
        r#"(() => {{
            {DOM_ACCESS_JS}
            const els = call(document, 'querySelectorAll', {});
            return Array.from(els).map((el, i) => ({{
                index: i,
                tagName: get(el, 'tagName').toLowerCase(),
                text: (get(el, 'textContent') || '').trim().substring(0, 100),
                visible: get(el, 'offsetWidth') > 0 && get(el, 'offsetHeight') > 0,
            }}));
        }})()"#,
        serde_json::to_string(selector).unwrap_or_default()
    );

    let result = mgr.evaluate(&js, None).await?;
    Ok(json!({ "elements": result, "selector": selector }))
}

async fn handle_evalhandle(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let script = cmd
        .get("script")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'script' parameter")?;

    let result: super::cdp::types::EvaluateResult = mgr
        .client
        .send_command_typed(
            "Runtime.evaluate",
            &super::cdp::types::EvaluateParams {
                expression: script.to_string(),
                return_by_value: Some(false),
                await_promise: Some(true),
            },
            Some(&session_id),
        )
        .await?;

    let handle = result.result.object_id.unwrap_or_default();
    Ok(json!({ "handle": handle }))
}

// ---------------------------------------------------------------------------
// Advanced interaction handlers
// ---------------------------------------------------------------------------

async fn handle_drag(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let source = cmd
        .get("source")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'source' parameter")?;
    let target = cmd
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'target' parameter")?;

    let (sx, sy, source_session_id) = super::element::resolve_element_center(
        &mgr.client,
        &session_id,
        &state.ref_map,
        source,
        &state.iframe_sessions,
        false,
    )
    .await?;
    let (tx, ty, target_session_id) = super::element::resolve_element_center(
        &mgr.client,
        &session_id,
        &state.ref_map,
        target,
        &state.iframe_sessions,
        false,
    )
    .await?;

    let options = PointerMoveOptions::from_cmd(cmd, state);
    let human = options.human();

    // Approach the source before pressing so hover and pointer path handlers fire.
    let source_offset = super::element::session_viewport_offset(
        &mgr.client,
        &session_id,
        &source_session_id,
        &state.iframe_sessions,
    )
    .await?;
    let target_offset = super::element::session_viewport_offset(
        &mgr.client,
        &session_id,
        &target_session_id,
        &state.iframe_sessions,
    )
    .await?;
    move_mouse_interpolated(
        &mgr.client,
        &source_session_id,
        &mut state.mouse_state,
        sx,
        sy,
        &PointerMoveOptions {
            duration_ms: 0,
            steps: (!human).then_some(1),
            ..options.clone()
        },
        0,
        source_offset,
        &state.recording_state.shared_cursor,
    )
    .await?;
    mgr.client
        .send_command(
            "Input.dispatchMouseEvent",
            Some(json!({ "type": "mousePressed", "x": sx, "y": sy, "button": "left", "buttons": 1, "clickCount": 1 })),
            Some(&source_session_id),
        )
        .await?;
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(sx + source_offset.0, sy + source_offset.1, 1);
    }

    // Move in steps to target, keeping the left button held (buttons: 1) so
    // that the browser sees a drag rather than a plain pointer move.
    state.mouse_state.x = sx + source_offset.0;
    state.mouse_state.y = sy + source_offset.1;
    state.mouse_state.buttons = 1;
    move_mouse_interpolated(
        &mgr.client,
        &target_session_id,
        &mut state.mouse_state,
        tx,
        ty,
        &PointerMoveOptions {
            duration_ms: if human { 250 } else { 100 },
            steps: (!human).then_some(10),
            seed: options.seed.wrapping_add(1),
            ..options
        },
        1,
        target_offset,
        &state.recording_state.shared_cursor,
    )
    .await?;

    // Mouse up at target
    mgr.client
        .send_command(
            "Input.dispatchMouseEvent",
            Some(json!({ "type": "mouseReleased", "x": tx, "y": ty, "button": "left", "buttons": 0, "clickCount": 1 })),
            Some(&target_session_id),
        )
        .await?;
    state.mouse_state.buttons = 0;
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(tx + target_offset.0, ty + target_offset.1, 0);
    }

    Ok(json!({ "dragged": true, "source": source, "target": target }))
}

async fn handle_expose(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name' parameter")?;

    mgr.client
        .send_command(
            "Runtime.addBinding",
            Some(json!({ "name": name })),
            Some(&session_id),
        )
        .await?;

    Ok(json!({ "exposed": name }))
}

async fn handle_pause(_state: &DaemonState) -> Result<Value, String> {
    Ok(json!({ "paused": true, "note": "Use DevTools to inspect. The daemon remains running." }))
}

async fn handle_multiselect(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let values: Vec<String> = cmd
        .get("values")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let by = select_by(cmd)?;
    let values_json = serde_json::to_string(&values).unwrap_or("[]".to_string());
    let by_json = serde_json::to_string(&by).unwrap_or("null".to_string());
    // A locator miss returns a sentinel instead of throwing, so it is detected in
    // Rust and normalized to the anchored "No element found: ..." shape. A thrown
    // error surfaces as "Evaluation error: ...", which is_locator_miss skips, and
    // a sentinel avoids misclassifying an invalid-selector error too.
    let js = format!(
        r#"(() => {{
            const select = document.querySelector({sel});
            if (!select) return {{ __ab_miss: true }};
            const vals = {vals};
            if (!(select instanceof HTMLSelectElement)) {{
                return {{ kind: 'multi_not_select' }};
            }}
            if (select.matches(':disabled')) {{
                return {{ kind: 'multi_disabled' }};
            }}
            if (vals.length > 1 && !select.multiple) {{
                return {{ kind: 'not_multiple' }};
            }}
            const by = {by};
            const keyOf = (o) => (by === 'label' ? o.label.trim() : o.value);
            const missing = vals.map((v, i) => i).filter((i) => !Array.from(select.options).some((o) => keyOf(o) === vals[i]));
            if (missing.length > 0) {{
                return {{ kind: 'multi_not_found', missing, n: select.options.length }};
            }}
            for (const opt of select.options) {{
                opt.selected = vals.includes(keyOf(opt));
            }}
            select.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return {{ selected: Array.from(select.selectedOptions).map(o => o.value) }};
        }})()"#,
        sel = serde_json::to_string(selector).unwrap_or_default(),
        vals = values_json,
        by = by_json,
    );

    let result = mgr.evaluate(&js, None).await?;
    if result
        .get("__ab_miss")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(format!("No element found: {selector}"));
    }
    if let Some((code, message)) = forms::select_failure(&result, &values, by) {
        return Err(match code {
            Some(code) => forms::form_error(code, message),
            None => message,
        });
    }
    let selected = result.get("selected").cloned().unwrap_or_else(|| json!([]));
    Ok(json!({ "selected": selected }))
}

async fn handle_responsebody(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let url_pattern = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url' parameter")?;
    let timeout_ms = state.timeout_ms(cmd);

    let mut rx = mgr.client.subscribe();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "Timeout waiting for response matching '{}'",
                url_pattern
            ));
        }

        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(event)) => {
                if event.method == "Network.responseReceived"
                    && session_matches(Some(&session_id), event.session_id.as_deref())
                {
                    if let Some(resp_url) = event
                        .params
                        .get("response")
                        .and_then(|r| r.get("url"))
                        .and_then(|u| u.as_str())
                    {
                        if resp_url.contains(url_pattern) {
                            let request_id = event
                                .params
                                .get("requestId")
                                .and_then(|v| v.as_str())
                                .ok_or("No requestId in response event")?;
                            let status = event
                                .params
                                .get("response")
                                .and_then(|r| r.get("status"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let headers = event
                                .params
                                .get("response")
                                .and_then(|r| r.get("headers"))
                                .cloned()
                                .unwrap_or(json!({}));

                            let body_result = mgr
                                .client
                                .send_command(
                                    "Network.getResponseBody",
                                    Some(json!({ "requestId": request_id })),
                                    Some(&session_id),
                                )
                                .await?;
                            let body = body_result
                                .get("body")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");

                            return Ok(
                                json!({ "body": body, "status": status, "headers": headers }),
                            );
                        }
                    }
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => return Err("Event stream closed".to_string()),
            Err(_) => {
                return Err(format!(
                    "Timeout waiting for response matching '{}'",
                    url_pattern
                ));
            }
        }
    }
}

async fn handle_waitfordownload(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let timeout_ms = state.timeout_ms(cmd);
    let mut rx = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .client
        .subscribe();
    // Events that arrived after the per-command drain, such as during the
    // liveness check, are not delivered to the new receiver. Drain them into
    // the ledger now so a download that already finished is claimed (#561).
    state.drain_cdp_events_background().await?;

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    let record = loop {
        if let Some(record) = state.downloads.claim_finished() {
            break record;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(event)) => {
                state.downloads.observe(&event.method, &event.params);
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => return Err("Event stream closed".to_string()),
            Err(_) => return Err("Timeout waiting for download".to_string()),
        }
    };

    if record.state == DownloadState::Canceled {
        return Err("Download was canceled".to_string());
    }
    let path_arg = cmd.get("path").and_then(|v| v.as_str());
    let Some(saved) = record.file_path else {
        if path_arg.is_none() {
            return Ok(json!({ "completed": true }));
        }
        return Err(
            "Download completed but the browser did not report where it saved the file".to_string(),
        );
    };
    let saved = PathBuf::from(saved);
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let launched_locally = !mgr.is_cdp_connection();
    let download_dir = mgr.download_path.clone();
    // A CDP endpoint reports a path on its own filesystem, which may not be
    // this machine's.
    if launched_locally && !wait_for_downloaded_file(&saved).await {
        return Err(format!(
            "Download completed but no file is at {}",
            saved.display()
        ));
    }

    let Some(path_str) = path_arg else {
        return Ok(json!({ "path": saved.to_string_lossy() }));
    };
    if !may_move_download(&saved, launched_locally, download_dir.as_deref()) {
        state.downloads.release(&record.guid);
        return Err(format!(
            "Refusing to move {}: only downloads from a browser agent-browser launched, inside its download directory, can be moved",
            saved.display()
        ));
    }
    // A bad destination must not consume the download, so a retry can claim it.
    move_download(&saved, path_str).inspect_err(|_| state.downloads.release(&record.guid))
}

/// Returns the file Chrome saved for `guid` in `download_dir`.
/// The GUID comes from a CDP event, so anything other than a single filename is rejected.
fn guid_download_path(download_dir: &std::path::Path, guid: &str) -> Result<PathBuf, String> {
    let path = download_dir.join(guid);
    if path.file_name() != Some(std::ffi::OsStr::new(guid)) {
        return Err(format!(
            "Refusing to move downloaded file: invalid download GUID {:?}",
            guid
        ));
    }
    Ok(path)
}

/// The saved path comes from a CDP event, so only a browser this daemon
/// launched is trusted to name a local file. A remote endpoint could otherwise
/// point the move at any file the daemon can read.
pub(crate) fn may_move_download(
    saved: &std::path::Path,
    launched_locally: bool,
    download_dir: Option<&str>,
) -> bool {
    if !launched_locally {
        return false;
    }
    let Some(dir) = download_dir else {
        return true;
    };
    match (fs::canonicalize(saved), fs::canonicalize(dir)) {
        (Ok(saved), Ok(dir)) => saved.starts_with(dir),
        _ => false,
    }
}

pub(crate) fn move_download(saved: &std::path::Path, path_str: &str) -> Result<Value, String> {
    let dest = if std::path::Path::new(path_str).is_absolute() {
        PathBuf::from(path_str)
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Failed to get current directory: {}", e))?
            .join(path_str)
    };
    if saved == dest {
        return Ok(json!({ "path": dest.to_string_lossy() }));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create download directory: {}", e))?;
    }
    if fs::rename(saved, &dest).is_err() {
        // rename fails across filesystems; copy, then remove the original.
        fs::copy(saved, &dest).map_err(|e| format!("Failed to move downloaded file: {}", e))?;
        let _ = fs::remove_file(saved);
    }
    Ok(json!({ "path": dest.to_string_lossy() }))
}

async fn handle_window_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let (tab_id, session_id) = {
        let mgr = state.browser.as_mut().ok_or("Browser not launched")?;

        // Create a new browser context
        let context_result = mgr
            .client
            .send_command_no_params("Target.createBrowserContext", None)
            .await?;
        let context_id = context_result
            .get("browserContextId")
            .and_then(|v| v.as_str())
            .ok_or("Failed to create browser context")?
            .to_string();

        let create_result = mgr
            .create_interactive_target("about:blank", Some(context_id))
            .await?;

        let attach: super::cdp::types::AttachToTargetResult = mgr
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &super::cdp::types::AttachToTargetParams {
                    target_id: create_result.target_id.clone(),
                    flatten: true,
                },
                None,
            )
            .await?;

        mgr.prepare_domains_pub(&attach.session_id).await?;

        let tab_id = mgr.assign_tab_id();
        mgr.add_page(super::browser::PageInfo {
            tab_id,
            label: None,
            target_id: create_result.target_id,
            session_id: attach.session_id.clone(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
        mgr.initialize_tab_keep(tab_id).await;
        (tab_id, attach.session_id)
    };

    state.active_frame_id = None;
    state.active_iframe_sessions.clear();
    state.webmcp.clear_invocations();

    let has_proxy_creds = state.proxy_credentials.read().await.is_some();
    apply_session_setup(state, &session_id).await?;
    install_network_controls_or_resume_prepared_session(state, has_proxy_creds, &session_id)
        .await?;
    state.drain_cdp_events_background().await?;
    state.refresh_active_iframe_sessions().await;

    if let Some(viewport) = cmd.get("viewport") {
        let width = viewport
            .get("width")
            .and_then(|v| v.as_i64())
            .unwrap_or(1280) as i32;
        let height = viewport
            .get("height")
            .and_then(|v| v.as_i64())
            .unwrap_or(720) as i32;
        // This window only: the size is not part of the session setup.
        apply_viewport(
            state,
            ViewportSetup {
                width,
                height,
                device_scale_factor: 1.0,
                mobile: false,
            },
            false,
        )
        .await?;
    }

    let total = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .page_count();
    state.ref_map.begin_snapshot();

    Ok(json!({
        "tabId": super::browser::format_tab_id(tab_id),
        "total": total,
    }))
}

async fn handle_diff_screenshot(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let baseline_path = cmd
        .get("baseline")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'baseline' parameter")?;

    let threshold = cmd.get("threshold").and_then(|v| v.as_f64()).unwrap_or(0.1);

    let options = ScreenshotOptions {
        selector: cmd
            .get("selector")
            .and_then(|v| v.as_str())
            .map(String::from),
        path: None,
        full_page: cmd
            .get("fullPage")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        format: "png".to_string(),
        format_warning: None,
        quality: None,
        annotate: false,
        output_dir: None,
    };

    let result = screenshot::take_screenshot(
        &mgr.client,
        &session_id,
        &state.ref_map,
        &options,
        &state.iframe_sessions,
    )
    .await?;

    let current_bytes =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &result.base64)
            .map_err(|e| format!("Failed to decode screenshot: {}", e))?;

    let baseline_bytes =
        std::fs::read(baseline_path).map_err(|e| format!("Failed to read baseline: {}", e))?;

    let result = diff::diff_screenshot(&baseline_bytes, &current_bytes, threshold)?;

    let output_path = cmd.get("output").and_then(|v| v.as_str());
    if let (Some(out_path), Some(ref diff_data)) = (output_path, &result.diff_image) {
        std::fs::write(out_path, diff_data)
            .map_err(|e| format!("Failed to write diff image: {}", e))?;
    }

    Ok(screenshot_diff_json(&result, output_path))
}

// ---------------------------------------------------------------------------
// Video and HAR handlers
// ---------------------------------------------------------------------------

async fn handle_video_start(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let path = cmd
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'path' parameter")?;

    if state.recording_state.active {
        return Err("A recording is already in progress".to_string());
    }

    let fps = recording_fps_from_command(cmd)?;
    recording::validate_output_path(path)?;

    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    recording::check_ffmpeg_available().await?;
    recording::recording_start(
        &mut state.recording_state,
        path,
        recording::RecordingOptions {
            fps,
            ..recording::RecordingOptions::default()
        },
    )?;
    state
        .start_recording_task(mgr.client.clone(), session_id)
        .await?;

    Ok(json!({
        "started": true,
        "fps": state.recording_state.fps,
        "note": "Video recording started. Use video_stop to save the recording."
    }))
}

async fn handle_video_stop(state: &mut DaemonState) -> Result<Value, String> {
    if !state.recording_state.active {
        return Ok(json!({
            "stopped": false,
            "note": "No video recording was started. Use recording_stop if you used recording_start."
        }));
    }

    state.stop_recording_task().await?;
    recording::recording_stop(&mut state.recording_state)
}

/// Begin capturing network traffic for a later HAR export.
async fn handle_har_start(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    // A passive recording is a convenience the session may drop: the user's
    // HAR recording owns the network from here, so passive steps and entries
    // go quietly instead of refusing a command the user asked for.
    if state.flow_passive {
        disable_passive_flow(state);
    }
    if state.har_recording {
        // A recording this session owns belongs to flow capture; any other one
        // is the user's, and starting again would discard its entries.
        if !state.flow.active() {
            return Err(HAR_IN_USE_ERROR.to_string());
        }
        return Err(
            "capture is owned by --capture flow; HAR recording is already running".to_string(),
        );
    }
    let content_mode = match cmd.get("content").and_then(|v| v.as_str()) {
        Some(s) => HarContentMode::parse(s)?,
        None => HarContentMode::default(),
    };
    state.refresh_active_iframe_sessions().await;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    // Larger buffers so response bodies survive until the periodic event
    // drain fetches them via Network.getResponseBody.
    let network_enable_params = json!({
        "maxTotalBufferSize": 100_000_000,
        "maxResourceBufferSize": 10_000_000,
    });
    mgr.client
        .send_command(
            "Network.enable",
            Some(network_enable_params.clone()),
            Some(&session_id),
        )
        .await?;
    // Also enable Network on cross-origin iframe sessions so their
    // requests are captured in the HAR output.
    for iframe_sid in &state.active_iframe_sessions {
        let _ = mgr
            .client
            .send_command(
                "Network.enable",
                Some(network_enable_params.clone()),
                Some(iframe_sid.as_str()),
            )
            .await;
    }
    state.har_recording = true;
    state.har_entries.clear();
    state.har_progress.clear();
    state.har_content_mode = content_mode;
    state.har_body_total_bytes = 0;
    Ok(json!({ "started": true }))
}

/// Stop HAR recording and write the captured requests to disk.
pub(crate) async fn handle_har_stop(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if state.flow.active() {
        return Err("capture is owned by --capture flow; use flow save".to_string());
    }
    if !state.har_recording {
        return Err("no_har_recording: no HAR recording is active; run `network har start` first. A daemon restart (close or idle shutdown) discards an active recording".to_string());
    }
    let path = har_output_path(cmd.get("path").and_then(|v| v.as_str()));

    let entries: Vec<Value> = state.har_entries.iter().map(har_entry_to_json).collect();
    let request_count = entries.len();
    let browser = har_browser_metadata(state).await;

    let mut log = json!({
        "version": "1.2",
        "creator": {
            "name": "agent-browser",
            "version": env!("CARGO_PKG_VERSION")
        },
        "entries": entries
    });
    if let Some(browser) = browser {
        log["browser"] = browser;
    }
    let har = json!({ "log": log });

    let har_str = serde_json::to_string_pretty(&har)
        .map_err(|e| format!("Failed to serialize HAR: {}", e))?;
    std::fs::write(&path, har_str).map_err(|e| format!("Failed to write HAR: {}", e))?;

    state.har_entries.clear();

    state.har_progress.clear();
    state.har_recording = false;
    state.har_body_total_bytes = 0;

    Ok(json!({ "path": path, "requestCount": request_count }))
}

// ---------------------------------------------------------------------------
// Saved flows
// ---------------------------------------------------------------------------

fn handle_flow_steps(_cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    if !state.flow.active() {
        return Err(NOT_CAPTURING.to_string());
    }
    Ok(state.flow.steps())
}

const NOT_CAPTURING: &str =
    "this session is not capturing flows; pass `--capture flow` on a command to start recording in the browser it already drives";

/// Whether the page the session shows asks for a password, so the session
/// touched an account and no flow should be distilled from it.
async fn probe_login_wall(state: &DaemonState) -> bool {
    match state.browser.as_ref() {
        Some(mgr) => mgr
            .evaluate(
                "[...document.querySelectorAll('input[type=password]')].some(e => e.offsetParent !== null)",
                None,
            )
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        None => false,
    }
}

/// Distils a passive recording into a flow file before the browser closes, and
/// returns the name it was saved under. Nothing is written when the session
/// typed a secret, met a login wall, already saved a flow by hand, or has
/// nothing a replay could use.
async fn auto_compile_flow(state: &mut DaemonState) -> Option<String> {
    let mode = flow_auto_mode(state)?;
    if !state.flow_passive {
        return None;
    }
    // A recording that dropped traffic the budget allows, ran opaque script
    // source, or holds the user's account is not a whole anonymous task.
    if state.passive_overflow
        || state.session_ran_script
        || (state.session_touched_auth && mode != FlowAutoMode::Always)
    {
        return None;
    }
    if !passive_recording_ready(&state.flow, probe_login_wall(state).await) {
        return None;
    }
    // The last gate before the file: a policy or a confirmation that guards a
    // HAR recording or `flow save` guards the flow this writes too.
    let (policy_allows, confirmation_free) = passive_clearances(state);
    if !policy_allows || !confirmation_free {
        return None;
    }
    // Preserve recorded network reach independently for each candidate range
    // (never reusing a narrower range's local reach for a wider range that
    // carried public peers), and refuse to save when any candidate's locality
    // is unconfirmed or mixed.
    let mut candidate_local_names: HashMap<u64, Vec<(String, super::flow::Reach)>> = HashMap::new();
    for from in super::flow::auto_candidate_starts(&state.flow) {
        if let Some((host, port, addrs)) =
            state
                .flow
                .start_host_addresses(Some(from), None, &state.passive_entries)
        {
            let reach = super::flow::recorded_local_host(&host, port, &addrs).await;
            match auto_classify_reach(&host, &addrs, reach) {
                AutoReachDecision::Public => {}
                AutoReachDecision::Local(r) => {
                    candidate_local_names
                        .entry(from)
                        .or_default()
                        .push((host, r));
                }
                AutoReachDecision::Refuse => return None,
            }
        }
    }
    // Drain any late network events that arrived during the login-wall probe or
    // DNS reach checks, then re-verify gates immediately before writing.
    let _ = state.drain_cdp_events_background().await;
    if !state.flow_passive
        || state.passive_overflow
        || state.session_ran_script
        || (state.session_touched_auth && mode != FlowAutoMode::Always)
    {
        return None;
    }
    let (name, _path) = super::flow::auto_save(super::flow::AutoInput {
        recorder: &state.flow,
        entries: &state.passive_entries,
        created_at: chrono::Utc::now().to_rfc3339(),
        login_wall: false,
        read_only: mode.read_only(),
        candidate_local_names: &candidate_local_names,
    })?;
    Some(name)
}

#[derive(Debug, PartialEq)]
enum AutoReachDecision {
    Public,
    Local(super::flow::Reach),
    Refuse,
}

fn auto_classify_reach(
    host: &str,
    addrs: &[std::net::SocketAddr],
    reach: super::flow::RecordedReach,
) -> AutoReachDecision {
    match reach {
        super::flow::RecordedReach::Local(r) => AutoReachDecision::Local(r),
        super::flow::RecordedReach::Unconfirmed(_) => AutoReachDecision::Refuse,
        super::flow::RecordedReach::Unknown => {
            // A `localhost` or `*.localhost` start host is local by its name,
            // so a recording that reached it only at loopback addresses is a
            // loopback flow: the name alone already restricts a run to this
            // machine. `recorded_local_host` reports `Unknown` for those names
            // because the start URL decides, and without this branch every
            // local development workflow was refused here and never saved.
            if super::flow::is_local_by_name(host)
                && !addrs.is_empty()
                && addrs.iter().all(|a| a.ip().is_loopback())
            {
                return AutoReachDecision::Local(super::flow::Reach::Loopback);
            }
            if addrs.iter().any(|a| super::flow::is_non_public_ip(a.ip())) {
                AutoReachDecision::Refuse
            } else {
                AutoReachDecision::Public
            }
        }
    }
}

/// Whether a passive recording is worth distilling at all: it is a passive
/// one, the user acted on the page, the session typed no secret, no flow of
/// the session was saved by hand, and the page does not ask for a password.
pub(crate) fn passive_recording_ready(
    recorder: &super::flow::FlowRecorder,
    login_wall: bool,
) -> bool {
    recorder.passive()
        && recorder.has_interactive_step()
        && !recorder.touched_secret()
        && !login_wall
        && recorder.saved().is_empty()
}

async fn handle_flow_save(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if !state.flow.active() {
        return Err(NOT_CAPTURING.to_string());
    }
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("flow save requires a name")?
        .to_string();
    super::flow::validate_name(&name)?;
    let params = super::flow::parse_params(cmd)?;
    let login_wall = probe_login_wall(state).await;
    // A request the range started may still be loading; let it finish so its
    // body is on the entry. Bounded by the command timeout.
    let from = cmd.get("from").and_then(|v| v.as_u64());
    let to = cmd.get("to").and_then(|v| v.as_u64());
    let deadline =
        tokio::time::Instant::now() + tokio::time::Duration::from_millis(state.timeout_ms(cmd));
    // A response with headers whose body gets no bytes for the network idle
    // window is a stream or a long poll.
    let idle = std::time::Duration::from_millis(super::browser::NETWORK_IDLE_MS);
    loop {
        state.drain_cdp_events_background().await?;
        let stalled = |e: &HarEntry| {
            state
                .har_progress
                .get(&e.request_id)
                .is_some_and(|t| t.elapsed() >= idle)
        };
        if !state
            .flow
            .awaiting_response(from, to, &state.har_entries, &stalled)
            || tokio::time::Instant::now() >= deadline
        {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(25)).await;
    }
    let still_loading = state.flow.loading_gaps(from, to, &state.har_entries);
    let entries = state.har_entries.clone();
    let mut local_names = Vec::new();
    let mut reach_note = None;
    if let Some((host, port, addrs)) = state.flow.start_host_addresses(from, to, &entries) {
        match super::flow::recorded_local_host(&host, port, &addrs).await {
            super::flow::RecordedReach::Local(reach) => local_names.push((host, reach)),
            super::flow::RecordedReach::Unconfirmed(note) => reach_note = Some(note),
            super::flow::RecordedReach::Unknown => {}
        }
    }
    let saved = state.flow.save(super::flow::SaveArgs {
        name: &name,
        from: cmd.get("from").and_then(|v| v.as_u64()),
        to: cmd.get("to").and_then(|v| v.as_u64()),
        description: cmd.get("description").and_then(|v| v.as_str()),
        params: &params,
        output: cmd.get("output").and_then(|v| v.as_str()),
        entries: &entries,
        login_wall,
        local_names: &local_names,
    });
    // A save that fails for want of requests names the ones still loading.
    let mut report = match saved {
        Ok(report) => report,
        Err(e) if !still_loading.is_empty() => {
            let loading: Vec<String> = still_loading
                .iter()
                .filter_map(|g| Some(format!("step {}: {}", g["step"], g["reason"].as_str()?)))
                .collect();
            return Err(format!("{e}; {}", loading.join("; ")));
        }
        Err(e) => return Err(e),
    };
    // Requests still loading at the deadline are not in the flow. The step
    // that started one says so instead of the generic reason.
    if let Some(gaps) = report["gaps"].as_array_mut() {
        gaps.retain(|g| {
            g["kind"] != "no-requests" || !still_loading.iter().any(|l| l["step"] == g["step"])
        });
        gaps.extend(still_loading);
        for g in gaps.iter_mut() {
            if let Some(g) = g.as_object_mut() {
                g.remove("kind");
            }
        }
    }
    if let Some(note) = reach_note {
        report["reachNote"] = json!(note);
    }
    Ok(report)
}

/// The single write gate: the first write a run sends that `--allow-write`
/// does not cover and no confirmation has approved.
fn uncovered_flow_write<'a>(
    flow: &'a super::flow::Flow,
    allow: &super::flow::AllowWrite,
    confirmed: &HashSet<String>,
) -> Option<&'a super::flow::Write> {
    flow.run_writes()
        .into_iter()
        .find(|w| !allow.covers(&w.id) && !confirmed.contains(&w.action()))
}

/// The policy action to confirm before the run starts. An id the flow does
/// not have is left to the run to report.
fn unconfirmed_flow_write(
    cmd: &Value,
    flow: &super::flow::Flow,
    state: &DaemonState,
) -> Option<String> {
    let allow = super::flow::AllowWrite::parse(cmd.get("allowWrite")).ok()?;
    allow.check(flow).ok()?;
    uncovered_flow_write(flow, &allow, &state.confirmed_policy_actions).map(|w| w.action())
}

async fn handle_flow_run(
    cmd: &Value,
    state: &mut DaemonState,
    flow: super::flow::Flow,
) -> Result<Value, String> {
    // Commands a run sends to the browser are not part of the recording.
    state.flow.set_suspended(true);
    let result = handle_flow_run_inner(cmd, state, flow).await;
    state.flow.set_suspended(false);
    result
}

async fn handle_flow_run_inner(
    cmd: &Value,
    state: &mut DaemonState,
    mut flow: super::flow::Flow,
) -> Result<Value, String> {
    let started = std::time::Instant::now();
    let run_deadline = started + std::time::Duration::from_millis(state.timeout_ms(cmd));
    let name = flow.name.clone();
    let name = name.as_str();
    let params = super::flow::parse_params(cmd)?;
    let requests = super::flow::prepare(&flow, &params)?;
    let allow = super::flow::AllowWrite::parse(cmd.get("allowWrite"))?;
    allow.check(&flow)?;
    if let Some(w) = uncovered_flow_write(&flow, &allow, &state.confirmed_policy_actions) {
        return Err(format!(
            "flow '{}' sends {} {} ({}); rerun with --allow-write {} to send it",
            name,
            w.method,
            w.url,
            match w.kind {
                super::flow::WriteKind::Explicit => "explicit",
                super::flow::WriteKind::Suspected => "suspected",
            },
            w.id
        ));
    }

    let filter = state.domain_filter.read().await.clone();
    let hosts = super::flow::HostPolicy::of(&flow);
    // Every request is checked before the first one is sent, on its template
    // with references unfilled; each is checked again once they are filled.
    for prepared in &requests {
        hosts
            .check(&prepared.url)
            .map_err(|e| format!("flow '{}' step {}: {}", name, prepared.step, e))?;
    }
    let client = super::flow::http_client(filter.clone(), &flow).await?;
    let results = {
        let mut senders = DaemonSenders {
            wiring: FlowWiring::new(state, &allow),
            client,
            flow: &flow,
            params: &params,
            replay_run: None,
            run_deadline,
        };
        let check = |req: &super::flow::PreparedRequest| -> Result<(), String> {
            hosts
                .check(&req.url)
                .map_err(|e| format!("flow '{}' step {}: {}", name, req.step, e))?;
            // Saved destinations follow the session's current domain
            // allowlist, not the one in force when the flow was recorded.
            match filter.as_ref().and_then(|f| f.check_url(&req.url).err()) {
                Some(reason) => Err(format!("flow '{}' step {}: {}", name, req.step, reason)),
                None => Ok(()),
            }
        };
        super::flow::run_requests(&flow, &requests, &mut senders, &check).await?
    };

    // The run's own result comes first: writes it sent happened whether or
    // not the flow file can be updated, so a save error never hides it.
    if let Some(outcome) = super::flow::RunOutcome::stopped(&results) {
        let saved = if super::flow::unverify_on_shape_change(&mut flow, &results) {
            super::flow::write_flow(&flow).err()
        } else {
            None
        };
        state.flow_stop = with_save_error(outcome.data(name), saved.as_deref());
        return Err(with_save_note(outcome.message(name), saved.as_deref()));
    }

    let shape = super::flow::Shape::from_cmd(cmd);
    if let Some(body) = results
        .iter()
        .find(|r| r.ok && r.id == flow.output)
        .and_then(|r| r.body.as_ref())
    {
        let unknown = super::flow::unknown_fields(body, &shape);
        if !unknown.is_empty() {
            return Err(format!(
                "no item has field(s) {}. Fields: {}",
                unknown.join(", "),
                flow.item_fields.join(", ")
            ));
        }
    }
    let now = chrono::Utc::now().to_rfc3339();
    let response = super::flow::finish_run(
        &mut flow,
        &results,
        &now,
        started.elapsed().as_millis(),
        &shape,
    );
    let saved = super::flow::write_flow(&flow).err();
    if response["ok"] != json!(true) {
        let outcome = super::flow::RunOutcome::failed(&results, &flow);
        state.flow_stop = with_save_error(outcome.data(name), saved.as_deref());
        return Err(with_save_note(outcome.message(name), saved.as_deref()));
    }
    let mut response = response;
    if let Some(e) = saved {
        response["saveError"] = json!(e);
    }
    Ok(response)
}

/// A run's stop data, with the error that kept the flow file from updating.
fn with_save_error(data: Option<Value>, saved: Option<&str>) -> Option<Value> {
    match (data, saved) {
        (Some(mut data), Some(e)) => {
            data["saveError"] = json!(e);
            Some(data)
        }
        (None, Some(e)) => Some(json!({ "saveError": e })),
        (data, None) => data,
    }
}

fn with_save_note(message: String, saved: Option<&str>) -> String {
    match saved {
        Some(e) => format!("{message} (the flow file was not updated: {e})"),
        None => message,
    }
}

/// The focused field's current value, when the page exposes one.
async fn flow_active_field_value(state: &DaemonState) -> Option<String> {
    let mgr = state.browser.as_ref()?;
    mgr.evaluate(
        "(() => { const e = document.activeElement; \
         return e && typeof e.value === 'string' ? e.value : null; })()",
        None,
    )
    .await
    .ok()?
    .as_str()
    .map(String::from)
}

/// What the focused element says about itself.
async fn flow_active_field_traits(state: &DaemonState) -> Option<super::flow::FieldTraits> {
    let mgr = state.browser.as_ref()?;
    let value = mgr
        .evaluate(
            "(() => { const e = document.activeElement; if (!e) return null; \
             const label = (e.labels && e.labels[0] && e.labels[0].innerText) || ''; \
             const a = (n) => (e.getAttribute && e.getAttribute(n)) || ''; \
             return { type: e.type || '', autocomplete: a('autocomplete'), \
             hint: [a('name'), e.id, a('aria-label'), a('placeholder'), label].filter(Boolean).join(' ') }; })()",
            None,
        )
        .await
        .ok()?;
    (!value.is_null()).then(|| super::flow::FieldTraits::from_value(&value))
}

/// Whether a passive step writes a field a selector names, so the field can be
/// read before the step runs: the read follows the frame the selector resolves
/// in, independent of focus. A step that types into whatever has focus cannot be
/// read that way, so it keeps its after-the-step read.
fn passive_reads_selector_field(action: &str) -> bool {
    matches!(action, "fill" | "type" | "setvalue")
}

/// The page's own description of the field a `fill`, `type`, or `setvalue`
/// writes to.
async fn flow_field_traits(
    action: &str,
    cmd: &Value,
    state: &DaemonState,
) -> Option<super::flow::FieldTraits> {
    let pastes =
        action == "clipboard" && cmd.get("operation").and_then(|v| v.as_str()) == Some("paste");
    let is_text_entry = pastes
        || matches!(action, "inserttext" | "press" | "keydown" | "keyup")
        || (action == "keyboard" && keyboard_types_text(cmd));
    if is_text_entry {
        return flow_active_field_traits(state).await;
    }
    if !matches!(action, "fill" | "type" | "setvalue") {
        return None;
    }
    let selector = cmd.get("selector").and_then(|v| v.as_str())?;
    let mgr = state.browser.as_ref()?;
    let session_id = mgr.active_session_id().ok()?.to_string();
    let value = super::element::get_field_traits(
        &mgr.client,
        &session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await
    .ok()?;
    Some(super::flow::FieldTraits::from_value(&value))
}

/// CDP `resourceType` of a flow's direct request: the type Fetch.requestPaused
/// reports for the page tier's `fetch()` (Chrome reports it as XHR).
const FLOW_DIRECT_RESOURCE_TYPE: &str = "XHR";

/// The route that answers a request: the first one, in registration order,
/// whose URL pattern and resource types match and that aborts or has a
/// response. Shared by browser interception and the flow HTTP tier.
fn select_route<'a>(
    routes: &'a [RouteEntry],
    url: &str,
    resource_type: &str,
) -> Option<&'a RouteEntry> {
    routes.iter().find(|route| {
        route_url_matches(&route.url_pattern, url)
            && (route.resource_types.is_empty()
                || route
                    .resource_types
                    .iter()
                    .any(|rt| rt.eq_ignore_ascii_case(resource_type)))
            && (route.abort || route.response.is_some())
    })
}

/// The session route that would answer this request in the page, if any.
async fn flow_routed_response(
    state: &DaemonState,
    url: &str,
) -> Option<super::flow::RoutedResponse> {
    let routes = state.routes.read().await;
    flow_route_answer(&routes, url)
}

fn flow_route_answer(routes: &[RouteEntry], url: &str) -> Option<super::flow::RoutedResponse> {
    let route = select_route(routes, url, FLOW_DIRECT_RESOURCE_TYPE)?;
    if route.abort {
        return Some(super::flow::RoutedResponse {
            abort: true,
            status: 0,
            body: String::new(),
        });
    }
    let resp = route.response.as_ref()?;
    Some(super::flow::RoutedResponse {
        abort: false,
        status: resp.status.unwrap_or(200),
        body: resp.body.clone().unwrap_or_default(),
    })
}

async fn flow_ensure_browser(state: &mut DaemonState) -> Result<(), String> {
    if let Some(error) = flow_replay_launch_error(state) {
        return Err(error);
    }
    if state.browser.is_none() {
        auto_launch(state, Vec::new()).await?;
        state.webmcp_enabled = state.settings.webmcp();
    }
    Ok(())
}

/// A write only the command replay sends: the policy file can deny it, and
/// it needs `--allow-write` or a confirmation like any other write.
fn replay_write_approved(
    state: &DaemonState,
    allow: &super::flow::AllowWrite,
    write: &super::flow::Write,
) -> Result<(), String> {
    let action = write.action();
    let confirmed = state.confirmed_policy_actions.contains(&action);
    if let Some(policy) = state.policy.as_ref() {
        match policy.check(&action) {
            PolicyResult::Allow => {}
            PolicyResult::Deny(reason) => return Err(format!("denied by policy: {}", reason)),
            PolicyResult::RequiresConfirmation if !confirmed => {
                return Err("the policy requires confirmation".to_string())
            }
            PolicyResult::RequiresConfirmation => {}
        }
    }
    if !confirmed
        && state
            .confirm_actions
            .as_ref()
            .is_some_and(|ca| ca.requires_confirmation(&action))
    {
        return Err("--confirm-actions requires confirmation".to_string());
    }
    if allow.covers(&write.id) || confirmed {
        Ok(())
    } else {
        Err(format!("rerun with --allow-write {} to allow it", write.id))
    }
}

/// The daemon behind the flow ports: the browser session, its cookies and
/// routes, and the commands a replay runs.
struct FlowWiring<'a> {
    state: &'a mut DaemonState,
    allow: &'a super::flow::AllowWrite,
    started_har: bool,
    /// The session's HAR content mode, to put back after a replay that
    /// needed bodies the mode would not keep.
    restore_content: Option<HarContentMode>,
    mark: usize,
    /// This run launched the browser it is sending from.
    launched: bool,
}

impl<'a> FlowWiring<'a> {
    fn new(state: &'a mut DaemonState, allow: &'a super::flow::AllowWrite) -> Self {
        FlowWiring {
            state,
            allow,
            started_har: false,
            restore_content: None,
            mark: 0,
            launched: false,
        }
    }
}

#[async_trait::async_trait]
impl super::flow::Browser for FlowWiring<'_> {
    async fn cookie_header(&mut self, url: &str) -> Option<String> {
        let mgr = self.state.browser.as_ref()?;
        let sid = mgr.active_session_id().ok()?;
        cookies::get_cookies(&mgr.client, sid, Some(vec![url.to_string()]))
            .await
            .ok()
            .map(|c| super::flow::cookie_header(&c))
    }

    async fn routed_response(&mut self, url: &str) -> Option<super::flow::RoutedResponse> {
        flow_routed_response(self.state, url).await
    }

    async fn tab_url(&mut self) -> Option<String> {
        match self.state.browser.as_ref() {
            Some(mgr) => mgr.get_url().await.ok(),
            None => None,
        }
    }

    async fn eval(&mut self, script: &str) -> Result<Value, String> {
        match self.state.browser.as_ref() {
            Some(mgr) => mgr.evaluate(script, None).await,
            None => Err("Browser not launched".to_string()),
        }
    }

    async fn ensure_browser(&mut self) -> Result<(), String> {
        let was_none = self.state.browser.is_none();
        flow_ensure_browser(self.state).await?;
        if was_none && self.state.browser.is_some() {
            self.launched = true;
        }
        Ok(())
    }

    async fn begin_capture(&mut self) -> Result<usize, String> {
        self.started_har = !self.state.har_recording;
        if self.started_har {
            handle_har_start(&json!({}), self.state).await?;
        }
        // Earlier tiers' responses may still be queued; they are not the
        // replay's, and they are drained before the mode changes so they
        // gain no bodies.
        let _ = self.state.drain_cdp_events_background().await;
        if !self.started_har && self.state.har_content_mode == HarContentMode::None {
            // The replay reads its answers from bodies, so it keeps them for
            // its own requests even when the session's HAR does not.
            self.restore_content = Some(HarContentMode::None);
            self.state.har_content_mode = HarContentMode::Text;
        }
        self.mark = self.state.har_entries.len();
        Ok(self.mark)
    }

    async fn run(&mut self, cmd: &Value) -> Value {
        Box::pin(execute_command(cmd, self.state)).await
    }

    async fn captured_since(&mut self, mark: usize) -> Vec<HarEntry> {
        let _ = self.state.drain_cdp_events_background().await;
        self.state.har_entries[mark.min(self.state.har_entries.len())..].to_vec()
    }

    async fn end_capture(&mut self) {
        let _ = self.state.drain_cdp_events_background().await;
        if let Some(mode) = self.restore_content.take() {
            // Entries from before the replay keep the no-body mode they had.
            let keep = self.mark.min(self.state.har_entries.len());
            for e in &mut self.state.har_entries[..keep] {
                let size = e.response_body.take().map_or(0, |b| b.len());
                e.response_body_base64 = false;
                self.state.har_body_total_bytes =
                    self.state.har_body_total_bytes.saturating_sub(size);
            }
            self.state.har_content_mode = mode;
        }
        if self.started_har {
            self.state.har_recording = false;
            self.state.har_entries.clear();
            self.state.har_body_total_bytes = 0;
        } else {
            // The session's own capture keeps only what it held before the run.
            let keep = self.mark.min(self.state.har_entries.len());
            let dropped: usize = self.state.har_entries[keep..]
                .iter()
                .map(|e| {
                    e.response_body.as_ref().map_or(0, |b| b.len())
                        + e.post_data.as_ref().map_or(0, |b| b.len())
                })
                .sum();
            self.state.har_entries.truncate(keep);
            self.state.har_body_total_bytes =
                self.state.har_body_total_bytes.saturating_sub(dropped);
        }
    }

    fn write_approved(&self, write: &super::flow::Write) -> Result<(), String> {
        replay_write_approved(self.state, self.allow, write)
    }

    fn protocol(&self) -> Option<Protocol> {
        self.state.protocol()
    }

    fn session_kind(&self) -> super::flow::SessionKind {
        if self.state.browser.is_some() {
            super::flow::SessionKind::Cdp
        } else if self.state.protocol().is_some() {
            super::flow::SessionKind::Other
        } else {
            super::flow::SessionKind::None
        }
    }

    fn launch_identity(&self) -> Option<&'static str> {
        let settings = &self.state.settings;
        let options = settings.launch_options();
        if options.profile.is_some() {
            Some("profile")
        } else if options.storage_state.is_some() {
            Some("state")
        } else if settings.restore().key.is_some() {
            Some("restore")
        } else if settings.connection() != Connection::Local {
            Some("attach")
        } else {
            None
        }
    }

    fn launched_by_run(&self) -> bool {
        self.launched
    }
}

/// One sender per tier over the same daemon wiring.
struct DaemonSenders<'a> {
    wiring: FlowWiring<'a>,
    client: super::flow::HttpClients,
    flow: &'a super::flow::Flow,
    params: &'a [(String, String)],
    replay_run: Option<super::flow::ReplayRun>,
    /// When the run must be done, so the CLI is still waiting for it.
    run_deadline: std::time::Instant,
}

#[async_trait::async_trait]
impl super::flow::Senders for DaemonSenders<'_> {
    async fn send(
        &mut self,
        tier: super::flow::Tier,
        req: &super::flow::PreparedRequest,
        ctx: &super::flow::SendCtx<'_>,
    ) -> super::flow::TierResult {
        use super::flow::{http, page, replay, Tier};
        match tier {
            Tier::Http => http::send(&self.client, &mut self.wiring, req, self.run_deadline).await,
            Tier::Page => page::send(self.flow, &mut self.wiring, req, self.run_deadline).await,
            Tier::Replay => {
                replay::send(
                    self.flow,
                    self.params,
                    &mut self.wiring,
                    &mut self.replay_run,
                    req,
                    ctx,
                    self.run_deadline,
                )
                .await
            }
        }
    }

    fn replay_ran(&self) -> bool {
        self.replay_run.is_some()
    }
}

fn attach_flow_availability<'a>(
    resp: &'a mut Value,
    action: &'a str,
    state: &'a mut DaemonState,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(add_flow_availability(resp, action, state))
}

async fn add_flow_availability(resp: &mut Value, action: &str, state: &mut DaemonState) {
    if !super::flow::wants_hint(action, resp) {
        return;
    }
    let url = match state.browser.as_ref() {
        Some(mgr) => mgr.get_url().await.ok(),
        None => None,
    };
    super::flow::attach_availability(
        resp,
        url.as_deref(),
        &mut state.flow_hinted,
        state.flow.saved(),
    );
}

fn handle_flow_list(cmd: &Value) -> Result<Value, String> {
    let origin = cmd.get("origin").and_then(|v| v.as_str());
    Ok(json!({ "flows": super::flow::list_flows(origin) }))
}

// ---------------------------------------------------------------------------
// HAR serialization helpers
// ---------------------------------------------------------------------------

/// Convert a `HarEntry` (collected from CDP events) into a HAR 1.2 entry object.
fn har_entry_to_json(e: &HarEntry) -> Value {
    let started_date_time = har_wall_time_to_rfc3339(e.wall_time);

    let request_cookies = e
        .request_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| har_parse_request_cookies(v))
        .unwrap_or_default();

    let query_string = har_parse_query_string(&e.url);

    let req_headers: Vec<Value> = e
        .request_headers
        .iter()
        .map(|(k, v)| json!({ "name": k, "value": v }))
        .collect();

    let resp_cookies: Vec<Value> = e
        .response_headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| {
            // Split on ';' first to discard attributes (Path, HttpOnly, etc.),
            // then split on '=' once to separate name from value.
            let name_value = v.split(';').next().unwrap_or("");
            let (name, value) = name_value.split_once('=').unwrap_or((name_value, ""));
            json!({ "name": name.trim(), "value": value.trim() })
        })
        .collect();

    let resp_headers: Vec<Value> = e
        .response_headers
        .iter()
        .map(|(k, v)| json!({ "name": k, "value": v }))
        .collect();

    let (timings, total_time) = e
        .response_started_timestamp
        .zip(e.response_completed_timestamp)
        .map(|(started, completed)| har_compute_bidi_timings(e.wall_time, started, completed))
        .unwrap_or_else(|| {
            har_compute_timings(e.cdp_timing.as_ref(), e.loading_finished_timestamp)
        });

    let mime_type = if e.mime_type.is_empty() {
        "application/octet-stream"
    } else {
        e.mime_type.as_str()
    };

    let post_content_type = e
        .request_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("text/plain")
        .to_string();

    let mut request = json!({
        "method": e.method,
        "url": e.url,
        "httpVersion": e.http_version,
        "cookies": request_cookies,
        "headers": req_headers,
        "queryString": query_string,
        "headersSize": -1,
        "bodySize": e.request_body_size,
    });
    if let Some(body) = &e.post_data {
        request["postData"] = json!({ "mimeType": post_content_type, "text": body });
    }

    let mut content = json!({
        "size": e.response_body_size,
        "mimeType": mime_type,
    });
    if let Some(body) = &e.response_body {
        content["text"] = json!(body);
        if e.response_body_base64 {
            content["encoding"] = json!("base64");
        }
    }

    let mut entry = json!({
        "startedDateTime": started_date_time,
        "time": total_time,
        "request": request,
        "response": {
            "status": e.status.unwrap_or(0),
            "statusText": e.status_text,
            "httpVersion": e.http_version,
            "cookies": resp_cookies,
            "headers": resp_headers,
            "content": content,
            "redirectURL": e.redirect_url,
            "headersSize": -1,
            "bodySize": e.response_body_size,
        },
        "cache": {},
        "timings": timings,
        "_resourceType": e.resource_type,
    });
    if let Some(error) = &e.error {
        entry["_error"] = json!(error);
    }
    entry
}

/// Convert a CDP headers object (`{ "Name": "value", ... }`) into a bounded flat
/// `Vec<(name, value)>` preserving insertion order.
fn har_extract_headers(headers_val: Option<&Value>) -> Vec<(String, String)> {
    network::clip_cdp_headers(headers_val)
}

/// The entry a `Network.requestWillBeSent` event starts, for a HAR recording
/// or a passive one. Both buffers hold the same shape; only the recording
/// flags decide where it goes and how much of it is kept.
fn har_entry_from_request(params: &Value, request: &Value, request_id: &str) -> HarEntry {
    let post_data = request
        .get("postData")
        .and_then(|v| v.as_str())
        .map(String::from);
    let request_body_size = post_data.as_ref().map(|s| s.len() as i64).unwrap_or(0);
    HarEntry {
        request_id: request_id.to_string(),
        wall_time: params
            .get("wallTime")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        method: request
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_string(),
        url: request
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        request_headers: har_extract_headers(request.get("headers")),
        post_data,
        request_body_size,
        resource_type: params
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("Other")
            .to_string(),
        http_version: "HTTP/1.1".to_string(),
        response_body_size: -1,
        ..HarEntry::default()
    }
}

/// Whether a MIME type is text-like enough to embed as HAR `content.text`
/// under [`HarContentMode::Text`].
pub(crate) fn har_mime_is_text(mime: &str) -> bool {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/x-www-form-urlencoded"
                | "application/graphql"
        )
}

/// Map a CDP `response.protocol` value to an HTTP-version string as required
/// by the HAR spec (e.g. `"h2"` → `"HTTP/2.0"`).
pub(crate) fn har_cdp_protocol_to_http_version(protocol: &str) -> String {
    match protocol.to_ascii_lowercase().as_str() {
        "h2" => "HTTP/2.0".to_string(),
        "h3" => "HTTP/3.0".to_string(),
        "http/1.0" => "HTTP/1.0".to_string(),
        _ => "HTTP/1.1".to_string(),
    }
}

/// Parse query-string parameters from a URL into a HAR `queryString` array.
fn har_parse_query_string(url_str: &str) -> Vec<Value> {
    url::Url::parse(url_str)
        .map(|u| {
            u.query_pairs()
                .map(|(k, v)| json!({ "name": k.as_ref(), "value": v.as_ref() }))
                .collect()
        })
        .unwrap_or_default()
}

/// Parse a `Cookie: name1=val1; name2=val2` header value into HAR cookie objects.
fn har_parse_request_cookies(cookie_header: &str) -> Vec<Value> {
    cookie_header
        .split(';')
        .filter_map(|pair| {
            let pair = pair.trim();
            if pair.is_empty() {
                return None;
            }
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some(json!({ "name": name.trim(), "value": value.trim() }))
        })
        .collect()
}

/// Copies a CDP `Response` (from `responseReceived` or a `redirectResponse`)
/// onto its tracked request.
fn tracked_fill_response(tracker: &mut RequestTracker, request_id: &str, response: &Value) {
    let status = response.get("status").and_then(|v| v.as_i64());
    let mime_type = response.get("mimeType").and_then(|v| v.as_str());
    let headers = response
        .get("headers")
        .map(|h| network::clip_cdp_header_object(Some(h)));
    tracker.attach_response(request_id, status, mime_type, headers);
}

/// Copies a CDP `Response` (from `responseReceived` or a `redirectResponse`)
/// onto its HAR entry.
fn har_fill_response(entry: &mut HarEntry, response: &Value) {
    entry.status = response.get("status").and_then(|v| v.as_i64());
    entry.status_text = network::clip(
        response
            .get("statusText")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        network::MAX_REQUEST_LABEL_BYTES,
    );
    entry.mime_type = network::clip(
        response
            .get("mimeType")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        network::MAX_REQUEST_LABEL_BYTES,
    );
    entry.http_version = response
        .get("protocol")
        .and_then(|v| v.as_str())
        .map(har_cdp_protocol_to_http_version)
        .unwrap_or_else(|| "HTTP/1.1".to_string());
    entry.response_headers = har_extract_headers(response.get("headers"));
    entry.redirect_url = entry
        .response_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
        .map(|(_, v)| network::clip(v, network::MAX_REQUEST_URL_BYTES))
        .unwrap_or_default();
    entry.response_body_size = response
        .get("encodedDataLength")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    entry.cdp_timing = response.get("timing").cloned();
    entry.remote_addr = response_remote_addr(response);
}

fn response_remote_addr(response: &Value) -> Option<std::net::SocketAddr> {
    response
        .get("remoteIPAddress")
        .and_then(|v| v.as_str())
        .and_then(|ip| {
            ip.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .ok()
        })
        .zip(
            response
                .get("remotePort")
                .and_then(|v| v.as_u64())
                .and_then(|p| u16::try_from(p).ok()),
        )
        .map(|(ip, port)| std::net::SocketAddr::new(ip, port))
}

/// The failure text a `Network.loadingFailed` event reports, from its error, block reason, CORS
/// status, and cancellation.
fn loading_failure(params: &Value) -> String {
    let field = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let error = field("errorText");
    let mut failure = error.unwrap_or("Failed").to_string();
    if let Some(reason) = field("blockedReason") {
        failure.push_str(&format!(" (blocked: {reason})"));
    }
    if let Some(cors) = params
        .get("corsErrorStatus")
        .and_then(|status| status.get("corsError"))
        .and_then(Value::as_str)
        .filter(|cors| !cors.is_empty())
    {
        failure.push_str(&format!(" ({cors})"));
    }
    if params
        .get("canceled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && matches!(error, None | Some("net::ERR_ABORTED"))
    {
        failure.push_str(" (canceled)");
    }
    failure
}

/// Records a failed request on the HAR entry and tracked request that hold it.
pub(crate) fn note_request_failure(
    entry: Option<&mut HarEntry>,
    tracked: Option<&mut RequestTracker>,
    request_id: &str,
    error: &str,
    finished: Option<f64>,
) {
    if let Some(entry) = entry.filter(|entry| entry.loading_finished_timestamp.is_none()) {
        let clipped = network::clip(error, network::MAX_REQUEST_LABEL_BYTES);
        if entry.status.is_none() {
            entry.status = Some(0);
            entry.status_text = clipped.clone();
        }
        entry.error = Some(clipped);
        entry.loading_finished_timestamp = finished.or(Some(0.0));
    }
    if let Some(tracked) = tracked {
        tracked.attach_failure(request_id, error);
    }
}

/// Compute HAR `timings` and total `time` (ms) from a CDP `ResourceTiming`
/// object and the optional `Network.loadingFinished` monotonic timestamp.
///
/// CDP timing values are milliseconds relative to `requestTime` (seconds since
/// browser start). A value of `-1` means the phase did not occur.
fn har_compute_timings(
    cdp_timing: Option<&Value>,
    loading_finished_ts: Option<f64>,
) -> (Value, f64) {
    let Some(t) = cdp_timing else {
        return (json!({ "send": 0, "wait": 0, "receive": 0 }), 0.0);
    };

    let get = |key: &str| t.get(key).and_then(|v| v.as_f64()).unwrap_or(-1.0);

    let request_time = get("requestTime");
    let dns_start = get("dnsStart");
    let dns_end = get("dnsEnd");
    let connect_start = get("connectStart");
    let connect_end = get("connectEnd");
    let ssl_start = get("sslStart");
    let ssl_end = get("sslEnd");
    let send_start = get("sendStart");
    let send_end = get("sendEnd");
    let recv_headers_start = get("receiveHeadersStart");
    let recv_headers_end = get("receiveHeadersEnd");

    let dns = if dns_start >= 0.0 && dns_end >= 0.0 {
        dns_end - dns_start
    } else {
        -1.0
    };
    let connect = if connect_start >= 0.0 && connect_end >= 0.0 {
        connect_end - connect_start
    } else {
        -1.0
    };
    let ssl = if ssl_start >= 0.0 && ssl_end >= 0.0 {
        ssl_end - ssl_start
    } else {
        -1.0
    };
    let send = (send_end - send_start).max(0.0);

    // wait: end of sending → first byte of response headers.
    let wait_end = if recv_headers_start >= 0.0 {
        recv_headers_start
    } else {
        recv_headers_end
    };
    let wait = if send_end >= 0.0 && wait_end >= send_end {
        wait_end - send_end
    } else {
        0.0
    };

    // receive: first response byte → loading complete.
    // requestTime (seconds) + recv_headers_end (ms) / 1000 = absolute headers-end timestamp.
    let receive = loading_finished_ts
        .filter(|_| request_time >= 0.0 && recv_headers_end >= 0.0)
        .map(|lf_ts| {
            let recv_start_abs = request_time + recv_headers_end / 1000.0;
            ((lf_ts - recv_start_abs) * 1000.0).max(0.0)
        })
        .unwrap_or(0.0);

    let blocked = if dns_start > 0.0 {
        dns_start
    } else if connect_start > 0.0 {
        connect_start
    } else if send_start > 0.0 {
        send_start
    } else {
        -1.0
    };

    let total: f64 = [
        if blocked > 0.0 { blocked } else { 0.0 },
        if dns >= 0.0 { dns } else { 0.0 },
        if connect >= 0.0 { connect } else { 0.0 },
        send,
        wait,
        receive,
    ]
    .iter()
    .sum();

    let mut timings = json!({ "send": send, "wait": wait, "receive": receive });
    if blocked > 0.0 {
        timings["blocked"] = json!(blocked);
    }
    if dns >= 0.0 {
        timings["dns"] = json!(dns);
    }
    if connect >= 0.0 {
        timings["connect"] = json!(connect);
    }
    if ssl >= 0.0 {
        timings["ssl"] = json!(ssl);
    }

    (timings, total)
}

fn har_compute_bidi_timings(started: f64, response_started: f64, completed: f64) -> (Value, f64) {
    let millis = |end: f64, start: f64| ((end - start) * 1000.0).max(0.0);
    (
        json!({
            "send": 0,
            "wait": millis(response_started, started),
            "receive": millis(completed, response_started),
        }),
        millis(completed, started),
    )
}

/// Format a Unix epoch timestamp (seconds, fractional) as RFC 3339 using the
/// `time` crate, e.g. `"2024-03-17T10:30:00.456Z"`.
fn har_wall_time_to_rfc3339(wall_time: f64) -> String {
    if wall_time > 0.0 {
        let nanos = (wall_time * 1_000_000_000.0).round() as i128;
        if let Ok(dt) = OffsetDateTime::from_unix_timestamp_nanos(nanos) {
            if let Ok(s) = dt.format(&Rfc3339) {
                return s;
            }
        }
    }
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn har_output_path(explicit_path: Option<&str>) -> String {
    match explicit_path {
        Some(path) => path.to_string(),
        None => {
            let dir = get_har_dir();
            let _ = std::fs::create_dir_all(&dir);
            dir.join(format!("har-{}.har", unix_timestamp_millis()))
                .to_string_lossy()
                .to_string()
        }
    }
}

fn get_har_dir() -> PathBuf {
    if let Some(home) = std::env::home_dir() {
        home.join(".agent-browser").join("tmp").join("har")
    } else {
        std::env::temp_dir().join("agent-browser").join("har")
    }
}

fn unix_timestamp_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

async fn har_browser_metadata(state: &DaemonState) -> Option<Value> {
    if let Some(ff) = state.bidi.as_ref() {
        return Some(json!({ "name": ff.browser_name, "version": ff.browser_version }));
    }
    let mgr = state.browser.as_ref()?;
    if !mgr.is_connection_alive().await {
        return None;
    }

    let version = mgr
        .client
        .send_command_no_params("Browser.getVersion", None)
        .await
        .ok()?;
    browser_metadata_from_version(&version)
}

fn browser_metadata_from_version(version: &Value) -> Option<Value> {
    let product = version.get("product").and_then(|v| v.as_str())?;
    let (name, browser_version) = product.split_once('/').unwrap_or((product, ""));
    Some(json!({
        "name": name,
        "version": browser_version,
    }))
}

// ---------------------------------------------------------------------------
// Fetch interception resolver (domain filter + routes + origin headers)
// ---------------------------------------------------------------------------

fn collapse_wildcards(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut last_was_star = false;
    for ch in pattern.chars() {
        if ch == '*' {
            if !last_was_star {
                out.push(ch);
            }
            last_was_star = true;
        } else {
            out.push(ch);
            last_was_star = false;
        }
    }
    out
}

/// Status, headers and base64 body for a mocked route response. A mock gets
/// CORS headers only for the origin the route allows (`--allow-origin`), so a
/// page from any other origin cannot read it.
pub(crate) fn mocked_response(
    resp: &RouteResponse,
    request_headers: Option<&serde_json::Map<String, Value>>,
) -> (u16, Vec<Value>, String) {
    let status = resp.status.unwrap_or(200);
    let body_str = resp.body.as_deref().unwrap_or("");
    let encoded = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        body_str.as_bytes(),
    );
    let mut headers = vec![];
    let route_sets = |name: &str| {
        resp.headers
            .as_ref()
            .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case(name)))
    };
    // A JSON body with no content type is labeled as JSON, so the
    // page and HAR capture read it as JSON.
    let content_type = resp.content_type.clone().or_else(|| {
        if route_sets("content-type") {
            return None;
        }
        serde_json::from_str::<Value>(body_str)
            .is_ok()
            .then(|| "application/json".to_string())
    });
    if let Some(ct) = &content_type {
        headers.push(json!({ "name": "Content-Type", "value": ct }));
    }
    if let Some(h) = &resp.headers {
        for (k, v) in h {
            headers.push(json!({ "name": k, "value": v }));
        }
    }
    let header = |name: &str| {
        request_headers.and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .and_then(|(_, v)| v.as_str())
                .map(String::from)
        })
    };
    let has_acao = route_sets("access-control-allow-origin");
    let origin = header("origin")
        .or_else(|| {
            header("referer")
                .and_then(|r| url::Url::parse(&r).ok())
                .map(|u| u.origin().ascii_serialization())
        })
        .filter(|o| {
            resp.allow_origin
                .as_deref()
                .is_some_and(|allowed| allowed.trim_end_matches('/') == o)
        });
    let preflight = header("access-control-request-method");
    if let (false, Some(origin)) = (has_acao, &origin) {
        let mut add = |name: &str, value: &str| {
            if !route_sets(name) {
                headers.push(json!({ "name": name, "value": value }));
            }
        };
        add("Access-Control-Allow-Origin", origin);
        add("Access-Control-Allow-Credentials", "true");
        if let Some(method) = &preflight {
            add("Access-Control-Allow-Methods", method);
            if let Some(h) = header("access-control-request-headers") {
                add("Access-Control-Allow-Headers", &h);
            }
        }
    }
    let (status, encoded) = if preflight.is_some() && !has_acao && origin.is_some() {
        (204, String::new())
    } else {
        (status, encoded)
    };
    (status, headers, encoded)
}

pub(crate) fn route_url_matches(pattern: &str, url: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return url.contains(pattern);
    }

    let pattern = collapse_wildcards(pattern);
    let parts: Vec<&str> = pattern.split('*').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }

    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    let mut pos = 0usize;
    let mut idx = 0usize;

    if anchored_start {
        let first = parts[0];
        if !url.starts_with(first) {
            return false;
        }
        pos = first.len();
        idx = 1;
    }

    while idx < parts.len() {
        let part = parts[idx];
        let Some(found) = url[pos..].find(part) else {
            return false;
        };
        pos += found + part.len();
        idx += 1;
    }

    if anchored_end {
        if let Some(last) = parts.last() {
            return url.ends_with(last);
        }
    }

    true
}

async fn resolve_fetch_paused(
    client: &CdpClient,
    domain_filter: Option<&DomainFilter>,
    routes: &[RouteEntry],
    origin_headers: &HashMap<String, HashMap<String, String>>,
    blocked_documents: &std::sync::Mutex<HashMap<String, String>>,
    offline_download: bool,
    paused: &FetchPausedRequest,
) {
    let session_id = &paused.session_id;

    // Domain filter check (takes priority over routes and origin headers)
    if let Some(filter) = domain_filter {
        if let Ok(parsed) = url::Url::parse(&paused.url) {
            let scheme = parsed.scheme();
            let enforce_host = matches!(scheme, "http" | "https" | "ws" | "wss");
            if !enforce_host {
                if paused.resource_type.eq_ignore_ascii_case("document") {
                    let _ = client
                        .send_command(
                            "Fetch.failRequest",
                            Some(json!({
                                "requestId": paused.request_id,
                                "errorReason": "BlockedByClient"
                            })),
                            Some(session_id),
                        )
                        .await;
                } else {
                    let _ = client
                        .send_command(
                            "Fetch.continueRequest",
                            Some(json!({ "requestId": paused.request_id })),
                            Some(session_id),
                        )
                        .await;
                }
                return;
            }

            if let Some(hostname) = parsed.host_str() {
                if !filter.is_allowed(hostname) {
                    if paused.resource_type.eq_ignore_ascii_case("document") {
                        blocked_documents
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(paused.frame_id.clone(), paused.url.clone());
                        let error_body = format!(
                            "<html><body><h1>Blocked</h1><p>Navigation to {} is not allowed by domain filter.</p></body></html>",
                            hostname
                        );
                        let encoded = base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            error_body.as_bytes(),
                        );
                        let _ = client
                            .send_command(
                                "Fetch.fulfillRequest",
                                Some(json!({
                                    "requestId": paused.request_id,
                                    "responseCode": 403,
                                    "responseHeaders": [
                                        { "name": "Content-Type", "value": "text/html" },
                                    ],
                                    "body": encoded,
                                })),
                                Some(session_id),
                            )
                            .await;
                    } else {
                        let _ = client
                            .send_command(
                                "Fetch.failRequest",
                                Some(json!({
                                    "requestId": paused.request_id,
                                    "errorReason": "BlockedByClient"
                                })),
                                Some(session_id),
                            )
                            .await;
                    }
                    return;
                }
            }
        }
    }

    // Route matching
    if let Some(route) = select_route(routes, &paused.url, &paused.resource_type) {
        if route.abort {
            let _ = client
                .send_command(
                    "Fetch.failRequest",
                    Some(json!({
                        "requestId": paused.request_id,
                        "errorReason": "Failed"
                    })),
                    Some(session_id),
                )
                .await;
            return;
        }

        if let Some(ref resp) = route.response {
            let (status, headers, encoded) = mocked_response(resp, paused.request_headers.as_ref());
            let _ = client
                .send_command(
                    "Fetch.fulfillRequest",
                    Some(json!({
                        "requestId": paused.request_id,
                        "responseCode": status,
                        "responseHeaders": headers,
                        "body": encoded,
                    })),
                    Some(session_id),
                )
                .await;
            return;
        }
    }

    // Nothing local answered this pause, so it would go to the network. While
    // offline, a browser-process download must not: it already left the page
    // network stack that `Network.emulateNetworkConditions` covers, so failing
    // it here is what keeps `set offline on` from saving the file (#2882).
    // Routes above already returned, so a mocked route still answers offline.
    if offline_download {
        let _ = client
            .send_command(
                "Fetch.failRequest",
                Some(json!({
                    "requestId": paused.request_id,
                    "errorReason": "InternetDisconnected"
                })),
                Some(session_id),
            )
            .await;
        return;
    }

    // No matching route — continue, injecting origin-scoped headers if applicable.
    let extra = url::Url::parse(&paused.url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .and_then(|o| origin_headers.get(&o));

    if let Some(extra_headers) = extra {
        // Merge original request headers with extra headers.
        // Fetch.continueRequest replaces (not merges), so include originals.
        let mut combined: Vec<Value> = Vec::new();
        if let Some(ref orig) = paused.request_headers {
            for (k, v) in orig {
                if !extra_headers.keys().any(|ek| ek.eq_ignore_ascii_case(k)) {
                    if let Some(s) = v.as_str() {
                        combined.push(json!({ "name": k, "value": s }));
                    }
                }
            }
        }
        for (k, v) in extra_headers {
            combined.push(json!({ "name": k, "value": v }));
        }
        let _ = client
            .send_command(
                "Fetch.continueRequest",
                Some(json!({ "requestId": paused.request_id, "headers": combined })),
                Some(session_id),
            )
            .await;
    } else {
        let _ = client
            .send_command(
                "Fetch.continueRequest",
                Some(json!({ "requestId": paused.request_id })),
                Some(session_id),
            )
            .await;
    }
}

// ---------------------------------------------------------------------------
// Route handlers
// ---------------------------------------------------------------------------

/// Build the Fetch.enable patterns list from current routes, domain filter,
/// origin headers, and offline mode.  When any of those needs every request, a
/// wildcard pattern is included. Offline mode needs it because a
/// browser-process download matches no route and never enters the page network
/// stack that network emulation covers.
async fn build_fetch_patterns(state: &DaemonState) -> Vec<Value> {
    let routes = state.routes.read().await;
    let mut patterns: Vec<Value> = routes
        .iter()
        .map(|r| json!({ "urlPattern": collapse_wildcards(&r.url_pattern) }))
        .collect();
    let has_domain_filter = state.domain_filter.read().await.is_some();
    let has_origin_headers = !state.origin_headers.read().await.is_empty();
    let has_proxy_creds = state.proxy_credentials.read().await.is_some();
    let has_poppy_guard = state.poppy_guard.read().await.is_some();
    let offline = state.session_setup.offline.unwrap_or(false);
    if (has_domain_filter || has_origin_headers || has_proxy_creds || has_poppy_guard || offline)
        && !patterns.iter().any(|p| p["urlPattern"] == "*")
    {
        patterns.push(json!({ "urlPattern": "*" }));
    }
    if has_poppy_guard {
        patterns.push(json!({ "urlPattern": "*", "requestStage": "Response" }));
    }
    patterns
}

/// Build the full Fetch.enable params object, including `handleAuthRequests`
/// when proxy credentials are configured.
async fn build_fetch_enable_params(state: &DaemonState, patterns: Vec<Value>) -> Value {
    let has_proxy_creds =
        state.proxy_credentials.read().await.is_some() || state.poppy_guard.read().await.is_some();
    if has_proxy_creds {
        json!({ "patterns": patterns, "handleAuthRequests": true })
    } else {
        json!({ "patterns": patterns })
    }
}

/// Enables or disables Fetch interception on `session_id` to match the
/// current routes, domain filter, origin headers, proxy credentials and
/// `poppy join` guard.
pub(super) async fn sync_fetch_interception(
    state: &DaemonState,
    session_id: &str,
) -> Result<(), String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let patterns = build_fetch_patterns(state).await;
    if patterns.is_empty() {
        mgr.client
            .send_command("Fetch.disable", None, Some(session_id))
            .await?;
    } else {
        let params = build_fetch_enable_params(state, patterns).await;
        mgr.client
            .send_command("Fetch.enable", Some(params), Some(session_id))
            .await?;
    }
    Ok(())
}

fn parse_route_response(cmd: &Value) -> Option<RouteResponse> {
    cmd.get("response")
        .and_then(|v| {
            if v.is_null() {
                return None;
            }
            Some(RouteResponse {
                status: v.get("status").and_then(|s| s.as_u64()).map(|s| s as u16),
                body: v.get("body").and_then(|s| s.as_str()).map(String::from),
                content_type: v
                    .get("contentType")
                    .and_then(|s| s.as_str())
                    .map(String::from),
                allow_origin: v
                    .get("allowOrigin")
                    .and_then(|s| s.as_str())
                    .map(String::from),
                headers: v.get("headers").and_then(|h| {
                    h.as_object().map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                }),
            })
        })
        .or_else(|| {
            cmd.get("body")
                .and_then(|v| v.as_str())
                .map(|body| RouteResponse {
                    status: None,
                    body: Some(body.to_string()),
                    content_type: None,
                    headers: None,
                    allow_origin: cmd
                        .get("allowOrigin")
                        .and_then(|s| s.as_str())
                        .map(String::from),
                })
        })
}

async fn handle_route(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let session_id = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .active_session_id()?
        .to_string();
    let url_pattern = add_route(cmd, state).await?;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let patterns = build_fetch_patterns(state).await;
    let params = build_fetch_enable_params(state, patterns).await;
    mgr.client
        .send_command("Fetch.enable", Some(params), Some(&session_id))
        .await?;

    Ok(json!({ "routed": url_pattern }))
}

/// Parses a `route` command and appends it to the shared route list. Returns the URL pattern.
pub(crate) async fn add_route(cmd: &Value, state: &DaemonState) -> Result<String, String> {
    let url_pattern = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url' parameter")?
        .to_string();
    let abort = cmd.get("abort").and_then(|v| v.as_bool()).unwrap_or(false);

    let resource_types: Vec<String> = cmd
        .get("resourceType")
        .or_else(|| cmd.get("resourceTypes"))
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(
                    s.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect(),
                )
            } else {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
            }
        })
        .unwrap_or_default();

    let response = parse_route_response(cmd);

    {
        let mut routes = state.routes.write().await;
        routes.push(RouteEntry {
            url_pattern: url_pattern.clone(),
            response,
            abort,
            resource_types,
        });
    }
    Ok(url_pattern)
}

async fn handle_unroute(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let label = remove_routes(cmd, state).await;

    let patterns = build_fetch_patterns(state).await;
    if patterns.is_empty() {
        mgr.client
            .send_command("Fetch.disable", None, Some(&session_id))
            .await?;
    } else {
        let params = build_fetch_enable_params(state, patterns).await;
        mgr.client
            .send_command("Fetch.enable", Some(params), Some(&session_id))
            .await?;
    }

    Ok(json!({ "unrouted": label }))
}

/// Removes the routes named by an `unroute` command, or all of them. Returns the label to report.
pub(crate) async fn remove_routes(cmd: &Value, state: &DaemonState) -> String {
    let url = cmd.get("url").and_then(|v| v.as_str());
    let mut routes = state.routes.write().await;
    match url {
        Some(pattern) => routes.retain(|r| r.url_pattern != pattern),
        None => routes.clear(),
    }
    url.unwrap_or("all").to_string()
}

pub fn matches_status_filter(status: Option<i64>, filter: &str) -> bool {
    let Some(code) = status else { return false };
    let f = filter.to_lowercase();
    if let Ok(exact) = f.parse::<i64>() {
        return code == exact;
    }
    if f.len() == 3 && f.ends_with("xx") {
        if let Ok(prefix) = f[..1].parse::<i64>() {
            return code / 100 == prefix;
        }
    }
    if let Some((lo, hi)) = f.split_once('-') {
        if let (Ok(lo), Ok(hi)) = (lo.parse::<i64>(), hi.parse::<i64>()) {
            return code >= lo && code <= hi;
        }
    }
    false
}

pub(crate) async fn handle_requests(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if cmd.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
        state.tracked_requests.clear();
        return Ok(json!({ "cleared": true }));
    }

    if !state.request_tracking {
        state.request_tracking = true;
        state.refresh_active_iframe_sessions().await;
        if let Some(ref mgr) = state.browser {
            if let Ok(session_id) = mgr.active_session_id() {
                let _ = mgr
                    .client
                    .send_command_no_params("Network.enable", Some(session_id))
                    .await;
            }
        }
    }

    let filter = cmd.get("filter").and_then(|v| v.as_str());
    let type_filter = cmd.get("type").and_then(|v| v.as_str());
    let method_filter = cmd.get("method").and_then(|v| v.as_str());
    let status_filter = cmd.get("status").and_then(|v| v.as_str());

    let type_list: Vec<String> = type_filter
        .map(|t| t.split(',').map(|s| s.trim().to_lowercase()).collect())
        .unwrap_or_default();

    let requests: Vec<&TrackedRequest> = state
        .tracked_requests
        .iter()
        .filter(|r| {
            if let Some(f) = filter {
                if !r.url.contains(f) {
                    return false;
                }
            }
            if !type_list.is_empty() && !type_list.contains(&r.resource_type.to_lowercase()) {
                return false;
            }
            if let Some(m) = method_filter {
                if !r.method.eq_ignore_ascii_case(m) {
                    return false;
                }
            }
            if let Some(s) = status_filter {
                if !matches_status_filter(r.status, s) {
                    return false;
                }
            }
            true
        })
        .collect();

    Ok(json!({ "requests": requests }))
}

pub(crate) async fn handle_request_detail(
    cmd: &Value,
    state: &mut DaemonState,
) -> Result<Value, String> {
    let request_id = cmd
        .get("requestId")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'requestId' parameter")?;

    // Redirect hops share a request id; the last one is the response a body
    // belongs to.
    let entry = state
        .tracked_requests
        .iter()
        .rev()
        .find(|r| r.request_id == request_id)
        .ok_or("Request not found")?;

    let mut result = serde_json::to_value(entry).unwrap_or(json!({}));

    if let Some(ref mgr) = state.browser {
        if let Ok(session_id) = mgr.active_session_id() {
            if let Ok(body_result) = mgr
                .client
                .send_command(
                    "Network.getResponseBody",
                    Some(json!({ "requestId": request_id })),
                    Some(session_id),
                )
                .await
            {
                let base64_encoded = body_result
                    .get("base64Encoded")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let body = body_result
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if base64_encoded {
                    result["responseBody"] = json!(format!("[base64, {} chars]", body.len()));
                } else {
                    result["responseBody"] = json!(body);
                }
            }
        }
    }

    Ok(result)
}

async fn handle_http_credentials(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let username = cmd
        .get("username")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'username' parameter")?;
    let password = cmd
        .get("password")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'password' parameter")?;

    let encoded = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        format!("{}:{}", username, password),
    );

    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), format!("Basic {}", encoded));
    network::set_extra_headers(&mgr.client, &session_id, &headers).await?;
    // Network.setExtraHTTPHeaders replaces the target's complete global
    // header set, so keep the same replacement ready for tabs opened later.
    state.session_setup.extra_headers = Some(headers);

    Ok(json!({ "set": true }))
}

// ---------------------------------------------------------------------------
// Auth handlers
// ---------------------------------------------------------------------------

struct AuthLoginElement {
    backend_node_id: i64,
}

/// Main-world pre-write checks. Nothing is written here and no origin decision
/// is made here; the outcome only decides whether the isolated-world fill may
/// proceed. Page method overrides stay visible in this world so tampering still
/// fails closed.
const AUTH_LOGIN_PROBE_JS: &str = r#"function() {
    const doc = this.ownerDocument;
    const win = doc && doc.defaultView;
    if (!win || win !== window) return 'document-changed';
    if (!this.isConnected) return 'document-changed';
    const editable = () => this.isConnected &&
        !this.matches(':disabled') && !this.readOnly;
    const focused = () => editable() &&
        this.ownerDocument.activeElement === this;
    if (!editable()) return 'unusable';
    this.focus();
    if (!focused()) return 'unusable';
    if (typeof this.select === 'function') {
        this.select();
    } else if (this.isContentEditable ||
        this.contentEditable === 'true' ||
        this.contentEditable === 'plaintext-only') {
        const range = this.ownerDocument.createRange();
        range.selectNodeContents(this);
        const selection = this.ownerDocument.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
    } else {
        return 'unusable';
    }
    if (!focused()) return 'unusable';
    return typeof this.ownerDocument.execCommand === 'function'
        ? 'ready-exec' : 'ready-native';
}"#;

/// Isolated-world write. Page globals and page wrappers cannot alter these
/// checks or intercept the insertion.
const AUTH_LOGIN_FILL_JS: &str = r#"function(value, expectedOrigin, useNativeEdit) {
    const doc = this.ownerDocument;
    const win = doc && doc.defaultView;
    if (!win || win !== window) return 'document-changed';
    if (!this.isConnected) return 'document-changed';
    if (String(doc.location.origin) !== expectedOrigin) return 'origin-mismatch';
    const editable = () => this.isConnected &&
        !this.matches(':disabled') && !this.readOnly;
    const focused = () => editable() &&
        this.ownerDocument.activeElement === this;
    if (!editable()) return 'unusable';
    this.focus();
    if (!focused()) return 'unusable';
    if (typeof this.select === 'function') {
        this.select();
    } else if (this.isContentEditable ||
        this.contentEditable === 'true' ||
        this.contentEditable === 'plaintext-only') {
        const range = this.ownerDocument.createRange();
        range.selectNodeContents(this);
        const selection = this.ownerDocument.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
    } else {
        return 'unusable';
    }
    if (!focused()) return 'unusable';
    if (!useNativeEdit && typeof this.ownerDocument.execCommand === 'function') {
        const inserted = this.ownerDocument.execCommand(
            value === '' ? 'delete' : 'insertText', false, value
        );
        if (!inserted) return 'unusable';
        return this.isConnected ? 'filled' : 'document-changed';
    }
    if (this instanceof HTMLInputElement || this instanceof HTMLTextAreaElement) {
        const prototype = this instanceof HTMLInputElement
            ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
        Object.getOwnPropertyDescriptor(prototype, 'value').set.call(this, value);
    } else {
        this.textContent = value;
    }
    this.dispatchEvent(new Event('input', { bubbles: true }));
    this.dispatchEvent(new Event('change', { bubbles: true }));
    return this.isConnected ? 'filled' : 'document-changed';
}"#;

/// Isolated-world submit. Owns the click so a swapped document or overlay
/// cannot receive it, and so the page cannot intercept the activation. Blurs
/// any previously focused input first so blur/change-committed forms commit
/// their values before clicking, and rejects disabled controls.
const AUTH_LOGIN_SUBMIT_JS: &str = r#"function(expectedOrigin) {
    const doc = this.ownerDocument;
    const win = doc && doc.defaultView;
    if (!win || win !== window) return 'document-changed';
    if (!this.isConnected) return 'document-changed';
    if (String(doc.location.origin) !== expectedOrigin) return 'origin-mismatch';
    const active = doc.activeElement;
    if (active && active !== this && typeof active.blur === 'function') {
        active.blur();
    }
    if (typeof this.focus === 'function') {
        this.focus({ preventScroll: true });
    }
    if (!this.isConnected) return 'document-changed';
    if (String(doc.location.origin) !== expectedOrigin) return 'origin-mismatch';
    if (this.disabled || this.matches(':disabled') ||
        (this.getAttribute('aria-disabled') || '').trim().toLowerCase() === 'true') {
        return 'disabled';
    }
    if (typeof this.click !== 'function') return 'unusable';
    this.click();
    return 'submitted';
}"#;

fn auth_login_argument(value: Value) -> super::cdp::types::CallArgument {
    super::cdp::types::CallArgument {
        value: Some(value),
        object_id: None,
    }
}

fn auth_login_call_object_ids(
    base_object_id: String,
    result: &Result<super::cdp::types::EvaluateResult, String>,
) -> std::collections::HashSet<String> {
    let mut object_ids = std::collections::HashSet::from([base_object_id]);
    if let Ok(result) = result {
        object_ids.extend(result.result.object_id.clone());
        object_ids.extend(
            result
                .exception_details
                .as_ref()
                .and_then(|details| details.exception.as_ref())
                .and_then(|exception| exception.object_id.clone()),
        );
    }
    object_ids
}

/// Isolated world pinned to one authorized document. The context id is reused
/// across fills and the submit; a document swap destroys it, so every later
/// call fails instead of running against a replaced document.
#[derive(Debug, Clone)]
struct AuthLoginPinnedWorld {
    execution_context_id: i64,
    loader_id: String,
}

impl AuthLoginPinnedWorld {
    fn still_pinned_to(&self, authorized_page: &AuthLoginLivePage) -> bool {
        self.loader_id == authorized_page.loader_id
    }
}

/// Create or reuse the isolated world for the authorized document, then confirm
/// from the browser that the frame is still the authorized loader and security
/// origin before any node in that world is resolved.
async fn pin_auth_login_world(
    client: &super::cdp::client::CdpClient,
    authorized_page: &AuthLoginLivePage,
    previous: Option<&AuthLoginPinnedWorld>,
) -> Result<AuthLoginPinnedWorld, String> {
    if let Some(previous) = previous {
        if previous.still_pinned_to(authorized_page) {
            return Ok(previous.clone());
        }
    }

    let execution_context_id = super::element::create_frame_isolated_world(
        client,
        &authorized_page.session_id,
        &authorized_page.frame_id,
    )
    .await
    .map_err(|_| AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string())?;
    let bound_page = AuthLoginBoundPage {
        target_id: authorized_page.target_id.clone(),
        session_id: authorized_page.session_id.clone(),
    };
    let live_page = read_auth_login_live_page(client, &bound_page)
        .await
        .map_err(|_| AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string())?;
    check_auth_login_live_page(
        Some(&live_page),
        &authorized_page.origin,
        Some(authorized_page),
    )?;

    Ok(AuthLoginPinnedWorld {
        execution_context_id,
        loader_id: authorized_page.loader_id.clone(),
    })
}

impl AuthLoginElement {
    /// Resolve the exact node into the page's main world (`None`) or into an
    /// isolated world, where page globals and wrappers are separate.
    async fn resolve_object(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        isolated_context: Option<i64>,
    ) -> Result<String, String> {
        let mut params = json!({
            "backendNodeId": self.backend_node_id,
            "objectGroup": "agent-browser-auth",
        });
        if let Some(context_id) = isolated_context {
            params["executionContextId"] = json!(context_id);
        }
        let resolved = client
            .send_command("DOM.resolveNode", Some(params), Some(session_id))
            .await
            .map_err(|_| AUTH_LOGIN_PAGE_CHANGED_ERROR.to_string())?;
        resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| AUTH_LOGIN_PAGE_CHANGED_ERROR.to_string())
    }

    /// Run `function_declaration` against the exact node in the requested
    /// world and return its string outcome. Exceptions and missing outcomes
    /// return `None` so callers fail closed.
    async fn call(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        isolated_context: Option<i64>,
        function_declaration: &str,
        arguments: Vec<super::cdp::types::CallArgument>,
    ) -> Result<Option<String>, String> {
        let object_id = self
            .resolve_object(client, session_id, isolated_context)
            .await?;
        let result = client
            .send_command_typed::<_, super::cdp::types::EvaluateResult>(
                "Runtime.callFunctionOn",
                &super::cdp::types::CallFunctionOnParams {
                    function_declaration: function_declaration.to_string(),
                    object_id: Some(object_id.clone()),
                    arguments: Some(arguments),
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await;
        for object_id in auth_login_call_object_ids(object_id, &result) {
            let _ = client
                .send_command(
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": object_id })),
                    Some(session_id),
                )
                .await;
        }
        let result = result?;
        if result.exception_details.is_some() {
            return Ok(None);
        }
        Ok(result
            .result
            .value
            .as_ref()
            .and_then(Value::as_str)
            .map(String::from))
    }

    /// Probe the page-visible behavior, then write through the pinned isolated
    /// world so the page cannot forge the origin checks or intercept the
    /// insertion.
    async fn fill(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        expected_origin: &AuthLoginOrigin,
        world: &AuthLoginPinnedWorld,
        value: &str,
    ) -> Result<(), String> {
        let probe = self
            .call(client, session_id, None, AUTH_LOGIN_PROBE_JS, Vec::new())
            .await
            .map_err(|_| AUTH_LOGIN_FILL_ERROR.to_string())?;
        let use_native_edit = match probe.as_deref() {
            Some("ready-exec") => false,
            Some("ready-native") => true,
            Some("document-changed") => return Err(AUTH_LOGIN_PAGE_CHANGED_ERROR.to_string()),
            _ => return Err(AUTH_LOGIN_FILL_ERROR.to_string()),
        };

        let outcome = self
            .call(
                client,
                session_id,
                Some(world.execution_context_id),
                AUTH_LOGIN_FILL_JS,
                vec![
                    auth_login_argument(json!(value)),
                    auth_login_argument(json!(expected_origin.0)),
                    auth_login_argument(json!(use_native_edit)),
                ],
            )
            .await
            .map_err(|_| AUTH_LOGIN_FILL_ERROR.to_string())?;

        match outcome.as_deref() {
            Some("filled") => Ok(()),
            Some("origin-mismatch") => Err(AUTH_LOGIN_PAGE_ORIGIN_CHANGED_ERROR.to_string()),
            Some("document-changed") => Err(AUTH_LOGIN_PAGE_CHANGED_ERROR.to_string()),
            _ => Err(AUTH_LOGIN_FILL_ERROR.to_string()),
        }
    }

    /// Click the exact submit node from the pinned isolated world so a swapped
    /// document or overlay cannot receive the activation. Disabled controls are
    /// rejected instead of being reported as a completed login.
    async fn submit(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        expected_origin: &AuthLoginOrigin,
        world: &AuthLoginPinnedWorld,
    ) -> Result<(), String> {
        let outcome = self
            .call(
                client,
                session_id,
                Some(world.execution_context_id),
                AUTH_LOGIN_SUBMIT_JS,
                vec![auth_login_argument(json!(expected_origin.0))],
            )
            .await
            .map_err(|_| AUTH_LOGIN_SUBMIT_ERROR.to_string())?;

        match outcome.as_deref() {
            Some("submitted") => Ok(()),
            Some("origin-mismatch") => Err(AUTH_LOGIN_PAGE_ORIGIN_CHANGED_ERROR.to_string()),
            Some("document-changed") => Err(AUTH_LOGIN_PAGE_CHANGED_ERROR.to_string()),
            Some("disabled") => Err(AUTH_LOGIN_SUBMIT_DISABLED_ERROR.to_string()),
            _ => Err(AUTH_LOGIN_SUBMIT_ERROR.to_string()),
        }
    }
}

/// Wait for any selector in `selectors` to match a usable element and retain
/// that element's exact backend node identity for the subsequent interaction.
///
/// This is used by `auth_login` auto-detection so SPA login forms can render
/// after initial navigation without requiring global network-idle. Every CDP
/// call is bounded by the remaining deadline, and terminal target or session
/// errors stop the wait instead of looping past it.
async fn wait_for_any_selector(
    client: &super::cdp::client::CdpClient,
    session_id: &str,
    selectors: &[&str],
    timeout_ms: u64,
) -> Result<AuthLoginElement, String> {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    let poll_interval = tokio::time::Duration::from_millis(AUTH_LOGIN_SELECTOR_POLL_INTERVAL_MS);
    let timed_out = || format!("Wait timed out after {}ms", timeout_ms);

    loop {
        for selector in selectors {
            if tokio::time::Instant::now() >= deadline {
                return Err(timed_out());
            }
            let expression = format!(
                r#"(() => {{
                    return Array.from(document.querySelectorAll({sel})).find((el) => {{
                        const r = el.getBoundingClientRect();
                        const s = window.getComputedStyle(el);
                        const opacity = parseFloat(s.opacity || '1');
                        const isVisible =
                            r.width > 0 &&
                            r.height > 0 &&
                            s.visibility !== 'hidden' &&
                            s.display !== 'none' &&
                            (!Number.isFinite(opacity) || opacity > 0);

                        if (!isVisible || el.matches(':disabled')) return false;
                        if (el instanceof HTMLInputElement && el.type === 'hidden') return false;
                        if ((el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) && el.readOnly) return false;
                        return true;
                    }}) || null;
                }})()"#,
                sel = serde_json::to_string(selector).unwrap_or_default()
            );

            let evaluated = tokio::time::timeout_at(
                deadline,
                client.send_command_typed::<_, super::cdp::types::EvaluateResult>(
                    "Runtime.evaluate",
                    &super::cdp::types::EvaluateParams {
                        expression,
                        return_by_value: Some(false),
                        await_promise: Some(true),
                    },
                    Some(session_id),
                ),
            )
            .await
            .map_err(|_| timed_out())?;
            let result = match evaluated {
                Ok(result) => result,
                // A dead transport, target, or session cannot recover by
                // polling, and a field-level diagnostic would hide the cause.
                Err(error) if auth_login_session_gone(&error) => {
                    return Err(AUTH_LOGIN_SESSION_CLOSED_ERROR.to_string());
                }
                // A navigation can destroy the execution context mid-poll.
                // Retry only those transient errors: the live document guard
                // rejects any document swap before credentials are written.
                Err(error) if auth_login_transient_navigation_error(&error) => continue,
                // Anything else stops the wait instead of polling to the
                // deadline and reporting a missing field.
                Err(error) => return Err(error),
            };

            if result.exception_details.is_some()
                || result.result.subtype.as_deref() != Some("node")
            {
                let mut object_ids = std::collections::HashSet::new();
                object_ids.extend(result.result.object_id);
                object_ids.extend(
                    result
                        .exception_details
                        .and_then(|details| details.exception)
                        .and_then(|exception| exception.object_id),
                );
                for object_id in object_ids {
                    let _ = tokio::time::timeout_at(
                        deadline,
                        client.send_command(
                            "Runtime.releaseObject",
                            Some(json!({ "objectId": object_id })),
                            Some(session_id),
                        ),
                    )
                    .await;
                }
                continue;
            }

            let Some(object_id) = result.result.object_id else {
                continue;
            };
            let described = tokio::time::timeout_at(
                deadline,
                client.send_command(
                    "DOM.describeNode",
                    Some(json!({ "objectId": object_id })),
                    Some(session_id),
                ),
            )
            .await
            .map_err(|_| timed_out())?;
            let _ = tokio::time::timeout_at(
                deadline,
                client.send_command(
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": object_id })),
                    Some(session_id),
                ),
            )
            .await;
            let describe = match described {
                Ok(describe) => describe,
                Err(error) if auth_login_session_gone(&error) => {
                    return Err(AUTH_LOGIN_SESSION_CLOSED_ERROR.to_string());
                }
                Err(error) if auth_login_transient_navigation_error(&error) => continue,
                Err(error) => return Err(error),
            };
            let Some(backend_node_id) = describe
                .pointer("/node/backendNodeId")
                .and_then(Value::as_i64)
            else {
                continue;
            };
            return Ok(AuthLoginElement { backend_node_id });
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(timed_out());
        }
        tokio::time::sleep((deadline - now).min(poll_interval)).await;
    }
}

/// Terminal browser, transport, or session failures that polling cannot
/// recover from, including the strings `CdpClient` emits when the connection or
/// a session goes away mid-command.
fn auth_login_session_gone(error: &str) -> bool {
    if is_session_detached_error(error) || is_target_crashed_error(error) {
        return true;
    }
    let error = error.to_ascii_lowercase();
    [
        "cdp connection closed",
        "cdp response channel closed",
        "cdp websocket",
        "failed to send cdp command",
        "target closed",
        "target crashed",
        "session closed",
        "browser closed",
        "inspector detached",
        "not attached to an active page",
        "no active page",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

/// CDP errors a document swap can raise while a selector poll is pending. The
/// wait retries only these until the deadline.
fn auth_login_transient_navigation_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "inspected target navigated or closed",
        "execution context was destroyed",
        "cannot find context with specified id",
        "cannot find default execution context",
        "execution context does not exist",
        "frame was detached",
        "frame with the given id was not found",
        "node with given id does not belong",
        "no node with given id found",
        "could not find node with given id",
        "no frame for given id",
        "cdp command timed out",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

/// Navigate to the login page, folding transport and URL details into one fixed
/// diagnostic.
async fn auth_login_navigate(
    mgr: &mut BrowserManager,
    url: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    mgr.navigate(url, AUTH_LOGIN_WAIT_UNTIL, timeout_ms)
        .await
        .map(|_| ())
        .map_err(|_| AUTH_LOGIN_NAVIGATION_ERROR.to_string())
}

/// Wait for a login field and keep a dead session distinct from a missing
/// field, so a mid-login disconnect is not reported as a layout problem.
async fn auth_login_locate(
    client: &super::cdp::client::CdpClient,
    session_id: &str,
    selectors: &[&str],
    timeout_ms: u64,
    field_error: &str,
) -> Result<AuthLoginElement, String> {
    wait_for_any_selector(client, session_id, selectors, timeout_ms)
        .await
        .map_err(|error| {
            if error == AUTH_LOGIN_SESSION_CLOSED_ERROR {
                error
            } else {
                field_error.to_string()
            }
        })
}

async fn handle_auth_save(cmd: &Value) -> Result<Value, String> {
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name'")?;
    let url = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url'")?;
    let username = cmd
        .get("username")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'username'")?;
    let password = cmd
        .get("password")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'password'")?;
    let username_selector = cmd.get("usernameSelector").and_then(|v| v.as_str());
    let password_selector = cmd.get("passwordSelector").and_then(|v| v.as_str());
    let submit_selector = cmd.get("submitSelector").and_then(|v| v.as_str());
    auth::auth_save(
        name,
        url,
        username,
        password,
        username_selector,
        password_selector,
        submit_selector,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthLoginOrigin(String);

#[derive(Debug, Clone)]
struct AuthLoginBoundPage {
    target_id: String,
    session_id: String,
}

/// Browser-authoritative identity of the top-level document. It comes from one
/// `Page.getFrameTree` response, so page globals cannot forge the origin.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthLoginLivePage {
    target_id: String,
    session_id: String,
    frame_id: String,
    loader_id: String,
    origin: AuthLoginOrigin,
}

/// Root frame fields reported by `Page.getFrameTree`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthLoginFrame {
    frame_id: String,
    loader_id: String,
    url: String,
    security_origin: String,
}

/// Parse a URL into the normalized HTTP(S) origin used to constrain
/// `auth login`. Paths, queries, and fragments are intentionally excluded, and
/// URL serialization normalizes explicit default ports. Non-HTTP(S) schemes
/// such as `about:`, `data:`, and `blob:` are rejected.
fn auth_login_origin(raw_url: &str, label: &str) -> Result<AuthLoginOrigin, String> {
    let has_unambiguous_authority = raw_url
        .split_once(':')
        .map(|(_, rest)| rest)
        .is_some_and(|rest| rest.starts_with("//") && !rest.starts_with("///"));
    let parsed = url::Url::parse(raw_url).map_err(|_| {
        format!(
            "Invalid {} URL: expected an absolute HTTP(S) URL with a host",
            label
        )
    })?;
    if !has_unambiguous_authority
        || !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
    {
        return Err(format!(
            "Invalid {} URL: expected an absolute HTTP(S) URL with a host",
            label
        ));
    }

    Ok(AuthLoginOrigin(parsed.origin().ascii_serialization()))
}

/// Resolve the URL the credentials belong to. A command override wins over the
/// provider or stored profile URL, matching the existing precedence.
fn auth_login_credential_url(url_override: Option<&str>, fallback: Option<String>) -> String {
    url_override
        .map(String::from)
        .or(fallback)
        .unwrap_or_default()
}

/// Build the authorized page from the root frame. The committed URL and the
/// browser-reported security origin must both be HTTP(S) and must agree, which
/// rejects `about:blank`, `data:`, `blob:`, and opaque origins.
fn auth_login_live_page(
    bound_page: &AuthLoginBoundPage,
    frame: &AuthLoginFrame,
) -> Result<AuthLoginLivePage, String> {
    let unverifiable = || AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string();
    if frame.frame_id.is_empty() || frame.loader_id.is_empty() {
        return Err(unverifiable());
    }
    let url_origin = auth_login_origin(&frame.url, "current page").map_err(|_| unverifiable())?;
    let security_origin =
        auth_login_origin(&frame.security_origin, "current page").map_err(|_| unverifiable())?;
    if url_origin != security_origin {
        return Err(unverifiable());
    }

    Ok(AuthLoginLivePage {
        target_id: bound_page.target_id.clone(),
        session_id: bound_page.session_id.clone(),
        frame_id: frame.frame_id.clone(),
        loader_id: frame.loader_id.clone(),
        origin: url_origin,
    })
}

/// Capture the page `auth login` is bound to before it navigates or resolves a
/// credential. Default navigation only needs the identity, so a blank initial
/// page still works; the origin is enforced after navigation.
fn bind_auth_login_navigation_target(state: &DaemonState) -> Result<AuthLoginBoundPage, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    Ok(AuthLoginBoundPage {
        target_id: mgr.active_target_id()?.to_string(),
        session_id: mgr.active_session_id()?.to_string(),
    })
}

/// Bind no-navigation login to the current top-level page before any external
/// credential provider is invoked, and keep that exact document bound while the
/// provider runs. Missing, blank, and opaque pages are rejected without reading
/// a secret unnecessarily.
async fn bind_auth_login_active_page(
    state: &DaemonState,
) -> Result<(AuthLoginBoundPage, AuthLoginLivePage), String> {
    let mgr = state
        .browser
        .as_ref()
        .ok_or(AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR)?;
    if mgr.page_count() == 0 {
        return Err(AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR.to_string());
    }
    let bound_page = bind_auth_login_navigation_target(state)
        .map_err(|_| AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR.to_string())?;
    let live_page = read_auth_login_live_page(&mgr.client, &bound_page)
        .await
        .map_err(|_| AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR.to_string())?;

    Ok((bound_page, live_page))
}

/// Read the root frame from a single `Page.getFrameTree` call. The frame URL
/// and the browser-reported security origin are the authority; nothing is read
/// through page JavaScript.
async fn read_auth_login_live_page(
    client: &super::cdp::client::CdpClient,
    bound_page: &AuthLoginBoundPage,
) -> Result<AuthLoginLivePage, String> {
    let frame_tree = client
        .send_command("Page.getFrameTree", None, Some(&bound_page.session_id))
        .await
        .map_err(|_| AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string())?;
    let frame = frame_tree
        .pointer("/frameTree/frame")
        .ok_or_else(|| AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string())?;
    let frame = AuthLoginFrame {
        frame_id: frame
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        loader_id: frame
            .get("loaderId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        url: frame
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        security_origin: frame
            .get("securityOrigin")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    };

    auth_login_live_page(bound_page, &frame)
}

/// Reject a live document that cannot be verified, moved to another origin, or
/// was replaced since it was authorized. Diagnostics contain origins only,
/// never URL paths, queries, fragments, or credential values.
fn check_auth_login_live_page(
    live_page: Option<&AuthLoginLivePage>,
    expected_origin: &AuthLoginOrigin,
    authorized_page: Option<&AuthLoginLivePage>,
) -> Result<(), String> {
    let Some(live_page) = live_page else {
        return Err(AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string());
    };
    ensure_auth_login_origin_matches(&live_page.origin, expected_origin)?;
    if let Some(authorized_page) = authorized_page {
        if authorized_page.target_id != live_page.target_id
            || authorized_page.session_id != live_page.session_id
            || authorized_page.frame_id != live_page.frame_id
            || authorized_page.loader_id != live_page.loader_id
        {
            return Err(AUTH_LOGIN_PAGE_CHANGED_ERROR.to_string());
        }
    }
    Ok(())
}

/// Ensure credential-bearing work still targets the bound page and that its
/// live top-level document is authorized. Returns the live page so the caller
/// can pin later checks to the same frame and document.
async fn validate_auth_login_live_page(
    mgr: &BrowserManager,
    bound_page: &AuthLoginBoundPage,
    expected_origin: &AuthLoginOrigin,
    authorized_page: Option<&AuthLoginLivePage>,
) -> Result<AuthLoginLivePage, String> {
    let active_target_id = mgr
        .active_target_id()
        .map_err(|_| AUTH_LOGIN_ACTIVE_PAGE_CHANGED_ERROR.to_string())?;
    let active_session_id = mgr
        .active_session_id()
        .map_err(|_| AUTH_LOGIN_ACTIVE_PAGE_CHANGED_ERROR.to_string())?;
    if active_target_id != bound_page.target_id.as_str()
        || active_session_id != bound_page.session_id.as_str()
    {
        return Err(AUTH_LOGIN_ACTIVE_PAGE_CHANGED_ERROR.to_string());
    }

    let live_page = read_auth_login_live_page(&mgr.client, bound_page)
        .await
        .ok();
    check_auth_login_live_page(live_page.as_ref(), expected_origin, authorized_page)?;
    live_page.ok_or_else(|| AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR.to_string())
}

fn ensure_auth_login_origin_matches(
    current_origin: &AuthLoginOrigin,
    expected_origin: &AuthLoginOrigin,
) -> Result<(), String> {
    if current_origin == expected_origin {
        return Ok(());
    }
    Err(format!(
        "Current page origin {} does not match credential origin {}",
        current_origin.0, expected_origin.0
    ))
}

async fn handle_auth_login(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let name = cmd
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'name'")?;
    let no_navigate = cmd
        .get("noNavigate")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if !no_navigate && state.browser.is_none() {
        return Err("Browser not launched".to_string());
    }
    let (bound_page, bound_live_page): (AuthLoginBoundPage, Option<AuthLoginLivePage>) =
        if no_navigate {
            let (bound_page, live_page) = bind_auth_login_active_page(state).await?;
            (bound_page, Some(live_page))
        } else {
            (bind_auth_login_navigation_target(state)?, None)
        };
    let url_override = cmd.get("url").and_then(|v| v.as_str());
    let override_origin = if no_navigate {
        url_override
            .map(|url| auth_login_origin(url, "credential"))
            .transpose()?
    } else {
        None
    };
    if let Some(override_origin) = &override_origin {
        let mgr = state
            .browser
            .as_ref()
            .ok_or(AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR)?;
        validate_auth_login_live_page(mgr, &bound_page, override_origin, bound_live_page.as_ref())
            .await?;
    }
    let cred = if let Some(provider) = cmd.get("credentialProvider").and_then(|v| v.as_str()) {
        let command_plugins = cmd
            .get("plugins")
            .and_then(|v| {
                serde_json::from_value::<Vec<crate::plugins::PluginConfig>>(v.clone()).ok()
            })
            .unwrap_or_else(crate::plugins::plugins_from_env);
        let resolved = crate::plugins::resolve_credential_with_plugins(
            provider,
            &command_plugins,
            crate::plugins::CredentialResolveRequest {
                profile_name: name,
                item_ref: cmd.get("credentialItem").and_then(|v| v.as_str()),
                url: url_override,
            },
        )
        .await?;
        auth::AuthProfile {
            name: name.to_string(),
            url: auth_login_credential_url(url_override, resolved.url),
            username: resolved.username,
            password: resolved.password,
            username_selector: resolved.username_selector,
            password_selector: resolved.password_selector,
            submit_selector: resolved.submit_selector,
            created_at: None,
            last_login_at: None,
        }
    } else {
        let mut profile = auth::credentials_get_full(name)?;
        profile.url = auth_login_credential_url(url_override, Some(profile.url));
        profile
    };
    if cred.url.is_empty() {
        return Err("Credential has no URL".to_string());
    }
    let auth::AuthProfile {
        url,
        username,
        password,
        username_selector: stored_username_selector,
        password_selector: stored_password_selector,
        submit_selector: stored_submit_selector,
        ..
    } = cred;
    let expected_origin = auth_login_origin(&url, "credential")?;

    // The login fills this password itself; a capture must not keep it.
    state.flow.add_secret(&password);
    let auth_timeout_ms = state.timeout_ms(cmd);
    let mgr = state.browser.as_mut().ok_or("Browser not launched")?;

    // Auth login always locates its form in the top-level document. Ignore a
    // prior `frame` selection for this command without mutating the caller's
    // persistent frame selection.
    super::element::set_active_frame(None);

    // No-navigation login pins the document bound before any external
    // credential provider ran. Default navigation rejects a cross-origin
    // redirect as soon as it returns, but it pins the loader only once the
    // username field exists, so a page that replaces itself with a same-origin
    // login document after load can still render the form.
    let pre_authorized_page = if no_navigate {
        Some(
            validate_auth_login_live_page(
                mgr,
                &bound_page,
                &expected_origin,
                bound_live_page.as_ref(),
            )
            .await?,
        )
    } else {
        auth_login_navigate(mgr, &url, auth_timeout_ms).await?;
        validate_auth_login_live_page(mgr, &bound_page, &expected_origin, None).await?;
        None
    };

    let session_id = mgr
        .active_session_id()
        .map_err(|_| AUTH_LOGIN_ACTIVE_PAGE_CHANGED_ERROR.to_string())?
        .to_string();
    let mut pinned_world: Option<AuthLoginPinnedWorld> = None;

    let preferred_user_selectors = [
        "input[type=email]",
        "input[name=email]",
        "input[id=email]",
        "input[autocomplete=email]",
        "input[autocomplete=username]",
        "input[name=username]",
        "input[name*=email i]",
        "input[name*=user i]",
        "input[id*=email i]",
        "input[id*=user i]",
        "input[type=text][name*=email i]",
        "input[type=text][name*=user i]",
        "input[type=text][id*=email i]",
        "input[type=text][id*=user i]",
        "input[type=text][autocomplete=email]",
        "input[type=text][autocomplete=username]",
    ];
    let fallback_user_selectors = ["input[type=text]", "input:not([type])"];
    let auto_submit_selectors = [
        "button[type=submit]",
        "input[type=submit]",
        "button:not([type])",
    ];

    let username_sel = cmd
        .get("usernameSelector")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or(stored_username_selector);
    let password_sel = cmd
        .get("passwordSelector")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or(stored_password_selector);
    let submit_sel = cmd
        .get("submitSelector")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or(stored_submit_selector);

    // Find and fill username
    let user_element = if let Some(s) = username_sel {
        auth_login_locate(
            &mgr.client,
            &session_id,
            &[s.as_str()],
            auth_timeout_ms,
            AUTH_LOGIN_USERNAME_FIELD_ERROR,
        )
        .await?
    } else {
        let preferred_window_ms = auth_timeout_ms.min(AUTH_LOGIN_PREFERRED_SELECTOR_WINDOW_MS);
        let fallback_window_ms = auth_timeout_ms.saturating_sub(preferred_window_ms);

        match auth_login_locate(
            &mgr.client,
            &session_id,
            &preferred_user_selectors,
            preferred_window_ms,
            AUTH_LOGIN_USERNAME_FIELD_ERROR,
        )
        .await
        {
            Ok(element) => element,
            Err(error) if error == AUTH_LOGIN_SESSION_CLOSED_ERROR => return Err(error),
            Err(_) => {
                if fallback_window_ms == 0 {
                    return Err(AUTH_LOGIN_USERNAME_FIELD_ERROR.to_string());
                }

                auth_login_locate(
                    &mgr.client,
                    &session_id,
                    &fallback_user_selectors,
                    fallback_window_ms,
                    AUTH_LOGIN_USERNAME_FIELD_ERROR,
                )
                .await?
            }
        }
    };
    // Pin the document that holds the form now that the username field is
    // found. A same-origin replacement before this point is accepted; a
    // replacement after it fails closed.
    let authorized_page = validate_auth_login_live_page(
        mgr,
        &bound_page,
        &expected_origin,
        pre_authorized_page.as_ref(),
    )
    .await?;
    let world = pin_auth_login_world(&mgr.client, &authorized_page, pinned_world.as_ref()).await?;
    user_element
        .fill(
            &mgr.client,
            &session_id,
            &expected_origin,
            &world,
            &username,
        )
        .await?;
    pinned_world = Some(world);

    // Find and fill password
    let pass_sel = password_sel.unwrap_or_else(|| "input[type=password]".to_string());
    let pass_element = auth_login_locate(
        &mgr.client,
        &session_id,
        &[pass_sel.as_str()],
        auth_timeout_ms,
        AUTH_LOGIN_PASSWORD_FIELD_ERROR,
    )
    .await?;
    validate_auth_login_live_page(mgr, &bound_page, &expected_origin, Some(&authorized_page))
        .await?;
    let world = pin_auth_login_world(&mgr.client, &authorized_page, pinned_world.as_ref()).await?;
    pass_element
        .fill(
            &mgr.client,
            &session_id,
            &expected_origin,
            &world,
            &password,
        )
        .await?;
    pinned_world = Some(world);

    // Find and submit
    let submit_element = if let Some(s) = submit_sel {
        auth_login_locate(
            &mgr.client,
            &session_id,
            &[s.as_str()],
            auth_timeout_ms,
            AUTH_LOGIN_SUBMIT_BUTTON_ERROR,
        )
        .await?
    } else {
        auth_login_locate(
            &mgr.client,
            &session_id,
            &auto_submit_selectors,
            auth_timeout_ms,
            AUTH_LOGIN_SUBMIT_BUTTON_ERROR,
        )
        .await?
    };
    validate_auth_login_live_page(mgr, &bound_page, &expected_origin, Some(&authorized_page))
        .await?;
    let world = pin_auth_login_world(&mgr.client, &authorized_page, pinned_world.as_ref()).await?;
    submit_element
        .submit(&mgr.client, &session_id, &expected_origin, &world)
        .await?;

    // Wait for navigation after submit (with fallback timeout)
    let mut rx = mgr.client.subscribe();
    let post_submit_timeout_ms = auth_timeout_ms.min(10_000);
    let deadline =
        tokio::time::Instant::now() + tokio::time::Duration::from_millis(post_submit_timeout_ms);
    let mut navigated = false;

    loop {
        let result = tokio::time::timeout_at(deadline, rx.recv()).await;
        match result {
            Ok(Ok(event)) => {
                if session_matches(Some(&session_id), event.session_id.as_deref()) {
                    match event.method.as_str() {
                        "Page.frameNavigated" | "Page.loadEventFired" => {
                            navigated = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }

    if !navigated {
        let fallback_sleep_ms = auth_timeout_ms.min(2_000);
        if fallback_sleep_ms > 0 {
            tokio::time::sleep(tokio::time::Duration::from_millis(fallback_sleep_ms)).await;
        }
    }

    Ok(json!({ "loggedIn": true, "name": name }))
}

// ---------------------------------------------------------------------------
// Confirmation handlers (stub)
// ---------------------------------------------------------------------------

pub(crate) async fn handle_confirm(_cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let pending = state
        .pending_confirmation
        .take()
        .ok_or("No pending confirmation")?;

    let mut approved_actions = pending.approved_actions.clone();
    if !approved_actions.iter().any(|a| a == &pending.action) {
        approved_actions.push(pending.action.clone());
    }
    let previous_confirmed = std::mem::replace(
        &mut state.confirmed_policy_actions,
        approved_actions.into_iter().collect(),
    );
    state.preloaded_flow = pending.flow.clone();
    let replay = confirmation_replay_command(&pending.cmd);
    let result = Box::pin(execute_command(&replay, state)).await;
    state.preloaded_flow = None;
    state.confirmed_policy_actions = previous_confirmed;

    Ok(json!({ "confirmed": true, "action": pending.action, "result": result }))
}

/// The parked command as `confirm` replays it: without its action policy and
/// confirm actions, which already applied when it was parked, so the replay
/// runs under the session's current policy. Its allowed domains stay, since
/// they apply only at the launch the replay runs; a change to the session's
/// allowed domains drops the pending confirmation instead.
fn confirmation_replay_command(cmd: &Value) -> Value {
    let mut replay = cmd.clone();
    if let Some(object) = replay.as_object_mut() {
        if let Ok(patch) = Patch::from_wire(object.get("settings")) {
            match patch.without_live_security_settings().to_wire() {
                Some(wire) => {
                    object.insert("settings".to_string(), wire);
                }
                None => {
                    object.remove("settings");
                }
            }
        }
    }
    replay
}

pub(crate) async fn handle_deny(_cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let pending = state
        .pending_confirmation
        .take()
        .ok_or("No pending confirmation")?;

    Ok(json!({ "denied": true, "action": pending.action }))
}

// ---------------------------------------------------------------------------
// iOS handlers (stub)
// ---------------------------------------------------------------------------

async fn handle_swipe(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();

    let start_x = cmd.get("startX").and_then(|v| v.as_f64()).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(|v| v.as_f64()).unwrap_or(400.0);
    let end_x = cmd.get("endX").and_then(|v| v.as_f64()).unwrap_or(200.0);
    let end_y = cmd.get("endY").and_then(|v| v.as_f64()).unwrap_or(100.0);

    if let Some(direction) = cmd.get("direction").and_then(|v| v.as_str()) {
        let distance = cmd
            .get("distance")
            .and_then(|v| v.as_f64())
            .unwrap_or(300.0);
        let (dx, dy) = match direction {
            "up" => (0.0, -distance),
            "down" => (0.0, distance),
            "left" => (-distance, 0.0),
            "right" => (distance, 0.0),
            _ => (0.0, -distance),
        };
        let cx = start_x;
        let cy = start_y;

        mgr.client
            .send_command(
                "Input.dispatchTouchEvent",
                Some(json!({ "type": "touchStart", "touchPoints": [{ "x": cx, "y": cy }] })),
                Some(&session_id),
            )
            .await?;

        let steps = 10;
        for i in 1..=steps {
            let x = cx + dx * (i as f64) / (steps as f64);
            let y = cy + dy * (i as f64) / (steps as f64);
            mgr.client
                .send_command(
                    "Input.dispatchTouchEvent",
                    Some(json!({ "type": "touchMove", "touchPoints": [{ "x": x, "y": y }] })),
                    Some(&session_id),
                )
                .await?;
            tokio::time::sleep(tokio::time::Duration::from_millis(16)).await;
        }

        mgr.client
            .send_command(
                "Input.dispatchTouchEvent",
                Some(json!({ "type": "touchEnd", "touchPoints": [] })),
                Some(&session_id),
            )
            .await?;

        return Ok(json!({ "swiped": direction }));
    }

    // Manual coordinates
    mgr.client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(json!({ "type": "touchStart", "touchPoints": [{ "x": start_x, "y": start_y }] })),
            Some(&session_id),
        )
        .await?;

    let steps = 10;
    for i in 1..=steps {
        let x = start_x + (end_x - start_x) * (i as f64) / (steps as f64);
        let y = start_y + (end_y - start_y) * (i as f64) / (steps as f64);
        mgr.client
            .send_command(
                "Input.dispatchTouchEvent",
                Some(json!({ "type": "touchMove", "touchPoints": [{ "x": x, "y": y }] })),
                Some(&session_id),
            )
            .await?;
        tokio::time::sleep(tokio::time::Duration::from_millis(16)).await;
    }

    mgr.client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(json!({ "type": "touchEnd", "touchPoints": [] })),
            Some(&session_id),
        )
        .await?;

    Ok(json!({ "swiped": true, "from": [start_x, start_y], "to": [end_x, end_y] }))
}

async fn handle_device_list() -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        use super::webdriver::ios;
        let devices = ios::list_all_devices()?;
        Ok(ios::to_device_json(&devices))
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err("device_list is only available on macOS with Xcode".to_string())
    }
}

// ---------------------------------------------------------------------------
// Input event handlers
// ---------------------------------------------------------------------------

pub(crate) fn mouse_button_mask(button: &str) -> i32 {
    match button {
        "left" => 1,
        "right" => 2,
        "middle" => 4,
        "back" => 8,
        "forward" => 16,
        _ => 0,
    }
}

fn primary_button_from_mask(buttons: i32) -> &'static str {
    if buttons & 1 != 0 {
        "left"
    } else if buttons & 2 != 0 {
        "right"
    } else if buttons & 4 != 0 {
        "middle"
    } else if buttons & 8 != 0 {
        "back"
    } else if buttons & 16 != 0 {
        "forward"
    } else {
        "none"
    }
}

/// The key fields a raw keyboard command may carry: logical key, physical code
/// and text.
pub(crate) struct RawKey<'a> {
    pub key: Option<&'a str>,
    pub code: Option<&'a str>,
    pub text: Option<&'a str>,
}

impl RawKey<'_> {
    /// Writes the fields the command carried into a CDP key event.
    pub(crate) fn apply(&self, params: &mut Value) {
        for (name, value) in [("key", self.key), ("code", self.code), ("text", self.text)] {
            if let Some(value) = value {
                params[name] = Value::String(value.to_string());
            }
        }
    }
}

pub(crate) fn raw_key(cmd: &Value) -> RawKey<'_> {
    RawKey {
        key: cmd.get("key").and_then(Value::as_str),
        code: cmd.get("code").and_then(Value::as_str),
        text: cmd.get("text").and_then(Value::as_str),
    }
}

/// The fields a raw mouse command may carry.
pub(crate) struct RawMouse<'a> {
    pub event_type: &'a str,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub button: Option<&'a str>,
    pub buttons: Option<i32>,
    pub click_count: Option<i32>,
    pub delta_x: Option<f64>,
    pub delta_y: Option<f64>,
    pub modifiers: Option<i32>,
}

pub(crate) fn raw_mouse(cmd: &Value) -> RawMouse<'_> {
    let as_i32 = |value: Option<&Value>| value.and_then(Value::as_i64).map(|value| value as i32);
    RawMouse {
        event_type: cmd
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("mouseMoved"),
        x: cmd.get("x").and_then(Value::as_f64),
        y: cmd.get("y").and_then(Value::as_f64),
        button: cmd.get("button").and_then(Value::as_str),
        buttons: as_i32(cmd.get("buttons")),
        click_count: as_i32(cmd.get("clickCount")),
        delta_x: cmd.get("deltaX").and_then(Value::as_f64),
        delta_y: cmd.get("deltaY").and_then(Value::as_f64),
        modifiers: as_i32(cmd.get("modifiers")),
    }
}

/// Returns the buttons held after a raw mouse event: an explicit mask wins over
/// the event's own press or release of `button`.
pub(crate) fn next_mouse_buttons(
    held: i32,
    event_type: &str,
    button: Option<&str>,
    buttons: Option<i32>,
) -> i32 {
    if let Some(buttons) = buttons {
        return buttons;
    }
    match event_type {
        "mousePressed" => held | mouse_button_mask(button.unwrap_or("left")),
        "mouseReleased" => held & !mouse_button_mask(button.unwrap_or("left")),
        _ => held,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_mouse_event_params(
    mouse_state: &mut MouseState,
    event_type: &str,
    x: Option<f64>,
    y: Option<f64>,
    button: Option<&str>,
    buttons: Option<i32>,
    click_count: Option<i32>,
    delta_x: Option<f64>,
    delta_y: Option<f64>,
    modifiers: Option<i32>,
) -> DispatchMouseEventParams {
    let x = x.unwrap_or(mouse_state.x);
    let y = y.unwrap_or(mouse_state.y);
    mouse_state.x = x;
    mouse_state.y = y;

    let mut next_buttons = buttons.unwrap_or(mouse_state.buttons);
    if buttons.is_none() {
        match event_type {
            "mousePressed" => {
                next_buttons |=
                    MouseButton::parse(button.unwrap_or("left")).map_or(0, MouseButton::mask);
            }
            "mouseReleased" => {
                next_buttons &=
                    !MouseButton::parse(button.unwrap_or("left")).map_or(0, MouseButton::mask);
            }
            _ => {}
        }
    }
    mouse_state.buttons = next_buttons;

    DispatchMouseEventParams {
        event_type: event_type.to_string(),
        x,
        y,
        button: Some(
            button
                .unwrap_or(primary_button_from_mask(next_buttons))
                .to_string(),
        ),
        buttons: Some(next_buttons),
        click_count,
        delta_x,
        delta_y,
        modifiers: modifiers.or((mouse_state.modifiers != 0).then_some(mouse_state.modifiers)),
    }
}

async fn handle_input_mouse(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let raw = raw_mouse(cmd);
    let event_type = raw.event_type;
    let mut mouse_state = state.mouse_state;
    let params = build_mouse_event_params(
        &mut mouse_state,
        event_type,
        raw.x,
        raw.y,
        raw.button,
        raw.buttons,
        raw.click_count,
        raw.delta_x,
        raw.delta_y,
        raw.modifiers,
    );

    mgr.client
        .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
        .await?;
    state.mouse_state = mouse_state;
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(mouse_state.x, mouse_state.y, mouse_state.buttons);
    }
    Ok(json!({ "dispatched": event_type }))
}

async fn handle_input_keyboard(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let event_type = cmd
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("keyDown");

    let mut params = json!({ "type": event_type });
    raw_key(cmd).apply(&mut params);

    mgr.client
        .send_command("Input.dispatchKeyEvent", Some(params), Some(&session_id))
        .await?;
    Ok(json!({ "dispatched": event_type }))
}

async fn handle_input_touch(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let event_type = cmd
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("touchStart");

    mgr.client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(json!({
                "type": event_type,
                "touchPoints": cmd.get("touchPoints").unwrap_or(&json!([])),
            })),
            Some(&session_id),
        )
        .await?;
    Ok(json!({ "dispatched": event_type }))
}

async fn handle_keydown(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let key = cmd
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'key' parameter")?;

    let next_modifiers =
        interaction::key_down(&mgr.client, &session_id, key, state.mouse_state.modifiers).await?;
    state.mouse_state.modifiers = next_modifiers;
    Ok(json!({ "keydown": key }))
}

async fn handle_keyup(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let key = cmd
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'key' parameter")?;

    let next_modifiers =
        interaction::key_up(&mgr.client, &session_id, key, state.mouse_state.modifiers).await?;
    state.mouse_state.modifiers = next_modifiers;
    Ok(json!({ "keyup": key }))
}

async fn handle_inserttext(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let text = cmd
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'text' parameter")?;

    let mut events = mgr.client.subscribe();
    mgr.client
        .send_command(
            "Input.insertText",
            Some(json!({ "text": text })),
            Some(&session_id),
        )
        .await?;
    if !state.has_pending_dialog_for_session(&session_id)
        && settle_after_input(&mgr.client, &session_id, state.auto_dialog, &mut events).await
    {
        state
            .last_input_settled_frame
            .store(true, Ordering::Relaxed);
    }
    Ok(json!({ "inserted": true }))
}

/// Pointer motion settings shared by the Chrome and Firefox engines.
#[derive(Clone)]
pub(crate) struct PointerMoveOptions {
    pub mode: String,
    pub seed: u64,
    pub duration_ms: u64,
    pub steps: Option<usize>,
}

impl PointerMoveOptions {
    /// Reads the motion settings from a command, falling back to the session input mode.
    pub(crate) fn from_cmd(cmd: &Value, state: &DaemonState) -> Self {
        let mode = cmd
            .get("inputMode")
            .and_then(Value::as_str)
            .unwrap_or(&state.input_mode);
        let duration_ms = cmd.get("duration").and_then(Value::as_u64).unwrap_or(0);
        let mut steps = cmd
            .get("steps")
            .and_then(Value::as_u64)
            .map(|steps| steps as usize);
        if mode == "instant" && duration_ms == 0 && steps.is_none() {
            steps = Some(1);
        }
        Self {
            mode: mode.to_string(),
            seed: cmd.get("seed").and_then(Value::as_u64).unwrap_or(0),
            duration_ms,
            steps,
        }
    }

    /// Whether the pointer samples a human-like path.
    pub(crate) fn human(&self) -> bool {
        self.mode == "human"
    }
}

/// Plans the points a pointer visits on its way from `from` to `to` as
/// `(x, y, delay_ms)`, ending exactly on `to`. Human mode adds a seeded
/// perpendicular bend and samples the path frequently enough for
/// animation-heavy pages.
pub(crate) fn plan_pointer_move(
    from: (f64, f64),
    to: (f64, f64),
    options: &PointerMoveOptions,
) -> Vec<(f64, f64, u64)> {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let distance = dx.hypot(dy);
    let human = options.human();
    let duration_ms = interpolated_mouse_duration(distance, options.duration_ms, human);
    let steps = interpolated_mouse_steps(distance, duration_ms, options.steps, human);
    let bend = interpolated_mouse_bend(distance, human, options.seed);
    let (perpendicular_x, perpendicular_y) = if distance > 0.0 {
        (-dy / distance, dx / distance)
    } else {
        (0.0, 0.0)
    };

    (1..=steps)
        .map(|step| {
            let (x, y) = interpolated_mouse_point(
                from.0,
                from.1,
                to.0,
                to.1,
                perpendicular_x,
                perpendicular_y,
                bend,
                step,
                steps,
            );
            let delay_ms =
                duration_ms / steps as u64 + u64::from(step as u64 <= duration_ms % steps as u64);
            (x, y, delay_ms)
        })
        .collect()
}

/// Move the session cursor along a planned path. Steps are scheduled against
/// one clock so Chrome's response time counts toward the requested duration
/// instead of being added to every step's delay.
#[allow(clippy::too_many_arguments)]
async fn move_mouse_interpolated(
    client: &CdpClient,
    session_id: &str,
    mouse_state: &mut MouseState,
    target_x: f64,
    target_y: f64,
    options: &PointerMoveOptions,
    buttons: i32,
    viewport_offset: (f64, f64),
    recording_cursor: &recording::SharedRecordingCursor,
) -> Result<(), String> {
    // Cursor state stays in page coordinates even when dispatching to an OOPIF.
    let start = (
        mouse_state.x - viewport_offset.0,
        mouse_state.y - viewport_offset.1,
    );
    let started = tokio::time::Instant::now();
    let mut elapsed_ms = 0;

    for (x, y, delay_ms) in plan_pointer_move(start, (target_x, target_y), options) {
        let params = build_mouse_event_params(
            mouse_state,
            "mouseMoved",
            Some(x),
            Some(y),
            None,
            Some(buttons),
            None,
            None,
            None,
            None,
        );
        client
            .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(session_id))
            .await?;
        mouse_state.x = x + viewport_offset.0;
        mouse_state.y = y + viewport_offset.1;
        if let Ok(mut cursor) = recording_cursor.lock() {
            cursor.record(mouse_state.x, mouse_state.y, buttons);
        }
        elapsed_ms += delay_ms;
        if elapsed_ms > 0 {
            tokio::time::sleep_until(started + tokio::time::Duration::from_millis(elapsed_ms))
                .await;
        }
    }
    Ok(())
}

pub(super) fn interpolated_mouse_duration(distance: f64, duration_ms: u64, human: bool) -> u64 {
    if duration_ms == 0 && human {
        (80.0 + distance * 0.35).clamp(100.0, 700.0) as u64
    } else {
        duration_ms
    }
}

pub(super) fn interpolated_mouse_bend(distance: f64, human: bool, seed: u64) -> f64 {
    if human && distance > 0.0 {
        let mixed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let unit = ((mixed >> 11) as f64) / ((1_u64 << 53) as f64);
        (unit * 2.0 - 1.0) * (distance * 0.08).min(36.0)
    } else {
        0.0
    }
}

pub(super) fn interpolated_mouse_steps(
    distance: f64,
    duration_ms: u64,
    requested_steps: Option<usize>,
    human: bool,
) -> usize {
    requested_steps
        .unwrap_or_else(|| {
            let spatial_steps = ((distance / 12.0).ceil() as usize).clamp(1, 60);
            if human && duration_ms > 0 {
                spatial_steps.max(duration_ms.div_ceil(16) as usize)
            } else {
                spatial_steps
            }
        })
        .clamp(1, 240)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn interpolated_mouse_point(
    start_x: f64,
    start_y: f64,
    target_x: f64,
    target_y: f64,
    perp_x: f64,
    perp_y: f64,
    bend: f64,
    step: usize,
    steps: usize,
) -> (f64, f64) {
    if step == steps {
        return (target_x, target_y);
    }
    let t = step as f64 / steps as f64;
    let eased = t * t * (3.0 - 2.0 * t);
    let curve = 4.0 * t * (1.0 - t) * bend;
    (
        start_x + (target_x - start_x) * eased + perp_x * curve,
        start_y + (target_y - start_y) * eased + perp_y * curve,
    )
}

async fn handle_mousemove(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let x = cmd.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y = cmd.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let options = PointerMoveOptions::from_cmd(cmd, state);
    let buttons = state.mouse_state.buttons;
    move_mouse_interpolated(
        &mgr.client,
        &session_id,
        &mut state.mouse_state,
        x,
        y,
        &options,
        buttons,
        (0.0, 0.0),
        &state.recording_state.shared_cursor,
    )
    .await?;
    Ok(json!({ "moved": true, "x": x, "y": y }))
}

async fn handle_mousedown(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let button = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
    let params = build_mouse_event_params(
        &mut state.mouse_state,
        "mousePressed",
        None,
        None,
        Some(button),
        None,
        Some(1),
        None,
        None,
        None,
    );

    mgr.client
        .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
        .await?;
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(
            state.mouse_state.x,
            state.mouse_state.y,
            state.mouse_state.buttons,
        );
    }
    Ok(json!({ "pressed": true }))
}

async fn handle_mouseup(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let session_id = mgr.active_session_id()?.to_string();
    let button = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
    let params = build_mouse_event_params(
        &mut state.mouse_state,
        "mouseReleased",
        None,
        None,
        Some(button),
        None,
        Some(1),
        None,
        None,
        None,
    );

    mgr.client
        .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
        .await?;
    if let Ok(mut cursor) = state.recording_state.shared_cursor.lock() {
        cursor.record(
            state.mouse_state.x,
            state.mouse_state.y,
            state.mouse_state.buttons,
        );
    }
    Ok(json!({ "released": true }))
}

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

fn success_response(id: &str, data: Value) -> Value {
    json!({
        "id": id,
        "success": true,
        "data": data,
    })
}

/// Enrich ordinary browser results so discovery does not depend on the agent
/// remembering to call `webmcp list`. Administrative commands stay page-free.
fn includes_webmcp_context(action: &str) -> bool {
    action != "webmcp_list"
        && (!skip_launch_action(action)
            || matches!(action, "launch" | "webmcp_result" | "webmcp_cancel"))
}

async fn attach_webmcp_availability(resp: &mut Value, action: &str, state: &mut DaemonState) {
    if !includes_webmcp_context(action)
        || !state.supports_webmcp()
        || !state.webmcp_enabled
        || state.browser.is_none()
    {
        return;
    }
    // The first subscription is bounded. Once installed, observation is passive
    // and the dispatcher already drains CDP events after every browser action.
    let initializing = state
        .browser
        .as_ref()
        .and_then(|b| b.active_session_id().ok())
        .is_some_and(|session| !state.webmcp.observations.contains_key(session));
    let observed = enable_webmcp_events(state).await;
    let drained = if initializing {
        state.drain_cdp_events_background().await
    } else {
        Ok(())
    };
    let session = state
        .browser
        .as_ref()
        .and_then(|b| b.active_session_id().ok())
        .map(str::to_string);
    if let Some(session) = session {
        if observed.is_ok() && drained.is_ok() {
            if let Ok(tools) = state.webmcp.tools(&session) {
                let filter = state.domain_filter.read().await;
                attach_webmcp_availability_from_tools(
                    resp,
                    action,
                    &tools,
                    filter.as_ref(),
                    &mut state.webmcp,
                    &session,
                );
                return;
            }
        }
    }
    if let Some(context) = state.webmcp.context_unavailable() {
        insert_webmcp_context(resp, context);
    }
}

fn attach_webmcp_availability_from_tools(
    resp: &mut Value,
    action: &str,
    tools: &[webmcp::ToolRecord],
    domain_filter: Option<&DomainFilter>,
    runtime: &mut webmcp::RuntimeState,
    session: &str,
) {
    if !includes_webmcp_context(action) {
        return;
    }
    let allowed: Vec<_> = tools
        .iter()
        .filter(|tool| {
            let Some(filter) = domain_filter else {
                return true;
            };
            // A passive advertisement follows the same rule as list and invoke:
            // under an allowlist only a verified frame origin counts.
            runtime.has_verified_origin(session, &tool.frame_id, &tool.name)
                && filter.check_url(&tool.origin).is_ok()
        })
        .cloned()
        .collect();
    if let Some(context) = runtime.context_update(session, &allowed) {
        insert_webmcp_context(resp, context);
    }
}

fn insert_webmcp_context(resp: &mut Value, context: Value) {
    let Some(response) = resp.as_object_mut() else {
        return;
    };
    let data = response.entry("data").or_insert_with(|| json!({}));
    if let Some(data) = data.as_object_mut() {
        data.insert("webmcp".to_string(), context);
    }
}

fn inject_lifecycle(
    resp: &mut Value,
    state: &DaemonState,
    reused: bool,
    launched: bool,
    relaunched_browser: bool,
) {
    if resp.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return;
    }

    let Some(data) = resp.get_mut("data") else {
        return;
    };
    let Some(obj) = data.as_object_mut() else {
        return;
    };

    let data_reused = obj.get("reused").and_then(|v| v.as_bool()).unwrap_or(false);
    let data_launched = obj
        .get("launched")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let data_relaunched = obj
        .get("relaunchedBrowser")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let effective_reused = reused || data_reused;
    let effective_launched = launched || data_launched;
    let effective_relaunched = relaunched_browser || data_relaunched;

    obj.insert(
        "lifecycle".to_string(),
        json!({
            "reused": effective_reused,
            "launched": effective_launched,
            "relaunchedBrowser": effective_relaunched,
            "restartedBackground": false,
            "restoreStatus": state.restore_status,
            "saveStatus": state.restore_save_status,
            "effectiveLaunch": {
                "browserLaunched": has_active_browser_session(state),
                "engine": state.engine,
                "launchHash": state.launch_identity,
            }
        }),
    );
}

/// Splits `poppy:<code>: <message>` into the error envelope with its code.
fn poppy_error_response(id: &str, error: &str) -> Value {
    let rest = error.trim_start_matches(super::poppy::ERROR_PREFIX);
    let (code, message) = rest.split_once(": ").unwrap_or(("join_failed", rest));
    let mut resp = error_response(id, message);
    resp["code"] = json!(code);
    resp["data"] = json!({ "experimental": true, "joined": false });
    resp
}

fn attach_failed_lifecycle(resp: &mut Value, launched: bool, relaunched_browser: bool) {
    if resp.get("success").and_then(Value::as_bool) != Some(false) {
        return;
    }
    if let Some(lifecycle) = resp
        .get_mut("data")
        .and_then(|data| data.get_mut("lifecycle"))
        .and_then(Value::as_object_mut)
    {
        lifecycle.insert("launched".to_string(), json!(launched));
        lifecycle.insert("relaunchedBrowser".to_string(), json!(relaunched_browser));
    }
}

fn error_response(id: &str, error: &str) -> Value {
    let mut resp = json!({
        "id": id,
        "success": false,
        "error": error,
    });
    // Machine-readable code for "the bound tab no longer exists" so scripts
    // using --json can match on it instead of parsing the message.
    if let Some(code) = error_code::declared_code(error) {
        resp["code"] = json!(code);
    } else if let Some(code) = forms::form_error_code(error) {
        resp["code"] = json!(code);
    } else if let Some((code, _)) = error.split_once(": ") {
        if code.starts_with("webmcp_") {
            resp["code"] = json!(code);
        }
    }
    resp
}

/// Applies the session's `--pin-tab` setting to state and whichever backend is running. A pin
/// the running backend cannot enforce is refused before anything changes.
fn set_session_pin(state: &mut DaemonState, pin: bool) -> Result<(), String> {
    if pin && pin_tab_unenforceable(state) {
        return Err(ATTACH_PIN_TAB_ERROR.to_string());
    }
    state.pin_tab = pin;
    if let Some(ref mut mgr) = state.browser {
        mgr.set_pin_tab(pin);
    }
    if let Some(ref mut ff) = state.bidi {
        ff.set_pin(pin);
    }
    if pin {
        state.set_follow_opened_tabs(false);
    }
    Ok(())
}

/// Applies the session's `--pin-tab` to a browser this daemon has just
/// created. An attach already did this while restoring its binding, so a
/// backend that is pinned is left alone: re-pinning a `tab_gone` attach would
/// bind the neighbouring tab it refused to adopt (#2620).
fn pin_new_backend(state: &mut DaemonState) {
    if !state.pin_tab {
        return;
    }
    if let Some(ref mut mgr) = state.browser {
        if !mgr.pin_tab() {
            mgr.set_pin_tab(true);
        }
    }
}

fn attach_tab_gone_data(resp: &mut Value, state: &DaemonState) {
    if resp.get("code").and_then(Value::as_str) != Some("tab_gone") {
        return;
    }
    let Some((target_id, last_url)) = state
        .browser
        .as_ref()
        .and_then(BrowserManager::bound_target_gone_details)
        .or_else(|| state.bidi.as_ref().and_then(|ff| ff.contexts.pinned_gone()))
    else {
        return;
    };

    let mut data = json!({ "targetId": target_id });
    if !last_url.is_empty() {
        data["lastUrl"] = json!(last_url);
    }
    resp["data"] = data;
}

#[cfg(test)]
pub(crate) mod tests;
