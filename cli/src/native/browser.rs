use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch, Mutex};

use super::browser_process::ProcessState;
use super::cdp::chrome::{
    auto_connect_cdp, launch_chrome, ChromeProcess, LaunchOptions, CHROME_STARTUP_BUDGET,
};
use super::cdp::client::{
    is_session_detached_error, is_target_crashed_error, is_transport_failure_error, CdpClient,
};
use super::cdp::discovery::{discover_cdp_target_with_tls, discover_cdp_url_with_headers_and_tls};
use super::cdp::lightpanda::{launch_lightpanda, LightpandaLaunchOptions, LightpandaProcess};
use super::cdp::obscura::{
    launch_obscura, stealth_from_env as obscura_stealth_from_env, ObscuraLaunchOptions,
    ObscuraProcess,
};
use super::cdp::types::*;
use super::element::{resolve_element_object_id, RefMap};
use super::tab_binding;
use super::webmcp;

/// `navigator.maxTouchPoints` reported while touch emulation is enabled.
pub const TOUCH_POINTS: u32 = 5;

// ---------------------------------------------------------------------------
// Launch validation
// ---------------------------------------------------------------------------

/// Validates launch/connect options for incompatible combinations.
/// Returns `Ok(())` if valid, or `Err(msg)` with a user-friendly error.
pub fn validate_launch_options(
    extensions: Option<&[String]>,
    has_cdp: bool,
    profile: Option<&str>,
    storage_state: Option<&str>,
    allow_file_access: bool,
    executable_path: Option<&str>,
    ca_cert: Option<&str>,
) -> Result<(), String> {
    let has_extensions = extensions.map(|e| !e.is_empty()).unwrap_or(false);

    if has_extensions && has_cdp {
        return Err(
            "Cannot use extensions with cdp_url (extensions require local browser launch)"
                .to_string(),
        );
    }
    if profile.is_some() && has_cdp {
        return Err(
            "Cannot use profile with cdp_url (profile requires local browser launch)".to_string(),
        );
    }
    if storage_state.is_some() && profile.is_some() {
        return Err("Cannot use storage_state with profile".to_string());
    }
    if storage_state.is_some() && has_extensions {
        return Err("Cannot use storage_state with extensions".to_string());
    }
    if ca_cert.is_some() && has_cdp {
        return Err("--ca-cert requires a locally launched Chromium browser on Linux".to_string());
    }
    if ca_cert.is_some() && profile.is_some() {
        return Err(
            "--ca-cert cannot be combined with a Chrome profile because isolated CA trust changes the profile's NSS environment"
                .to_string(),
        );
    }
    if ca_cert.is_some() && !cfg!(target_os = "linux") {
        return Err("--ca-cert is currently supported only on Linux".to_string());
    }
    if allow_file_access {
        if let Some(path) = executable_path {
            let lower = path.to_lowercase();
            if lower.contains("firefox") || lower.contains("webkit") || lower.contains("safari") {
                return Err(
                    "allow_file_access is not supported with non-Chromium browsers".to_string(),
                );
            }
        }
    }
    Ok(())
}

/// Validates that Chrome-only options are not used with Lightpanda.
fn validate_lightpanda_options(options: &LaunchOptions) -> Result<(), String> {
    if options
        .extensions
        .as_ref()
        .map(|e| !e.is_empty())
        .unwrap_or(false)
    {
        return Err("Extensions are not supported with Lightpanda".to_string());
    }
    if options.profile.is_some() {
        return Err("Profiles are not supported with Lightpanda".to_string());
    }
    if options.storage_state.is_some() {
        return Err("Storage state is not supported with Lightpanda".to_string());
    }
    if options.allow_file_access {
        return Err("File access is not supported with Lightpanda".to_string());
    }
    if !options.headless {
        return Err("Headed mode is not supported with Lightpanda (headless only)".to_string());
    }
    if options.webgpu {
        return Err("WebGPU (--webgpu) is not supported with Lightpanda".to_string());
    }
    if options.ca_cert.is_some() {
        return Err("--ca-cert is not supported with Lightpanda (Chromium only)".to_string());
    }
    if !options.args.is_empty() {
        return Err(
            "Custom Chrome arguments (--args) are not supported with Lightpanda".to_string(),
        );
    }
    Ok(())
}

/// Liveness-probe timeout. A live renderer answers in ms; a discarded tab has
/// no renderer and never answers, so a short timeout is the only discard signal
/// CDP exposes (#1528). A false positive is cheap: recovery reactivates the tab,
/// which only reloads a genuinely discarded one and just focuses a live one.
const RENDERER_PROBE_TIMEOUT_MS: u64 = 3_000;

/// Returns the renderer liveness-probe timeout, honoring the test-only
/// `AGENT_BROWSER_TEST_PROBE_TIMEOUT_MS` override when running tests.
pub(crate) fn renderer_probe_timeout_ms() -> u64 {
    #[cfg(test)]
    if let Ok(raw) = std::env::var("AGENT_BROWSER_TEST_PROBE_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return ms;
            }
        }
    }
    RENDERER_PROBE_TIMEOUT_MS
}

/// How long a reactivated renderer gets to start answering before the tab is
/// declared unrecoverable.
const REVIVED_RENDERER_TIMEOUT_MS: u64 = 10_000;

const RENDERER_REVIVAL_POLL: Duration = Duration::from_millis(100);

/// Outcome of ensuring a tab's renderer can serve commands.
enum RendererState {
    /// The renderer answered the liveness probe.
    Responsive,
    /// The renderer did not answer and was reactivated; the page may have reloaded.
    Revived,
    /// The tab is alive but paused by a JavaScript dialog, so it cannot answer
    /// renderer-bound commands until the dialog is resolved.
    DialogBlocked,
}

/// Rejects unsupported Obscura launch options, including proxy bypass rules.
fn validate_obscura_options(options: &LaunchOptions) -> Result<(), String> {
    if options
        .extensions
        .as_ref()
        .map(|e| !e.is_empty())
        .unwrap_or(false)
    {
        return Err("Extensions are not supported with Obscura".to_string());
    }
    if options.profile.is_some() {
        return Err("Profiles are not supported with Obscura".to_string());
    }
    if options.storage_state.is_some() {
        return Err("Storage state is not supported with Obscura".to_string());
    }
    if options.allow_file_access {
        return Err("File access is not supported with Obscura".to_string());
    }
    if !options.headless {
        return Err("Headed mode is not supported with Obscura (headless only)".to_string());
    }
    if options.webgpu {
        return Err("WebGPU (--webgpu) is not supported with Obscura".to_string());
    }
    if options.ca_cert.is_some() {
        return Err("--ca-cert is not supported with Obscura (Chromium only)".to_string());
    }
    if options.proxy_bypass.is_some() {
        return Err("--proxy-bypass is not supported with Obscura (including AGENT_BROWSER_PROXY_BYPASS and NO_PROXY)".to_string());
    }
    if !options.args.is_empty() {
        return Err("Custom Chrome arguments (--args) are not supported with Obscura".to_string());
    }
    Ok(())
}

/// Returns true for Chrome internal targets that should not be selected
/// during auto-connect (e.g. chrome://, chrome-extension://, devtools://).
fn is_internal_chrome_target(url: &str) -> bool {
    url.starts_with("chrome://")
        || url.starts_with("chrome-extension://")
        || url.starts_with("devtools://")
}

pub(crate) fn should_track_target(target: &TargetInfo) -> bool {
    (target.target_type == "page" || target.target_type == "webview")
        && (target.url.is_empty() || !is_internal_chrome_target(&target.url))
}

fn update_page_target_info_in_pages(pages: &mut [PageInfo], target: &TargetInfo) -> bool {
    if let Some(page) = pages.iter_mut().find(|p| p.target_id == target.target_id) {
        page.url = target.url.clone();
        page.title = target.title.clone();
        page.target_type = target.target_type.clone();
        return true;
    }
    false
}

fn active_page_index_after_removal(
    active_page_index: usize,
    removed_index: usize,
    remaining_pages: usize,
) -> usize {
    if remaining_pages == 0 {
        return 0;
    }

    if removed_index < active_page_index {
        return active_page_index - 1;
    }

    if active_page_index >= remaining_pages {
        return remaining_pages - 1;
    }

    active_page_index
}

/// Decides the active page index after a page is appended.
///
/// A freshly appended page becomes active only when the caller explicitly
/// activates it (an explicit user command such as `tab new` / `window new`) or
/// when it is the first page (so a non-empty manager always has a valid active
/// index). Event-discovered / human-opened tabs are appended with
/// `activate = false` and must not steal the active pointer.
fn active_page_index_after_add(
    active_page_index: usize,
    new_index: usize,
    was_empty: bool,
    activate: bool,
) -> usize {
    if was_empty || activate {
        new_index
    } else {
        active_page_index
    }
}

/// The precondition code an error declares, from the shared code list.
pub fn precondition_code(error: &str) -> Option<&'static str> {
    super::error_code::precondition_code(error)
}

const HTML_TAGS: &[&str] = &[
    "a",
    "abbr",
    "address",
    "area",
    "article",
    "aside",
    "audio",
    "b",
    "base",
    "bdi",
    "bdo",
    "blockquote",
    "body",
    "br",
    "button",
    "canvas",
    "caption",
    "cite",
    "code",
    "col",
    "colgroup",
    "data",
    "datalist",
    "dd",
    "del",
    "details",
    "dfn",
    "dialog",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "i",
    "iframe",
    "img",
    "input",
    "ins",
    "kbd",
    "label",
    "legend",
    "li",
    "link",
    "main",
    "map",
    "mark",
    "menu",
    "meta",
    "meter",
    "nav",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "output",
    "p",
    "param",
    "picture",
    "pre",
    "progress",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "script",
    "search",
    "section",
    "select",
    "slot",
    "small",
    "source",
    "span",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "svg",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "u",
    "ul",
    "var",
    "video",
    "wbr",
];

const INPUT_TYPES: &[&str] = &[
    "button",
    "checkbox",
    "color",
    "date",
    "datetime-local",
    "email",
    "file",
    "hidden",
    "image",
    "month",
    "number",
    "password",
    "radio",
    "range",
    "reset",
    "search",
    "submit",
    "tel",
    "text",
    "time",
    "url",
    "week",
];

/// The static entry of `list` equal to `value`, ignoring ASCII case. Returning
/// the entry, not `value`, keeps page-controlled text out of messages.
fn known(list: &'static [&'static str], value: &str) -> Option<&'static str> {
    list.iter()
        .copied()
        .find(|item| item.eq_ignore_ascii_case(value))
}

/// Rejects a node that is not `<input type=file>`. The message names the node
/// only through the fixed tag and input type lists, never through text the page
/// controls.
pub(crate) fn ensure_file_input_shape(
    selector: &str,
    name: &str,
    input_type: Option<&str>,
) -> Result<(), String> {
    let tag = known(HTML_TAGS, name);
    if tag == Some("input") && input_type.and_then(|t| known(INPUT_TYPES, t)) == Some("file") {
        return Ok(());
    }
    let found = match (tag, input_type) {
        (Some("input"), Some(t)) => format!(
            "<input type={}>",
            known(INPUT_TYPES, t).unwrap_or("<unknown>")
        ),
        (Some(tag), _) => format!("<{tag}>"),
        (None, _) => "<unknown>".to_string(),
    };
    Err(format!(
        "not_file_input: '{selector}' matched {found}, not an <input type=file>"
    ))
}

/// Rejects a node that is not `<input type=file>`; `describe` is the
/// `DOM.describeNode` result.
fn ensure_file_input(selector: &str, describe: &Value) -> Result<(), String> {
    let node = describe.get("node");
    let name = node
        .and_then(|n| n.get("nodeName"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input_type = node
        .and_then(|n| n.get("attributes"))
        .and_then(|a| a.as_array())
        .and_then(|attrs| {
            attrs
                .chunks(2)
                .find(|pair| pair[0].as_str() == Some("type"))
                .and_then(|pair| pair.get(1))
                .and_then(|v| v.as_str())
        });
    ensure_file_input_shape(selector, name, input_type)
}

/// Converts common error messages into AI-friendly, actionable descriptions.
pub fn to_ai_friendly_error(error: &str) -> String {
    if super::error_code::declared_code(error).is_some() {
        return error.to_string();
    }
    if super::forms::form_error_code(error).is_some() {
        return error.to_string();
    }
    let lower = error.to_lowercase();
    // Classify a genuine locator miss first: its anchored shape ("No element
    // found: ...") echoes the selector/name, which may itself contain a word like
    // "timeout" or "intercept". The broad substring checks below would otherwise
    // flatten such a miss into the wrong guidance.
    if is_locator_miss(&lower) {
        let detail = error.trim_end_matches('.');
        return format!(
            "{detail}. Verify the selector, role, or name is correct and the element exists in the DOM."
        );
    }
    if lower.contains("strict mode violation") {
        return "Element matched multiple results. Use a more specific selector.".to_string();
    }
    if lower.contains("element is not visible") {
        return "Element exists but is not visible. Wait for it to become visible or scroll it into view."
            .to_string();
    }
    if lower.contains("intercept") {
        return "Another element is covering the target element. Try scrolling or closing overlays."
            .to_string();
    }
    if lower.contains("waiting for load state") {
        // Load-state timeouts already name the state and the budget that
        // expired; the generic message below would hide both.
        return error.to_string();
    }
    if lower.contains("timeout") {
        return "Operation timed out. The page may still be loading or the element may not exist."
            .to_string();
    }
    error.to_string()
}

/// True for the "couldn't find a matching element" family of messages
/// produced by locator code (`find role`, `find text`, CSS/ref resolution,
/// and friends). Every such message already carries the selector, role, or
/// name that failed to match, so this only appends actionable advice
/// instead of discarding that detail.
///
/// Deliberately narrower than a bare "no element" substring match, which
/// would also catch WebDriver protocol errors like "No element in response"
/// or "No element ID in response"; those indicate a malformed driver
/// payload, and "verify the selector is correct" is misleading advice for
/// them. A genuine WebDriver locator miss never reaches this function in
/// protocol shape: `element_id_from_value` translates the driver's
/// "no such element" error into the anchored "No element found by ..."
/// form, which this function classifies like any other miss.
fn is_locator_miss(lower: &str) -> bool {
    lower.starts_with("element not found")
        || lower.starts_with("no element found")
        || lower.starts_with("no element at index")
}

#[derive(Debug, Clone)]
pub struct PageInfo {
    pub tab_id: u32,
    /// Optional user-assigned label (e.g. "docs", "app"). Set via
    /// `tab new --label <name>`. Labels are agent-assigned and never
    /// auto-generated, never rewritten on navigation, and unique within a
    /// session. Agents use labels instead of `t<N>` for readable multi-tab
    /// workflows.
    pub label: Option<String>,
    pub target_id: String,
    pub session_id: String,
    pub url: String,
    pub title: String,
    pub target_type: String, // "page" or "webview"
}

/// How a tab runs while it is in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabKeep {
    /// The browser's own background throttling.
    #[default]
    Throttled,
    /// Focus emulation is held on the tab, so it runs at full speed.
    Live,
    /// The page is frozen until the tab becomes active again.
    Frozen,
}

impl TabKeep {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "throttled" => Ok(Self::Throttled),
            "live" => Ok(Self::Live),
            "frozen" => Ok(Self::Frozen),
            _ => Err(format!(
                "Unknown tab keep mode `{s}`; expected live, throttled, or frozen"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Throttled => "throttled",
            Self::Live => "live",
            Self::Frozen => "frozen",
        }
    }
}

/// Canonical string form of a stable tab id: `t1`, `t2`, ... The `t` prefix
/// disambiguates stable ids from positional indices (which the CLI no longer
/// accepts) and matches the `@e<N>` convention used for element refs.
pub fn format_tab_id(tab_id: u32) -> String {
    format!("t{}", tab_id)
}

/// A tab reference as parsed from CLI/JSON input. Either a stable id like
/// `t2`, a user-assigned label like `docs`, or a CDP target id like
/// `4A0B...C3`. Target ids are stable across daemon restarts, unlike `t<N>`
/// ids which are per-daemon counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabRef {
    Id(u32),
    Label(String),
    Target(String),
}

/// Heuristic for CDP target ids: long hex strings (Chrome uses 32 uppercase
/// hex chars). Only used for inputs that are not valid labels; label-shaped
/// hex strings resolve label-first with a target-id fallback.
fn looks_like_target_id(s: &str) -> bool {
    s.len() >= 16 && s.chars().all(|c| c.is_ascii_hexdigit())
}

impl TabRef {
    /// Parse a user-supplied string tab reference. Rejects bare integers
    /// with a teaching error so agents and scripts don't silently confuse
    /// stable ids with positional indices.
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        if input.is_empty() {
            return Err("Empty tab reference; expected `t<N>` (e.g. `t2`) or a label".to_string());
        }
        if let Some(digits) = input.strip_prefix('t').or_else(|| input.strip_prefix('T')) {
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                let id: u32 = digits.parse().map_err(|_| {
                    format!(
                        "Tab id `{}` out of range; ids are incrementing positive integers",
                        input
                    )
                })?;
                if id == 0 {
                    return Err(format!(
                        "Tab id `{}` is invalid; tab ids start at t1",
                        input
                    ));
                }
                return Ok(TabRef::Id(id));
            }
        }
        if looks_like_target_id(input) && !is_valid_label(input) {
            return Ok(TabRef::Target(input.to_string()));
        }
        if input.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!(
                "Expected a tab id like `t{}` or a label; positional integers are not accepted \
                 (run `agent-browser tab` to list stable tab ids)",
                input
            ));
        }
        if !is_valid_label(input) {
            return Err(format!(
                "Invalid tab label `{}`; labels must start with a letter and contain only \
                 letters, digits, `-`, and `_`",
                input
            ));
        }
        Ok(TabRef::Label(input.to_string()))
    }
}

/// Labels must look like identifiers: start with a letter, contain only
/// letters/digits/dashes/underscores. This keeps them distinguishable from
/// `t<N>` ids at a glance and safe to pass through shells without quoting.
pub fn is_valid_label(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    Load,
    DomContentLoaded,
    NetworkIdle,
    None,
}

impl WaitUntil {
    pub fn from_str(s: &str) -> Self {
        match s {
            "domcontentloaded" => Self::DomContentLoaded,
            "networkidle" => Self::NetworkIdle,
            "none" => Self::None,
            _ => Self::Load,
        }
    }

    /// CLI-facing name for this state, used in wait errors.
    pub fn label(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::DomContentLoaded => "domcontentloaded",
            Self::NetworkIdle => "networkidle",
            Self::None => "none",
        }
    }
}

/// Why a lifecycle wait stopped before reaching its state.
#[derive(Debug, PartialEq, Eq)]
enum LifecycleWaitError {
    TimedOut,
    StreamClosed,
}

/// Page events that report a navigation's commit and its load completion. A
/// dedicated tap for these keeps a heavy page's event volume from dropping them.
const NAVIGATION_EVENTS: &[&str] = &[
    "Page.frameNavigated",
    "Page.loadEventFired",
    "Page.domContentEventFired",
];

/// Error returned when a load-state wait exceeds the caller's timeout budget.
pub(crate) fn load_state_timeout_error(wait_until: WaitUntil, timeout: Duration) -> String {
    format!(
        "Timed out after {}ms waiting for load state '{}'",
        timeout.as_millis(),
        wait_until.label()
    )
}

/// Error returned when the navigation did not start within its budget.
fn navigation_timeout_error(timeout: Duration) -> String {
    format!(
        "Timed out after {}ms waiting for the page to start navigating",
        timeout.as_millis()
    )
}

/// Turns a lifecycle wait failure into a message that reports the caller's
/// configured budget rather than whatever slice of it remained.
fn lifecycle_wait_error(
    wait_until: WaitUntil,
    timeout: Duration,
    error: LifecycleWaitError,
) -> String {
    match error {
        LifecycleWaitError::TimedOut => load_state_timeout_error(wait_until, timeout),
        LifecycleWaitError::StreamClosed => "Event stream closed".to_string(),
    }
}

/// Time left before `deadline`, never zero so a helper timeout still expires.
fn remaining_budget(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1))
}

/// Verdict on one liveness probe (`None` means it timed out).
///
/// A reply proves life only while the transport is still open: a response
/// delivered just as the reader sees EOF must not mask a dead socket (#2108).
/// A protocol error on an external session keeps it attached; an owned browser
/// that stops answering is relaunched. A timeout is not a verdict: the caller
/// probes the transport with a Ping/Pong before it decides.
fn liveness_verdict(
    answer: Option<Result<Value, String>>,
    external: bool,
    transport_open: bool,
) -> bool {
    match answer {
        Some(Ok(_)) => transport_open,
        Some(Err(error)) => external && transport_open && !is_transport_failure_error(&error),
        None => false,
    }
}

pub enum BrowserProcess {
    Chrome(ChromeProcess),
    Lightpanda(LightpandaProcess),
    Obscura(ObscuraProcess),
}

impl BrowserProcess {
    pub fn wait_or_kill(&mut self, timeout: std::time::Duration) -> Result<(), String> {
        match self {
            BrowserProcess::Chrome(p) => p.wait_or_kill(timeout),
            BrowserProcess::Lightpanda(p) => p.kill(),
            BrowserProcess::Obscura(p) => p.kill(),
        }
    }

    /// Kills the process tree and waits for it to exit, confirming it is reaped.
    pub fn kill_and_wait(&mut self) -> Result<(), String> {
        match self {
            BrowserProcess::Chrome(p) => p.kill_and_wait(),
            BrowserProcess::Lightpanda(p) => p.kill(),
            BrowserProcess::Obscura(p) => p.kill(),
        }
    }

    fn process_state(&mut self) -> ProcessState {
        match self {
            BrowserProcess::Chrome(p) => p.process_state(),
            BrowserProcess::Lightpanda(p) => p.process_state(),
            BrowserProcess::Obscura(p) => p.process_state(),
        }
    }

    #[cfg(test)]
    pub fn has_exited(&mut self) -> bool {
        self.process_state() == ProcessState::Exited
    }
}

/// A CDP socket that a preflight already dialed and probed, ready to become a
/// [`BrowserManager`]. Attaching with it keeps the single WebSocket upgrade the
/// preflight made instead of dialing the browser a second time (#2777).
///
/// Its `Debug` prints nothing about the socket, which can carry credentials.
/// Dropping an unconsumed transport closes it in the background; callers that
/// can await should use [`PreparedCdp::close`] instead.
pub struct PreparedCdp {
    ws_url: String,
    client: Option<Arc<CdpClient>>,
}

impl PreparedCdp {
    /// Wraps an existing CDP client and its WebSocket URL.
    pub fn from_client(client: CdpClient, ws_url: String) -> Self {
        Self {
            ws_url,
            client: Some(Arc::new(client)),
        }
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// The probed client, while the transport is still armed.
    fn client(&self) -> &CdpClient {
        self.client
            .as_deref()
            .expect("prepared CDP transport already consumed")
    }

    /// A handle to the probed socket, for a caller that has not taken ownership
    /// yet. The transport stays armed, so a cancelled caller still closes it.
    fn clone_client(&self) -> Arc<CdpClient> {
        Arc::clone(
            self.client
                .as_ref()
                .expect("prepared CDP transport already consumed"),
        )
    }

    /// Closes an abandoned candidate transport without rebuilding it.
    pub async fn close(mut self) {
        if let Some(client) = self.client.take() {
            client.close().await;
        }
    }

    /// Stops `Drop` from closing a transport its new owner now holds.
    fn disarm(mut self) {
        self.client = None;
    }
}

impl Drop for PreparedCdp {
    fn drop(&mut self) {
        // Last resort for a transport abandoned on an early return; the paths
        // that can await close it explicitly.
        let Some(client) = self.client.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { client.close().await });
        }
    }
}

/// Prints nothing about the socket: not the endpoint (it can carry
/// credentials) and not the client.
impl std::fmt::Debug for PreparedCdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedCdp")
            .field("consumed", &self.client.is_none())
            .finish_non_exhaustive()
    }
}

pub struct BrowserManager {
    pub client: Arc<CdpClient>,
    /// Keep CDP tab creation and selection from taking desktop focus.
    pub background: bool,
    browser_process: Option<BrowserProcess>,
    ws_url: String,
    pages: Vec<PageInfo>,
    /// Background mode per CDP target id. A tab without an entry is throttled.
    tab_keep: HashMap<String, TabKeep>,
    /// CDP sessions retained for observed pages so network controls (domain
    /// filter, proxy auth) can run on a peer-pinned tab without adopting it.
    /// Keyed by target id. A session is only reused when the peer releases the
    /// pin and this session explicitly promotes the tab.
    observed_control_sessions: HashMap<String, String>,
    active_page_index: usize,
    /// Stored download path from launch options, re-applied to new contexts (e.g., recording)
    pub download_path: Option<String>,
    /// Whether to ignore HTTPS certificate errors, re-applied to new contexts (e.g., recording)
    pub ignore_https_errors: bool,
    /// Origins visited during this session, used by save_state to collect cross-origin localStorage.
    visited_origins: HashSet<String>,
    next_tab_id: u32,
    /// True when the CDP WebSocket is already scoped to a page target and
    /// browser-level Target.* commands are not available.
    direct_page: bool,
    /// Strict session-to-tab binding (`--pin-tab`). When enabled, the session
    /// never silently adopts another tab: if the bound tab goes away, page
    /// commands fail with a `tab_gone` error until the agent re-binds via
    /// `tab new` or `tab <ref>`.
    pin_tab: bool,
    /// CDP target id of the tab this session is bound to. Updated whenever
    /// the session creates a tab or explicitly switches tabs; persisted by
    /// the daemon so re-attach selects the same tab instead of index 0.
    bound_target_id: Option<String>,
    /// Set when `pin_tab` is enabled and the bound tab was destroyed
    /// (externally, or found missing at attach time): `(target_id, last_url)`.
    /// While set, commands that need the active page fail with `tab_gone`.
    bound_target_gone: Option<(String, String)>,
    /// Target that timed out and failed the liveness probe once. A second
    /// strike on the same target replaces it; a working command clears it,
    /// so a long but finite script does not cost the tab.
    wedge_suspect: Option<String>,
    /// Whether the daemon-spawned browser actually runs headless after
    /// launch rules such as extension-forced headed mode. Meaningless for
    /// attached browsers (browser_process is None).
    headless: bool,
    /// Whether the outdated-browser check already read this connection's
    /// product. A reconnect builds a new manager, so even a reused CDP URL
    /// is checked again.
    product_checked: bool,
}

/// Stable machine-readable prefix for "the bound tab no longer exists"
/// errors, so scripts using `--json` can match on it.
pub const TAB_GONE_PREFIX: &str = "tab_gone:";

/// Stable machine-readable prefix for "the active tab stopped responding"
/// errors (#1713). The message says whether the tab was replaced.
pub const PAGE_WEDGED_PREFIX: &str = "page_wedged:";

/// What happened to a tab whose renderer stopped answering.
pub struct WedgeReport {
    pub target_id: String,
    /// CDP session of the wedged tab, for dropping its per-session state.
    pub session_id: String,
    pub last_url: String,
    /// Target of the blank tab that took its slot; `None` when the tab was
    /// left alone (attached browser, or the browser itself did not answer).
    pub replacement_target_id: Option<String>,
    /// The tab is left alone for good (attached browser, or policy does not
    /// allow the agent to replace tabs): the user acts.
    pub kept: bool,
}

impl WedgeReport {
    pub fn error_message(&self) -> String {
        let url = if self.last_url.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.last_url)
        };
        match self.replacement_target_id {
            Some(_) => format!(
                "{} the active tab{} stopped responding and was replaced by a blank tab; \
                 navigate again to continue",
                PAGE_WEDGED_PREFIX, url
            ),
            None if self.kept => format!(
                "{} the active tab{} stopped responding; close it or switch tabs to continue",
                PAGE_WEDGED_PREFIX, url
            ),
            None => format!(
                "{} the active tab{} stopped responding; if it still does not respond, the next \
                 command that times out replaces it with a blank tab",
                PAGE_WEDGED_PREFIX, url
            ),
        }
    }

    pub fn data(&self) -> Value {
        let mut data = json!({
            "targetId": self.target_id,
            "replaced": self.replacement_target_id.is_some(),
        });
        if !self.last_url.is_empty() {
            data["lastUrl"] = json!(self.last_url);
        }
        if let Some(ref id) = self.replacement_target_id {
            data["newTargetId"] = json!(id);
        }
        data
    }
}

pub(crate) fn tab_gone_error(target_id: &str, last_url: &str) -> String {
    let url_part = if last_url.is_empty() {
        String::new()
    } else {
        format!(", last url {}", last_url)
    };
    format!(
        "{} bound tab is gone (target {}{}). Run `agent-browser tab new <url>` to bind a new \
         tab, or `agent-browser tab list` to pick an existing one",
        TAB_GONE_PREFIX, target_id, url_part
    )
}

const LIGHTPANDA_CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const LIGHTPANDA_TARGET_INIT_TIMEOUT: Duration = Duration::from_secs(10);
const FAILED_INITIALIZATION_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

const OBSCURA_CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OBSCURA_CDP_CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const OBSCURA_TARGET_INIT_TIMEOUT: Duration = Duration::from_secs(10);

const CDP_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Budget for the liveness probe. A slow reply only condemns an owned browser.
const LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Budget for the Ping/Pong check that decides a timed-out external probe.
const LIVENESS_PING_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// Owned browsers that answered within this window and are not wedge-suspected skip `Browser.getVersion`.
const OWNED_LIVENESS_REUSE_WINDOW: Duration = Duration::from_secs(5);

/// Runs `kill` off the async runtime and returns the handle on failure so the
/// caller can retry. Once scheduled, the blocking task keeps running if the
/// caller cancels, and any leftover handle is dropped with the shared slot.
pub(crate) async fn kill_shared_process<T: Send + 'static>(
    process: T,
    kill: impl FnOnce(&mut T) -> Result<(), String> + Send + 'static,
) -> (Option<T>, Result<(), String>) {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(Some(process)));
    let worker = std::sync::Arc::clone(&shared);
    let task = tokio::task::spawn_blocking(move || {
        let mut slot = worker.lock().expect("browser process slot mutex poisoned");
        let Some(process) = slot.as_mut() else {
            return Err("the browser process handle was lost".to_string());
        };
        // Keep ownership available for retry without poisoning the slot if kill panics.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| kill(process)))
            .unwrap_or_else(|_| Err("browser kill task panicked".to_string()));
        if result.is_ok() {
            let killed = slot.take();
            drop(slot);
            drop(killed);
        }
        result
    })
    .await;
    let leftover = shared
        .lock()
        .expect("browser process slot mutex poisoned")
        .take();
    match task {
        Ok(result) => (leftover, result),
        Err(error) => (
            leftover,
            Err(format!("could not join the browser kill task: {error}")),
        ),
    }
}

impl BrowserManager {
    #[cfg(test)]
    pub(super) fn owns_obscura_process(&self) -> bool {
        matches!(
            self.browser_process.as_ref(),
            Some(BrowserProcess::Obscura(_))
        )
    }

    /// True when a *default* idle timeout must not close this browser:
    /// a headed window may be in direct human use outside the daemon's socket
    /// commands and dashboard input, and a user-attached browser
    /// (`connect_cdp`) was not spawned by the daemon and cannot be relaunched
    /// on the next command. Provider connections also use `connect_cdp`, so
    /// callers must override this result when the daemon owns the provider
    /// lifecycle. An explicit AGENT_BROWSER_IDLE_TIMEOUT_MS applies regardless.
    pub fn blocks_default_idle_shutdown(&self) -> bool {
        self.browser_process.is_none() || !self.headless
    }

    pub async fn launch(
        options: LaunchOptions,
        engine: Option<&str>,
        background: bool,
        pending: &super::actions::TeardownQueue,
    ) -> Result<Self, String> {
        let engine = engine.unwrap_or("chrome");
        let deadline = Instant::now() + CHROME_STARTUP_BUDGET;

        match engine {
            "chrome" => {
                validate_launch_options(
                    options.extensions.as_deref(),
                    false,
                    options.profile.as_deref(),
                    options.storage_state.as_deref(),
                    options.allow_file_access,
                    options.executable_path.as_deref(),
                    options.ca_cert.as_deref(),
                )?;
                if options.ca_cert.is_some() && options.ignore_https_errors {
                    return Err(
                        "--ca-cert cannot be combined with --ignore-https-errors".to_string()
                    );
                }
            }
            "lightpanda" => {
                validate_lightpanda_options(&options)?;
            }
            "obscura" => {
                validate_obscura_options(&options)?;
            }
            _ => {
                return Err(format!(
                    "unknown_engine: Unknown engine '{}'. Supported engines: chrome, lightpanda, obscura, firefox",
                    engine
                ));
            }
        }

        let ignore_https_errors = options.ignore_https_errors;
        let user_agent = options.user_agent.clone();
        let color_scheme = options.color_scheme.clone();
        let download_path = options.download_path.clone();
        let headless = options.effectively_headless();

        let (ws_url, process) = match engine {
            "lightpanda" => {
                let lp_options = LightpandaLaunchOptions {
                    executable_path: options.executable_path.clone(),
                    proxy: options.proxy.clone(),
                    port: None,
                };
                let lp = launch_lightpanda(&lp_options, pending).await?;
                let url = lp.ws_url.clone();
                (url, BrowserProcess::Lightpanda(lp))
            }
            "obscura" => {
                let obscura_options = ObscuraLaunchOptions {
                    executable_path: options.executable_path.clone(),
                    proxy: options.proxy.clone(),
                    port: None,
                    stealth: obscura_stealth_from_env(),
                };
                let ob = launch_obscura(&obscura_options, pending).await?;
                let url = ob.ws_url.clone();
                (url, BrowserProcess::Obscura(ob))
            }
            _ => {
                let mut launch =
                    tokio::task::spawn_blocking(move || launch_chrome(&options, deadline));
                let chrome = match tokio::time::timeout_at(deadline.into(), &mut launch).await {
                    Ok(Ok(Ok(chrome))) => chrome,
                    Ok(Ok(Err(error))) => return Err(error),
                    Ok(Err(join)) => return Err(format!("Chrome launch task failed: {}", join)),
                    Err(_) => {
                        pending.defer_chrome(launch);
                        return Err(chrome_startup_timeout());
                    }
                };
                let url = chrome.ws_url.clone();
                (url, BrowserProcess::Chrome(chrome))
            }
        };

        let mut defer_teardown =
            |process| pending.push(super::actions::PendingTeardown::Browser(process));
        let manager = if engine == "lightpanda" {
            initialize_lightpanda_manager(ws_url, process, background, &mut defer_teardown).await?
        } else if engine == "obscura" {
            initialize_obscura_manager(ws_url, process, background, &mut defer_teardown).await?
        } else {
            let client = match within_launch_deadline(deadline, CdpClient::connect(&ws_url)).await {
                Ok(client) => Arc::new(client),
                Err(error) => {
                    return Err(Self::failed_connection(process, error, defer_teardown).await);
                }
            };
            let mut manager = Self {
                client,
                browser_process: Some(process),
                ws_url,
                pages: Vec::new(),
                background,
                tab_keep: HashMap::new(),
                observed_control_sessions: HashMap::new(),
                active_page_index: 0,
                download_path: download_path.clone(),
                ignore_https_errors,
                visited_origins: HashSet::new(),
                next_tab_id: 1,
                direct_page: false,
                pin_tab: false,
                bound_target_id: None,
                bound_target_gone: None,
                wedge_suspect: None,
                headless,
                product_checked: false,
            };
            if let Err(error) =
                within_launch_deadline(deadline, manager.discover_and_attach_targets()).await
            {
                return Err(manager.failed_initialization(error, defer_teardown).await);
            }
            manager
        };

        let configured = within_launch_deadline(deadline, async {
            let session_id = manager.active_session_id()?;
            if ignore_https_errors {
                let _ = manager
                    .client
                    .send_command(
                        "Security.setIgnoreCertificateErrors",
                        Some(json!({ "ignore": true })),
                        Some(session_id),
                    )
                    .await;
            }

            if let Some(ref ua) = user_agent {
                let _ = manager
                    .client
                    .send_command(
                        "Emulation.setUserAgentOverride",
                        Some(json!({ "userAgent": ua })),
                        Some(session_id),
                    )
                    .await;
            }

            if let Some(ref scheme) = color_scheme {
                let _ = manager
                    .client
                    .send_command(
                        "Emulation.setEmulatedMedia",
                        Some(json!({ "features": [{ "name": "prefers-color-scheme", "value": scheme }] })),
                        Some(session_id),
                    )
                    .await;
            }

            manager.enable_download_events().await;
            Ok(())
        })
        .await;
        match configured {
            Ok(()) => Ok(manager),
            Err(error) => Err(manager.failed_initialization(error, defer_teardown).await),
        }
    }

    #[cfg(test)]
    pub async fn connect_cdp(url: &str) -> Result<Self, String> {
        Self::connect_cdp_with_tls(url, &crate::tls::TrustOptions::default(), false).await
    }

    pub async fn connect_cdp_with_tls(
        url: &str,
        trust: &crate::tls::TrustOptions,
        background: bool,
    ) -> Result<Self, String> {
        Self::connect_cdp_inner(url, false, None, trust, background).await
    }

    /// Resolves and probes a CDP target without creating or attaching pages.
    /// The returned transport keeps the probed socket, so the attach that
    /// follows reuses it instead of dialing the browser again (#2777).
    pub async fn resolve_cdp_target(
        input: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<PreparedCdp, String> {
        Self::resolve_cdp_target_with_tls(input, headers, &crate::tls::TrustOptions::default())
            .await
    }

    pub async fn resolve_cdp_target_with_tls(
        input: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
    ) -> Result<PreparedCdp, String> {
        Self::resolve_cdp_target_with_discovery(input, headers, trust, false).await
    }

    pub(crate) async fn resolve_cdp_target_with_discovery(
        input: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
        explicit_port: bool,
    ) -> Result<PreparedCdp, String> {
        let address = cdp_port_address(input).or_else(|| {
            if !explicit_port {
                return None;
            }
            let url = url::Url::parse(input).ok()?;
            Some(format!(
                "{}:{}",
                url.host_str()?,
                url.port_or_known_default()?
            ))
        });
        let ws_url = resolve_cdp_url(
            input,
            headers.as_deref().unwrap_or_default(),
            trust,
            true,
            !explicit_port,
        )
        .await?;
        Self::prepare_cdp_target(input, ws_url, headers, trust, address).await
    }

    /// Resolves CDP with HTTP discovery on the URL's authority, even for a root
    /// URL without a port, so a plain HTTP(S) endpoint is probed for CDP first.
    pub(crate) async fn resolve_cdp_target_with_http_discovery(
        input: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
    ) -> Result<PreparedCdp, String> {
        let address = cdp_port_address(input);
        let ws_url = resolve_cdp_url(
            input,
            headers.as_deref().unwrap_or_default(),
            trust,
            true,
            false,
        )
        .await?;
        Self::prepare_cdp_target(input, ws_url, headers, trust, address).await
    }

    /// Dials a resolved CDP WebSocket and verifies it answers `Browser.getVersion`.
    async fn prepare_cdp_target(
        input: &str,
        ws_url: String,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
        address: Option<String>,
    ) -> Result<PreparedCdp, String> {
        let headers = headers_for_resolved_websocket(input, &ws_url, headers);
        let client = tokio::time::timeout(
            CDP_PROBE_TIMEOUT,
            CdpClient::connect_with_headers_and_tls(&ws_url, headers, trust),
        )
        .await
        .map_err(|_| match &address {
            Some(address) => format!("CDP connect to {address} timed out"),
            None => "CDP connect timed out".to_string(),
        })??;
        // Guard the socket from the upgrade on: a dropped or failed probe closes
        // the transport instead of leaving it to the `Drop` fallback.
        let prepared = PreparedCdp::from_client(client, ws_url);
        let probe = tokio::time::timeout(
            CDP_PROBE_TIMEOUT,
            prepared
                .client()
                .send_command("Browser.getVersion", None, None),
        )
        .await;
        match probe {
            Ok(Ok(value))
                if value.get("ready").and_then(|v| v.as_bool()).is_some()
                    && value.get("protocolVersion").is_none()
                    && value.get("product").is_none() =>
            {
                prepared.close().await;
                Err(match &address {
                    Some(address) => {
                        format!("Target {address} returned a non-CDP reply to Browser.getVersion")
                    }
                    None => "Target returned a non-CDP reply to Browser.getVersion".to_string(),
                })
            }
            Ok(Ok(_)) => Ok(prepared),
            // A rejected or unanswered probe leaves nothing to reuse, so the
            // candidate socket is closed here.
            Ok(Err(error)) => {
                prepared.close().await;
                Err(error)
            }
            Err(_) => {
                prepared.close().await;
                Err(match &address {
                    Some(address) => {
                        format!("CDP target {address} did not answer Browser.getVersion")
                    }
                    None => "CDP target did not answer Browser.getVersion".to_string(),
                })
            }
        }
    }

    /// Connect to a provider CDP proxy where the WebSocket IS the page session.
    /// Skips browser-level Target.* commands that most proxies don't support.
    pub async fn connect_cdp_direct(url: &str) -> Result<Self, String> {
        Self::connect_cdp_direct_with_headers_and_tls(
            url,
            None,
            &crate::tls::TrustOptions::default(),
            false,
        )
        .await
    }

    pub async fn connect_cdp_direct_with_headers_and_tls(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
        background: bool,
    ) -> Result<Self, String> {
        Self::connect_cdp_inner(url, true, headers, trust, background).await
    }

    pub async fn connect_cdp_with_headers_and_tls(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
        background: bool,
    ) -> Result<Self, String> {
        Self::connect_cdp_inner(url, false, headers, trust, background).await
    }

    /// Connects with a transport that [`Self::resolve_cdp_target_with_tls`]
    /// already dialed and probed (#2777). The transport stays armed through the
    /// async initialization, so a cancelled or failed attach still closes it.
    pub async fn connect_cdp_prepared(
        prepared: PreparedCdp,
        pin_tab: bool,
        background: bool,
    ) -> Result<Self, String> {
        let ws_url = prepared.ws_url().to_string();
        let client = prepared.clone_client();
        let manager =
            Self::from_connected_client(client, ws_url, false, pin_tab, background).await?;
        // The manager owns the socket now; only here is the guard disarmed.
        prepared.disarm();
        Ok(manager)
    }

    async fn connect_cdp_inner(
        url: &str,
        direct_page: bool,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
        background: bool,
    ) -> Result<Self, String> {
        let ws_url = resolve_cdp_url(
            url,
            headers.as_deref().unwrap_or_default(),
            trust,
            false,
            true,
        )
        .await?;
        let headers = headers_for_resolved_websocket(url, &ws_url, headers);
        let client =
            Arc::new(CdpClient::connect_with_headers_and_tls(&ws_url, headers, trust).await?);
        Self::from_connected_client(client, ws_url, direct_page, false, background).await
    }

    async fn from_connected_client(
        client: Arc<CdpClient>,
        ws_url: String,
        direct_page: bool,
        pin_tab: bool,
        background: bool,
    ) -> Result<Self, String> {
        let mut manager = Self {
            client,
            browser_process: None,
            ws_url,
            pages: Vec::new(),
            background,
            tab_keep: HashMap::new(),
            observed_control_sessions: HashMap::new(),
            active_page_index: 0,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            next_tab_id: 1,
            direct_page,
            pin_tab,
            bound_target_id: None,
            bound_target_gone: None,
            wedge_suspect: None,
            headless: true,
            product_checked: false,
        };

        let initialization = if direct_page {
            let tab_id = manager.assign_tab_id();
            manager.pages.push(PageInfo {
                tab_id,
                label: None,
                target_id: "provider-page".to_string(),
                session_id: String::new(),
                url: String::new(),
                title: String::new(),
                target_type: "page".to_string(),
            });
            manager.active_page_index = 0;
            manager.enable_domains_direct().await
        } else {
            manager.discover_and_attach_targets().await
        };
        if let Err(error) = initialization {
            // This was an attachment; only our transport needs cleanup.
            return Err(match manager.close().await {
                Ok(()) => error,
                Err(close_error) => format!("{error}; {close_error}"),
            });
        }
        Ok(manager)
    }

    pub async fn connect_auto(pin_tab: bool, background: bool) -> Result<Self, String> {
        let ws_url = auto_connect_cdp().await?;
        let client = Arc::new(CdpClient::connect(&ws_url).await?);
        Self::from_connected_client(client, ws_url, false, pin_tab, background).await
    }

    async fn discover_and_attach_targets(&mut self) -> Result<(), String> {
        self.client
            .send_command_typed::<_, Value>(
                "Target.setDiscoverTargets",
                &SetDiscoverTargetsParams { discover: true },
                None,
            )
            .await?;

        let result: GetTargetsResult = self
            .client
            .send_command_typed("Target.getTargets", &json!({}), None)
            .await?;

        let page_targets: Vec<TargetInfo> = result
            .target_infos
            .into_iter()
            .filter(should_track_target)
            .collect();

        if page_targets.is_empty() {
            // A pinned attach creates its own tab after checking the binding.
            // A missing persisted target must stay gone until explicit recovery.
            if !self.pin_tab {
                self.tab_new(None, None).await?;
            }
        } else {
            for target in &page_targets {
                let attach_result: AttachToTargetResult = self
                    .client
                    .send_command_typed(
                        "Target.attachToTarget",
                        &AttachToTargetParams {
                            target_id: target.target_id.clone(),
                            flatten: true,
                        },
                        None,
                    )
                    .await?;

                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                self.pages.push(PageInfo {
                    tab_id,
                    label: None,
                    target_id: target.target_id.clone(),
                    session_id: attach_result.session_id.clone(),
                    url: target.url.clone(),
                    title: target.title.clone(),
                    target_type: target.target_type.clone(),
                });
            }

            // A pinned attach selects and initializes its own target after
            // reading the binding. Don't probe or revive an arbitrary tab
            // first, even when every existing renderer has been discarded.
            if self.pin_tab {
                return Ok(());
            }

            // Enable domains on a live tab, not blindly on the first target.
            // Target.getTargets order is not activity-sorted, so the first
            // target is often a Memory-Saver-discarded tab whose renderer is
            // gone; Page.enable on it never answers and connect hangs (#1036).
            // Probe for a live renderer and make that tab active. Only if every
            // tab is discarded do we revive the first one (browser-level and
            // bounded, so connect never rides the 30s renderer-command ceiling).
            let session_ids: Vec<String> =
                self.pages.iter().map(|p| p.session_id.clone()).collect();
            let active = match self.find_live_page_index(&session_ids).await {
                Some(index) => index,
                None => {
                    // No live tab to fall back to: revive the first one. There
                    // is no active dialog at connect time, so dialog_session is
                    // None. The RendererState is discarded; we only need it to
                    // not error (an unrevivable tab fails connect fast).
                    let target_id = self.pages[0].target_id.clone();
                    self.ensure_renderer_alive(&session_ids[0], &target_id, None)
                        .await?;
                    0
                }
            };
            self.active_page_index = active;
            let session_id = self.pages[active].session_id.clone();
            self.enable_domains(&session_id).await?;
        }

        Ok(())
    }

    /// Revive the active tab if the browser discarded it (Memory Saver), then
    /// enable CDP domains on it. The pin-tab restore path re-selects a
    /// persisted tab that may be discarded; enabling domains on it directly
    /// hangs on `Page.enable`, so revive first (the path tab switch uses).
    pub async fn revive_and_enable_active(&self) -> Result<(), String> {
        let session_id = self.active_session_id()?.to_string();
        let target_id = self.active_target_id()?.to_string();
        self.ensure_renderer_alive(&session_id, &target_id, None)
            .await?;
        self.enable_domains(&session_id).await
    }

    pub async fn prepare_domains_pub(&self, session_id: &str) -> Result<(), String> {
        self.prepare_domains(session_id).await
    }

    pub async fn resume_if_waiting_pub(&self, session_id: &str) -> Result<(), String> {
        self.resume_if_waiting(session_id).await
    }

    pub async fn enable_browser_auto_attach_pub(&self) -> Result<(), String> {
        self.client
            .send_command(
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true
                })),
                None,
            )
            .await?;
        Ok(())
    }

    async fn enable_domains(&self, session_id: &str) -> Result<(), String> {
        self.prepare_domains(session_id).await?;
        self.resume_if_waiting(session_id).await?;
        Ok(())
    }

    async fn prepare_domains(&self, session_id: &str) -> Result<(), String> {
        self.client
            .send_command_no_params("Page.enable", Some(session_id))
            .await?;
        self.client
            .send_command_no_params("Runtime.enable", Some(session_id))
            .await?;
        self.client
            .send_command_no_params("Network.enable", Some(session_id))
            .await?;
        let _ = webmcp::probe_page(
            self.client.as_ref(),
            Some(session_id),
            false,
            webmcp::probe_window(),
        )
        .await
        .enabled;
        // Enable auto-attach for cross-origin iframe support.
        // flatten: true gives each iframe its own session_id.
        // waitForDebuggerOnStart keeps child targets paused until the daemon
        // installs any required network controls and explicitly resumes them.
        // Ignored on engines that don't support it (e.g. Lightpanda).
        let _ = self
            .client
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

    /// Whether the tab's renderer answers a renderer-bound command within
    /// `timeout_ms`. A discarded tab keeps its CDP session but has no
    /// renderer to reply (#1528). A CDP error still counts as responding.
    async fn renderer_responds(&self, session_id: &str, timeout_ms: u64) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        self.renderer_responds_until(session_id, deadline).await
    }

    /// [`Self::renderer_responds`] against a deadline shared with the other
    /// probes of the same round.
    async fn renderer_responds_until(
        &self,
        session_id: &str,
        deadline: tokio::time::Instant,
    ) -> bool {
        let answer = tokio::time::timeout_at(
            deadline,
            self.client.send_command(
                "Runtime.evaluate",
                Some(json!({ "expression": "1", "returnByValue": true })),
                Some(session_id),
            ),
        )
        .await;
        match answer {
            Ok(Ok(_)) => true,
            // A CDP error still answers for the tab unless it proves the tab or
            // the socket is gone: a detached session, a closed transport or a
            // crashed renderer is not a live tab.
            Ok(Err(error)) => {
                self.client.is_transport_open()
                    && !is_target_crashed_error(&error)
                    && !is_session_detached_error(&error)
                    && !is_transport_failure_error(&error)
            }
            Err(_) => false,
        }
    }

    async fn renderer_revives(&self, session_id: &str, timeout_ms: u64) -> bool {
        tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            while !self.renderer_responds(session_id, timeout_ms).await {
                tokio::time::sleep(RENDERER_REVIVAL_POLL).await;
            }
        })
        .await
        .is_ok()
    }

    /// Called after a command on the active tab hit the CDP timeout. If the
    /// renderer still does not answer the liveness probe (and no dialog is
    /// holding it), the tab is wedged, for example by `while(true){}`: its
    /// renderer never yields, so every later command would time out too.
    ///
    /// For a daemon-launched browser the first strike only reports. On a
    /// second strike on the same target, the wedged target is closed from the
    /// browser endpoint, which still answers, and a blank tab takes its slot
    /// (same tab id and label). Attached browsers keep their tab: it belongs
    /// to the user, and they are the only ones `--pin-tab` applies to. So
    /// does a session whose policy does not allow `may_replace`.
    /// Returns `None` when the tab is not wedged.
    pub async fn handle_command_timeout(
        &mut self,
        dialog_session: Option<&str>,
        may_replace: bool,
    ) -> Option<WedgeReport> {
        if self.direct_page {
            return None;
        }
        // Only a controlled page can be probed or replaced. An observed
        // peer-pinned tab has no session of this daemon's, and an empty
        // session id would otherwise become a browser-level command.
        let page = self.active_controlled_page()?;
        let (session_id, target_id) = (page.session_id.clone(), page.target_id.clone());
        let last_url = tab_binding::sanitize_url(&page.url);
        if dialog_session == Some(session_id.as_str()) {
            return None;
        }
        if self
            .renderer_responds(&session_id, renderer_probe_timeout_ms())
            .await
        {
            // A slow command, not a wedge: an earlier strike no longer applies.
            self.wedge_suspect = None;
            return None;
        }
        let mut report = WedgeReport {
            target_id: target_id.clone(),
            session_id: session_id.clone(),
            last_url,
            replacement_target_id: None,
            kept: self.browser_process.is_none() || !may_replace,
        };
        if report.kept {
            return Some(report);
        }
        if self.wedge_suspect.as_deref() != Some(target_id.as_str()) {
            self.wedge_suspect = Some(target_id);
            return Some(report);
        }
        self.wedge_suspect = None;
        // Create first: the replacement must exist before the wedged tab
        // closes, or closing the last tab would close the browser.
        let Ok(replacement) = self.open_target("about:blank").await else {
            return Some(report);
        };
        let _ = self
            .client
            .send_command_typed::<_, Value>(
                "Target.closeTarget",
                &CloseTargetParams {
                    target_id: target_id.clone(),
                },
                None,
            )
            .await;
        let was_bound = self.bound_target_id.as_deref() == Some(target_id.as_str());
        self.tab_keep.remove(&target_id);
        let page = &mut self.pages[self.active_page_index];
        page.url = "about:blank".to_string();
        page.title.clear();
        page.target_id = replacement.0.clone();
        page.session_id = replacement.1;
        let tab_id = page.tab_id;
        if was_bound {
            self.bind_active_target();
        }
        self.initialize_tab_keep(tab_id).await;
        report.replacement_target_id = Some(replacement.0);
        Some(report)
    }

    /// A command completed. Commands such as `tab list` never reach the
    /// renderer, so only a renderer that answers clears a suspected wedge.
    pub async fn clear_wedge_suspect_if_responsive(&mut self) {
        let Some(suspect) = self.wedge_suspect.as_deref() else {
            return;
        };
        let Some(page) = self.active_controlled_page() else {
            // No controlled tab to probe; never send an empty session id as a
            // browser-level evaluate.
            return;
        };
        if page.target_id != suspect
            || self
                .renderer_responds(&page.session_id, renderer_probe_timeout_ms())
                .await
        {
            self.wedge_suspect = None;
        }
    }

    /// Interactive pages must remain visible to CDP screenshots, even when created in the background.
    pub async fn create_interactive_target(
        &self,
        url: &str,
        browser_context_id: Option<String>,
    ) -> Result<CreateTargetResult, String> {
        self.client
            .send_command_typed(
                "Target.createTarget",
                &CreateTargetParams {
                    url: url.to_string(),
                    background: self.background.then_some(true),
                    hidden: None,
                    browser_context_id,
                },
                None,
            )
            .await
    }

    /// Set the initial keep mode once, only for tabs this session creates.
    pub async fn initialize_tab_keep(&mut self, tab_id: u32) {
        if self.background {
            if let Err(error) = self.set_tab_keep(Some(tab_id), TabKeep::Live).await {
                eprintln!("could not keep tab {} live: {error}", format_tab_id(tab_id));
            }
        }
    }

    /// Create and attach a target, returning `(target_id, session_id)`.
    async fn open_target(&self, url: &str) -> Result<(String, String), String> {
        let created = self.create_interactive_target(url, None).await?;
        let target_id = created.target_id;
        match self.attach_new_target(&target_id).await {
            Ok(session_id) => Ok((target_id, session_id)),
            Err(error) => match self.rollback_new_target(&target_id).await {
                Ok(()) => Err(error),
                Err(cleanup) => Err(format!("{error}; {cleanup}")),
            },
        }
    }

    async fn attach_new_target(&self, target_id: &str) -> Result<String, String> {
        let attach: AttachToTargetResult = self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: target_id.to_string(),
                    flatten: true,
                },
                None,
            )
            .await?;
        self.enable_domains(&attach.session_id).await?;
        Ok(attach.session_id)
    }

    /// Close only the target this operation created, leaving other tabs alone.
    pub(super) async fn rollback_new_target(&self, target_id: &str) -> Result<(), String> {
        if self.owns_browser() {
            // Closing the last tab can shut down the owned browser.
            let targets: GetTargetsResult = self
                .client
                .send_command_typed("Target.getTargets", &json!({}), None)
                .await
                .map_err(|error| format!("cannot roll back tab {target_id}: {error}"))?;
            if !targets
                .target_infos
                .iter()
                .any(|target| target.target_id != target_id && should_track_target(target))
            {
                return Err(format!(
                    "cannot roll back tab {target_id}: it is the last tab"
                ));
            }
        }
        let response: Value = self
            .client
            .send_command_typed(
                "Target.closeTarget",
                &CloseTargetParams {
                    target_id: target_id.to_string(),
                },
                None,
            )
            .await
            .map_err(|error| format!("cannot roll back tab {target_id}: {error}"))?;
        if response.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(format!(
                "Target.closeTarget rejected rollback of tab {target_id}"
            ));
        }
        Ok(())
    }

    /// Ensure the tab's renderer can serve commands. A non-responsive renderer
    /// is reactivated with Target.activateTarget, which reloads a genuinely
    /// discarded tab but only focuses a live one, so a probe false positive
    /// cannot lose page state, and it answers promptly rather than riding the
    /// renderer command timeout. A tab paused by a JavaScript dialog is alive
    /// and reported as blocked, not revived.
    async fn ensure_renderer_alive(
        &self,
        session_id: &str,
        target_id: &str,
        dialog_session: Option<&str>,
    ) -> Result<RendererState, String> {
        if self
            .renderer_responds(session_id, renderer_probe_timeout_ms())
            .await
        {
            return Ok(RendererState::Responsive);
        }
        // A tab blocked by a JavaScript dialog is alive; its main thread is
        // paused, so the probe times out without the tab being discarded.
        if dialog_session == Some(session_id) {
            return Ok(RendererState::DialogBlocked);
        }
        if self.background {
            return Err(format!("Target {target_id} is not responding. Activate the tab in the browser (or run `bringtofront` if it is already the session's active tab) and retry."));
        }
        match tokio::time::timeout(
            Duration::from_millis(REVIVED_RENDERER_TIMEOUT_MS),
            self.client.send_command(
                "Target.activateTarget",
                Some(json!({ "targetId": target_id })),
                None,
            ),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                return Err(format!(
                    "tab is not responding and Target.activateTarget \
                     failed: {}",
                    e
                ))
            }
            Err(_) => {
                return Err("tab is not responding and Target.activateTarget \
                     timed out"
                    .to_string())
            }
        }
        if self
            .renderer_revives(session_id, REVIVED_RENDERER_TIMEOUT_MS)
            .await
        {
            Ok(RendererState::Revived)
        } else {
            Err("tab is not responding and did not recover after activation".to_string())
        }
    }

    /// Index of the lowest-numbered page whose renderer answers a liveness
    /// probe, or `None` if every tab is discarded.
    ///
    /// One probe round: every tab is polled concurrently under a single shared
    /// renderer deadline and the result is returned as soon as the lowest live
    /// index is known, dropping the remaining probes (#2431). Probing one tab
    /// at a time paid the probe timeout once per discarded tab, which made
    /// connect take seconds with several Memory-Saver tabs. Probing is
    /// browser-safe: a `Runtime.evaluate` to a discarded session simply never
    /// answers (cleaned up when the probe times out) and does not reload or
    /// focus the tab.
    async fn find_live_page_index(&self, session_ids: &[String]) -> Option<usize> {
        let timeout = Duration::from_millis(renderer_probe_timeout_ms());
        self.find_live_page_index_within(session_ids, timeout).await
    }

    async fn find_live_page_index_within(
        &self,
        session_ids: &[String],
        timeout: Duration,
    ) -> Option<usize> {
        use futures_util::StreamExt;

        let deadline = tokio::time::Instant::now() + timeout;
        let mut probes = futures_util::stream::FuturesUnordered::new();
        for (index, session_id) in session_ids.iter().enumerate() {
            probes.push(async move {
                (
                    index,
                    self.renderer_responds_until(session_id, deadline).await,
                )
            });
        }
        let mut reported = vec![false; session_ids.len()];
        let mut live = vec![false; session_ids.len()];
        while let Some((index, answers)) = probes.next().await {
            reported[index] = true;
            live[index] = answers;
            // The lowest live tab is known once every tab before it has
            // reported dead; the rest of the round is dropped then.
            if let Some(candidate) = (0..session_ids.len()).find(|&i| !reported[i] || live[i]) {
                if reported[candidate] {
                    return Some(candidate);
                }
            }
        }
        (0..session_ids.len()).find(|&index| live[index])
    }

    async fn resume_if_waiting(&self, session_id: &str) -> Result<(), String> {
        // Needed for real browser sessions (Chrome 144+) where targets are
        // paused after attach until explicitly resumed. No-op otherwise.
        let _ = self
            .client
            .send_command_no_wait("Runtime.runIfWaitingForDebugger", None, Some(session_id))
            .await;
        Ok(())
    }

    /// Enable domains on a direct page connection (no session_id needed).
    async fn enable_domains_direct(&self) -> Result<(), String> {
        self.client
            .send_command_no_params("Page.enable", None)
            .await?;
        self.client
            .send_command_no_params("Runtime.enable", None)
            .await?;
        let _ = self
            .client
            .send_command_no_params("Runtime.runIfWaitingForDebugger", None)
            .await;
        self.client
            .send_command_no_params("Network.enable", None)
            .await?;
        let _ = webmcp::probe_page(self.client.as_ref(), None, false, webmcp::probe_window())
            .await
            .enabled;
        Ok(())
    }

    pub fn active_session_id(&self) -> Result<&str, String> {
        self.check_bound()?;
        self.active_controlled_page()
            .map(|page| page.session_id.as_str())
            .ok_or_else(|| "No active page".to_string())
    }

    // -----------------------------------------------------------------------
    // Session-to-tab binding
    // -----------------------------------------------------------------------

    /// Enable or disable strict pin-tab semantics. Enabling binds the active
    /// tab now, so a runtime toggle enforces on the live tab rather than
    /// waiting for a restart to re-derive it. Disabling clears any pending
    /// `tab_gone` state so the session falls back to legacy selection.
    pub fn set_pin_tab(&mut self, pin: bool) {
        self.pin_tab = pin;
        if pin {
            self.bind_active_target();
        } else {
            self.bound_target_gone = None;
        }
    }

    pub fn pin_tab(&self) -> bool {
        self.pin_tab
    }

    /// The target id this session is bound to, if any.
    pub fn bound_target_id(&self) -> Option<&str> {
        self.bound_target_id.as_deref()
    }

    /// Returns the `tab_gone` error when the bound tab no longer exists.
    /// Commands that operate on the active page call this (via
    /// `active_session_id` / `active_target_id`) so they fail loudly instead
    /// of acting on a neighboring tab. Recovery commands (`tab list`,
    /// `tab new`, `tab <ref>`) do not.
    fn check_bound(&self) -> Result<(), String> {
        match self.bound_target_gone {
            Some((ref target_id, ref last_url)) => Err(tab_gone_error(target_id, last_url)),
            None => Ok(()),
        }
    }

    /// True when the bound tab is gone and the session needs an explicit
    /// re-bind (`tab new` / `tab <ref>`) before page commands can proceed.
    pub fn bound_target_is_gone(&self) -> bool {
        self.bound_target_gone.is_some()
    }

    /// Recovery identifiers for a `tab_gone` response. The URL is already
    /// reduced by `tab_binding::sanitize_url`; an empty value must be omitted
    /// from public structured output.
    pub fn bound_target_gone_details(&self) -> Option<(&str, &str)> {
        self.bound_target_gone
            .as_ref()
            .map(|(target_id, last_url)| (target_id.as_str(), last_url.as_str()))
    }

    /// Bind this session to the currently active tab. Called whenever the
    /// session creates a tab or explicitly switches tabs; clears any
    /// `tab_gone` state. Never binds a tab this session only observes.
    fn bind_active_target(&mut self) {
        self.bound_target_id = self.active_controlled_page().map(|p| p.target_id.clone());
        self.bound_target_gone = None;
    }

    /// Restore a persisted binding after (re)attach. If the bound target is
    /// still alive, make it the active page and return `true`. If it is
    /// gone, return `false`: with `pin_tab` the manager enters the `tab_gone`
    /// state, otherwise the legacy selection (index 0) is kept unchanged.
    pub fn restore_target_binding(&mut self, target_id: &str, last_url: &str) -> bool {
        if let Some(index) = self.pages.iter().position(|p| p.target_id == target_id) {
            self.active_page_index = index;
            self.bound_target_id = Some(target_id.to_string());
            self.bound_target_gone = None;
            return true;
        }
        self.bound_target_id = None;
        if self.pin_tab {
            self.bound_target_gone =
                Some((target_id.to_string(), tab_binding::sanitize_url(last_url)));
        }
        false
    }

    /// React to the bound tab disappearing (closed externally, or closed by
    /// this session). With `pin_tab`, enter the `tab_gone` state so nothing
    /// silently retargets; otherwise just drop the stale binding.
    fn handle_bound_target_removed(&mut self, target_id: &str, last_url: &str) {
        if self.bound_target_id.as_deref() != Some(target_id) {
            return;
        }
        self.bound_target_id = None;
        if self.pin_tab {
            self.bound_target_gone =
                Some((target_id.to_string(), tab_binding::sanitize_url(last_url)));
        }
    }

    /// Navigates the active page and reports its url, title, and target.
    ///
    /// A same-document navigation returns without waiting, since no lifecycle
    /// event follows it.
    pub async fn navigate(
        &mut self,
        url: &str,
        wait_until: WaitUntil,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let session_id = self.active_session_id()?.to_string();
        let mut events = matches!(wait_until, WaitUntil::Load | WaitUntil::DomContentLoaded)
            .then(|| self.client.subscribe_methods(NAVIGATION_EVENTS));
        let network_events =
            (wait_until == WaitUntil::NetworkIdle).then(|| self.client.subscribe());
        let timeout = Duration::from_millis(timeout_ms);
        let deadline = Instant::now() + timeout;

        let nav_result: PageNavigateResult = match tokio::time::timeout(
            remaining_budget(deadline),
            self.client.send_command_typed(
                "Page.navigate",
                &PageNavigateParams {
                    url: url.to_string(),
                    referrer: None,
                },
                Some(&session_id),
            ),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => return Err(navigation_timeout_error(timeout)),
        };

        if let Some(ref error_text) = nav_result.error_text {
            return Err(format!("Navigation failed: {}", error_text));
        }

        if let Some(loader_id) = nav_result.loader_id.as_deref() {
            self.wait_for_lifecycle(
                wait_until,
                &session_id,
                Some((nav_result.frame_id.as_str(), loader_id)),
                events.as_mut(),
                network_events,
                deadline,
            )
            .await
            .map_err(|error| lifecycle_wait_error(wait_until, timeout, error))?;
        }

        let page_url = self
            .navigation_read("location.href", deadline)
            .await
            .unwrap_or_else(|| url.to_string());
        let title = self
            .navigation_read("document.title", deadline)
            .await
            .unwrap_or_default();

        // Track visited origin for cross-origin localStorage collection in save_state
        if let Ok(parsed) = url::Url::parse(&page_url) {
            let origin = parsed.origin().ascii_serialization();
            if origin != "null" {
                self.visited_origins.insert(origin);
            }
        }

        if let Some(page) = self.pages.get_mut(self.active_page_index) {
            page.url = page_url.clone();
            page.title = title.clone();
        }

        let target_id = self
            .pages
            .get(self.active_page_index)
            .map(|p| p.target_id.clone());
        Ok(json!({ "url": page_url, "title": title, "targetId": target_id }))
    }

    /// Waits until `session_id` reports `wait_until`, bounded by `deadline`.
    ///
    /// `commit` names the navigation the wait belongs to: its completion event
    /// only counts after that navigation commits, so a load event from the
    /// document being replaced cannot end the wait.
    async fn wait_for_lifecycle(
        &self,
        wait_until: WaitUntil,
        session_id: &str,
        commit: Option<(&str, &str)>,
        events: Option<&mut mpsc::UnboundedReceiver<CdpEvent>>,
        network: Option<broadcast::Receiver<CdpEvent>>,
        deadline: Instant,
    ) -> Result<(), LifecycleWaitError> {
        let method = match wait_until {
            WaitUntil::None => return Ok(()),
            WaitUntil::NetworkIdle => {
                let mut network = network.unwrap_or_else(|| self.client.subscribe());
                return poll_network_idle(session_id, &mut network, remaining_budget(deadline))
                    .await
                    .map_err(|_| LifecycleWaitError::TimedOut);
            }
            WaitUntil::Load => "Page.loadEventFired",
            WaitUntil::DomContentLoaded => "Page.domContentEventFired",
        };
        let mut fallback;
        let events = match events {
            Some(events) => events,
            None => {
                fallback = self.client.subscribe_methods(NAVIGATION_EVENTS);
                &mut fallback
            }
        };
        wait_for_lifecycle_event(method, session_id, commit, events, deadline).await
    }

    /// Reads a value for the navigation result within the navigation budget, so
    /// a renderer that stops answering cannot hold the command past it.
    async fn navigation_read(&self, expression: &str, deadline: Instant) -> Option<String> {
        let session_id = self.active_session_id().ok()?.to_string();
        let params = EvaluateParams {
            expression: expression.to_string(),
            return_by_value: Some(true),
            await_promise: Some(false),
        };
        let result = tokio::time::timeout(
            remaining_budget(deadline),
            self.client
                .send_command_typed::<EvaluateParams, EvaluateResult>(
                    "Runtime.evaluate",
                    &params,
                    Some(&session_id),
                ),
        )
        .await
        .ok()?
        .ok()?;
        result
            .result
            .value
            .as_ref()
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    pub async fn get_url(&self) -> Result<String, String> {
        let result = self.evaluate_simple("location.href").await?;
        Ok(result.as_str().unwrap_or("").to_string())
    }

    pub async fn get_title(&self) -> Result<String, String> {
        let result = self.evaluate_simple("document.title").await?;
        Ok(result.as_str().unwrap_or("").to_string())
    }

    pub async fn get_content(&self) -> Result<String, String> {
        let result = self
            .evaluate_simple("document.documentElement.outerHTML")
            .await?;
        Ok(result.as_str().unwrap_or("").to_string())
    }

    pub async fn evaluate(&self, script: &str, _args: Option<Value>) -> Result<Value, String> {
        let result = self.evaluate_remote_object(script).await?;
        Ok(result.value.unwrap_or(Value::Null))
    }

    pub(crate) async fn evaluate_remote_object(
        &self,
        script: &str,
    ) -> Result<RemoteObject, String> {
        let session_id = self.active_session_id()?.to_string();
        self.evaluate_remote_object_in(script, &session_id).await
    }

    pub(crate) async fn evaluate_remote_object_in(
        &self,
        script: &str,
        session_id: &str,
    ) -> Result<RemoteObject, String> {
        self.eval_remote_object(session_id, script, None).await
    }

    async fn eval_remote_object(
        &self,
        session_id: &str,
        script: &str,
        context_id: Option<i64>,
    ) -> Result<RemoteObject, String> {
        let mut params = json!({
            "expression": script,
            "returnByValue": true,
            "awaitPromise": true,
        });
        if let Some(id) = context_id {
            params["contextId"] = json!(id);
        }
        let result: EvaluateResult = self
            .client
            .send_command_typed("Runtime.evaluate", &params, Some(session_id))
            .await?;

        if let Some(ref details) = result.exception_details {
            let msg = details
                .exception
                .as_ref()
                .and_then(|e| e.description.as_deref())
                .unwrap_or(&details.text);
            return Err(format!("Evaluation error: {}", msg));
        }

        Ok(result.result)
    }

    pub(crate) async fn eval_remote_object_in_context(
        &self,
        session_id: &str,
        script: &str,
        context_id: i64,
    ) -> Result<RemoteObject, String> {
        self.eval_remote_object(session_id, script, Some(context_id))
            .await
    }

    pub(crate) async fn evaluate_in_same_process_frame(
        &self,
        script: &str,
        session_id: &str,
        frame_id: &str,
        known_context_id: Option<i64>,
    ) -> Result<(RemoteObject, Option<i64>), String> {
        if let Some(id) = known_context_id {
            match self.eval_remote_object(session_id, script, Some(id)).await {
                Ok(obj) => return Ok((obj, None)),
                Err(error) if error.contains("Cannot find context") => {}
                Err(error) => return Err(error),
            }
        }
        let fresh_id = self.frame_execution_context(session_id, frame_id).await?;
        let obj = self
            .eval_remote_object(session_id, script, Some(fresh_id))
            .await?;
        Ok((obj, Some(fresh_id)))
    }

    pub(crate) async fn frame_execution_context(
        &self,
        session_id: &str,
        frame_id: &str,
    ) -> Result<i64, String> {
        let mut rx = self
            .client
            .subscribe_methods(&["Runtime.executionContextCreated"]);
        let _ = self
            .client
            .send_command_no_params("Runtime.disable", Some(session_id))
            .await;
        self.client
            .send_command_no_params("Runtime.enable", Some(session_id))
            .await?;

        // CDP flushes existing contexts before Runtime.enable resolves; drain
        // buffered matches first before waiting on a short grace window.
        while let Ok(event) = rx.try_recv() {
            if event.session_id.as_deref().unwrap_or_default() == session_id {
                if let Some((fid, id)) = parse_default_execution_context(&event.params) {
                    if fid == frame_id {
                        return Ok(id);
                    }
                }
            }
        }

        let lookup = async {
            while let Some(event) = rx.recv().await {
                if event.session_id.as_deref().unwrap_or_default() != session_id {
                    continue;
                }
                if let Some((fid, id)) = parse_default_execution_context(&event.params) {
                    if fid == frame_id {
                        return Ok(id);
                    }
                }
            }
            Err("Lost the browser connection while resolving the frame".to_string())
        };
        tokio::time::timeout(Duration::from_millis(250), lookup)
            .await
            .map_err(|_| "Could not resolve the selected frame's execution context".to_string())?
    }

    async fn evaluate_simple(&self, expression: &str) -> Result<Value, String> {
        self.evaluate(expression, None).await
    }

    /// Waits for a page lifecycle state within the caller's timeout budget.
    ///
    /// The ready-state probe and the event wait share one deadline, so a slow
    /// probe cannot extend the total wait past the budget.
    pub async fn wait_for_lifecycle_external(
        &self,
        wait_until: WaitUntil,
        session_id: &str,
        timeout_ms: u64,
    ) -> Result<(), String> {
        let timeout = Duration::from_millis(timeout_ms);
        let deadline = Instant::now() + timeout;
        // Subscribe before probing so a lifecycle event that fires between
        // the probe and the wait cannot be missed.
        let mut events = matches!(wait_until, WaitUntil::Load | WaitUntil::DomContentLoaded)
            .then(|| self.client.subscribe_methods(NAVIGATION_EVENTS));

        // `wait_for_lifecycle` waits for the NEXT lifecycle event, which is
        // right mid-navigation but wrong for a standalone `wait --load`: a
        // page that already finished loading (or navigated client-side,
        // which fires no new load event) never emits another one, so the
        // wait would burn its entire timeout. Resolve immediately when the
        // document is already in the requested state.
        let already_reached = match wait_until {
            WaitUntil::Load => Some("document.readyState === 'complete'"),
            // readyState leaves 'loading' when DOMContentLoaded fires.
            WaitUntil::DomContentLoaded => Some("document.readyState !== 'loading'"),
            // Network idle is tracked from live network events; its poller
            // already treats a quiet stream as idle.
            WaitUntil::NetworkIdle | WaitUntil::None => None,
        };
        if let Some(expression) = already_reached {
            let params = EvaluateParams {
                expression: expression.to_string(),
                return_by_value: Some(true),
                await_promise: Some(false),
            };
            let probe = self
                .client
                .send_command_typed::<EvaluateParams, EvaluateResult>(
                    "Runtime.evaluate",
                    &params,
                    Some(session_id),
                );
            // The probe draws from the same budget as the wait that follows.
            match tokio::time::timeout(remaining_budget(deadline), probe).await {
                Ok(Ok(result)) => {
                    if result.result.value.as_ref().and_then(|v| v.as_bool()) == Some(true) {
                        return Ok(());
                    }
                }
                // A failed probe is not fatal; fall back to waiting for the event.
                Ok(Err(_)) => {}
                Err(_) => return Err(load_state_timeout_error(wait_until, timeout)),
            }
        }

        self.wait_for_lifecycle(
            wait_until,
            session_id,
            None,
            events.as_mut(),
            None,
            deadline,
        )
        .await
        .map_err(|error| lifecycle_wait_error(wait_until, timeout, error))
    }

    pub async fn close(&mut self) -> Result<(), String> {
        self.close_with_timeout(None).await
    }

    /// The engine never acquired a manager, so stop the process directly.
    async fn failed_connection(
        process: BrowserProcess,
        error: String,
        defer_teardown: impl FnOnce(BrowserProcess),
    ) -> String {
        let (leftover, cleanup) = kill_shared_process(process, BrowserProcess::kill_and_wait).await;
        Self::launch_error(error, cleanup, leftover, defer_teardown)
    }

    async fn failed_initialization(
        mut self,
        error: String,
        defer_teardown: impl FnOnce(BrowserProcess),
    ) -> String {
        let cleanup = self
            .close_with_timeout(Some(FAILED_INITIALIZATION_CLOSE_TIMEOUT))
            .await;
        Self::launch_error(error, cleanup, self.browser_process.take(), defer_teardown)
    }

    fn launch_error(
        error: String,
        cleanup: Result<(), String>,
        leftover: Option<BrowserProcess>,
        defer_teardown: impl FnOnce(BrowserProcess),
    ) -> String {
        if let Some(process) = leftover {
            defer_teardown(process);
        }
        match cleanup {
            Ok(()) => error,
            Err(cleanup) => format!("{error} (also failed to close browser: {cleanup})"),
        }
    }

    /// Kills the launched browser process tree and waits for it to exit, so it is
    /// reaped before this returns. On failure the handle stays on the manager, so
    /// the caller keeps an owner for the process and can try again, even when the
    /// blocking task itself fails.
    pub(crate) async fn kill_and_reap(&mut self) -> Result<(), String> {
        let Some(process) = self.browser_process.take() else {
            return Ok(());
        };
        let (leftover, result) =
            kill_shared_process(process, |process| process.kill_and_wait()).await;
        self.browser_process = leftover;
        result
    }

    /// Takes the launched process handle out of the manager, leaving it without
    /// one. A failed kill uses this so the handle survives for a later retry.
    pub(crate) fn take_browser_process(&mut self) -> Option<BrowserProcess> {
        self.browser_process.take()
    }

    /// The PID of the Chrome this daemon launched, for tests that assert a
    /// command reused the same browser.
    #[cfg(test)]
    pub(crate) fn process_id(&self) -> Option<u32> {
        match &self.browser_process {
            Some(BrowserProcess::Chrome(process)) => Some(process.process_id()),
            _ => None,
        }
    }

    async fn close_with_timeout(
        &mut self,
        browser_close_timeout: Option<Duration>,
    ) -> Result<(), String> {
        let _ = self.thaw_frozen_tabs().await;
        if self.browser_process.is_some() {
            // Only send Browser.close when we launched the browser ourselves.
            // For external connections (--auto-connect, --cdp) we just disconnect
            // without shutting down the user's browser.
            let close = self.client.send_command_no_params("Browser.close", None);
            if let Some(timeout) = browser_close_timeout {
                let _ = tokio::time::timeout(timeout, close).await;
            } else {
                let _ = close.await;
            }
        }

        self.client.close().await;

        if let Some(process) = self.browser_process.take() {
            let timeout = std::time::Duration::from_secs(5);
            let (leftover, result) =
                kill_shared_process(process, move |process| process.wait_or_kill(timeout)).await;
            self.browser_process = leftover;
            result?;
        }

        Ok(())
    }

    pub fn has_pages(&self) -> bool {
        !self.pages.is_empty()
    }

    /// Checks if the CDP connection is alive by sending a simple command.
    /// Returns false if the command times out or fails on an owned browser.
    ///
    /// An external browser whose slow reply outlives the probe stays attached
    /// only while its socket still answers a WebSocket Ping with a Pong: a Pong
    /// keeps the session, while an unanswered Ping, a closed socket, or a
    /// transport failure condemns it and the caller redials (#2108). Redialing
    /// on a merely slow reply dropped the user's session every time the browser
    /// stalled for a moment.
    pub async fn is_connection_alive(&self) -> bool {
        self.liveness_probe(LIVENESS_PROBE_TIMEOUT).await
    }

    pub async fn is_connection_ready(&self) -> bool {
        if !self.client.is_transport_open() {
            return false;
        }
        if self.browser_process.is_some()
            && self.wedge_suspect.is_none()
            && self
                .client
                .last_rx_elapsed()
                .is_some_and(|elapsed| elapsed < OWNED_LIVENESS_REUSE_WINDOW)
        {
            return true;
        }
        self.is_connection_alive().await
    }

    async fn liveness_probe(&self, timeout: Duration) -> bool {
        let external = self.browser_process.is_none();
        let answer = tokio::time::timeout(
            timeout,
            self.client
                .send_command_no_params("Browser.getVersion", None),
        )
        .await
        .ok();
        if answer.is_none() && external && self.client.is_transport_open() {
            // A stalled reply says nothing about the socket: an external
            // browser can be busy while its transport is fine, and a silently
            // dropped socket leaves `closed` false. Only a transport-level Pong
            // separates the two, so a dead socket redials instead of paying the
            // command timeout on every call.
            return self
                .client
                .probe_transport_ping(LIVENESS_PING_PROBE_TIMEOUT)
                .await;
        }
        liveness_verdict(answer, external, self.client.is_transport_open())
    }

    pub fn disconnect_signal(&self) -> watch::Receiver<bool> {
        self.client.disconnect_signal()
    }

    /// Non-blocking check whether the locally-launched browser process has exited
    /// (crashed or terminated). Also reaps the zombie if it has exited.
    /// Returns false for external CDP connections (no child process to monitor).
    pub fn has_process_exited(&mut self) -> bool {
        self.process_state() == ProcessState::Exited
    }

    pub(crate) fn process_state(&mut self) -> ProcessState {
        self.browser_process
            .as_mut()
            .map_or(ProcessState::Running, BrowserProcess::process_state)
    }

    pub fn get_cdp_url(&self) -> &str {
        &self.ws_url
    }

    /// A manager over an already connected client, for tests that serve CDP
    /// from a mock socket.
    #[cfg(test)]
    pub(crate) fn for_test(client: CdpClient, ws_url: String) -> Self {
        Self {
            client: Arc::new(client),
            browser_process: None,
            ws_url,
            pages: Vec::new(),
            background: false,
            tab_keep: HashMap::new(),
            observed_control_sessions: HashMap::new(),
            active_page_index: 0,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            next_tab_id: 1,
            direct_page: false,
            pin_tab: false,
            bound_target_id: None,
            bound_target_gone: None,
            wedge_suspect: None,
            headless: true,
            product_checked: false,
        }
    }

    /// Test manager that owns a browser process, so tests can check that a
    /// failed join kills and reaps it.
    #[cfg(test)]
    pub(crate) fn for_test_with_process(
        client: CdpClient,
        ws_url: String,
        process: BrowserProcess,
    ) -> Self {
        let mut manager = Self::for_test(client, ws_url);
        manager.browser_process = Some(process);
        manager
    }

    /// Adds one controlled page so tests can drive paths that read the active
    /// session of a mock client.
    #[cfg(test)]
    pub(crate) fn seed_page(&mut self, session_id: &str) {
        let tab_id = self.assign_tab_id();
        self.add_page(PageInfo {
            tab_id,
            label: None,
            target_id: format!("T-{session_id}"),
            session_id: session_id.to_string(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
    }

    pub fn product_checked(&self) -> bool {
        self.product_checked
    }

    /// Seeds the strike a prior renderer timeout would have left behind, so
    /// tests can drive the timeout path without a real hung renderer.
    #[cfg(test)]
    pub(crate) fn seed_wedge_suspect(&mut self, target_id: Option<&str>) {
        self.wedge_suspect = target_id.map(str::to_string);
    }

    #[cfg(test)]
    pub(crate) fn wedge_suspect(&self) -> Option<&str> {
        self.wedge_suspect.as_deref()
    }

    pub fn mark_product_checked(&mut self) {
        self.product_checked = true;
    }

    /// Returns the Chrome debug server address as "host:port".
    pub fn chrome_host_port(&self) -> &str {
        let stripped = self
            .ws_url
            .strip_prefix("ws://")
            .or_else(|| self.ws_url.strip_prefix("wss://"))
            .unwrap_or(&self.ws_url);
        stripped.split('/').next().unwrap_or(stripped)
    }

    pub fn active_target_id(&self) -> Result<&str, String> {
        self.check_bound()?;
        self.active_controlled_page()
            .map(|page| page.target_id.as_str())
            .ok_or_else(|| "No active page".to_string())
    }

    pub fn has_page_session(&self, session_id: &str) -> bool {
        !session_id.is_empty() && self.pages.iter().any(|page| page.session_id == session_id)
    }

    pub fn session_id_for_target(&self, target_id: &str) -> Option<&str> {
        self.pages
            .iter()
            .find(|page| page.target_id == target_id)
            .map(|page| page.session_id.as_str())
            .filter(|session_id| !session_id.is_empty())
    }

    /// Returns true if this manager was connected via CDP (as opposed to local launch).
    pub fn is_cdp_connection(&self) -> bool {
        self.browser_process.is_none()
    }

    pub fn is_direct_page_connection(&self) -> bool {
        self.direct_page
    }

    /// Ensures the browser has a page this session controls. When only
    /// observed pages (another session's pinned tabs) are tracked, a fresh
    /// about:blank page is created and attached instead of adopting one.
    pub async fn ensure_page(&mut self) -> Result<(), String> {
        if self.has_controlled_page() {
            return Ok(());
        }
        // A pinned session in the tab_gone state must not get a fresh blank
        // tab: creating one binds it and clears tab_gone, silently recovering
        // onto a blank page. Recovery stays explicit (tab new / tab <ref>).
        if self.pin_tab && self.bound_target_gone.is_some() {
            return Ok(());
        }

        let result = self.create_interactive_target("about:blank", None).await?;

        let attach_result: AttachToTargetResult = self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id: result.target_id.clone(),
                    flatten: true,
                },
                None,
            )
            .await?;

        let tab_id = self.assign_tab_id();
        let index = self.pages.len();
        self.pages.push(PageInfo {
            tab_id,
            label: None,
            target_id: result.target_id,
            session_id: attach_result.session_id.clone(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
        // Observed pages may precede the new one, so select it by index.
        self.active_page_index = index;
        self.bind_active_target();
        self.enable_domains(&attach_result.session_id).await?;
        self.initialize_tab_keep(tab_id).await;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Tab management
    // -----------------------------------------------------------------------

    /// Checks if `active_page_index` is still valid and adjusts it if not
    /// (e.g., after a tab was closed).
    pub fn update_active_page_if_needed(&mut self) {
        if self.pages.is_empty() {
            self.active_page_index = 0;
            return;
        }
        if self.active_page_index >= self.pages.len() {
            self.active_page_index = self.pages.len() - 1;
        }
    }

    /// Recompute the active slot after a page is removed. The slot follows the
    /// neighbor the plain index arithmetic selects, but only a page this
    /// session controls may occupy it: when the arithmetic lands on an observed
    /// peer tab, the nearest controlled page takes the slot instead. With no
    /// controlled page left, the slot keeps the arithmetic index and no
    /// controlled page is active.
    fn update_active_page_after_removal(&mut self, removed_index: usize) {
        let preferred = active_page_index_after_removal(
            self.active_page_index,
            removed_index,
            self.pages.len(),
        );
        self.active_page_index = preferred;
        let lands_on_observed = self
            .pages
            .get(preferred)
            .is_some_and(|page| self.is_observed_page(page));
        if lands_on_observed {
            if let Some(index) = self.nearest_controlled_index(preferred) {
                self.active_page_index = index;
            }
        }
    }

    /// Index of the controlled page nearest to `fallback` on either side.
    /// Equidistant pages break toward the right, the direction a close falls
    /// back to.
    fn nearest_controlled_index(&self, fallback: usize) -> Option<usize> {
        self.pages
            .iter()
            .enumerate()
            .filter(|(_, page)| !self.is_observed_page(page))
            .map(|(index, _)| index)
            .min_by_key(|&index| (index.abs_diff(fallback), usize::from(index < fallback)))
    }

    pub fn tab_list(&self) -> Vec<Value> {
        self.pages
            .iter()
            .enumerate()
            .map(|(i, p)| {
                json!({
                    "tabId": format_tab_id(p.tab_id),
                    "targetId": p.target_id,
                    "label": p.label,
                    "title": p.title,
                    "url": p.url,
                    "type": p.target_type,
                    "active": i == self.active_page_index
                        && !self.bound_target_is_gone()
                        && !self.is_observed_page(p),
                    "keep": self.tab_keep_of(&p.target_id).as_str(),
                })
            })
            .collect()
    }

    /// Whether `index` is the tab commands act on. No tab is while the bound
    /// tab is gone, and an observed page this session does not control is
    /// never the active command target.
    fn is_active_index(&self, index: usize) -> bool {
        index == self.active_page_index
            && !self.bound_target_is_gone()
            && self
                .pages
                .get(index)
                .is_some_and(|page| !self.is_observed_page(page))
    }

    /// The background mode of the tab with this CDP target id.
    fn tab_keep_of(&self, target_id: &str) -> TabKeep {
        self.tab_keep.get(target_id).copied().unwrap_or_default()
    }

    /// Sets how a tab runs while it is in the background. `None` targets the
    /// active tab, which cannot be frozen. A change that fails leaves the tab
    /// in the mode it had.
    pub async fn set_tab_keep(
        &mut self,
        tab_id: Option<u32>,
        keep: TabKeep,
    ) -> Result<Value, String> {
        let index = match tab_id {
            Some(id) => self
                .pages
                .iter()
                .position(|p| p.tab_id == id)
                .ok_or_else(|| format!("Tab ID {} not found", id))?,
            None => {
                self.check_bound()?;
                if self.active_controlled_page().is_none() {
                    return Err("No active page".to_string());
                }
                self.active_page_index
            }
        };
        let page = self.pages.get(index).ok_or("No active page")?;
        let tab = format_tab_id(page.tab_id);
        let result = json!({ "tabId": tab, "label": page.label, "keep": keep.as_str() });
        let target_id = self.pages[index].target_id.clone();
        let current = self.tab_keep_of(&target_id);
        if keep == current {
            return Ok(result);
        }
        if keep == TabKeep::Frozen && self.is_active_index(index) {
            return Err(
                "Cannot freeze the active tab; switch to another tab first, then run `tab keep frozen <tab>`"
                    .to_string(),
            );
        }
        // Another session's pinned tab is only observed here until the pin is
        // released; attach before sending it page commands.
        if self.is_observed_page(&self.pages[index]) {
            self.attach_observed_page(index).await?;
        }
        let session_id = self.pages[index].session_id.clone();

        self.apply_keep(&session_id, current, false).await?;
        let entered = async {
            if keep == TabKeep::Frozen && !self.wait_until_hidden(&session_id).await? {
                return Err(format!(
                    "Tab {tab} is visible; only a tab hidden behind another tab can be frozen"
                ));
            }
            self.apply_keep(&session_id, keep, true).await
        }
        .await;
        match entered {
            Ok(()) => {
                self.tab_keep.insert(target_id, keep);
                Ok(result)
            }
            Err(error) => {
                if self.apply_keep(&session_id, current, true).await.is_err() {
                    self.tab_keep.remove(&target_id);
                }
                Err(error)
            }
        }
    }

    /// Turns the page state behind a mode on or off. `Throttled` has none.
    async fn apply_keep(&self, session_id: &str, keep: TabKeep, on: bool) -> Result<(), String> {
        let (method, params) = match keep {
            TabKeep::Throttled => return Ok(()),
            TabKeep::Live => (
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": on }),
            ),
            TabKeep::Frozen => (
                "Page.setWebLifecycleState",
                json!({ "state": if on { "frozen" } else { "active" } }),
            ),
        };
        self.client
            .send_command(method, Some(params), Some(session_id))
            .await?;
        Ok(())
    }

    /// Whether the page reports itself hidden within a second. Freezing a page
    /// the browser is still showing leaves it reporting hidden for good, and a
    /// page takes a moment to report hidden after focus emulation is turned off.
    async fn wait_until_hidden(&self, session_id: &str) -> Result<bool, String> {
        for _ in 0..20 {
            let state = self
                .client
                .send_command(
                    "Runtime.evaluate",
                    Some(
                        json!({ "expression": "document.visibilityState", "returnByValue": true }),
                    ),
                    Some(session_id),
                )
                .await?;
            if state.pointer("/result/value").and_then(Value::as_str) == Some("hidden") {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(false)
    }

    /// Unfreezes a page and says whether it is no longer frozen. A page whose
    /// target is gone counts. One that does not answer in time does not.
    async fn thaw(&self, session_id: &str) -> bool {
        let request = self.apply_keep(session_id, TabKeep::Frozen, false);
        match tokio::time::timeout(Duration::from_millis(renderer_probe_timeout_ms()), request)
            .await
        {
            Ok(Ok(())) => true,
            Ok(Err(error)) => is_session_detached_error(&error),
            Err(_) => false,
        }
    }

    /// Unfreezes the active tab, because a command that awaits a timer or a
    /// promise never finishes on a frozen page. `may_touch` says whether this
    /// session may act on the tab with that target id. A tab that could not be
    /// unfrozen stays recorded as frozen, so the next command tries again.
    pub async fn thaw_active_tab(&mut self, may_touch: impl FnOnce(&str) -> bool) {
        let index = self.active_page_index;
        let Some(page) = self
            .pages
            .get(index)
            .filter(|_| self.is_active_index(index))
        else {
            return;
        };
        if self.tab_keep_of(&page.target_id) == TabKeep::Frozen
            && may_touch(&page.target_id)
            && self.thaw(&page.session_id).await
        {
            self.tab_keep.remove(&page.target_id);
        }
    }

    /// Unfreezes every frozen tab before the daemon leaves a browser that keeps
    /// running, because a frozen page stays frozen after the session ends.
    /// Fails with the tabs that are still frozen.
    pub async fn thaw_frozen_tabs(&mut self) -> Result<(), String> {
        if self.browser_process.is_some() {
            return Ok(());
        }
        let mut stuck = Vec::new();
        for page in &self.pages {
            if self.is_observed_page(page) {
                continue;
            }
            if self.tab_keep_of(&page.target_id) != TabKeep::Frozen {
                continue;
            }
            if self.thaw(&page.session_id).await {
                self.tab_keep.remove(&page.target_id);
            } else {
                stuck.push(format_tab_id(page.tab_id));
            }
        }
        if stuck.is_empty() {
            return Ok(());
        }
        Err(format!(
            "Could not unfreeze {}; bring it to the front in the browser to resume it",
            stuck.join(", ")
        ))
    }

    /// Resolve a user-supplied `TabRef` (either `t<N>` or a label) to the
    /// stable numeric `tab_id`. Returns a teaching error for unknown tabs.
    pub fn resolve_tab_ref(&self, tab_ref: &TabRef) -> Result<u32, String> {
        match tab_ref {
            TabRef::Id(id) => {
                if self.has_tab_id(*id) {
                    Ok(*id)
                } else {
                    Err(format!(
                        "Tab {} not found; run `agent-browser tab` to list open tabs",
                        format_tab_id(*id)
                    ))
                }
            }
            TabRef::Label(name) => self
                .pages
                .iter()
                .find(|p| p.label.as_deref() == Some(name.as_str()))
                .map(|p| p.tab_id)
                // A label-shaped hex string may actually be a CDP target id
                // (target ids can start with a letter); fall back to an
                // exact target-id match before giving up.
                .or_else(|| {
                    if looks_like_target_id(name) {
                        self.find_tab_id_by_target(name)
                    } else {
                        None
                    }
                })
                .ok_or_else(|| {
                    format!(
                        "No tab with label `{}`; run `agent-browser tab` to list open tabs",
                        name
                    )
                }),
            TabRef::Target(target_id) => self.find_tab_id_by_target(target_id).ok_or_else(|| {
                format!(
                    "No tab with target id `{}`; run `agent-browser tab list --json` to \
                         list open tabs with their target ids",
                    target_id
                )
            }),
        }
    }

    /// Exact, case-insensitive match of a CDP target id to a stable tab id.
    fn find_tab_id_by_target(&self, target_id: &str) -> Option<u32> {
        self.pages
            .iter()
            .find(|p| p.target_id.eq_ignore_ascii_case(target_id))
            .map(|p| p.tab_id)
    }

    /// Returns true iff a tab already carries the given label.
    pub fn has_label(&self, label: &str) -> bool {
        self.pages.iter().any(|p| p.label.as_deref() == Some(label))
    }

    /// Creates a tab with an optional unique label; `t<N>` forms are reserved for tab IDs.
    /// Rejected labels preserve the current tab and its selection.
    pub async fn tab_new(
        &mut self,
        url: Option<&str>,
        label: Option<&str>,
    ) -> Result<Value, String> {
        if let Some(label) = label {
            if !is_valid_label(label) {
                return Err(format!(
                    "Invalid tab label `{}`; labels must start with a letter and contain only \
                     letters, digits, `-`, and `_`",
                    label
                ));
            }
            if !matches!(TabRef::parse(label), Ok(TabRef::Label(_))) {
                return Err(format!(
                    "Tab label `{}` uses syntax reserved for tab IDs",
                    label
                ));
            }
            if self.has_label(label) {
                return Err(format!(
                    "Label `{}` is already used by another tab; labels must be unique within a \
                     session",
                    label
                ));
            }
        }

        let target_url = url.unwrap_or("about:blank");
        let (target_id, session_id) = self.open_target(target_url).await?;

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let index = self.pages.len();
        let label = label.map(|s| s.to_string());
        self.pages.push(PageInfo {
            tab_id,
            label: label.clone(),
            target_id: target_id.clone(),
            session_id,
            url: target_url.to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
        self.active_page_index = index;
        self.bind_active_target();
        self.initialize_tab_keep(tab_id).await;

        Ok(json!({
            "tabId": format_tab_id(tab_id),
            "targetId": target_id,
            "label": label,
            "url": target_url,
            "total": self.pages.len(),
        }))
    }

    pub async fn tab_switch(
        &mut self,
        index: usize,
        dialog_session: Option<&str>,
    ) -> Result<Value, String> {
        if index >= self.pages.len() {
            return Err(format!(
                "Tab index {} out of range (0-{})",
                index,
                self.pages.len().saturating_sub(1)
            ));
        }

        // A page another session pinned is only observed here until that
        // session releases it: attach now so the switch owns a CDP session.
        if self.is_observed_page(&self.pages[index]) {
            self.attach_observed_page(index).await.map_err(|e| {
                format!(
                    "Cannot switch to tab {}: {}",
                    format_tab_id(self.pages[index].tab_id),
                    e
                )
            })?;
        }

        let session_id = self.pages[index].session_id.clone();
        let target_id = self.pages[index].target_id.clone();
        // A discarded tab has no renderer to answer Page.enable, so revive it
        // first and commit the switch only once it is usable.
        let renderer_state = self
            .ensure_renderer_alive(&session_id, &target_id, dialog_session)
            .await
            .map_err(|e| {
                format!(
                    "Cannot switch to tab {}: {}",
                    format_tab_id(self.pages[index].tab_id),
                    e
                )
            })?;
        self.enable_domains(&session_id).await?;
        self.active_page_index = index;
        // An explicit switch re-binds the session and clears any tab_gone.
        self.bind_active_target();

        if !self.background {
            let _ = self.bring_to_front().await;
        }

        // A dialog-blocked tab cannot answer script evaluation until the dialog
        // is resolved, so fall back to the last known url/title instead of
        // hanging on get_url/get_title.
        let (url, title) = if matches!(renderer_state, RendererState::DialogBlocked) {
            (
                self.pages[index].url.clone(),
                self.pages[index].title.clone(),
            )
        } else {
            let url = self.get_url().await.unwrap_or_default();
            let title = self.get_title().await.unwrap_or_default();
            if let Some(page) = self.pages.get_mut(index) {
                page.url = url.clone();
                page.title = title.clone();
            }
            (url, title)
        };

        let page = &self.pages[index];
        let mut result = json!({
            "tabId": format_tab_id(page.tab_id),
            "targetId": page.target_id,
            "label": page.label,
            "url": url,
            "title": title,
        });
        // Surface the revival so agents know a discarded tab was reactivated
        // and its page may have been reloaded, rather than recovering silently.
        if matches!(renderer_state, RendererState::Revived) {
            result["revived"] = json!(true);
        }
        // Surface a dialog block so agents resolve the dialog before treating
        // the tab as interactive, since its renderer is paused, not discarded.
        if matches!(renderer_state, RendererState::DialogBlocked) {
            result["dialogBlocked"] = json!(true);
        }
        Ok(result)
    }

    pub async fn tab_close(
        &mut self,
        index: Option<usize>,
        dialog_session: Option<&str>,
    ) -> Result<Value, String> {
        let target_index = match index {
            Some(index) => index,
            None => {
                // "Close the current tab" must not silently close a fallback
                // tab when the bound tab is already gone, nor when the active
                // slot holds another session's pinned tab.
                self.check_bound()?;
                if self.active_controlled_page().is_none() {
                    return Err("No active page".to_string());
                }
                self.active_page_index
            }
        };

        if target_index >= self.pages.len() {
            return Err(format!("Tab index {} out of range", target_index));
        }

        if self.pages.len() <= 1 {
            return Err("Cannot close the last tab".to_string());
        }

        let closed_tab_id = self.pages[target_index].tab_id;
        let closed_label = self.pages[target_index].label.clone();
        let closed_target_id = self.pages[target_index].target_id.clone();
        let was_active = target_index == self.active_page_index;

        // Ask Chrome first: a rejected close must leave the local tab list
        // untouched so the caller can retry the same tab.
        let response = self
            .client
            .send_command_typed::<_, Value>(
                "Target.closeTarget",
                &CloseTargetParams {
                    target_id: closed_target_id.clone(),
                },
                None,
            )
            .await?;
        if response.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(format!(
                "Failed to close tab {}",
                format_tab_id(closed_tab_id)
            ));
        }

        // Chrome accepted the close. Re-locate the tab before removing it in
        // case the list shifted while the command was in flight.
        if let Some(position) = self
            .pages
            .iter()
            .position(|p| p.target_id == closed_target_id)
        {
            let page = self.pages.remove(position);
            self.tab_keep.remove(&page.target_id);
            self.observed_control_sessions.remove(&page.target_id);
            self.update_active_page_after_removal(position);
            self.handle_bound_target_removed(&page.target_id, &page.url);
        }

        let mut result = json!({
            "tabId": format_tab_id(closed_tab_id),
            "targetId": closed_target_id,
            "label": closed_label,
            "closed": true,
        });

        // With pin-tab, closing the bound tab leaves the session unbound (page
        // commands return `tab_gone` until an explicit re-bind), so don't touch
        // the neighboring tab that inherited the active slot. That neighbor is
        // also never a peer-pinned observed tab: this session must not attach
        // to it as a side effect of closing its own tab. Closing a background
        // tab leaves the active tab untouched, so it is not probed either.
        if was_active && !self.bound_target_is_gone() {
            if let Some(active) = self.active_controlled_page() {
                // The close has already committed. The tab that becomes active
                // may itself be discarded, which would hang enable_domains;
                // revive it first. A successor that cannot revive must not turn
                // the completed close into a reported failure, so its error is
                // not propagated.
                let session_id = active.session_id.clone();
                let target_id = active.target_id.clone();
                if let Ok(state) = self
                    .ensure_renderer_alive(&session_id, &target_id, dialog_session)
                    .await
                {
                    // Best-effort: enabling domains on the successor must not
                    // turn the completed close into a reported failure either.
                    let _ = self.enable_domains(&session_id).await;
                    // Surface a reload of the newly active tab, mirroring tab switch.
                    if matches!(state, RendererState::Revived) {
                        result["activeTabRevived"] = json!(true);
                    }
                }
            }
        }

        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Emulation
    // -----------------------------------------------------------------------

    pub async fn set_viewport(
        &self,
        width: i32,
        height: i32,
        device_scale_factor: f64,
        mobile: bool,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": device_scale_factor,
                    "mobile": mobile,
                })),
                Some(session_id),
            )
            .await?;

        self.sync_contents_size(width, height).await;
        Ok(())
    }

    /// Screencast captures the actual content area, not the emulated CSS
    /// viewport, so resize the content area to match.
    pub async fn sync_contents_size(&self, width: i32, height: i32) {
        if let Ok(target_id) = self.active_target_id() {
            if let Ok(window_info) = self
                .client
                .send_command(
                    "Browser.getWindowForTarget",
                    Some(json!({ "targetId": target_id })),
                    None,
                )
                .await
            {
                if let Some(window_id) = window_info.get("windowId").and_then(|v| v.as_i64()) {
                    if let Err(e) = self
                        .client
                        .send_command(
                            "Browser.setContentsSize",
                            Some(json!({
                                "windowId": window_id,
                                "width": width,
                                "height": height,
                            })),
                            None,
                        )
                        .await
                    {
                        eprintln!("Browser.setContentsSize failed (experimental CDP): {e}");
                    }
                }
            }
        }
    }

    pub async fn set_user_agent(&self, user_agent: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setUserAgentOverride",
                Some(json!({ "userAgent": user_agent })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn set_emulated_media(
        &self,
        media: Option<&str>,
        features: Option<Vec<(String, String)>>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        let mut params = json!({});
        if let Some(m) = media {
            params["media"] = Value::String(m.to_string());
        }
        if let Some(feats) = features {
            let features_arr: Vec<Value> = feats
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            params["features"] = Value::Array(features_arr);
        }
        self.client
            .send_command("Emulation.setEmulatedMedia", Some(params), Some(session_id))
            .await?;
        Ok(())
    }

    pub async fn bring_to_front(&self) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command("Page.bringToFront", None, Some(session_id))
            .await?;
        Ok(())
    }

    pub async fn set_timezone(&self, timezone_id: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setTimezoneOverride",
                Some(json!({ "timezoneId": timezone_id })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn set_locale(&self, locale: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setLocaleOverride",
                Some(json!({ "locale": locale })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn set_geolocation(
        &self,
        latitude: f64,
        longitude: f64,
        accuracy: Option<f64>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Emulation.setGeolocationOverride",
                Some(json!({
                    "latitude": latitude,
                    "longitude": longitude,
                    "accuracy": accuracy.unwrap_or(1.0),
                })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn grant_permissions(&self, permissions: &[String]) -> Result<(), String> {
        self.client
            .send_command(
                "Browser.grantPermissions",
                Some(json!({ "permissions": permissions })),
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn handle_dialog(
        &self,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        let mut params = json!({ "accept": accept });
        if let Some(text) = prompt_text {
            params["promptText"] = Value::String(text.to_string());
        }
        self.client
            .send_command(
                "Page.handleJavaScriptDialog",
                Some(params),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn upload_files(
        &self,
        selector: &str,
        files: &[String],
        ref_map: &RefMap,
        iframe_sessions: &HashMap<String, String>,
    ) -> Result<(), String> {
        let session_id = self.active_session_id()?;

        let (object_id, effective_session_id) =
            resolve_element_object_id(&self.client, session_id, ref_map, selector, iframe_sessions)
                .await?;

        let describe: Value = self
            .client
            .send_command(
                "DOM.describeNode",
                Some(json!({ "objectId": object_id })),
                Some(&effective_session_id),
            )
            .await?;

        ensure_file_input(selector, &describe)?;

        let backend_node_id = describe
            .get("node")
            .and_then(|n| n.get("backendNodeId"))
            .and_then(|v| v.as_i64())
            .ok_or("Could not get backendNodeId for file input")?;

        self.client
            .send_command(
                "DOM.setFileInputFiles",
                Some(json!({
                    "files": files,
                    "backendNodeId": backend_node_id,
                })),
                Some(&effective_session_id),
            )
            .await?;

        Ok(())
    }

    pub async fn add_script_to_evaluate(&self, source: &str) -> Result<String, String> {
        let session_id = self.active_session_id()?;
        let result = self
            .client
            .send_command(
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": source })),
                Some(session_id),
            )
            .await?;
        Ok(result
            .get("identifier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn remove_script_to_evaluate(&self, identifier: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Page.removeScriptToEvaluateOnNewDocument",
                Some(json!({ "identifier": identifier })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn tab_switch_by_id(
        &mut self,
        tab_id: u32,
        dialog_session: Option<&str>,
    ) -> Result<Value, String> {
        let index = self
            .pages
            .iter()
            .position(|p| p.tab_id == tab_id)
            .ok_or_else(|| format!("Tab ID {} not found", tab_id))?;
        self.tab_switch(index, dialog_session).await
    }

    pub async fn tab_close_by_id(
        &mut self,
        tab_id: Option<u32>,
        dialog_session: Option<&str>,
    ) -> Result<Value, String> {
        let index = match tab_id {
            Some(id) => Some(
                self.pages
                    .iter()
                    .position(|p| p.tab_id == id)
                    .ok_or_else(|| format!("Tab ID {} not found", id))?,
            ),
            None => None,
        };
        self.tab_close(index, dialog_session).await
    }

    pub fn assign_tab_id(&mut self) -> u32 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    /// Append a page and make it active (and bound). Use for explicit user
    /// commands (`window new`, recording setup) where the new page should
    /// become active.
    pub fn add_page(&mut self, page: PageInfo) {
        self.add_page_with_activation(page, true);
    }

    /// Append a page WITHOUT activating it. Use for event-discovered targets
    /// (`Target.targetCreated` drained from the shared Chrome) so a tab the
    /// human opens never steals the agent's active tab or its binding.
    pub fn add_page_without_activation(&mut self, page: PageInfo) {
        self.add_page_with_activation(page, false);
    }

    fn add_page_with_activation(&mut self, page: PageInfo, activate: bool) {
        let new_index = self.pages.len();
        // In the tab_gone state, adopting a discovered tab would clear it and
        // re-bind to a tab the session never opened. Recovery stays explicit
        // (`tab new` / `tab <ref>` pass `activate = true`).
        if !activate && self.pin_tab && self.bound_target_gone.is_some() {
            self.pages.push(page);
            return;
        }
        // The first controlled page takes the active slot even when only
        // observed rows came before it, so a pinned session does not stay on
        // "No active page" while it already controls a tab.
        let takes_first_controlled_slot = !activate
            && self.pin_tab
            && self.bound_target_gone.is_none()
            && !self.is_observed_page(&page)
            && self.active_controlled_page().is_none();
        let was_empty = self.pages.is_empty();
        self.pages.push(page);
        self.active_page_index = if takes_first_controlled_slot {
            new_index
        } else {
            active_page_index_after_add(self.active_page_index, new_index, was_empty, activate)
        };
        // Only pages that actually became active update the session binding;
        // background-registered pages must never overwrite it.
        if self.active_page_index == new_index {
            self.bind_active_target();
        }
    }

    /// The active page's `(target_id, url)` for binding persistence, or
    /// `None` when there is no page or the bound tab is gone (a stale
    /// binding must not be overwritten by the fallback tab).
    pub fn binding_snapshot(&self) -> Option<(String, String)> {
        if self.bound_target_is_gone() {
            return None;
        }
        // Never persist a tab this session only observes: it belongs to
        // another session and must not become this session's binding.
        self.active_controlled_page()
            .map(|page| (page.target_id.clone(), page.url.clone()))
    }

    pub fn update_page_target_info(&mut self, target: &TargetInfo) -> bool {
        update_page_target_info_in_pages(&mut self.pages, target)
    }

    /// Remove a page by target id. Returns `true` when a tracked page was removed.
    pub fn remove_page_by_target_id(&mut self, target_id: &str) -> bool {
        if let Some(pos) = self.pages.iter().position(|p| p.target_id == target_id) {
            let page = self.pages.remove(pos);
            self.tab_keep.remove(target_id);
            self.observed_control_sessions.remove(target_id);
            self.update_active_page_after_removal(pos);
            // If the destroyed target was the bound tab (closed externally,
            // e.g. by another session sharing this browser), fail loudly
            // under pin-tab instead of silently pointing at a neighbor.
            self.handle_bound_target_removed(&page.target_id, &page.url);
            return true;
        }
        false
    }

    pub fn has_target(&self, target_id: &str) -> bool {
        self.pages.iter().any(|p| p.target_id == target_id)
    }

    /// Registers a discovered page. It becomes the active tab only when the
    /// active tab opened it, `follow_opener` is set and the session is not
    /// pinned. Returns the tab id when the page was left in the background.
    #[allow(clippy::too_many_arguments)]
    pub fn register_discovered_page(
        &mut self,
        target_id: &str,
        session_id: &str,
        url: String,
        title: String,
        target_type: String,
        opener_id: Option<&str>,
        follow_opener: bool,
    ) -> Option<u32> {
        let existing_is_observed = self
            .pages
            .iter()
            .find(|p| p.target_id == target_id)
            .is_some_and(|p| self.is_observed_page(p));
        // A CDP attachment arriving for a row that is still observed (the peer
        // released its pin between drains) is retained for a later promotion
        // instead of attaching again. The row stays observed: it is never
        // activated and the binding is untouched.
        if existing_is_observed && !session_id.is_empty() {
            self.record_observed_control_session(target_id, session_id);
        }
        if let Some(p) = self.pages.iter_mut().find(|p| p.target_id == target_id) {
            p.url = url;
            p.title = title;
            p.target_type = target_type;
            return None;
        }
        let tab_id = self.assign_tab_id();
        let activate = follow_opener
            && !self.pin_tab
            && opener_id.is_some()
            && opener_id == self.active_target_id().ok();
        self.add_page_with_activation(
            PageInfo {
                tab_id,
                label: None,
                target_id: target_id.to_string(),
                session_id: session_id.to_string(),
                url,
                title,
                target_type,
            },
            activate,
        );
        (self.active_target_id().ok() != Some(target_id)).then_some(tab_id)
    }

    /// Register a target another live session pinned with `--pin-tab` so this
    /// session can see it in `tab list` without controlling it. An observed
    /// page carries no CDP session (it is never attached), never becomes
    /// active, and never touches the pin binding or the `tab_gone` state.
    /// Returns `true` when the page is new.
    pub fn register_observed_page(
        &mut self,
        target_id: &str,
        url: String,
        title: String,
        target_type: String,
    ) -> bool {
        if let Some(p) = self.pages.iter_mut().find(|p| p.target_id == target_id) {
            p.url = url;
            p.title = title;
            p.target_type = target_type;
            return false;
        }
        let tab_id = self.assign_tab_id();
        self.pages.push(PageInfo {
            tab_id,
            label: None,
            target_id: target_id.to_string(),
            session_id: String::new(),
            url,
            title,
            target_type,
        });
        true
    }

    /// A page this session only observes: another live session pinned it, so it
    /// has no CDP session and no command may be sent to it. A direct page
    /// connection legitimately has no session id.
    pub fn is_observed_page(&self, page: &PageInfo) -> bool {
        !self.direct_page && page.session_id.is_empty()
    }

    /// The active page when this session controls it. An observed page pinned
    /// by another live session is never returned, so callers cannot send its
    /// commands to the browser connection or act on its target.
    fn active_controlled_page(&self) -> Option<&PageInfo> {
        self.pages
            .get(self.active_page_index)
            .filter(|page| !self.is_observed_page(page))
    }

    /// Whether any tracked page this session controls exists.
    pub fn has_controlled_page(&self) -> bool {
        self.pages.iter().any(|page| !self.is_observed_page(page))
    }

    /// The pages this session controls through a CDP session. Observed pages
    /// pinned by another live session are excluded; a direct page connection
    /// keeps its pages, which use the connection itself as their session.
    pub fn controlled_pages(&self) -> Vec<PageInfo> {
        self.pages
            .iter()
            .filter(|page| !self.is_observed_page(page))
            .cloned()
            .collect()
    }

    /// Attach a page this session only observed until now (the pin holder
    /// released it) and store the CDP session on it. A session retained for
    /// network controls is reused instead of attaching a second time.
    async fn attach_observed_page(&mut self, index: usize) -> Result<(), String> {
        let target_id = self.pages[index].target_id.clone();
        if let Some(session_id) = self.observed_control_sessions.remove(&target_id) {
            self.pages[index].session_id = session_id;
            return Ok(());
        }
        let attach: AttachToTargetResult = self
            .client
            .send_command_typed(
                "Target.attachToTarget",
                &AttachToTargetParams {
                    target_id,
                    flatten: true,
                },
                None,
            )
            .await?;
        self.pages[index].session_id = attach.session_id;
        Ok(())
    }

    /// Retain the CDP session this daemon holds on a peer-pinned target so
    /// network controls keep applying to it, without treating the page as
    /// controlled or activatable. Only an explicit promotion reuses it.
    pub fn record_observed_control_session(&mut self, target_id: &str, session_id: &str) {
        self.observed_control_sessions
            .insert(target_id.to_string(), session_id.to_string());
    }

    /// Drop a retained control session that detached, so a later promotion
    /// attaches fresh instead of reusing a dead session.
    pub fn forget_observed_control_session(&mut self, session_id: &str) {
        self.observed_control_sessions
            .retain(|_, retained| retained != session_id);
    }

    #[cfg(test)]
    pub(crate) fn observed_control_session_for(&self, target_id: &str) -> Option<&str> {
        self.observed_control_sessions
            .get(target_id)
            .map(String::as_str)
    }

    #[cfg(test)]
    pub(crate) fn observed_control_sessions_is_empty(&self) -> bool {
        self.observed_control_sessions.is_empty()
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Returns the stable `tab_id` of the currently active page, if any.
    pub fn active_tab_id(&self) -> Option<u32> {
        self.pages.get(self.active_page_index).map(|p| p.tab_id)
    }

    /// CDP target id for a tab's stable `tab_id`.
    pub fn target_id_for_tab(&self, tab_id: u32) -> Option<&str> {
        self.pages
            .iter()
            .find(|p| p.tab_id == tab_id)
            .map(|p| p.target_id.as_str())
    }

    /// CDP session id for a tab's stable `tab_id`, if the tab is still open.
    pub fn session_id_for_tab(&self, tab_id: u32) -> Option<&str> {
        self.pages
            .iter()
            .find(|p| p.tab_id == tab_id)
            .map(|p| p.session_id.as_str())
    }

    /// CDP target id of the active slot, without the `check_bound` guard.
    /// Callers compare it before and after a tab close to tell whether the
    /// active tab actually changed; the `tab_gone` state is tracked
    /// separately by [`Self::bound_target_is_gone`].
    pub fn raw_active_target_id(&self) -> Option<&str> {
        self.pages
            .get(self.active_page_index)
            .map(|p| p.target_id.as_str())
    }

    /// Returns true if a tab with the given stable `tab_id` is still open.
    pub fn has_tab_id(&self, tab_id: u32) -> bool {
        self.pages.iter().any(|p| p.tab_id == tab_id)
    }

    pub fn pages_list(&self) -> Vec<PageInfo> {
        self.pages.clone()
    }

    pub fn visited_origins(&self) -> &HashSet<String> {
        &self.visited_origins
    }

    /// Returns true if this session launched and owns the browser process
    /// (not an external `--cdp`, `--auto-connect`, provider, or direct-page connection).
    pub fn owns_browser(&self) -> bool {
        self.browser_process.is_some() && !self.direct_page
    }

    /// Whether this manager launched Chrome itself. Only Chrome has a process
    /// tree the daemon can kill and confirm dead.
    pub(crate) fn launches_chrome(&self) -> bool {
        matches!(self.browser_process, Some(BrowserProcess::Chrome(_)))
    }

    /// Final argv passed when launching owned Chrome, or empty when no owned
    /// Chrome process is attached.
    pub(crate) fn launched_chrome_args(&self) -> &[String] {
        match self.browser_process {
            Some(BrowserProcess::Chrome(ref chrome)) => chrome.launch_args(),
            _ => &[],
        }
    }

    pub fn is_pin_tab(&self) -> bool {
        self.pin_tab
    }

    pub fn tracked_target_ids(&self) -> HashSet<String> {
        self.controlled_pages()
            .iter()
            .map(|p| p.target_id.clone())
            .collect()
    }

    pub fn record_visited_origins(&mut self, origins: impl IntoIterator<Item = String>) {
        for origin in origins {
            if let Ok(parsed) = url::Url::parse(&origin) {
                let o = parsed.origin().ascii_serialization();
                if o != "null" && !o.is_empty() {
                    self.visited_origins.insert(o);
                }
            }
        }
    }

    /// Keep the configured download location and turn on `Browser.download*`
    /// events, which carry the saved file's path, so `wait --download` can
    /// find the file. Without `eventsEnabled` Chrome sends only `Page.*`
    /// download events, which have no path.
    pub async fn enable_download_events(&self) {
        let params = match self.download_path {
            Some(ref path) => {
                json!({ "behavior": "allow", "downloadPath": path, "eventsEnabled": true })
            }
            None => json!({ "behavior": "default", "eventsEnabled": true }),
        };
        let _ = self
            .client
            .send_command("Browser.setDownloadBehavior", Some(params), None)
            .await;
    }

    pub async fn set_download_behavior(&self, download_path: &str) -> Result<(), String> {
        let session_id = self.active_session_id()?;
        self.client
            .send_command(
                "Browser.setDownloadBehavior",
                Some(json!({
                    "behavior": "allowAndName",
                    "downloadPath": download_path,
                    "eventsEnabled": true,
                })),
                Some(session_id),
            )
            .await?;
        Ok(())
    }
}

/// How long the network must be quiet to count as idle.
pub const NETWORK_IDLE_MS: u64 = 500;

/// Waits for `method` on `session_id` from a dedicated tap, bounded by `deadline`.
///
/// The wait arms only when the navigation's own loader commits, so neither the
/// document it replaces nor an older commit can satisfy it. A later commit for
/// the same frame supersedes that document, and the wait then ends on the load
/// of the document the frame actually holds.
async fn wait_for_lifecycle_event(
    method: &str,
    session_id: &str,
    commit: Option<(&str, &str)>,
    events: &mut mpsc::UnboundedReceiver<CdpEvent>,
    deadline: Instant,
) -> Result<(), LifecycleWaitError> {
    let mut armed = commit.is_none();
    loop {
        let event = match tokio::time::timeout(remaining_budget(deadline), events.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => return Err(LifecycleWaitError::StreamClosed),
            Err(_) => return Err(LifecycleWaitError::TimedOut),
        };
        if !session_matches(Some(session_id), event.session_id.as_deref()) {
            continue;
        }
        if let Some((frame_id, loader_id)) = commit {
            if event.method == "Page.frameNavigated" {
                let (navigated_frame, navigated_loader) = frame_and_loader(&event.params);
                if navigated_frame == Some(frame_id) {
                    if navigated_loader == Some(loader_id) {
                        armed = true;
                    }
                    continue;
                }
            }
        }
        if armed && event.method == method {
            return Ok(());
        }
    }
}

/// The frame and loader a `Page.frameNavigated` event reports.
fn frame_and_loader(params: &Value) -> (Option<&str>, Option<&str>) {
    let frame = params.get("frame");
    (
        frame
            .and_then(|frame| frame.get("id"))
            .and_then(Value::as_str),
        frame
            .and_then(|frame| frame.get("loaderId"))
            .and_then(Value::as_str),
    )
}

/// Core network-idle polling loop, extracted so it can be unit-tested without a
/// full `BrowserManager` / CDP connection.
///
/// Returns `Ok(())` once no network requests have been in-flight for at least
/// 500 ms, or `Err` if `overall_timeout` elapses first.
async fn poll_network_idle(
    session_id: &str,
    rx: &mut broadcast::Receiver<CdpEvent>,
    overall_timeout: Duration,
) -> Result<(), tokio::time::error::Elapsed> {
    let pending = Arc::new(Mutex::new(HashSet::<String>::new()));

    tokio::time::timeout(overall_timeout, async {
        let mut idle_start: Option<tokio::time::Instant> = None;

        loop {
            let recv_result =
                tokio::time::timeout(tokio::time::Duration::from_millis(600), rx.recv()).await;

            match recv_result {
                Ok(Ok(event)) if session_matches(Some(session_id), event.session_id.as_deref()) => {
                    let mut p = pending.lock().await;
                    match event.method.as_str() {
                        "Network.requestWillBeSent" => {
                            if let Some(id) = event.params.get("requestId").and_then(|v| v.as_str())
                            {
                                p.insert(id.to_string());
                                idle_start = None;
                            }
                        }
                        "Network.loadingFinished" | "Network.loadingFailed" => {
                            if let Some(id) = event.params.get("requestId").and_then(|v| v.as_str())
                            {
                                p.remove(id);
                                if p.is_empty() {
                                    idle_start = Some(tokio::time::Instant::now());
                                }
                            }
                        }
                        "Page.loadEventFired" if p.is_empty() => {
                            idle_start = Some(tokio::time::Instant::now());
                        }
                        _ => {}
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Err(_) => {
                    // Timeout on recv -- if no pending requests, start (or
                    // continue) the idle timer instead of returning
                    // immediately.  This prevents false-positive idle
                    // detection when the subscription starts after the page
                    // has already loaded (e.g. cached pages).
                    let p = pending.lock().await;
                    if p.is_empty() && idle_start.is_none() {
                        idle_start = Some(tokio::time::Instant::now());
                    }
                }
            }

            if let Some(start) = idle_start {
                if start.elapsed() >= tokio::time::Duration::from_millis(NETWORK_IDLE_MS) {
                    return;
                }
            }
        }
    })
    .await
}

async fn connect_cdp_with_retry(
    ws_url: &str,
    total_timeout: Duration,
    poll_interval: Duration,
) -> Result<CdpClient, String> {
    let deadline = Instant::now() + total_timeout;

    loop {
        match CdpClient::connect(ws_url).await {
            Ok(client) => return Ok(client),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
            }
        }

        tokio::time::sleep(poll_interval).await;
    }
}

async fn initialize_lightpanda_manager(
    ws_url: String,
    process: BrowserProcess,
    background: bool,
    defer_teardown: impl FnOnce(BrowserProcess),
) -> Result<BrowserManager, String> {
    let deadline = Instant::now() + LIGHTPANDA_TARGET_INIT_TIMEOUT;
    let error = loop {
        let client = match connect_cdp_with_retry(
            &ws_url,
            LIGHTPANDA_CDP_CONNECT_TIMEOUT,
            LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL,
        )
        .await
        {
            Ok(client) => client,
            Err(err) => {
                if Instant::now() >= deadline {
                    break lightpanda_target_init_timeout(Some(&err));
                }
                tokio::time::sleep(LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL).await;
                continue;
            }
        };

        let mut manager = BrowserManager {
            client: Arc::new(client),
            browser_process: None,
            ws_url: ws_url.clone(),
            pages: Vec::new(),
            background,
            tab_keep: HashMap::new(),
            observed_control_sessions: HashMap::new(),
            active_page_index: 0,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            next_tab_id: 1,
            direct_page: false,
            pin_tab: false,
            bound_target_id: None,
            bound_target_gone: None,
            wedge_suspect: None,
            headless: true,
            product_checked: false,
        };

        match discover_and_attach_lightpanda_targets(&mut manager, deadline).await {
            Ok(()) => {
                manager.browser_process = Some(process);
                return Ok(manager);
            }
            Err(err) => {
                let _ = manager
                    .close_with_timeout(Some(FAILED_INITIALIZATION_CLOSE_TIMEOUT))
                    .await;
                if Instant::now() >= deadline {
                    break lightpanda_target_init_timeout(Some(&err));
                }
                tokio::time::sleep(LIGHTPANDA_CDP_CONNECT_POLL_INTERVAL).await;
            }
        }
    };
    Err(BrowserManager::failed_connection(process, error, defer_teardown).await)
}

async fn discover_and_attach_lightpanda_targets(
    manager: &mut BrowserManager,
    deadline: Instant,
) -> Result<(), String> {
    run_with_lightpanda_deadline(
        deadline,
        manager.discover_and_attach_targets(),
        "Target domain initialization attempt exceeded the remaining startup deadline",
    )
    .await
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now())
}

/// Runs one launch step inside the shared cold-start deadline.
async fn within_launch_deadline<T>(
    deadline: Instant,
    step: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let remaining = remaining_until(deadline).ok_or_else(chrome_startup_timeout)?;
    tokio::time::timeout(remaining, step)
        .await
        .map_err(|_| chrome_startup_timeout())?
}

fn chrome_startup_timeout() -> String {
    format!(
        "Timed out after {}ms waiting for Chrome to start",
        CHROME_STARTUP_BUDGET.as_millis()
    )
}

async fn run_with_lightpanda_deadline<F, T>(
    deadline: Instant,
    operation: F,
    timeout_context: &'static str,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let remaining = remaining_until(deadline)
        .ok_or_else(|| lightpanda_target_init_timeout(Some("deadline expired before retry")))?;

    match tokio::time::timeout(remaining, operation).await {
        Ok(result) => result,
        Err(_) => Err(lightpanda_target_init_timeout(Some(timeout_context))),
    }
}

fn lightpanda_target_init_timeout(last_error: Option<&str>) -> String {
    let mut message = format!(
        "Timed out after {}ms waiting for Lightpanda Target domain to initialize",
        LIGHTPANDA_TARGET_INIT_TIMEOUT.as_millis(),
    );
    if let Some(last_error) = last_error {
        message.push_str(&format!("\nLast error: {}", last_error));
    }
    message
}

async fn initialize_obscura_manager(
    ws_url: String,
    process: BrowserProcess,
    background: bool,
    defer_teardown: impl FnOnce(BrowserProcess),
) -> Result<BrowserManager, String> {
    let deadline = Instant::now() + OBSCURA_TARGET_INIT_TIMEOUT;
    let error = loop {
        let client = match run_with_obscura_deadline(
            deadline,
            connect_cdp_with_retry(
                &ws_url,
                OBSCURA_CDP_CONNECT_TIMEOUT,
                OBSCURA_CDP_CONNECT_POLL_INTERVAL,
            ),
            "CDP WebSocket connection exceeded the remaining startup deadline",
        )
        .await
        {
            Ok(client) => client,
            Err(err) => {
                if Instant::now() >= deadline {
                    break obscura_target_init_timeout(Some(&err));
                }
                tokio::time::sleep(OBSCURA_CDP_CONNECT_POLL_INTERVAL).await;
                continue;
            }
        };

        let mut manager = BrowserManager {
            client: Arc::new(client),
            browser_process: None,
            ws_url: ws_url.clone(),
            pages: Vec::new(),
            background,
            tab_keep: HashMap::new(),
            observed_control_sessions: HashMap::new(),
            active_page_index: 0,
            download_path: None,
            ignore_https_errors: false,
            visited_origins: HashSet::new(),
            next_tab_id: 1,
            direct_page: false,
            pin_tab: false,
            bound_target_id: None,
            bound_target_gone: None,
            wedge_suspect: None,
            headless: true,
            product_checked: false,
        };

        match run_with_obscura_deadline(
            deadline,
            manager.discover_and_attach_targets(),
            "Target domain initialization attempt exceeded the remaining startup deadline",
        )
        .await
        {
            Ok(()) => {
                manager.browser_process = Some(process);
                return Ok(manager);
            }
            Err(err) => {
                let _ = manager
                    .close_with_timeout(Some(FAILED_INITIALIZATION_CLOSE_TIMEOUT))
                    .await;
                if Instant::now() >= deadline {
                    break obscura_target_init_timeout(Some(&err));
                }
                tokio::time::sleep(OBSCURA_CDP_CONNECT_POLL_INTERVAL).await;
            }
        }
    };
    Err(BrowserManager::failed_connection(process, error, defer_teardown).await)
}

/// Bounds Obscura connection and target setup; failed managers still need explicit cleanup.
async fn run_with_obscura_deadline<F, T>(
    deadline: Instant,
    operation: F,
    timeout_context: &'static str,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let remaining = remaining_until(deadline)
        .ok_or_else(|| obscura_target_init_timeout(Some("deadline expired before retry")))?;
    match tokio::time::timeout(remaining, operation).await {
        Ok(result) => result,
        Err(_) => Err(obscura_target_init_timeout(Some(timeout_context))),
    }
}

fn obscura_target_init_timeout(last_error: Option<&str>) -> String {
    let mut message = format!(
        "Timed out after {}ms waiting for Obscura Target domain to initialize",
        OBSCURA_TARGET_INIT_TIMEOUT.as_millis(),
    );
    if let Some(last_error) = last_error {
        message.push_str(&format!("\nLast error: {}", last_error));
    }
    message
}

/// Returns the `host:port` a CDP target listens on, or `None` when the input has no
/// explicit port, such as a provider `wss://` endpoint.
fn cdp_port_address(input: &str) -> Option<String> {
    if let Ok(port) = input.parse::<u16>() {
        return Some(format!("127.0.0.1:{}", port));
    }
    let parsed = url::Url::parse(input).ok()?;
    Some(format!("{}:{}", parsed.host_str()?, parsed.port()?))
}

/// Polls the CDP port until it stops refusing connections or `window` elapses.
///
/// An endpoint the environment routes through a proxy is left alone: a direct
/// TCP dial would leave the proxy and send packets the proxy setting exists to
/// prevent, and it would stall the attach for the whole window. That includes a
/// proxy setting this client rejects, which must not fall back to a direct
/// connection either.
#[cfg(test)]
async fn wait_while_cdp_port_refuses(input: &str, window: Duration) {
    if super::cdp::proxy::applies_to(input) {
        return;
    }
    let Some(address) = cdp_port_address(input) else {
        return;
    };
    let Ok(url) = url::Url::parse(&format!("http://{address}")) else {
        return;
    };
    super::connect::wait_while_port_refuses(&url, window).await;
}

/// The HTTP authority CDP discovery dials for a parsed CDP URL.
struct CdpAuthority {
    host: String,
    port: u16,
    secure: bool,
}

/// Derives the discovery authority from a CDP URL, using the scheme's default
/// port when the URL omits one so credentials stay on the configured origin.
fn cdp_authority(parsed: &url::Url) -> Result<CdpAuthority, String> {
    Ok(CdpAuthority {
        host: parsed
            .host_str()
            .ok_or_else(|| format!("No host in CDP URL: {parsed}"))?
            .to_string(),
        port: parsed
            .port_or_known_default()
            .ok_or_else(|| format!("No default port for CDP URL: {parsed}"))?,
        secure: parsed.scheme() == "https",
    })
}

/// Returns true for an empty or `/` path.
fn is_cdp_root_path(parsed: &url::Url) -> bool {
    parsed.path().is_empty() || parsed.path() == "/"
}

/// Keeps endpoint headers only when the resolved WebSocket stays on the origin
/// of `input`, so discovery results cannot redirect credentials elsewhere.
fn headers_for_resolved_websocket(
    input: &str,
    ws_url: &str,
    headers: Option<Vec<(String, String)>>,
) -> Option<Vec<(String, String)>> {
    let headers = headers?;
    let target = url::Url::parse(ws_url).ok()?;
    match url::Url::parse(input) {
        Ok(source) if source.host().is_some() => {
            let allowed = crate::native::connect::headers_on_origin(&source, &target, &headers);
            (!allowed.is_empty()).then_some(allowed)
        }
        _ => Some(headers),
    }
}

async fn resolve_cdp_url(
    input: &str,
    headers: &[(String, String)],
    trust: &crate::tls::TrustOptions,
    retain_probe: bool,
    provider_root: bool,
) -> Result<String, String> {
    if input.starts_with("ws://") || input.starts_with("wss://") {
        return Ok(input.to_string());
    }

    if input.starts_with("http://") || input.starts_with("https://") {
        let parsed = url::Url::parse(input).map_err(|e| format!("Invalid CDP URL: {}", e))?;
        // A root URL without a port is likely a provider WebSocket endpoint
        // (e.g. https://xxx.cdp0.browser-use.com), so dial it directly unless
        // the caller wants HTTP discovery on the default port.
        if provider_root && parsed.port().is_none() && is_cdp_root_path(&parsed) {
            let ws_scheme = if parsed.scheme() == "https" {
                "wss"
            } else {
                "ws"
            };
            let mut ws_url = parsed;
            let _ = ws_url.set_scheme(ws_scheme);
            return Ok(ws_url.to_string());
        }
        let authority = cdp_authority(&parsed)?;
        let query = parsed.query().map(|q| q.to_string());
        // Preserve the input's encryption: an https:// CDP URL must discover
        // over https/wss so CDP auth headers are never sent in plaintext.
        return if retain_probe {
            discover_cdp_target_with_tls(
                &authority.host,
                authority.port,
                query.as_deref(),
                headers,
                authority.secure,
                trust,
            )
            .await
        } else {
            discover_cdp_url_with_headers_and_tls(
                &authority.host,
                authority.port,
                query.as_deref(),
                headers,
                authority.secure,
                trust,
            )
            .await
        };
    }

    // Try as numeric port
    if let Ok(port) = input.parse::<u16>() {
        return if retain_probe {
            discover_cdp_target_with_tls("127.0.0.1", port, None, headers, false, trust).await
        } else {
            discover_cdp_url_with_headers_and_tls("127.0.0.1", port, None, headers, false, trust)
                .await
        };
    }

    Err(format!(
        "Invalid CDP target: {}. Use ws://, http://, or a port number.",
        input
    ))
}

/// Parse a `Runtime.executionContextCreated` payload for a frame's default
/// JavaScript execution context (`(frame_id, context_id)`).
pub(crate) fn parse_default_execution_context(params: &Value) -> Option<(String, i64)> {
    let context = params.get("context")?;
    let aux = context.get("auxData")?;
    if aux.get("isDefault").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let frame_id = aux.get("frameId").and_then(Value::as_str)?;
    let id = context.get("id").and_then(Value::as_i64)?;
    Some((frame_id.to_string(), id))
}

#[cfg(test)]
mod tests;
