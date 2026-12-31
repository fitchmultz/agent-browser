//! `--observe` / `AGENT_BROWSER_OBSERVE=1`: attach a delta snapshot of the page
//! to the reply of the command that changed it.
//!
//! The observation is a normal `snapshot --delta` run against the same session
//! baseline, so it continues the revision series an explicit `snapshot` uses and
//! costs one full tree per page change. It is bounded by a timeout, obeys the
//! active policy for `snapshot`, and never parks a confirmation of its own.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;

use super::actions::DaemonState;
use super::cdp::types::CdpEvent;

/// Actions whose successful reply can carry a page observation.
pub(crate) const OBSERVED_ACTIONS: &[&str] = &[
    "click",
    "dblclick",
    "tap",
    "swipe",
    "drag",
    "hover",
    "fill",
    "type",
    "press",
    "keyboard",
    "inserttext",
    "clear",
    "selectall",
    "setvalue",
    "select",
    "multiselect",
    "check",
    "uncheck",
    "upload",
    "dispatch",
    "wheel",
    "scroll",
    "scrollintoview",
    "navigate",
    "back",
    "forward",
    "reload",
    "wait",
    "waitforfunction",
    "waitforurl",
    "waitforloadstate",
];

/// Commands that dispatch a `find` subaction on their match.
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

/// `find` subactions that change the page. `text` and the rest only read it.
const OBSERVED_FIND_SUBACTIONS: &[&str] = &["click", "fill", "check", "hover"];

/// Whether a command changes the page, so an observation is worth attaching.
pub(crate) fn is_observable_command(cmd: &Value) -> bool {
    let Some(action) = cmd.get("action").and_then(Value::as_str) else {
        return false;
    };
    if OBSERVED_ACTIONS.contains(&action) {
        return true;
    }
    if FIND_SUBACTION_COMMANDS.contains(&action) {
        let subaction = cmd
            .get("subaction")
            .and_then(Value::as_str)
            .unwrap_or("click");
        return OBSERVED_FIND_SUBACTIONS.contains(&subaction);
    }
    false
}

/// How long the observation may add to a command before the reply gives up on it.
pub(crate) const OBSERVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an observation waits for the requests its command started.
pub(crate) const NETWORK_SETTLE_CAP: Duration = Duration::from_millis(1500);

/// How long the page must stay quiet before the settle step stops waiting.
const NETWORK_SETTLE_GRACE: Duration = Duration::from_millis(100);

/// How long the settle step waits for the page URL it compares request origins
/// against. Losing it only makes cross-origin requests render with their host.
const NETWORK_PAGE_URL_TIMEOUT: Duration = Duration::from_millis(500);

/// CDP events the settle step watches between the action and its snapshot.
pub(crate) const OBSERVE_NET_METHODS: &[&str] = &[
    "Network.requestWillBeSent",
    "Network.responseReceived",
    "Network.loadingFinished",
    "Network.loadingFailed",
    "Runtime.exceptionThrown",
    "Page.javascriptDialogOpening",
];

/// Resource types whose requests can change what the page means. Images, fonts,
/// stylesheets, beacons, media, and prefetches never hold the snapshot back.
const OBSERVED_RESOURCE_TYPES: &[&str] = &["XHR", "Fetch", "Script", "Document"];

const MAX_SETTLE_PENDING: usize = 5;
const MAX_SETTLE_FAILED: usize = 5;
const MAX_SETTLE_PAGE_ERRORS: usize = 3;
const MAX_PAGE_ERROR_CHARS: usize = 200;
const MAX_SETTLE_ERROR_CHARS: usize = 120;
const MAX_SETTLE_URL_CHARS: usize = 120;
const MAX_SETTLE_METHOD_CHARS: usize = 16;
/// Events one bounded drain may pull before the step calls the stream saturated.
const MAX_DRAIN_EVENTS: usize = 2048;
/// Requests the settle step tracks at once. Past this a page cannot grow it.
const MAX_TRACKED_REQUESTS: usize = 256;

/// Lowercase URL prefixes a free-form token can start with.
const URL_PREFIXES: &[&str] = &[
    "https://", "http://", "wss://", "ws://", "ftp://", "file://", "data:", "blob:",
];

/// Opening punctuation a token may carry without belonging to its URL.
const LEADING_PUNCTUATION: &[char] = &['"', '\'', '`', '(', '[', '{', '<'];

/// Closing punctuation a token may carry without belonging to its URL.
const TRAILING_PUNCTUATION: &[char] = &['"', '\'', '`', ')', ']', '}', '>', ',', '.', ':', ';'];

/// Stands in for a URL the reply may not show at all.
const URL_REDACTION_PLACEHOLDER: &str = "[redacted-url]";

/// Host a root-relative URL token is parsed against, so the token renders as the
/// path it names rather than as a made-up absolute URL.
const RELATIVE_URL_HOST: &str = "local.invalid";

const OBSERVATION_TIMED_OUT: &str = "observation timed out";

type SnapshotRunner =
    for<'a> fn(
        &'a Value,
        &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Adds `data.observation` to `resp` when the command asked for one. Every early
/// exit leaves `resp` untouched, and the observation never changes the primary
/// reply's `success`, `warning`, or `code`. `tap`, when the caller opened one
/// before running the command, is drained to report what the action started.
pub(crate) async fn attach(
    cmd: &Value,
    state: &mut DaemonState,
    resp: &mut Value,
    tap: Option<ObserveNetworkTap>,
) {
    attach_with(cmd, state, resp, tap, OBSERVE_TIMEOUT, snapshot_future).await;
}

async fn attach_with(
    cmd: &Value,
    state: &mut DaemonState,
    resp: &mut Value,
    tap: Option<ObserveNetworkTap>,
    timeout: Duration,
    run: SnapshotRunner,
) {
    if cmd.get("observe").and_then(Value::as_bool) != Some(true)
        || !is_observable_command(cmd)
        || resp.get("success").and_then(Value::as_bool) != Some(true)
    {
        return;
    }
    // A reply whose data is a scalar (a bare title or URL) is not an action result.
    match resp.get("data") {
        None | Some(Value::Null) | Some(Value::Object(_)) => {}
        Some(_) => return,
    }
    if resp
        .get("data")
        .and_then(|data| data.get("confirmation_required"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return;
    }
    let dialog_open = resp
        .get("data")
        .and_then(|data| data.get("dialogOpened"))
        .and_then(Value::as_bool)
        == Some(true)
        || state.pending_dialog.is_some();
    if dialog_open {
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": "dialog" }));
        return;
    }

    // A snapshot the policy denies, or one that would need its own confirmation,
    // is skipped rather than run or parked.
    if let Some(reason) = super::actions::observation_skip_reason(state) {
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": reason }));
        return;
    }

    // Classic WebDriver sessions hold a stateful driver-side frame cursor that
    // cannot be rolled back atomically if an observation times out mid-walk.
    if state.webdriver.is_some() {
        data_slot(resp).insert(
            "observation".to_string(),
            json!({ "skipped": "unsupported_engine" }),
        );
        return;
    }

    // Wait for the work the action started before reading the page, so a fetch
    // that renders after the click is part of the same observation. Policy can
    // deny the signals the observation reports; it never denies the snapshot.
    let track_requests = state.observation_allows_network();
    let track_errors = state.observation_allows_errors();
    let network = match tap {
        Some(mut tap) => {
            Some(settle_with_state(state, &mut tap, track_requests, track_errors).await)
        }
        None => None,
    };
    if network.as_ref().is_some_and(|network| network.dialog) {
        let _ = state.drain_cdp_events_background().await;
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": "dialog" }));
        return;
    }

    // A frame-scoped observation renders another frame's tree, which must not
    // replace the tab's implicit `diff snapshot` baseline.
    let framed = state.active_frame_id.is_some();
    let snapshot = observation_command(state, framed);
    let checkpoint = state.checkpoint_observation();
    // The primary reply already carries its own warning and no staged failure
    // data, so anything the snapshot queues belongs to the observation.
    let queued = state.take_action_warning();
    let result = match tokio::time::timeout(timeout, run(&snapshot, state)).await {
        Ok(result) => result,
        Err(_) => Err(OBSERVATION_TIMED_OUT.to_string()),
    };
    if result.is_err() {
        // A snapshot that failed or ran out of time leaves no trace: refs and
        // the delta baseline must match what the successful action left behind.
        state.restore_observation(checkpoint);
    } else if framed {
        // The tab keeps the baseline its earlier full-tab snapshot set, so a
        // bare `diff snapshot` after `mainframe` still diffs against that tree.
        state.restore_snapshot_baseline(checkpoint);
    }
    let warning = state.take_action_warning();
    state.discard_error_data();
    if let Some(queued) = queued {
        state.push_action_warning(&queued);
    }

    let mut observation = match result {
        Ok(mut value) => {
            if let (Some(warning), Some(object)) = (warning, value.as_object_mut()) {
                object.insert("warning".to_string(), json!(warning));
            }
            value
        }
        Err(error) => json!({ "error": super::browser::to_ai_friendly_error(&error) }),
    };
    // The settle report rides on the observation, a failed one included: what the
    // page was still loading usually explains why the snapshot did not finish.
    // A policy that denies every signal leaves no `network` key at all.
    if let Some(payload) = network.as_ref().and_then(NetworkSettle::payload) {
        if let Some(object) = observation.as_object_mut() {
            object.insert("network".to_string(), payload);
        }
    }
    data_slot(resp).insert("observation".to_string(), observation);
}

/// The snapshot call is the largest future involved; boxing it keeps it out of
/// the state machine of every command that carries an observation.
fn snapshot_future<'a>(
    cmd: &'a Value,
    state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    if state.protocol() == Some(super::command_spec::Protocol::Bidi) {
        Box::pin(super::bidi::snapshot::snapshot(cmd, state))
    } else {
        Box::pin(super::actions::handle_snapshot(cmd, state))
    }
}

/// The CDP events an observed command produced, plus the client's word that it
/// dropped none of them and a handle that ends when the reader does.
pub(crate) struct ObserveNetworkTap {
    pub(crate) rx: Receiver<CdpEvent>,
    pub(crate) dropped: Arc<AtomicBool>,
}

impl ObserveNetworkTap {
    /// Whether the client already told us this stream is incomplete.
    fn lost_events(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }
}

/// Scheme, host, and port of the page an action left behind.
type OriginParts = (String, Option<String>, Option<u16>);

/// The origin a root-relative token is parsed against: with it as the page
/// origin, `sanitize_url` renders the token as the path it started with.
fn relative_url_origin() -> OriginParts {
    (
        "https".to_string(),
        Some(RELATIVE_URL_HOST.to_string()),
        Some(443),
    )
}

/// One request the settle step is waiting on, keyed by the session that made
/// it so an identical request id on another session cannot collide.
struct TrackedRequest {
    session: String,
    id: String,
    method: String,
    url: String,
}

/// What the settle step learned about the requests an action started.
struct NetworkSettle {
    track_requests: bool,
    waited_ms: u64,
    settled: bool,
    requests: usize,
    pending: Vec<Value>,
    pending_more: usize,
    failed: Vec<Value>,
    failed_more: usize,
    page_errors: Vec<String>,
    dialog: bool,
}

impl NetworkSettle {
    /// The `data.observation.network` object, or `None` when the policy leaves
    /// nothing to report. A denied `network` action must not leak a URL, a
    /// request count, or a wait time, so only `pageErrors` can survive it.
    fn payload(&self) -> Option<Value> {
        if !self.track_requests {
            return (!self.page_errors.is_empty())
                .then(|| json!({ "pageErrors": self.page_errors }));
        }
        let mut object = Map::new();
        object.insert("waitedMs".to_string(), json!(self.waited_ms));
        object.insert("settled".to_string(), json!(self.settled));
        object.insert("requests".to_string(), json!(self.requests));
        object.insert("pending".to_string(), Value::Array(self.pending.clone()));
        if self.pending_more > 0 {
            object.insert("pendingMore".to_string(), json!(self.pending_more));
        }
        object.insert("failed".to_string(), Value::Array(self.failed.clone()));
        if self.failed_more > 0 {
            object.insert("failedMore".to_string(), json!(self.failed_more));
        }
        object.insert("pageErrors".to_string(), json!(self.page_errors));
        Some(Value::Object(object))
    }
}

/// Whether an event belongs to the page the observation describes. Fail closed:
/// an empty set names no page, so it allows nothing. A direct page connection
/// addresses its target with no session id, which matches only the empty id
/// `active_observation_sessions` records for it.
fn session_allowed(session: Option<&str>, allowed_sessions: &HashSet<String>) -> bool {
    match session {
        Some(session) => allowed_sessions.contains(session),
        None => allowed_sessions.contains(""),
    }
}

/// What one CDP event means to the settle step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ingested {
    /// Nothing the settle step tracks.
    Ignored,
    /// A tracked request started or finished, so the quiet window restarts.
    Activity,
    /// A dialog opened: the page cannot be snapshotted until it is resolved.
    Dialog,
}

/// How long a settle step may wait, and which signals the policy lets it keep.
#[derive(Clone, Copy)]
struct SettleRules {
    cap: Duration,
    grace: Duration,
    track_requests: bool,
    track_errors: bool,
    auto_dialog: bool,
}

/// The in-flight requests, failures, and page errors seen between the action
/// and the snapshot.
struct SettleTracker<'a> {
    rules: SettleRules,
    allowed_sessions: &'a HashSet<String>,
    /// Scheme, host, and port of the page the action left behind, when known.
    page_origin: Option<OriginParts>,
    in_flight: Vec<TrackedRequest>,
    requests: usize,
    /// Requests counted but not stored because the map was full.
    overflow: usize,
    /// Whether the event stream outran either bound, so `settled` can never be
    /// reported as `true` again.
    saturated: bool,
    failed: Vec<Value>,
    failed_more: usize,
    page_errors: Vec<String>,
}

impl SettleTracker<'_> {
    fn ingest(&mut self, event: &CdpEvent) -> Ingested {
        // Background tabs and frames outside the active page report under their
        // own sessions, and an unattributed event has no page to belong to.
        if !self.session_allowed(event.session_id.as_deref()) {
            return Ingested::Ignored;
        }
        let params = &event.params;
        let session = event.session_id.clone();
        match event.method.as_str() {
            // A dialog that needs the agent blocks the snapshot, so it is checked
            // even when policy denies every signal this step could report. Alerts
            // and beforeunload dialogs auto-dismissed by `auto_dialog` do not.
            "Page.javascriptDialogOpening" => {
                let dialog_type = params.get("type").and_then(Value::as_str).unwrap_or("");
                if super::interaction::dialog_needs_attention(dialog_type, self.rules.auto_dialog) {
                    Ingested::Dialog
                } else {
                    Ingested::Ignored
                }
            }
            "Network.requestWillBeSent" if self.rules.track_requests => {
                self.request_started(params, session)
            }
            "Network.responseReceived" if self.rules.track_requests => {
                self.response_received(params, session)
            }
            "Network.loadingFinished" if self.rules.track_requests => {
                self.request_finished(params, session)
            }
            "Network.loadingFailed" if self.rules.track_requests => {
                self.request_failed(params, session)
            }
            "Runtime.exceptionThrown" if self.rules.track_errors => {
                if self.page_errors.len() < MAX_SETTLE_PAGE_ERRORS {
                    let allow_url_host = self.rules.track_requests;
                    if let Some(message) =
                        page_error_message(params, self.page_origin.as_ref(), allow_url_host)
                    {
                        self.page_errors.push(message);
                    }
                }
                Ingested::Ignored
            }
            _ => Ingested::Ignored,
        }
    }

    fn session_allowed(&self, session: Option<&str>) -> bool {
        session_allowed(session, self.allowed_sessions)
    }

    fn request_index(&self, id: &str, session: Option<&str>) -> Option<usize> {
        let session = session.unwrap_or_default();
        self.in_flight
            .iter()
            .position(|tracked| tracked.id == id && tracked.session == session)
    }

    fn request_started(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        let Some(kind) = params.get("type").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        if !OBSERVED_RESOURCE_TYPES.contains(&kind) {
            return Ingested::Ignored;
        }
        let request = params.get("request");
        let method = request
            .and_then(|request| request.get("method"))
            .and_then(Value::as_str)
            .unwrap_or("GET");
        let method = sanitize_method(method);
        let url = request
            .and_then(|request| request.get("url"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = sanitize_url(url, self.page_origin.as_ref());
        let session = session.unwrap_or_default();
        match self
            .in_flight
            .iter_mut()
            .find(|tracked| tracked.id == id && tracked.session == session)
        {
            // A redirect reuses the request id: it is one request going
            // somewhere else, not a second request to wait for.
            Some(tracked) => {
                tracked.method = method;
                tracked.url = url;
            }
            None => {
                self.requests += 1;
                if self.in_flight.len() >= MAX_TRACKED_REQUESTS {
                    // Keep counting, but stop storing: a page that never settles
                    // cannot grow this map, and the reply says it is incomplete.
                    self.overflow += 1;
                    self.saturated = true;
                } else {
                    self.in_flight.push(TrackedRequest {
                        session,
                        id: id.to_string(),
                        method,
                        url,
                    });
                }
            }
        }
        Ingested::Activity
    }

    fn response_received(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        // A request that started before the tap opened is not this action's work.
        let Some(index) = self.request_index(id, session.as_deref()) else {
            return Ingested::Ignored;
        };
        let status = params
            .get("response")
            .and_then(|response| response.get("status"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if status >= 400 {
            let tracked = &self.in_flight[index];
            let (method, url) = (tracked.method.clone(), tracked.url.clone());
            self.record_failure(&method, &url, Some(status), None);
        }
        Ingested::Activity
    }

    fn request_finished(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        let Some(index) = self.request_index(id, session.as_deref()) else {
            return Ingested::Ignored;
        };
        self.in_flight.remove(index);
        Ingested::Activity
    }

    fn request_failed(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        let Some(index) = self.request_index(id, session.as_deref()) else {
            return Ingested::Ignored;
        };
        // A canceled or aborted request is the page changing its mind, which is
        // not a failure worth reporting back to the agent.
        let benign = params.get("canceled").and_then(Value::as_bool) == Some(true)
            || params.get("errorText").and_then(Value::as_str) == Some("net::ERR_ABORTED");
        let tracked = self.in_flight.remove(index);
        if !benign {
            let error = params
                .get("errorText")
                .and_then(Value::as_str)
                .unwrap_or("request failed");
            // A transport error is part of the `network` signal, so the policy
            // that let this request be tracked also lets its URL host show.
            let error = cap_chars(
                &redact_urls_in_text(error, self.page_origin.as_ref(), self.rules.track_requests),
                MAX_SETTLE_ERROR_CHARS,
            );
            self.record_failure(&tracked.method, &tracked.url, None, Some(&error));
        }
        Ingested::Activity
    }

    fn record_failure(
        &mut self,
        method: &str,
        url: &str,
        status: Option<u64>,
        error: Option<&str>,
    ) {
        if self.failed.len() >= MAX_SETTLE_FAILED {
            self.failed_more += 1;
            return;
        }
        let mut entry = Map::new();
        entry.insert("method".to_string(), json!(method));
        entry.insert("url".to_string(), json!(url));
        if let Some(status) = status {
            entry.insert("status".to_string(), json!(status));
        }
        if let Some(error) = error {
            entry.insert("error".to_string(), json!(error));
        }
        self.failed.push(Value::Object(entry));
    }

    fn finish(self, dialog: bool, started: Instant) -> NetworkSettle {
        let pending_total = self.in_flight.len() + self.overflow;
        let pending: Vec<Value> = self
            .in_flight
            .iter()
            .take(MAX_SETTLE_PENDING)
            .map(|tracked| json!({ "method": tracked.method, "url": tracked.url }))
            .collect();
        NetworkSettle {
            track_requests: self.rules.track_requests,
            // A tap that never counted work costs no wait at all.
            waited_ms: if dialog || (self.requests == 0 && !self.saturated) {
                0
            } else {
                started.elapsed().as_millis() as u64
            },
            settled: self.in_flight.is_empty() && !self.saturated,
            requests: self.requests,
            pending_more: pending_total.saturating_sub(pending.len()),
            pending,
            failed_more: self.failed_more,
            failed: self.failed,
            page_errors: self.page_errors,
            dialog,
        }
    }
}

/// Waits for the requests the action started to finish, up to `rules.cap`, and
/// keeps the page quiet for `rules.grace` so a chained request is waited out too.
/// A tap that never opened a counted request returns at once: a static page pays
/// nothing.
async fn settle_network_events(
    tap: &mut ObserveNetworkTap,
    allowed_sessions: &HashSet<String>,
    page_url: Option<&str>,
    rules: SettleRules,
) -> NetworkSettle {
    let started = Instant::now();
    let deadline = started + rules.cap;
    let mut tracker = SettleTracker {
        rules,
        allowed_sessions,
        page_origin: page_origin_of(page_url),
        in_flight: Vec::new(),
        requests: 0,
        overflow: 0,
        saturated: false,
        failed: Vec::new(),
        failed_more: 0,
        page_errors: Vec::new(),
    };
    // Everything the action queued while it ran is already here: a click handler
    // starts its request during the input settle window, before this step.
    let mut dialog = false;
    let mut disconnected = false;
    let mut drained = 0;
    loop {
        // A queue this deep means the count below cannot be trusted as complete.
        if drained >= MAX_DRAIN_EVENTS || Instant::now() >= deadline {
            tracker.saturated = true;
            break;
        }
        match tap.rx.try_recv() {
            Ok(event) => {
                drained += 1;
                if tracker.ingest(&event) == Ingested::Dialog {
                    dialog = true;
                    break;
                }
            }
            Err(TryRecvError::Empty) => break,
            // The client is gone, so no further event can arrive.
            Err(TryRecvError::Disconnected) => {
                tracker.saturated = true;
                disconnected = true;
                break;
            }
        }
    }
    // A drop the client recorded while the action ran makes the reply incomplete,
    // but what it did deliver is still worth reading: a buffered 500 belongs in
    // `failed` whether or not a later event went missing.
    if tap.lost_events() {
        tracker.saturated = true;
    }
    // A saturated stream still settles what it tracked: the caps bound how much
    // this step remembers, not whether it waits for the quiet window.
    if !dialog && !disconnected && tracker.rules.track_requests && tracker.requests > 0 {
        let mut quiet_since = Instant::now();
        loop {
            // A drop recorded at any point makes this stream partial, so the quiet
            // window can never end in a settled reply. It does not end the wait.
            if tap.lost_events() {
                tracker.saturated = true;
            }
            if tracker.in_flight.is_empty() && quiet_since.elapsed() >= rules.grace {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // With nothing in flight, wake when the quiet window closes; with
            // requests still open, only the cap ends the wait.
            let wait_until = if tracker.in_flight.is_empty() {
                (quiet_since + rules.grace).min(deadline)
            } else {
                deadline
            };
            tokio::select! {
                biased;
                event = tap.rx.recv() => match event {
                    Some(event) => match tracker.ingest(&event) {
                        Ingested::Dialog => {
                            dialog = true;
                            break;
                        }
                        Ingested::Activity => quiet_since = Instant::now(),
                        Ingested::Ignored => {}
                    },
                    None => {
                        tracker.saturated = true;
                        break;
                    }
                },
                _ = tokio::time::sleep_until(wait_until) => {}
            }
        }
    }
    // The reader clears the tap when it exits, so a drop or channel closure
    // observed before finishing makes this reply incomplete.
    if tap.lost_events() || tap.rx.is_closed() {
        tracker.saturated = true;
    }
    let mut settle = tracker.finish(dialog, started);
    // Timer jitter must not report a wait longer than the documented cap.
    settle.waited_ms = settle.waited_ms.min(rules.cap.as_millis() as u64);
    settle
}

/// Runs the settle step against the live session, with the sessions and page
/// origin the snapshot will see. `track_requests` and `track_errors` come from
/// the action policy: a denied signal is never collected or reported.
async fn settle_with_state(
    state: &mut DaemonState,
    tap: &mut ObserveNetworkTap,
    track_requests: bool,
    track_errors: bool,
) -> NetworkSettle {
    let allowed_sessions = state.active_observation_sessions();
    let rules = SettleRules {
        cap: NETWORK_SETTLE_CAP,
        grace: NETWORK_SETTLE_GRACE,
        track_requests,
        track_errors,
        auto_dialog: state.auto_dialog,
    };
    let page_url = if track_requests || track_errors {
        match state.browser.as_ref() {
            Some(manager) => tokio::time::timeout(NETWORK_PAGE_URL_TIMEOUT, manager.get_url())
                .await
                .ok()
                .and_then(Result::ok),
            None => None,
        }
    } else {
        None
    };
    settle_network_events(tap, &allowed_sessions, page_url.as_deref(), rules).await
}

/// Test hook: run the settle step on a tap the real CDP tap machinery built, so
/// the client's loss flag and the settle verdict are tested together.
#[cfg(test)]
pub(crate) async fn settle_tap_for_test(
    mut tap: ObserveNetworkTap,
    allowed_sessions: HashSet<String>,
) -> bool {
    settle_network_events(
        &mut tap,
        &allowed_sessions,
        None,
        SettleRules {
            cap: NETWORK_SETTLE_CAP,
            grace: NETWORK_SETTLE_GRACE,
            track_requests: true,
            track_errors: true,
            auto_dialog: true,
        },
    )
    .await
    .settled
}

/// Scheme, host, and port of a page URL, when it has one worth comparing.
fn page_origin_of(page_url: Option<&str>) -> Option<OriginParts> {
    let url = url::Url::parse(page_url?).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| origin_parts(&url))
}

fn origin_parts(url: &url::Url) -> OriginParts {
    (
        url.scheme().to_string(),
        url.host_str().map(str::to_string),
        url.port_or_known_default(),
    )
}

/// A request URL an agent can read: no query, no fragment, no credentials, and
/// only a path when the request stays on the page's own origin. Any other scheme
/// keeps just its scheme name, because its payload can carry a whole document.
fn sanitize_url(raw: &str, page_origin: Option<&OriginParts>) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return "(unparsed)".to_string();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return cap_chars(&format!("{}:", url.scheme()), MAX_SETTLE_URL_CHARS);
    }
    let Some(host) = url.host_str() else {
        return cap_chars(&format!("{}:", url.scheme()), MAX_SETTLE_URL_CHARS);
    };
    // Matrix parameters carry data the same way a query does (`/p;a=1`), so the
    // path ends at the first semicolon.
    let path = url.path().split(';').next().unwrap_or_default();
    let same_origin = page_origin.is_some_and(|origin| *origin == origin_parts(&url));
    let rendered = if same_origin {
        path.to_string()
    } else {
        match url.port() {
            Some(port) => format!("{host}:{port}{path}"),
            None => format!("{host}{path}"),
        }
    };
    cap_chars(&rendered, MAX_SETTLE_URL_CHARS)
}

/// An HTTP method as a short, clean token: page code chooses the string, so a
/// bizarre method cannot carry text or grow the reply.
fn sanitize_method(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .take(MAX_SETTLE_METHOD_CHARS)
        .collect();
    if cleaned.is_empty() {
        "?".to_string()
    } else {
        cleaned
    }
}

/// URLs an agent can read, even inside free-form text such as an exception
/// message or a transport error. Every whitespace-delimited token is inspected
/// case-insensitively, so an uppercase scheme, a matrix parameter (`/p;a=1`), a
/// query, or a fragment cannot slip through. A token with no scheme is inspected
/// too: a root-relative `/api/x?token=1`, a bare `api.example.com/x?token=1`, and
/// a `localhost:3000/api?token=1` all lose everything past their path.
/// `allow_url_host` is false when the policy denies `network`: the token then
/// collapses to a placeholder, because even a host and path would leak.
fn redact_urls_in_text(
    text: &str,
    page_origin: Option<&OriginParts>,
    allow_url_host: bool,
) -> String {
    let mut output = String::with_capacity(text.len());
    let mut token_start: Option<usize> = None;
    for (index, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = token_start.take() {
                push_redacted_token(
                    &mut output,
                    &text[start..index],
                    page_origin,
                    allow_url_host,
                );
            }
            output.push(ch);
        } else if token_start.is_none() {
            token_start = Some(index);
        }
    }
    if let Some(start) = token_start {
        push_redacted_token(&mut output, &text[start..], page_origin, allow_url_host);
    }
    output
}

/// Rewrites one whitespace-delimited token when its core is a URL, keeping the
/// punctuation that wrapped it.
const MAX_KEY_VALUE_PREFIXES: usize = 4;

fn push_redacted_token(
    output: &mut String,
    token: &str,
    page_origin: Option<&OriginParts>,
    allow_url_host: bool,
) {
    let mut current = token;
    let mut trailing_stack: [&str; MAX_KEY_VALUE_PREFIXES] = [""; MAX_KEY_VALUE_PREFIXES];
    let mut depth = 0usize;

    // Iteratively peel a bounded number of `key=value` prefixes such as
    // `url=//host/path` or `src="https://host/path"` without recursing over
    // page-controlled text.
    loop {
        let (leading, core, trailing) = split_token_punctuation(current);
        if core.is_empty() {
            output.push_str(current);
            break;
        }
        if let Some((lhs, rhs)) = core.split_once('=') {
            if !lhs.is_empty()
                && lhs
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                let (_, rhs_core, _) = split_token_punctuation(rhs);
                if !rhs_core.is_empty() && looks_like_url(rhs_core) {
                    if depth >= MAX_KEY_VALUE_PREFIXES {
                        output.push_str(leading);
                        output.push_str(URL_REDACTION_PLACEHOLDER);
                        output.push_str(trailing);
                        break;
                    }
                    output.push_str(leading);
                    output.push_str(lhs);
                    output.push('=');
                    trailing_stack[depth] = trailing;
                    depth += 1;
                    current = rhs;
                    continue;
                }
            }
        }
        if !looks_like_url(core) {
            output.push_str(current);
            break;
        }
        output.push_str(leading);
        if allow_url_host {
            let sanitized = if has_url_scheme(core) {
                sanitize_url(core, page_origin)
            } else if core.starts_with("//") {
                sanitize_url(&format!("https:{core}"), None)
            } else if core.starts_with('/') {
                // A root-relative path keeps its own path and drops the query,
                // fragment, or matrix parameters that follow it.
                let origin = relative_url_origin();
                sanitize_url(
                    &format!("https://{}{core}", RELATIVE_URL_HOST),
                    Some(&origin),
                )
            } else if looks_like_host_path(core) {
                let valid_authority = core
                    .split_once('/')
                    .is_some_and(|(authority, _)| valid_scheme_less_authority(authority));
                if valid_authority {
                    sanitize_url(&format!("https://{core}"), None)
                } else {
                    URL_REDACTION_PLACEHOLDER.to_string()
                }
            } else {
                sanitize_url(core, page_origin)
            };
            if sanitized == "(unparsed)" {
                output.push_str(URL_REDACTION_PLACEHOLDER);
            } else {
                output.push_str(&sanitized);
            }
        } else {
            output.push_str(URL_REDACTION_PLACEHOLDER);
        }
        output.push_str(trailing);
        break;
    }

    for trailing in trailing_stack[..depth].iter().rev() {
        output.push_str(trailing);
    }
}

/// Splits the punctuation a token carries around its core, such as the quotes of
/// `"https://x/y"` or the period that ends a sentence.
fn split_token_punctuation(token: &str) -> (&str, &str, &str) {
    let leading_end = token
        .char_indices()
        .find(|(_, ch)| !LEADING_PUNCTUATION.contains(ch))
        .map(|(index, _)| index)
        .unwrap_or(token.len());
    let rest = &token[leading_end..];
    let core_end = rest
        .char_indices()
        .rev()
        .find(|(_, ch)| !TRAILING_PUNCTUATION.contains(ch))
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(0);
    (&token[..leading_end], &rest[..core_end], &rest[core_end..])
}

/// Whether a token's core names a URL or carries `user:pass@host` credentials.
fn looks_like_url(core: &str) -> bool {
    if core.contains("//") && core.len() > 2 {
        return true;
    }
    let lower = core.to_ascii_lowercase();
    if URL_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    if lower.contains("://") {
        return true;
    }
    // `/api/x?token=...`: a root-relative path only carries something a URL
    // sanitizer must strip when it has a query, a fragment, or matrix parameters.
    // A bare `/usr/bin/foo` in an error message stays untouched.
    if core.starts_with('/') && core.len() > 1 && has_url_payload(core) {
        return true;
    }
    // `api.example.com/x?token=...` or `localhost:3000/api?token=...`: an
    // authority and a path, with no scheme.
    if looks_like_host_path(core) {
        return true;
    }
    // `user:pass@host`: a colon in the userinfo half and a host after it.
    match core.split_once('@') {
        Some((userinfo, host)) => {
            userinfo.contains(':') && !userinfo.contains('/') && !host.is_empty()
        }
        None => false,
    }
}

/// Whether a token is a scheme-less `host/path` URL such as
/// `api.example.com/x?token=1` or `localhost:3000/api?token=1`: an authority a
/// browser could dial and a path after it. A token with no `/`, such as
/// `foo.bar`, is not one.
fn looks_like_host_path(core: &str) -> bool {
    let Some((authority, _path)) = core.split_once('/') else {
        return false;
    };
    if valid_scheme_less_authority(authority) {
        return true;
    }
    // A recognizable host with a malformed port (such as `host:+8080/x?q=1` or
    // `host:99999/x?q=1`) or a host-like authority carrying a query/fragment
    // must still be redacted instead of passing through verbatim.
    if let Some((host, _port)) = authority.rsplit_once(':') {
        if valid_host(host, true) && has_url_payload(core) {
            return true;
        }
    }
    has_url_payload(core) && authority_is_hostish(authority)
}

/// Whether the part of a scheme-less URL before its first `/` is an authority a
/// browser could use: a dotted hostname, or a single-label hostname that came
/// with a port, plus an optional port within `1..=65535`.
fn valid_scheme_less_authority(authority: &str) -> bool {
    match authority.rsplit_once(':') {
        Some((host, port)) => valid_port(port) && valid_host(host, true),
        None => valid_host(authority, false),
    }
}

/// A port a browser accepts: one to five decimal digits within `1..=65535`.
fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

/// A hostname whose labels are valid ASCII hostname labels. A single label only
/// counts when `allow_single` and an authority carried a port, so a bare
/// `word/path` in prose is not read as a URL; a dotted hostname also needs a
/// letter TLD.
fn valid_host(host: &str, allow_single: bool) -> bool {
    fn valid_label(label: &str) -> bool {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    }
    if !host.contains('.') {
        return allow_single && valid_label(host);
    }
    let mut labels = host.split('.');
    let Some(tld) = labels.next_back() else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    labels.all(valid_label)
}

/// Whether an authority is built from hostname and port characters at all, so a
/// port the browser would reject still cannot let a query through.
fn authority_is_hostish(authority: &str) -> bool {
    !authority.is_empty()
        && (authority.contains('.') || authority.contains(':'))
        && authority.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'-' | b':' | b'_' | b'@' | b'[' | b']')
        })
}

/// Whether a token names its own scheme at the start, so `://` inside a query
/// string cannot make a relative or scheme-less URL look like an absolute one.
fn has_url_scheme(core: &str) -> bool {
    let lower = core.to_ascii_lowercase();
    if URL_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    let Some((scheme, _)) = core.split_once("://") else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Whether a token carries a query, a fragment, or matrix parameters.
fn has_url_payload(core: &str) -> bool {
    core.contains('?') || core.contains('#') || core.contains(';')
}

/// Bounds `text` to `max` characters on a UTF-8 boundary.
fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut capped: String = text.chars().take(max.saturating_sub(3)).collect();
    capped.push_str("...");
    capped
}

/// The first line of an uncaught exception's description, falling back to its
/// text, with URLs redacted and bounded so a stack trace cannot fill the reply.
fn page_error_message(
    params: &Value,
    page_origin: Option<&OriginParts>,
    allow_url_host: bool,
) -> Option<String> {
    let details = params.get("exceptionDetails")?;
    let description = details
        .get("exception")
        .and_then(|exception| exception.get("description"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .or_else(|| details.get("text").and_then(Value::as_str))?;
    let redacted = redact_urls_in_text(description, page_origin, allow_url_host);
    let first = redacted
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(cap_chars(first, MAX_PAGE_ERROR_CHARS))
}

/// The snapshot command that continues the session's delta series.
fn observation_command(state: &DaemonState, framed: bool) -> Value {
    let baseline = active_session_key(state).and_then(|key| state.delta_baseline_options(&key));
    baseline_snapshot_command(baseline.as_deref(), framed)
}

/// The page session key `snapshot_response` records revisions under.
fn active_session_key(state: &DaemonState) -> Option<String> {
    #[cfg(test)]
    if let Some(key) = state.session_key_override.as_deref() {
        return Some(key.to_string());
    }
    if state.protocol() == Some(super::command_spec::Protocol::Bidi) {
        return state
            .bidi
            .as_ref()
            .map(|ff| ff.active_tab().to_string())
            .filter(|tab| !tab.is_empty());
    }
    if state.browser.is_none() {
        return state
            .webdriver
            .as_ref()
            .and_then(|webdriver| webdriver.session_key().ok());
    }
    state
        .browser
        .as_ref()
        .and_then(|manager| manager.active_session_id().ok())
        .map(str::to_string)
}

/// Rebuilds the snapshot command from the stored option set. A different set
/// would force a full snapshot instead of a delta against the same baseline.
/// A frame-scoped observation always asks for a full tree because the baseline
/// key does not record frames.
fn baseline_snapshot_command(baseline: Option<&str>, framed: bool) -> Value {
    let mut cmd = Map::new();
    let stored = baseline
        .and_then(|options| serde_json::from_str::<Value>(options).ok())
        .filter(Value::is_object);
    match stored {
        Some(stored) => {
            // A tab-level CSS selector belongs to the parent document and must
            // not be replayed inside a selected child frame.
            if !framed {
                if let Some(selector) = stored.get("selector").and_then(Value::as_str) {
                    cmd.insert("selector".to_string(), json!(selector));
                }
            }
            for flag in ["interactive", "compact", "cursor", "urls"] {
                if stored.get(flag).and_then(Value::as_bool) == Some(true) {
                    cmd.insert(flag.to_string(), json!(true));
                }
            }
            if let Some(depth) = stored.get("depth").and_then(Value::as_u64) {
                cmd.insert("maxDepth".to_string(), json!(depth));
            }
        }
        // A page the agent has not seen yet is most useful as interactive entries.
        None => {
            cmd.insert("interactive".to_string(), json!(true));
        }
    }
    cmd.insert("action".to_string(), json!("snapshot"));
    // A frame tree must not replace the tab's revision baseline, whose key
    // ignores frames (O8b), so a frame-scoped observation is one plain full
    // snapshot that moves no revision.
    cmd.insert("delta".to_string(), json!(!framed));
    Value::Object(cmd)
}

/// `resp["data"]` as an object, created when the reply carried none.
fn data_slot(resp: &mut Value) -> &mut Map<String, Value> {
    if !resp.get("data").is_some_and(Value::is_object) {
        resp["data"] = json!({});
    }
    resp["data"]
        .as_object_mut()
        .expect("data was just replaced with an object")
}

#[cfg(test)]
mod tests;
