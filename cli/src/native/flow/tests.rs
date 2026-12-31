use super::page::*;
use super::*;

mod dispatch;
mod host_policy;
mod linking;
mod outcomes;
mod parameters;
mod privacy;
mod recorded_writes;
mod recording;
mod replaying;
mod responses;
mod secret_clipboard;
mod secret_keys;
mod secret_redaction;
mod sessions;
mod storage;
mod transport;
mod write_policy;

pub(super) fn build_flow_value(input: SaveInput<'_>) -> Result<(Value, Value), String> {
    build_flow(input).map(|(f, r)| (serde_json::to_value(&f).unwrap(), r))
}

pub(super) fn entry(id: &str, url: &str, rtype: &str, mime: &str, body: &str) -> HarEntry {
    HarEntry {
        request_id: id.to_string(),
        wall_time: 0.0,
        method: "GET".to_string(),
        url: url.to_string(),
        request_headers: vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Cookie".to_string(), "session=secret".to_string()),
            ("X-CSRF-Token".to_string(), "abc".to_string()),
        ],
        post_data: None,
        request_body_size: 0,
        resource_type: rtype.to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        error: None,
        http_version: "HTTP/2.0".to_string(),
        response_headers: Vec::new(),
        mime_type: mime.to_string(),
        redirect_url: String::new(),
        response_body_size: body.len() as i64,
        cdp_timing: None,
        loading_finished_timestamp: None,
        response_started_timestamp: None,
        response_completed_timestamp: None,
        response_body: Some(body.to_string()),
        response_body_base64: false,
        remote_addr: None,
    }
}

fn recorder() -> FlowRecorder {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.tag_now("doc");
    r.tag_now("api");
    r.tag_now("ga");
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "@e4" }),
        None,
        None,
    );
    r
}

fn expect_of(v: Value) -> Expect {
    serde_json::from_value(v).unwrap()
}

pub(super) fn prepared(id: &str) -> PreparedRequest {
    PreparedRequest {
        id: id.to_string(),
        step: 1,
        method: "GET".to_string(),
        url: "https://api.site.example/m?film=Film".to_string(),
        headers: vec![
            ("User-Agent".to_string(), "x".to_string()),
            ("sec-ch-ua".to_string(), "x".to_string()),
            ("country".to_string(), "AR".to_string()),
        ],
        body: None,
        expect: expect_of(json!({ "signature": signature(&json!({ "data": [{ "id": 1 }] })) })),
        write: false,
        parts: None,
        repeated_headers: Vec::new(),
    }
}

fn attempt(id: &str, tier: Tier, outcome: Result<(u16, String), Failure>) -> TierResult {
    tier_result(&prepared(id), tier, Instant::now(), outcome)
}

fn flow_of_entries(
    r: &FlowRecorder,
    entries: &[HarEntry],
    output: Option<&str>,
) -> Result<(Value, Value), String> {
    build_flow_value(SaveInput {
        name: "t",
        recorder: r,
        commands: &r.commands,
        description: None,
        entries,
        params: &[],
        output,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
}

fn recorded(steps: &[(&str, bool)]) -> FlowRecorder {
    let mut r = FlowRecorder::default();
    r.begin_capture(Some("https://www.example.com.ar/".to_string()));
    for (action, ok) in steps {
        let seq = r
            .begin_command(
                action,
                &json!({ "action": action, "url": "https://a.test/" }),
                None,
                None,
            )
            .unwrap();
        r.finish_command(seq, *ok, Some("https://a.test/".to_string()));
    }
    r
}

/// Whether a request carrying `body` would be kept if the recording were
/// saved now: a request the recorder knows to carry a secret is dropped.
fn survives_save(r: &mut FlowRecorder, body: &str) -> bool {
    r.begin_command(
        "click",
        &json!({ "action": "click", "selector": "#send" }),
        None,
        None,
    );
    r.tag_now("probe");
    let mut probe = entry(
        "probe",
        "https://api.example.com.ar/send",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    probe.method = "POST".to_string();
    probe.post_data = Some(body.to_string());
    build_flow(SaveInput {
        name: "probe",
        recorder: r,
        commands: &r.commands,
        description: None,
        entries: &[probe],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .is_ok()
}

fn assert_withheld(r: &mut FlowRecorder, secret: &str) {
    assert!(
        !survives_save(r, &format!(r#"{{"v":"{}"}}"#, secret)),
        "a request carrying {secret:?} was kept"
    );
}

pub(super) fn traits(input_type: &str, autocomplete: &str, hint: &str) -> FieldTraits {
    FieldTraits {
        input_type: input_type.to_string(),
        autocomplete: autocomplete.to_string(),
        hint: hint.to_string(),
    }
}

fn replayed(url: &str) -> HarEntry {
    let mut e = entry("r", url, "Fetch", "application/json", r#"{"items":[]}"#);
    e.status = Some(200);
    e
}

fn write_ids(flow: &Flow) -> Vec<String> {
    flow.run_writes().iter().map(|w| w.id.clone()).collect()
}

fn flow_with_request(tier: Option<&str>, write: bool) -> Flow {
    flow_of(json!({
        "output": "s1r1",
        "steps": [{ "command": {}, "requests": [{
            "id": "s1r1", "method": if write { "POST" } else { "GET" },
            "url": "https://a.test/x", "tier": tier
        }] }]
    }))
}

fn result(
    tier: Tier,
    ok: bool,
    status: Option<u16>,
    drift: bool,
    kind: Option<Stop>,
) -> TierResult {
    TierResult {
        id: "s1r1".to_string(),
        step: 1,
        ok,
        status,
        reason: None,
        body: None,
        ms: 0,
        drift,
        shape_changed: false,
        empty: false,
        tier,
        stop: kind,
        soft_stop: None,
        transport: false,
        skipped: false,
        retry_after: None,
    }
}

fn run_flow(rows: Value) -> (Flow, Vec<PreparedRequest>) {
    let flow = flow_of(json!({
        "output": rows["output"],
        "writes": rows["writes"],
        "steps": rows["steps"],
    }));
    let requests = prepare(&flow, &[]).unwrap();
    (flow, requests)
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

const OK_JSON: &str = r#"{"ok":true}"#;

fn ok_expect() -> Value {
    json!({ "signature": signature(&json!({ "ok": true })) })
}

fn attempt_result(
    tier: Tier,
    status: Option<u16>,
    reason: &str,
    drift: bool,
    stop: Option<Stop>,
    retry_after: Option<&str>,
) -> TierResult {
    TierResult {
        reason: Some(reason.to_string()),
        retry_after: retry_after.map(String::from),
        ..result(tier, false, status, drift, stop)
    }
}

fn signed_request(id: &str) -> PreparedRequest {
    let mut req = prepared(id);
    req.headers
        .push(("X-Ts".to_string(), "1730000000".to_string()));
    req
}

fn denied_attempt(req: &PreparedRequest, tier: Tier, status: u16) -> TierResult {
    tier_result(req, tier, Instant::now(), Ok((status, "{}".to_string())))
}

/// A browser that answers each replayed command from a script and
/// reports a fixed capture.
struct ScriptBrowser {
    tab: Option<String>,
    replies: Vec<Value>,
    entries: Vec<HarEntry>,
    ran: Vec<Value>,
    page: Result<Value, String>,
    /// A request that never finishes, started by every command.
    poll_each_run: Option<String>,
    /// How long a command, or the in-page eval, takes to answer.
    delay: Duration,
    /// Whether reading the tab's URL never returns in time.
    tab_hangs: bool,
    /// Stalled HTTP preflight lookup (`"cookies"` or `"routes"`).
    preflight_hangs: Option<&'static str>,
    /// Last script passed to `eval`.
    last_eval: Option<String>,
    /// Why the browser cannot start, if it cannot.
    launch_error: Option<String>,
    /// The kind of session open, as the run can read it.
    kind: SessionKind,
    /// Whether this run launched the browser.
    started_here: bool,
    /// Whether asking for a browser starts one, the way a cold run's
    /// replay does: the session becomes a CDP session this run launched.
    launches: bool,
    /// A session route's answer for every request.
    route: Option<RoutedResponse>,
    /// The configured way a launch would supply a session.
    identity: Option<&'static str>,
}

impl ScriptBrowser {
    fn new(replies: Vec<Value>, entries: Vec<HarEntry>) -> ScriptBrowser {
        ScriptBrowser {
            tab: Some("https://a.test/".to_string()),
            replies,
            entries,
            ran: Vec::new(),
            page: Err("no page".to_string()),
            poll_each_run: None,
            delay: Duration::ZERO,
            tab_hangs: false,
            preflight_hangs: None,
            last_eval: None,
            launch_error: None,
            kind: SessionKind::Cdp,
            started_here: false,
            launches: false,
            route: None,
            identity: None,
        }
    }

    fn launched(mut self) -> ScriptBrowser {
        self.started_here = true;
        self
    }

    /// The browser a run launches on a fallback to the replay: asking for
    /// one starts a CDP session this run owns.
    fn launching(mut self) -> ScriptBrowser {
        self.launches = true;
        self
    }

    fn cold(mut self) -> ScriptBrowser {
        self.kind = SessionKind::None;
        self
    }

    fn non_cdp(mut self) -> ScriptBrowser {
        self.kind = SessionKind::Other;
        self
    }

    fn routed(mut self, route: RoutedResponse) -> ScriptBrowser {
        self.route = Some(route);
        self
    }

    fn with_identity(mut self, identity: &'static str) -> ScriptBrowser {
        self.identity = Some(identity);
        self
    }

    fn failing_launch(mut self, reason: &str) -> ScriptBrowser {
        self.launch_error = Some(reason.to_string());
        self
    }

    fn hanging_tab(mut self) -> ScriptBrowser {
        self.tab_hangs = true;
        self
    }

    fn slow(mut self, delay: Duration) -> ScriptBrowser {
        self.delay = delay;
        self
    }

    fn polling(mut self, url: &str) -> ScriptBrowser {
        self.poll_each_run = Some(url.to_string());
        self
    }

    fn answering_in_page(mut self, page: Value) -> ScriptBrowser {
        self.page = Ok(page);
        self
    }
}

#[async_trait::async_trait]
impl Browser for ScriptBrowser {
    async fn cookie_header(&mut self, _: &str) -> Option<String> {
        if self.preflight_hangs == Some("cookies") {
            std::future::pending::<()>().await;
        }
        None
    }
    async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
        if self.preflight_hangs == Some("routes") {
            std::future::pending::<()>().await;
        }
        self.route.take()
    }
    async fn tab_url(&mut self) -> Option<String> {
        if self.tab_hangs {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        self.tab.clone()
    }
    async fn eval(&mut self, script: &str) -> Result<Value, String> {
        self.last_eval = Some(script.to_string());
        tokio::time::sleep(self.delay).await;
        self.page.clone()
    }
    async fn ensure_browser(&mut self) -> Result<(), String> {
        if let Some(reason) = self.launch_error.clone() {
            return Err(reason);
        }
        if self.launches {
            self.kind = SessionKind::Cdp;
            self.started_here = true;
        }
        Ok(())
    }
    async fn begin_capture(&mut self) -> Result<usize, String> {
        Ok(0)
    }
    async fn run(&mut self, cmd: &Value) -> Value {
        tokio::time::sleep(self.delay).await;
        let reply = self
            .replies
            .get(self.ran.len())
            .cloned()
            .unwrap_or_else(|| json!({ "success": true }));
        self.ran.push(cmd.clone());
        if let Some(url) = &self.poll_each_run {
            self.entries.push(entry("p", url, "Fetch", "", ""));
        }
        reply
    }
    async fn captured_since(&mut self, _: usize) -> Vec<HarEntry> {
        self.entries.clone()
    }
    async fn end_capture(&mut self) {}
    fn write_approved(&self, _: &Write) -> Result<(), String> {
        Ok(())
    }
    fn protocol(&self) -> Option<crate::native::command_spec::Protocol> {
        None
    }
    fn session_kind(&self) -> SessionKind {
        self.kind
    }
    fn launch_identity(&self) -> Option<&'static str> {
        self.identity
    }
    fn launched_by_run(&self) -> bool {
        self.started_here
    }
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(3600)
}

fn finished(mut e: HarEntry) -> HarEntry {
    e.loading_finished_timestamp = Some(1.0);
    e
}

fn posted(body: Option<&str>, status: i64) -> HarEntry {
    let mut e = finished(entry(
        "w",
        "https://a.test/cart",
        "Fetch",
        "application/json",
        body.unwrap_or(""),
    ));
    e.method = "POST".to_string();
    e.post_data = Some("{}".to_string());
    e.status = Some(status);
    e.response_body = body.map(String::from);
    e
}

fn click_flow() -> Flow {
    flow_of(json!({ "steps": [
            { "command": { "action": "click", "selector": "#a" } },
            { "command": { "action": "click", "selector": "#b" } }
        ] }))
}

fn soon(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}
