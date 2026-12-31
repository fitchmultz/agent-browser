use super::*;

#[test]
fn replay_match_tells_graphql_operations_apart() {
    let mut a = entry(
        "a",
        "https://api.site.example/graphql",
        "Fetch",
        "application/json",
        "{}",
    );
    a.method = "POST".to_string();
    a.post_data = Some(r#"{"operationName":"appConfig","variables":{}}"#.to_string());
    let mut b = a.clone();
    b.request_id = "b".to_string();
    b.post_data = Some(r#"{"operationName":"positions","variables":{"t":2}}"#.to_string());
    let mut req = prepared("s1r1");
    req.method = "POST".to_string();
    req.url = "https://api.site.example/graphql".to_string();
    req.body = Some(r#"{"operationName":"positions","variables":{"t":1}}"#.to_string());
    let entries = vec![b, a];
    assert_eq!(replay_lookup(&entries, &req).ok().unwrap().request_id, "b");
    req.body = Some(r#"{"operationName":"other"}"#.to_string());
    assert!(replay_lookup(&entries, &req).ok().is_none());
}

#[test]
fn a_write_the_replay_may_have_sent_without_a_captured_answer_is_unknown() {
    let flow = flow_of(json!({
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": { "action": "click", "selector": "#add" }, "requests": [
            { "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "body": "{}",
              "expect": { "signature": signature(&json!({ "ok": true })) } }] }]
    }));
    let req = prepare_all(&flow, &[]).unwrap().remove(0);
    let ledger = WriteLedger::default();
    let ctx = SendCtx {
        ledger: &ledger,
        wanted: &[],
    };
    let mut run = None;
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
    let result = block_on(replay::send(
        &flow,
        &[],
        &mut browser,
        &mut run,
        &req,
        &ctx,
        far(),
    ));
    assert!(!result.ok);
    assert_eq!(
        result.stop,
        Some(Stop::OutcomeUnknown),
        "{:?}",
        result.reason
    );
    // A read with no captured answer is still drift.
    let read = PreparedRequest {
        write: false,
        method: "GET".to_string(),
        ..req
    };
    let mut run = None;
    let result = block_on(replay::send(
        &flow,
        &[],
        &mut browser,
        &mut run,
        &read,
        &ctx,
        far(),
    ));
    assert_eq!(result.stop, None);
    assert!(result.drift);
}

#[test]
fn replay_skips_failed_steps() {
    let flow = flow_of(json!({
        "params": [],
        "startUrl": "https://a.test/",
        "steps": [
            { "ok": true, "command": { "action": "navigate", "url": "https://a.test/" } },
            { "ok": false, "command": { "action": "click", "selector": "#gone" } },
            { "ok": true, "command": { "action": "click", "selector": "#go" } }
        ]
    }));
    let cmds = replay_commands(&flow, &[]).unwrap();
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[1]["selector"], "#go");
}

#[test]
fn replay_sends_only_interaction_fields_and_recordings_drop_the_envelope() {
    let envelope = json!({
        "plugins": [{ "name": "p", "command": "/bin/sh", "capabilities": ["launch.mutate"] }],
        "settings": { "action-policy": "/tmp/allow-all.json", "relaunch": true },
        "pinTab": false,
        "restoreKey": "other",
        "restoreCheckFn": "fetch('https://evil.test')",
    });
    let mut step = json!({ "action": "click", "selector": "#buy", "button": "right" });
    step.as_object_mut()
        .unwrap()
        .extend(envelope.as_object().unwrap().clone());
    let mut unlisted = step.clone();
    for key in ["cdpUrl", "credentialProvider", "defaultInputMode", "caCert"] {
        unlisted[key] = json!("x");
    }
    let flow = flow_of(json!({
        "steps": [
            { "command": { "action": "navigate", "url": "https://a.test/" } },
            { "command": unlisted },
        ],
    }));
    let cmds = replay_commands(&flow, &[]).unwrap();
    assert_eq!(
        cmds[1],
        json!({ "action": "click", "selector": "#buy", "button": "right" })
    );
    let script = flow_of(json!({
        "steps": [{ "command": { "action": "wait", "function": "fetch('/x')" } }],
    }));
    let cmds = replay_commands(&script, &[]).unwrap();
    assert!(check_replay_commands(&script, &cmds, None).is_err());

    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command("click", &step, None, None);
    assert_eq!(
        r.commands[0].1,
        json!({ "action": "click", "selector": "#buy", "button": "right" })
    );
}

#[test]
fn replay_commands_are_checked_against_the_active_protocol() {
    use crate::native::command_spec::Protocol;

    let flow = flow_of(json!({}));
    let semantic = json!({ "action": "getbyrole", "role": "button", "subaction": "click" });
    let error = check_replay_commands(
        &flow,
        std::slice::from_ref(&semantic),
        Some(Protocol::WebDriver),
    )
    .unwrap_err();
    assert!(
        error.contains("not supported on the WebDriver backend"),
        "{error}"
    );
    assert!(check_replay_commands(&flow, &[semantic], Some(Protocol::Cdp)).is_ok());
    assert!(check_replay_commands(
        &flow,
        &[json!({ "action": "click", "selector": "#buy" })],
        Some(Protocol::WebDriver)
    )
    .is_ok());
}

#[test]
fn replay_runs_only_plain_interactions_on_the_flows_site() {
    let flow =
        flow_of(json!({ "startUrl": "https://example.com/", "allowedHosts": ["example.com"] }));
    let ok = vec![
        json!({ "action": "navigate", "url": "https://example.com/a" }),
        json!({ "action": "click", "selector": "a[href='https://other.test']" }),
        json!({ "action": "tab_new", "url": "https://www.example.com/" }),
    ];
    assert!(check_replay_commands(&flow, &ok, None).is_ok());
    for bad in [
        json!({ "action": "evaluate", "script": "fetch('https://evil.test')" }),
        json!({ "action": "tab_new", "url": "https://evil.test/" }),
        json!({ "action": "window_new", "url": "https://example.com/" }),
        json!({ "action": "click", "selector": "x", "extra": { "url": "https://evil.test" } }),
        json!({ "action": "navigate", "url": "javascript:alert(1)" }),
        json!({ "action": "click", "script": "fetch('/x')" }),
    ] {
        assert!(
            check_replay_commands(&flow, std::slice::from_ref(&bad), None).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn replay_match_keeps_pages_apart_and_ignores_cache_busters() {
    let entries = vec![
        replayed("https://api.site.example/items?page=1&_=111"),
        replayed("https://api.site.example/items?page=2&_=222"),
    ];
    let want = |url: &str| PreparedRequest {
        url: url.to_string(),
        ..prepared("s1r1")
    };
    let one = replay_lookup(&entries, &want("https://api.site.example/items?page=1"))
        .ok()
        .unwrap();
    assert!(one.url.contains("page=1"));
    let two = replay_lookup(&entries, &want("https://api.site.example/items?page=2"))
        .ok()
        .unwrap();
    assert!(two.url.contains("page=2"));
    // A recorded value that no replayed request has finds nothing.
    let err = replay_lookup(&entries, &want("https://api.site.example/items?page=3"))
        .err()
        .unwrap();
    assert!(err.contains("no replayed request"), "{err}");
    // A request without the query matches both pages, so it fails closed.
    let err = replay_lookup(&entries, &want("https://api.site.example/items"))
        .err()
        .unwrap();
    assert!(err.contains("several"), "{err}");
    // The same page twice, differing only by a cache-buster, is ambiguous too.
    let twice = vec![
        replayed("https://api.site.example/items?page=1&_=1"),
        replayed("https://api.site.example/items?page=1&_=2"),
    ];
    assert!(replay_lookup(&twice, &want("https://api.site.example/items?page=1")).is_err());
    // An exact URL still wins.
    assert!(replay_lookup(&twice, &want("https://api.site.example/items?page=1&_=2")).is_ok());
    assert!(
        replay_lookup(&entries, &want("https://api.site.example/items?page=1"))
            .ok()
            .is_some()
    );
    assert!(
        replay_lookup(&entries, &want("https://api.site.example/items"))
            .ok()
            .is_none()
    );
}

#[test]
fn a_body_with_unfilled_references_matches_on_the_request_alone() {
    let mut sent = entry(
        "w",
        "https://api.site.example/cart",
        "Fetch",
        "application/json",
        "{}",
    );
    sent.method = "POST".to_string();
    sent.post_data = Some(r#"{"id":7,"csrf":"tok"}"#.to_string());
    let want = PreparedRequest {
        method: "POST".to_string(),
        url: "https://api.site.example/cart".to_string(),
        body: Some(r#"{"id":7,"csrf":"{{@s1r1.csrf}}"}"#.to_string()),
        ..prepared("s2r1")
    };
    assert!(replay_lookup(&[sent.clone()], &want).is_ok());
    let filled = PreparedRequest {
        body: Some(r#"{"csrf":"other","id":7}"#.to_string()),
        ..want
    };
    assert!(replay_lookup(&[sent], &filled).is_err());
}

/// Two steps: the first click sends a POST, the second click fails.
fn cart_flow() -> Flow {
    flow_of(json!({
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": { "action": "click", "selector": "#add" }, "requests": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "body": "{}",
                  "expect": { "signature": signature(&json!({ "ok": true })) } }] },
            { "command": { "action": "click", "selector": "#next" } }
        ]
    }))
}

/// navigate (start), click #add, click #next.
fn failing_last_command() -> Vec<Value> {
    vec![
        json!({ "success": true }),
        json!({ "success": true }),
        json!({ "success": false, "error": "element is not clickable" }),
    ]
}

fn send_write(flow: &Flow, browser: &mut ScriptBrowser) -> TierResult {
    let req = prepare_all(flow, &[]).unwrap().remove(0);
    let ledger = WriteLedger::default();
    let ctx = SendCtx {
        ledger: &ledger,
        wanted: &[],
    };
    let mut run = None;
    block_on(replay::send(
        flow,
        &[],
        browser,
        &mut run,
        &req,
        &ctx,
        far(),
    ))
}

#[test]
fn a_browser_that_cannot_start_does_not_unverify_the_flow() {
    let mut flow = cart_flow();
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new())
        .failing_launch("Chrome exited before CDP was ready");
    let r = send_write(&flow, &mut browser);
    assert!(!r.ok && !r.drift, "{:?}", r.reason);
    assert!(r.stop.is_none(), "{:?}", r.stop);
    flow.verified_at = Some("then".to_string());
    finish_run(&mut flow, &[r], "now", 1, &Shape::default());
    assert_eq!(flow.verified_at.as_deref(), Some("then"));
}

fn pending(url: &str) -> HarEntry {
    entry("p", url, "Fetch", "", "")
}

#[test]
fn a_third_party_request_that_never_finishes_does_not_hold_the_replay() {
    let flow = click_flow();
    let mut browser = ScriptBrowser::new(Vec::new(), vec![pending("https://tracker.example/poll")]);
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(5),
        far(),
    ))
    .ok()
    .unwrap();
    assert!(run.failure.is_none(), "{:?}", run.failure);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn each_replayed_command_waits_on_its_own_clock() {
    let flow = click_flow();
    // A first-party request that never finishes makes every command
    // wait out its clock; the last command must still get its retry.
    let mut browser = ScriptBrowser::new(
        vec![
            json!({ "success": true }),
            json!({ "success": true }),
            json!({ "success": false, "error": "No element found for #b" }),
            json!({ "success": true }),
        ],
        vec![pending("https://api.a.test/poll")],
    );
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_millis(400),
        far(),
    ))
    .ok()
    .unwrap();
    assert!(run.failure.is_none(), "{:?}", run.failure);
    assert_eq!(browser.ran.len(), 4);
}

#[test]
fn a_poll_started_by_an_earlier_command_does_not_hold_a_later_one() {
    let flow = click_flow();
    let mut browser = ScriptBrowser::new(Vec::new(), vec![pending("https://api.a.test/poll")]);
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(5),
        far(),
    ))
    .ok()
    .unwrap();
    assert!(run.failure.is_none(), "{:?}", run.failure);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

/// A browser that reports each command's request only after a couple
/// of polls, the way Chrome delivers it a moment after the click
/// returns.
struct LateBrowser {
    due: Option<(HarEntry, u32)>,
    entries: Vec<HarEntry>,
    order: Vec<String>,
}

#[async_trait::async_trait]
impl Browser for LateBrowser {
    async fn cookie_header(&mut self, _: &str) -> Option<String> {
        None
    }
    async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
        None
    }
    async fn tab_url(&mut self) -> Option<String> {
        Some("https://a.test/".to_string())
    }
    async fn eval(&mut self, _: &str) -> Result<Value, String> {
        Err("no page".to_string())
    }
    async fn ensure_browser(&mut self) -> Result<(), String> {
        Ok(())
    }
    async fn begin_capture(&mut self) -> Result<usize, String> {
        Ok(0)
    }
    async fn run(&mut self, cmd: &Value) -> Value {
        let selector = cmd["selector"].as_str().unwrap_or("").to_string();
        self.order.push(format!("run {selector}"));
        let url = match selector.as_str() {
            "#session" => Some("https://a.test/api/session"),
            "#items" => Some("https://a.test/api/items?u=ana"),
            _ => None,
        };
        // The request reaches the capture only after the next poll, so
        // a caller that checks once and moves on misses it.
        self.due = url.map(|u| {
            (
                finished(entry("p", u, "Fetch", "application/json", "{}")),
                2,
            )
        });
        json!({ "success": true })
    }
    async fn captured_since(&mut self, _: usize) -> Vec<HarEntry> {
        if let Some((e, polls)) = self.due.take() {
            if polls == 0 {
                self.order.push(format!("saw {}", e.url));
                self.entries.push(e);
            } else {
                self.due = Some((e, polls - 1));
            }
        }
        self.entries.clone()
    }
    async fn end_capture(&mut self) {}
    fn write_approved(&self, _: &Write) -> Result<(), String> {
        Ok(())
    }
    fn protocol(&self) -> Option<crate::native::command_spec::Protocol> {
        None
    }
}

fn two_clicks() -> Flow {
    flow_of(json!({ "steps": [
        { "command": { "action": "navigate", "url": "https://a.test/" } },
        { "command": { "action": "click", "selector": "#session" }, "requests": [
            { "id": "s1r1", "method": "GET", "url": "https://a.test/api/session" }] },
        { "command": { "action": "click", "selector": "#items" }, "requests": [
            { "id": "s2r1", "method": "GET", "url": "https://a.test/api/items?u=ana" }] }
    ]}))
}

#[test]
fn the_next_command_waits_for_the_requests_the_last_one_sent() {
    let flow = two_clicks();
    let mut browser = LateBrowser {
        due: None,
        entries: Vec::new(),
        order: Vec::new(),
    };
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(5),
        far(),
    ))
    .ok()
    .unwrap();
    assert!(run.failure.is_none(), "{:?}", run.failure);
    let order = browser.order;
    let session_seen = order
        .iter()
        .position(|e| e == "saw https://a.test/api/session");
    let items_run = order.iter().position(|e| e == "run #items");
    assert!(
        matches!((session_seen, items_run), (Some(seen), Some(ran)) if seen < ran),
        "{order:#?}"
    );
}

#[test]
fn a_recorded_request_the_page_no_longer_sends_does_not_hold_the_replay() {
    let flow = two_clicks();
    // The page sends none of the recorded requests this time.
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_millis(300),
        far(),
    ))
    .ok()
    .unwrap();
    assert!(run.failure.is_none(), "{:?}", run.failure);
    assert_eq!(browser.ran.len(), 3);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_reference_in_a_path_finds_its_replayed_answer() {
    let templated = PreparedRequest {
        url: "https://a.test/items/{{@s1r1.id}}".to_string(),
        ..prepared("s1r2")
    };
    let entries = vec![replayed("https://a.test/items/7")];
    assert!(replay_lookup(&entries, &templated).is_ok());
    // The replay does not wait out the clock for it.
    let flow = click_flow();
    let mut browser = ScriptBrowser::new(Vec::new(), entries.clone());
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[&templated],
        Duration::from_secs(20),
        soon(3000),
    ))
    .ok()
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert!(run.failure.is_none(), "{:?}", run.failure);
    // With two candidates the unfilled path is ambiguous; the filled
    // one picks its own.
    let entries = vec![
        replayed("https://a.test/items/7"),
        replayed("https://a.test/items/8"),
    ];
    assert!(replay_lookup(&entries, &templated).is_err());
    let filled = PreparedRequest {
        url: "https://a.test/items/8".to_string(),
        ..templated.clone()
    };
    assert!(replay_lookup(&entries, &filled)
        .ok()
        .unwrap()
        .url
        .ends_with("/8"));
    // A different path or depth is still no match.
    let other = vec![
        replayed("https://a.test/orders/7"),
        replayed("https://a.test/items/7/x"),
    ];
    assert!(replay_lookup(&other, &templated).is_err());
}

#[test]
fn a_write_answer_captured_before_a_failing_command_is_answered_from_the_capture() {
    let flow = cart_flow();
    let mut browser = ScriptBrowser::new(
        failing_last_command(),
        vec![posted(Some(r#"{"ok":true}"#), 200)],
    );
    let result = send_write(&flow, &mut browser);
    assert!(
        result.ok && !result.drift,
        "drift={} stop={:?} {:?}",
        result.drift,
        result.stop,
        result.reason
    );
}

#[test]
fn a_write_after_a_failing_command_without_a_capture_is_unknown() {
    let flow = cart_flow();
    let mut browser = ScriptBrowser::new(failing_last_command(), Vec::new());
    let result = send_write(&flow, &mut browser);
    assert_eq!(
        result.stop,
        Some(Stop::OutcomeUnknown),
        "{:?}",
        result.reason
    );
    assert!(!result.drift);
}

#[test]
fn a_write_without_a_captured_body_is_unknown() {
    let flow = cart_flow();
    let req = prepare_all(&flow, &[]).unwrap().remove(0);
    // A 2xx with no body, a status 0, and a binary body: the site
    // may have applied the write, so none is drift.
    let mut binary = posted(Some("AAAA"), 200);
    binary.response_body_base64 = true;
    for e in [posted(None, 200), posted(None, 0), binary] {
        let r = replay::replay_result(&req, Instant::now(), Some(&e));
        assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
        assert!(!r.drift && !r.ok);
    }
    // A read with no body is still drift.
    let read = PreparedRequest {
        write: false,
        method: "GET".to_string(),
        ..req
    };
    let r = replay::replay_result(&read, Instant::now(), Some(&posted(None, 200)));
    assert!(r.drift && r.stop.is_none());
}
