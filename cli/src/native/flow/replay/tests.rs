use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

fn flow(writes: Value, steps: Value) -> Flow {
    serde_json::from_value(json!({
        "version": 1,
        "name": "t",
        "origin": "a.test",
        "startUrl": "https://a.test/",
        "writes": writes,
        "steps": steps,
    }))
    .expect("fixture is not a flow")
}

fn open() -> Value {
    json!({ "seq": 1, "command": { "action": "navigate", "url": "https://a.test/" } })
}

fn delete_write(step: usize) -> Value {
    json!([{
        "id": "s2r1",
        "method": "POST",
        "url": "https://a.test/api/delete",
        "kind": "explicit",
        "step": step,
    }])
}

fn two_step(writes: Value, command: Value) -> Flow {
    let click = json!({ "seq": 2, "command": command });
    flow(writes, json!([open(), click]))
}

fn check(flow: &Flow) -> Result<(), String> {
    let commands = replay_commands(flow, &[]).expect("this fixture replays");
    check_replay_commands(flow, &commands, None)
}

#[test]
fn write_step_refuses_indexed_and_ordinal_locators() {
    let indexed = json!({
        "action": "click",
        "selector": "@e5",
        "locator": { "role": "button", "name": "Delete", "exact": true, "index": 1 },
    });
    assert_eq!(
        check(&two_step(delete_write(2), indexed)).unwrap_err(),
        "ambiguous element on step 2, on a flow that sends writes: it picks a match by index (1); re-record with a uniquely named control or CSS id/testid"
    );

    let ordinal = json!({
        "action": "getbyrole",
        "role": "button",
        "name": "Delete",
        "index": 1,
        "subaction": "click",
    });
    assert!(check(&two_step(delete_write(2), ordinal))
        .unwrap_err()
        .contains("it picks a match by index (1)"));

    // A nested null index does not mask a top-level index, and is harmless alone.
    let masked = json!({
        "action": "click",
        "selector": "#delete",
        "locator": { "role": "button", "name": "Delete", "exact": true, "index": null },
        "index": 1,
    });
    assert!(check(&two_step(delete_write(2), masked))
        .unwrap_err()
        .contains("it picks a match by index (1)"));
    let absent = json!({
        "action": "click",
        "selector": "#delete",
        "locator": { "role": "button", "name": "Delete", "exact": true, "index": null },
    });
    check(&two_step(delete_write(2), absent)).expect("a null index replays");
}

#[test]
fn write_step_refuses_blank_locator_names() {
    let blank = json!({
        "action": "click",
        "selector": "@e5",
        "locator": { "role": "button", "name": "", "exact": true },
    });
    assert_eq!(
        check(&two_step(delete_write(2), blank)).unwrap_err(),
        "ambiguous element on step 2, on a flow that sends writes: its locator has an empty name, which matches every unnamed control; re-record with a uniquely named control or CSS id/testid"
    );

    for cmd in [
        json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "name": "   ", "exact": true },
        }),
        json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "exact": true },
        }),
        json!({
            "action": "getbyrole",
            "role": "button",
            "subaction": "click",
        }),
    ] {
        assert!(
            check(&two_step(delete_write(2), cmd.clone()))
                .unwrap_err()
                .contains("its locator has an empty name"),
            "{cmd}"
        );
    }
}

#[test]
fn write_step_refuses_raw_refs_and_reports_flow_step_numbers() {
    let raw = json!({ "action": "click", "selector": "@e5" });
    let expected_raw = "ambiguous element on step 2, on a flow that sends writes: it targets the snapshot ref @e5; re-record with a uniquely named control or CSS id/testid";
    for step in [0, 2, 9] {
        assert_eq!(
            check(&two_step(delete_write(step), raw.clone())).unwrap_err(),
            expected_raw,
            "write step {step}"
        );
    }

    // Step numbers count from the flow start, not recording sequence numbers.
    let mid_flow = flow(
        delete_write(2),
        json!([
            { "seq": 10, "command": { "action": "navigate", "url": "https://a.test/" } },
            { "seq": 11, "command": { "action": "click", "selector": "@e5" } },
        ]),
    );
    assert!(check(&mid_flow)
        .unwrap_err()
        .starts_with("ambiguous element on step 2,"));

    // Steps preceding a write cannot pick by ordinal either.
    let before_write = flow(
        delete_write(3),
        json!([
            open(),
            {
                "seq": 2,
                "command": {
                    "action": "click",
                    "selector": "@e7",
                    "locator": { "role": "row", "name": "Row 2", "exact": true, "index": 1 },
                },
            },
            {
                "seq": 3,
                "command": {
                    "action": "click",
                    "selector": "@e9",
                    "locator": { "role": "button", "name": "Delete Selected", "exact": true },
                },
            },
        ]),
    );
    assert_eq!(
        check(&before_write).unwrap_err(),
        "ambiguous element on step 2, on a flow that sends writes: it picks a match by index (1); re-record with a uniquely named control or CSS id/testid"
    );

    // Failed steps are skipped and a missing navigate is synthesized, preserving step 2.
    let with_failed = flow(
        delete_write(2),
        json!([
            {
                "seq": 1,
                "ok": false,
                "command": { "action": "click", "selector": "@e9" },
            },
            {
                "seq": 2,
                "command": {
                    "action": "click",
                    "selector": "@e5",
                    "locator": { "role": "button", "name": "Delete", "exact": true, "index": 1 },
                },
            },
        ]),
    );
    let commands = replay_commands(&with_failed, &[]).expect("this fixture replays");
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["action"], "navigate");
    assert!(check_replay_commands(&with_failed, &commands, None)
        .unwrap_err()
        .starts_with("ambiguous element on step 2,"));
}

#[test]
fn write_step_refuses_positional_css_and_xpath_selectors() {
    for selector in [
        "button:nth-child(2)",
        "li:nth-of-type(2) button",
        "button:nth-last-child(1)",
        "button:first-child",
        "button:last-of-type",
        "button >> nth=1",
        "BUTTON:NTH-CHILD(2)",
        r"button:\6e th-child(2)",
        r"button:\nth-child(2)",
        "button:/*x*/nth-child(2)",
        r"li:\66 irst-child",
        r#"[title="/*"]:nth-child(2)"#,
        r#"[title='/*']:nth-of-type(2)"#,
    ] {
        let f = two_step(
            delete_write(2),
            json!({ "action": "click", "selector": selector }),
        );
        let commands = replay_commands(&f, &[]).expect("replay commands");
        let Err(err) = check_write_targets(&f, &commands) else {
            panic!("expected refusal for {selector}");
        };
        assert!(
            err.contains("picks the element by its position"),
            "{selector}: {err}"
        );
    }

    for selector in [
        "xpath=//button[2]",
        "//button[2]",
        "XPATH=//button[2]",
        "(//button)[2]",
        ".//button[position()=2]",
    ] {
        let xpath = json!({ "action": "click", "selector": selector });
        assert_eq!(
            check(&two_step(delete_write(2), xpath)).unwrap_err(),
            "ambiguous element on step 2, on a flow that sends writes: it uses an XPath selector; re-record with a uniquely named control or CSS id/testid",
            "{selector}"
        );
    }
}

#[test]
fn write_step_allows_unique_locators_and_stable_selectors() {
    let unique = json!({
        "action": "click",
        "selector": "@e5",
        "locator": { "role": "button", "name": "Delete Row 2", "exact": true },
    });
    check(&two_step(delete_write(2), unique)).expect("a unique locator replays");

    for selector in [
        "#delete-btn",
        r"#radix-\:r1\:",
        "[data-testid=\"delete-row-2\"]",
        "button.row-2",
        "form button.delete",
    ] {
        let cmd = json!({ "action": "click", "selector": selector });
        if let Err(err) = check(&two_step(delete_write(2), cmd)) {
            panic!("{selector}: {err}");
        }
    }
}

#[test]
fn read_only_flows_keep_ambiguous_targets() {
    let steps = json!([
        open(),
        {
            "seq": 2,
            "command": {
                "action": "click",
                "selector": "@e5",
                "locator": { "role": "button", "name": "Delete", "exact": true, "index": 1 },
            },
        },
        {
            "seq": 3,
            "command": {
                "action": "gettext",
                "selector": "@e6",
                "locator": { "role": "button", "name": "", "exact": true },
            },
        },
        { "seq": 4, "command": { "action": "gettext", "selector": "@e7" } },
        { "seq": 5, "command": { "action": "gettext", "selector": "xpath=//button[2]" } },
    ]);
    check(&flow(json!([]), steps)).expect("a read-only flow replays");
}

struct ScheduledEntry {
    /// 1-based command index that triggers this entry.
    after_command: usize,
    /// Number of post-command polls before the entry appears in capture.
    delay_polls: usize,
    /// Number of polls after appearing during which it is still in flight.
    in_flight_polls: usize,
    entry: HarEntry,
}

#[derive(Default)]
struct Spy {
    launches: Arc<AtomicUsize>,
    captures: Arc<AtomicUsize>,
    commands: Arc<Mutex<Vec<Value>>>,
    probes: Arc<AtomicUsize>,
    entries: Vec<ScheduledEntry>,
    ran: usize,
    polls_since_run: usize,
    tab_url_settled: Vec<bool>,
}

impl Spy {
    fn holding(entries: Vec<HarEntry>) -> Self {
        Spy {
            entries: entries
                .into_iter()
                .enumerate()
                .map(|(i, entry)| ScheduledEntry {
                    after_command: i + 1,
                    delay_polls: 0,
                    in_flight_polls: 0,
                    entry,
                })
                .collect(),
            ..Spy::default()
        }
    }

    fn scheduled(entries: Vec<ScheduledEntry>) -> Self {
        Spy {
            entries,
            ..Spy::default()
        }
    }
}

#[async_trait::async_trait]
impl Browser for Spy {
    async fn cookie_header(&mut self, _: &str) -> Option<String> {
        None
    }

    async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
        None
    }

    async fn tab_url(&mut self) -> Option<String> {
        let all_settled = self
            .entries
            .iter()
            .filter(|e| e.after_command <= self.ran)
            .all(|e| {
                e.after_command < self.ran
                    || self.polls_since_run > e.delay_polls + e.in_flight_polls
            });
        self.tab_url_settled.push(all_settled);
        None
    }

    async fn eval(&mut self, _: &str) -> Result<Value, String> {
        Err("no page".to_string())
    }

    async fn ensure_browser(&mut self) -> Result<(), String> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn begin_capture(&mut self) -> Result<usize, String> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn run(&mut self, cmd: &Value) -> Value {
        self.commands.lock().unwrap().push(cmd.clone());
        self.ran += 1;
        self.polls_since_run = 0;
        json!({ "success": true })
    }

    async fn captured_since(&mut self, mark: usize) -> Vec<HarEntry> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let poll_idx = self.polls_since_run;
        if self.ran > 0 {
            self.polls_since_run += 1;
        }
        let visible: Vec<HarEntry> = self
            .entries
            .iter()
            .filter_map(|scheduled| {
                if scheduled.after_command > self.ran {
                    return None;
                }
                if scheduled.after_command < self.ran {
                    return Some(scheduled.entry.clone());
                }
                if poll_idx < scheduled.delay_polls {
                    return None;
                }
                let mut entry = scheduled.entry.clone();
                if poll_idx < scheduled.delay_polls + scheduled.in_flight_polls {
                    entry.loading_finished_timestamp = None;
                }
                Some(entry)
            })
            .collect();
        let start = mark.min(visible.len());
        visible[start..].to_vec()
    }

    async fn end_capture(&mut self) {}

    fn write_approved(&self, _: &Write) -> Result<(), String> {
        Ok(())
    }

    fn protocol(&self) -> Option<Protocol> {
        Some(Protocol::Cdp)
    }
}

#[tokio::test]
async fn refused_replay_never_launches_the_browser() {
    let f = two_step(
        delete_write(2),
        json!({ "action": "click", "selector": "@e5" }),
    );
    let mut browser = Spy::default();
    let outcome = capture(
        &f,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(5),
        Instant::now() + Duration::from_secs(30),
    )
    .await;
    let reason = match outcome {
        Err(Ok(reason)) => reason,
        _ => panic!("the replay is refused before it runs"),
    };
    assert!(reason.contains("ambiguous element on step 2"), "{reason}");
    assert_eq!(browser.launches.load(Ordering::SeqCst), 0);
    assert_eq!(browser.captures.load(Ordering::SeqCst), 0);
    assert!(browser.commands.lock().unwrap().is_empty());
}

fn captured(url: &str, resource_type: &str, mime: &str) -> HarEntry {
    HarEntry {
        url: url.to_string(),
        method: "GET".to_string(),
        resource_type: resource_type.to_string(),
        mime_type: mime.to_string(),
        status: Some(200),
        loading_finished_timestamp: Some(1.0),
        ..HarEntry::default()
    }
}

async fn replay_of(flow: &Flow, browser: &mut Spy) -> Result<ReplayRun, String> {
    match capture(
        flow,
        &[],
        browser,
        &[],
        Duration::from_secs(5),
        Instant::now() + Duration::from_secs(30),
    )
    .await
    {
        Ok(run) => Ok(run),
        Err(_) => Err("the replay did not start".to_string()),
    }
}

#[tokio::test]
async fn quiet_command_skips_deferred_poll_while_active_command_takes_it() {
    let steps = flow(
        json!([]),
        json!([
            open(),
            { "seq": 2, "command": { "action": "fill", "selector": "#q", "value": "kettle" } },
        ]),
    );

    // Fill sends nothing: navigate takes 2 polls, fill takes 1.
    let mut quiet = Spy::holding(vec![captured("https://a.test/", "Document", "text/html")]);
    let run = replay_of(&steps, &mut quiet).await.expect("replay runs");
    assert_eq!(run.entries.len(), 1);
    assert_eq!(quiet.probes.load(Ordering::SeqCst), 7);

    // Fill triggers a beacon: it takes the deferred poll as well.
    let mut active = Spy::holding(vec![
        captured("https://a.test/", "Document", "text/html"),
        captured("https://a.test/beacon", "XHR", "application/json"),
    ]);
    let run = replay_of(&steps, &mut active).await.expect("replay runs");
    assert_eq!(run.entries.len(), 2);
    assert_eq!(active.probes.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn actions_that_may_start_requests_catch_late_responses_before_tab_url() {
    let mut post_entry = captured("https://a.test/items/1", "XHR", "application/json");
    post_entry.method = "POST".to_string();

    let cases = [
        (
            "click",
            json!([]),
            json!({ "action": "click", "selector": "#next" }),
            captured("https://a.test/next", "Document", "text/html"),
        ),
        (
            "getbyrole click",
            json!([]),
            json!({ "action": "getbyrole", "role": "button", "name": "Submit", "subaction": "click" }),
            captured("https://a.test/submit", "Document", "text/html"),
        ),
        (
            "getbyrole default click",
            json!([]),
            json!({ "action": "getbyrole", "role": "button", "name": "Submit" }),
            captured("https://a.test/submit", "Document", "text/html"),
        ),
        (
            "type with newline",
            json!([]),
            json!({ "action": "type", "selector": "#q", "text": "kettle\n" }),
            captured("https://a.test/search", "Document", "text/html"),
        ),
        (
            "fill with recorded write",
            delete_write(2),
            json!({ "action": "fill", "selector": "#q", "value": "kettle" }),
            post_entry,
        ),
    ];

    for (label, writes, command, late_entry) in cases {
        let steps = flow(writes, json!([open(), { "seq": 2, "command": command }]));
        let mut browser = Spy::scheduled(vec![
            ScheduledEntry {
                after_command: 1,
                delay_polls: 0,
                in_flight_polls: 0,
                entry: captured("https://a.test/", "Document", "text/html"),
            },
            ScheduledEntry {
                after_command: 2,
                delay_polls: 1,
                in_flight_polls: 1,
                entry: late_entry,
            },
        ]);
        let run = replay_of(&steps, &mut browser).await.expect("replay runs");
        assert_eq!(run.entries.len(), 2, "{label}");
        assert_eq!(browser.tab_url_settled, vec![true, true], "{label}");
    }
}
