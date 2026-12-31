use super::*;

#[test]
fn next_tier_follows_the_order_and_never_resends_a_write() {
    use Tier::*;
    // (preferred tier, write, attempts so far, expected next)
    type Case = (Option<&'static str>, bool, Vec<TierResult>, Option<Tier>);
    let cases: Vec<Case> = vec![
        (None, false, vec![], Some(Http)),
        (Some("page"), false, vec![], Some(Page)),
        (
            None,
            false,
            vec![result(Http, true, Some(200), false, None)],
            None,
        ),
        (
            None,
            false,
            vec![result(Http, false, Some(200), true, None)],
            Some(Page),
        ),
        (
            None,
            false,
            vec![result(Http, false, Some(400), false, None)],
            None,
        ),
        (
            None,
            false,
            vec![result(
                Http,
                false,
                Some(403),
                false,
                Some(Stop::AuthExpired),
            )],
            None,
        ),
        (
            None,
            false,
            vec![
                result(Http, false, Some(200), true, None),
                result(Page, false, None, true, None),
            ],
            Some(Replay),
        ),
        (
            None,
            false,
            vec![result(Replay, false, None, true, None)],
            None,
        ),
        // A write the site rejected may go out again; an accepted one may not.
        (
            None,
            true,
            vec![result(Http, false, Some(500), false, None)],
            Some(Page),
        ),
        (
            None,
            true,
            vec![result(Http, false, Some(401), false, None)],
            Some(Page),
        ),
        (
            None,
            true,
            vec![result(Http, false, Some(303), false, None)],
            None,
        ),
        (
            None,
            true,
            vec![result(Http, false, None, false, Some(Stop::OutcomeUnknown))],
            None,
        ),
    ];
    for (i, (tier, write, attempts, want)) in cases.into_iter().enumerate() {
        let flow = flow_with_request(tier, write);
        let req = PreparedRequest {
            write,
            ..prepared("s1r1")
        };
        let got = next_tier(&flow, &req, &attempts, &WriteLedger::default());
        assert_eq!(got, want, "case {i}");
    }
}

#[test]
fn a_sent_write_is_only_read_back_from_the_replay() {
    let flow = flow_with_request(None, true);
    let req = PreparedRequest {
        write: true,
        ..prepared("s1r1")
    };
    let mut ledger = WriteLedger::default();
    ledger.record(&req, &result(Tier::Http, false, Some(500), false, None));
    assert!(
        !ledger.already_sent("s1r1"),
        "a 5xx is not an accepted write"
    );
    ledger.record(&req, &result(Tier::Http, false, Some(401), false, None));
    assert!(
        !ledger.already_sent("s1r1"),
        "a rejection is not a sent write"
    );
    ledger.record(
        &req,
        &result(Tier::Http, false, None, false, Some(Stop::OutcomeUnknown)),
    );
    assert!(ledger.already_sent("s1r1"));
    assert_eq!(next_tier(&flow, &req, &[], &ledger), None);
    let mut flow_writes = flow.clone();
    flow_writes.writes = vec![Write {
        id: "s1r1".to_string(),
        method: "POST".to_string(),
        url: String::new(),
        kind: WriteKind::Explicit,
        step: 1,
    }];
    let mut after_replay = WriteLedger::default();
    after_replay.replay_ran(&flow_writes);
    assert_eq!(
        next_tier(&flow, &req, &[], &after_replay),
        Some(Tier::Replay)
    );
    assert_eq!(
        after_replay
            .first_repeated_by_replay(&flow_writes)
            .as_deref(),
        Some("s1r1")
    );
}

#[test]
fn the_run_loop_sends_an_accepted_write_once_and_falls_back_for_reads() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s2r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/items?c={{@s1r1.ok}}", "expect": ok_expect() }] }
        ]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::json(200, OK_JSON))
        .answer(
            Tier::Http,
            "s2r1",
            Scripted::json(200, "<html>sign in</html>"),
        )
        .answer(Tier::Page, "s2r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.iter().all(|r| r.ok || r.tier == Tier::Http));
    assert_eq!(senders.times("s1r1"), 1);
    assert_eq!(
        senders.sent,
        vec![
            (Tier::Http, "s1r1".to_string()),
            (Tier::Http, "s2r1".to_string()),
            (Tier::Page, "s2r1".to_string()),
        ]
    );
}

#[test]
fn the_run_loop_never_resends_a_write_the_replay_sent() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s2r1",
        "writes": [{ "id": "s2r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/session", "tier": "replay", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "POST", "url": "https://a.test/cart?c={{@s1r1.ok}}", "expect": ok_expect() }] }
        ]
    }));
    // The replay answers the session read and, having repeated every
    // command, the write too; the write is then read back, not sent.
    let mut senders = MemorySenders::default()
        .answer(Tier::Replay, "s1r1", Scripted::json(200, OK_JSON))
        .answer(Tier::Replay, "s2r1", Scripted::json(200, OK_JSON))
        .answer(Tier::Http, "s2r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(
        senders.sent,
        vec![
            (Tier::Replay, "s1r1".to_string()),
            (Tier::Replay, "s2r1".to_string()),
        ],
        "the write is answered by the replay, not by HTTP"
    );
}

#[test]
fn the_run_loop_stops_on_an_unknown_write_outcome() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::unknown())
        .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert_eq!(results.last().unwrap().stop, Some(Stop::OutcomeUnknown));
    assert_eq!(senders.times("s1r1"), 1);
}

#[test]
fn a_write_answered_with_a_soft_error_is_never_sent_again() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "version": FLOW_VERSION_OK_FLAGS,
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart",
            "expect": { "signature": signature(&json!({ "ok": true })), "okFlags": [["ok", true]] } }] }]
    }));
    let mut senders = MemorySenders::default()
        .answer(
            Tier::Http,
            "s1r1",
            Scripted::json(200, r#"{"ok":false,"error":"duplicate"}"#),
        )
        .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    let last = results.last().unwrap();
    assert_eq!(last.stop, Some(Stop::OutcomeUnknown));
    assert!(!last.ok && !last.drift);
    assert!(
        last.reason
            .as_deref()
            .unwrap_or("")
            .contains("reports ok=false"),
        "{:?}",
        last.reason
    );
    assert_eq!(senders.times("s1r1"), 1, "the page tier never re-sends it");
    let outcome = RunOutcome::stopped(&results).unwrap();
    assert!(
        matches!(
            outcome,
            RunOutcome::Stopped {
                stop: Stop::OutcomeUnknown,
                ..
            }
        ),
        "{outcome:?}"
    );
}

#[test]
fn a_write_answered_with_a_server_error_is_not_sent_again() {
    use memory::{MemorySenders, Scripted};
    for status in [500u16, 502, 503, 408] {
        let (flow, requests) = run_flow(json!({
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::json(status, "{}"))
            .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert_eq!(
            senders.sent,
            vec![(Tier::Http, "s1r1".to_string())],
            "{status}"
        );
        assert_eq!(results.last().unwrap().stop, Some(Stop::OutcomeUnknown));
    }
    // A 4xx rejection means the write was not applied; the page may still send it.
    let (flow, requests) = run_flow(json!({
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::json(422, "{}"))
        .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
    block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert_eq!(senders.times("s1r1"), 2);
}

#[test]
fn the_run_loop_refuses_a_request_the_check_rejects() {
    use memory::MemorySenders;
    let (flow, requests) = run_flow(json!({
        "output": "s1r1", "writes": [],
        "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://evil.test/x", "expect": ok_expect() }] }]
    }));
    let mut senders = MemorySenders::default();
    let check = |r: &PreparedRequest| Err(format!("{} refused", r.url));
    let err = block_on(run_requests(&flow, &requests, &mut senders, &check))
        .err()
        .unwrap();
    assert!(err.contains("evil.test"));
    assert!(senders.sent.is_empty());
}

#[test]
fn a_read_falls_through_after_drift_a_transport_error_or_a_5xx_after_drift() {
    use Tier::*;
    let flow = flow_with_request(None, false);
    let req = prepared("s1r1");
    let transport = TierResult {
        transport: true,
        ..result(Http, false, None, false, None)
    };
    let cases: Vec<(Vec<TierResult>, Option<Tier>)> = vec![
        (vec![transport.clone()], Some(Page)),
        (
            vec![
                result(Http, false, Some(200), true, None),
                result(Page, false, Some(500), false, None),
            ],
            Some(Replay),
        ),
        (vec![result(Http, false, Some(500), false, None)], None),
        (vec![result(Http, false, Some(404), false, None)], None),
        (
            vec![
                result(Http, false, Some(200), true, None),
                result(Page, false, Some(404), false, None),
            ],
            None,
        ),
    ];
    for (i, (attempts, want)) in cases.into_iter().enumerate() {
        let got = next_tier(&flow, &req, &attempts, &WriteLedger::default());
        assert_eq!(got, want, "case {i}");
    }
}

#[test]
fn a_write_that_may_have_been_sent_is_not_retried_after_a_transport_error() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::unknown())
        .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert_eq!(senders.times("s1r1"), 1);
    assert_eq!(results.last().unwrap().stop, Some(Stop::OutcomeUnknown));
}

#[test]
fn the_run_loop_reads_through_a_transport_error() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s1r1", "writes": [],
        "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x", "expect": ok_expect() }] }]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::transport())
        .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.last().unwrap().ok);
    assert_eq!(senders.times("s1r1"), 2);
}

const CHANGED: &str = r#"{"done":1}"#;

#[test]
fn an_address_refused_by_http_cannot_fall_through_to_the_browser() {
    for method in ["GET", "POST"] {
        let write = method == "POST";
        let flow = flow_with_request(None, write);
        let req = PreparedRequest {
            url: "https://a.test/x".to_string(),
            method: method.to_string(),
            write,
            ..prepared("s1r1")
        };
        let refused = TierResult::fail(
            &req,
            Tier::Http,
            Instant::now(),
            Failure::refused("a.test resolved to a non-public address".to_string()),
        );
        assert_eq!(refused.stop, Some(Stop::AddressRefused));
        assert_eq!(
            next_tier(&flow, &req, &[refused], &WriteLedger::default()),
            None,
            "{method}"
        );
    }
}

fn cart_write(tier: &str) -> (Flow, Vec<PreparedRequest>) {
    run_flow(json!({
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [
            { "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "tier": tier, "expect": ok_expect() }] }]
    }))
}

#[test]
fn an_accepted_write_with_a_changed_shape_ends_as_applied_on_every_tier() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = cart_write("http");
    let req = &requests[0];
    // Each tier's own answer path.
    let policy = HostPolicy::of(&flow);
    let entry = {
        let mut e = posted(Some(CHANGED), 200);
        e.post_data = None;
        e
    };
    let by_tier = [
        (
            "http",
            tier_result(
                req,
                Tier::Http,
                Instant::now(),
                Ok((200, CHANGED.to_string())),
            ),
        ),
        (
            "page",
            page::page_result(
                &policy,
                req,
                Instant::now(),
                Ok(json!({ "status": 200, "text": CHANGED })),
            ),
        ),
        (
            "replay",
            replay::replay_result(req, Instant::now(), Some(&entry)),
        ),
    ];
    for (tier, r) in &by_tier {
        assert_eq!(r.stop, Some(Stop::WriteApplied), "{tier}: {:?}", r.reason);
        assert!(r.shape_changed && !r.drift && !r.ok, "{tier}");
    }
    // A run ends there: no other tier sends it, the flow is
    // unverified, and the message says not to repeat it.
    for tier in [Tier::Http, Tier::Page, Tier::Replay] {
        let (mut flow, requests) = cart_write(tier.name());
        let mut senders =
            MemorySenders::default().answer(tier, "s1r1", Scripted::json(200, CHANGED));
        flow.verified_at = Some("t".to_string());
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert_eq!(senders.times("s1r1"), 1, "{tier:?}");
        assert!(unverify_on_shape_change(&mut flow, &results));
        assert_eq!(flow.verified_at, None);
        let message = RunOutcome::stopped(&results).unwrap().message("f");
        assert!(
            message.contains("write_applied") && message.contains("do not repeat"),
            "{message}"
        );
        assert!(!message.contains("drive the browser"), "{message}");
    }
}

#[test]
fn a_write_answered_with_a_redirect_or_a_page_is_unknown_not_applied() {
    let (flow, requests) = cart_write("http");
    let req = &requests[0];
    let policy = HostPolicy::of(&flow);
    let login = "<html><body>Sign in</body></html>";
    let mut redirected = posted(Some(""), 302);
    redirected.post_data = None;
    let mut page = posted(Some(login), 200);
    page.post_data = None;
    let by_tier = [
        (
            "http 302",
            tier_result(req, Tier::Http, Instant::now(), Ok((302, String::new()))),
        ),
        (
            "http html",
            tier_result(
                req,
                Tier::Http,
                Instant::now(),
                Ok((200, login.to_string())),
            ),
        ),
        (
            "page 302",
            page::page_result(
                &policy,
                req,
                Instant::now(),
                Ok(json!({ "status": 302, "text": "" })),
            ),
        ),
        (
            "page html",
            page::page_result(
                &policy,
                req,
                Instant::now(),
                Ok(json!({ "status": 200, "text": login })),
            ),
        ),
        (
            "replay 302",
            replay::replay_result(req, Instant::now(), Some(&redirected)),
        ),
        (
            "replay html",
            replay::replay_result(req, Instant::now(), Some(&page)),
        ),
    ];
    for (name, r) in &by_tier {
        assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{name}: {:?}", r.reason);
        assert!(!r.drift && !r.ok, "{name}");
    }
}

#[test]
fn a_write_answered_with_a_challenge_page_is_unknown_not_blocked() {
    let (_, requests) = cart_write("http");
    let challenge = "<html><body>cf-chl captcha</body></html>";
    let r = tier_result(
        &requests[0],
        Tier::Http,
        Instant::now(),
        Ok((200, challenge.to_string())),
    );
    assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
    // A read keeps the challenge stop.
    let read = PreparedRequest {
        write: false,
        method: "GET".to_string(),
        ..requests[0].clone()
    };
    let r = tier_result(
        &read,
        Tier::Http,
        Instant::now(),
        Ok((200, challenge.to_string())),
    );
    assert_eq!(r.stop, Some(Stop::Blocked));
}
