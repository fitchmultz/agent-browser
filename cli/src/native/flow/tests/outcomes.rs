use super::*;

#[test]
fn a_tier_that_got_a_page_instead_of_data_falls_back_and_the_flow_stays_verified() {
    let mut flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": null,
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
    }));
    let attempts = vec![
        attempt(
            "s1r1",
            Tier::Http,
            Ok((200, "<html>sign in</html>".to_string())),
        ),
        attempt(
            "s1r1",
            Tier::Page,
            Ok((200, r#"{"data":[{"id":1}]}"#.to_string())),
        ),
    ];
    let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
    assert_eq!(out["verified"], true);
    assert_eq!(out["steps"][0]["tier"], "page");
    assert_eq!(out["steps"][0]["fellBack"][0]["tier"], "http");
    assert_eq!(flow.verified_at.as_deref(), Some("now"));
    assert_eq!(flow.steps[0].requests[0].tier, Some(Tier::Page));
    assert_eq!(tiers_for(&flow, "s1r1"), vec![Tier::Page, Tier::Replay]);
}

#[test]
fn a_changed_shape_marks_the_flow_unverified_even_if_a_lower_tier_answers() {
    let mut flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": "before",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
    }));
    let attempts = vec![
        attempt("s1r1", Tier::Http, Ok((200, r#"{"items":[]}"#.to_string()))),
        attempt(
            "s1r1",
            Tier::Page,
            Ok((200, r#"{"data":[{"id":1}]}"#.to_string())),
        ),
    ];
    let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
    assert_eq!(out["ok"], true);
    assert_eq!(out["verified"], false);
    assert_eq!(out["drift"]["tier"], "http");
    assert_eq!(flow.verified_at, None);
}

#[test]
fn a_rejected_input_keeps_the_flow_verified() {
    let mut flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": "before",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
    }));
    let attempts = vec![attempt("s1r1", Tier::Http, Ok((400, "{}".to_string())))];
    let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
    assert_eq!(out["ok"], false);
    assert_eq!(flow.verified_at.as_deref(), Some("before"));
}

#[test]
fn a_run_outcome_names_what_stopped_the_run() {
    // (results, flow name, expected message, expected data status)
    let cases: Vec<(Vec<TierResult>, &str, Option<&str>)> = vec![
            (
                vec![attempt_result(Tier::Http, Some(429), "HTTP 429", false, Some(Stop::RateLimited), Some("17"))],
                "flow 'cart' step 1 (http): HTTP 429; retry after 17. Wait before rerunning",
                Some("rate_limited"),
            ),
            (
                vec![attempt_result(Tier::Http, Some(401), "HTTP 401", false, Some(Stop::AuthExpired), None)],
                "flow 'cart' step 1 (http): HTTP 401. Sign in again in the browser, then rerun",
                Some("auth_expired"),
            ),
            (
                vec![attempt_result(
                    Tier::Http,
                    Some(401),
                    "HTTP 401: the session is signed out or lacks access; no browser session is open",
                    false,
                    Some(Stop::SessionRequired),
                    None,
                )],
                "flow 'cart' step 1 (http): HTTP 401: the session is signed out or lacks access; no browser session is open. Open the site in a signed-in session (`agent-browser open <url>`, or `--profile`/`--state`), then rerun",
                Some("session_required"),
            ),
            (
                vec![
                    attempt_result(Tier::Http, Some(401), "soft", true, None, None),
                    attempt_result(Tier::Page, Some(403), "soft", true, None, None),
                ],
                "flow 'cart' step 1 (page): soft. The flow cannot send the credential this request needs; use the page UI for this task",
                Some("credential_not_sendable"),
            ),
            (
                vec![attempt_result(Tier::Http, None, "sent, no answer", false, Some(Stop::OutcomeUnknown), None)],
                "flow 'cart' step 1 (http): sent, no answer. Check the site before rerunning; the write is not sent again",
                Some("outcome_unknown"),
            ),
        ];
    for (results, tail, status) in cases {
        let outcome = RunOutcome::stopped(&results).expect("a stop");
        let message = outcome.message("cart");
        assert!(message.ends_with(tail), "{message}");
        assert!(message.starts_with(status.unwrap()), "{message}");
        assert_eq!(outcome.data("cart").unwrap()["status"], status.unwrap());
    }
    let fine = vec![result(Tier::Http, true, Some(200), false, None)];
    assert_eq!(RunOutcome::stopped(&fine), None);
}

#[test]
fn a_failed_run_says_drift_or_rejected_params() {
    let flow = flow_of(json!({ "params": [{ "name": "q", "example": "kettle" }] }));
    let drift = vec![
        attempt_result(
            Tier::Http,
            Some(200),
            "response is not JSON",
            true,
            None,
            None,
        ),
        attempt_result(Tier::Page, None, "skipped", true, None, None),
    ];
    let outcome = RunOutcome::failed(&drift, &flow);
    assert_eq!(
            outcome.message("f"),
            "flow 'f' failed at step 1 (http: response is not JSON; page: skipped). The flow is now marked unverified; drive the browser for this task instead"
        );
    assert_eq!(outcome.data("f"), None);
    let rejected = vec![attempt_result(
        Tier::Http,
        Some(400),
        "HTTP 400",
        false,
        None,
        None,
    )];
    assert_eq!(
            RunOutcome::failed(&rejected, &flow).message("f"),
            "flow 'f' failed at step 1: HTTP 400. The site likely rejected the param values; the recorded run used q=kettle"
        );
    let unreachable = vec![attempt_result(
        Tier::Http,
        None,
        "request failed",
        false,
        None,
        None,
    )];
    assert_eq!(
        RunOutcome::failed(&unreachable, &flow).message("f"),
        "flow 'f' failed at step 1: request failed"
    );
}

#[test]
fn a_replay_that_answered_with_a_changed_shape_is_drift_not_a_soft_stop() {
    let mut req = signed_request("s1r1");
    req.expect.signature = signature(&json!({ "ok": true }));
    let http = denied_attempt(&req, Tier::Http, 401);
    let page = denied_attempt(&req, Tier::Page, 401);
    let replay = tier_result(
        &req,
        Tier::Replay,
        Instant::now(),
        Ok((200, r#"{"moved":1}"#.to_string())),
    );
    assert!(replay.shape_changed, "{:?}", replay.reason);
    let results = [http, page, replay];
    assert_eq!(RunOutcome::stopped(&results), None);
    let flow = flow_of(json!({}));
    assert!(matches!(
        RunOutcome::failed(&results, &flow),
        RunOutcome::Drift {
            shape_changed: true,
            ..
        }
    ));
}

#[test]
fn a_transport_error_does_not_move_the_preferred_tier() {
    let mut flow = flow_with_request(None, false);
    let transport = TierResult {
        transport: true,
        ..result(Tier::Http, false, None, false, None)
    };
    let page = result(Tier::Page, true, Some(200), false, None);
    finish_run(
        &mut flow,
        &[transport.clone(), page.clone()],
        "now",
        1,
        &Shape::default(),
    );
    assert_eq!(flow.steps[0].requests[0].tier, None);
    // A failure that says the site changed does move it.
    let drifted = result(Tier::Http, false, Some(200), true, None);
    finish_run(&mut flow, &[drifted, page], "now", 1, &Shape::default());
    assert_eq!(flow.steps[0].requests[0].tier, Some(Tier::Page));
    // A transport error on the preferred tier keeps that preference.
    let replay = result(Tier::Replay, true, Some(200), false, None);
    let transport = TierResult {
        transport: true,
        ..result(Tier::Page, false, None, false, None)
    };
    finish_run(&mut flow, &[transport, replay], "now", 1, &Shape::default());
    assert_eq!(flow.steps[0].requests[0].tier, Some(Tier::Page));
}

#[test]
fn a_skipped_tier_does_not_move_the_preferred_tier() {
    let skipped = |tier| TierResult {
        skipped: true,
        ..result(tier, false, None, true, None)
    };
    let transport = TierResult {
        transport: true,
        ..result(Tier::Http, false, None, false, None)
    };
    let replay = result(Tier::Replay, true, Some(200), false, None);
    let tier_after = |attempts: &[TierResult]| {
        let mut flow = flow_with_request(None, false);
        finish_run(&mut flow, attempts, "now", 1, &Shape::default());
        flow.steps[0].requests[0].tier
    };
    // Transport error, skipped page, replay answers: nothing was learned.
    assert_eq!(
        tier_after(&[transport, skipped(Tier::Page), replay.clone()]),
        None
    );
    // The http shape changed and the page was not tried: start at the page.
    let mut shape = result(Tier::Http, false, Some(200), true, None);
    shape.shape_changed = true;
    assert_eq!(
        tier_after(&[shape, skipped(Tier::Page), replay]),
        Some(Tier::Page)
    );
    // The page answered after http drifted: unchanged.
    let drifted = result(Tier::Http, false, Some(200), true, None);
    let page = result(Tier::Page, true, Some(200), false, None);
    assert_eq!(tier_after(&[drifted, page]), Some(Tier::Page));
}

#[test]
fn a_skipped_tier_is_not_drift_for_unverify_or_the_outcome() {
    let skipped = TierResult {
        skipped: true,
        reason: Some("not on the site".to_string()),
        ..result(Tier::Page, false, None, true, None)
    };
    let http = TierResult {
        reason: Some("HTTP 500".to_string()),
        ..result(Tier::Http, false, Some(500), false, None)
    };
    let replay = TierResult {
        transport: true,
        reason: Some("request failed".to_string()),
        ..result(Tier::Replay, false, None, false, None)
    };
    let attempts = [http, skipped.clone(), replay];
    let mut flow = flow_with_request(None, false);
    flow.verified_at = Some("then".to_string());
    finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
    assert_eq!(flow.verified_at.as_deref(), Some("then"));
    let outcome = RunOutcome::failed(&attempts, &flow);
    assert!(
        matches!(&outcome, RunOutcome::Failed { reason, .. } if reason == "request failed"),
        "{outcome:?}"
    );
    // A shape change before the skipped tier still unverifies.
    let mut shape = result(Tier::Http, false, Some(200), true, None);
    shape.shape_changed = true;
    let replay = result(Tier::Replay, true, Some(200), false, None);
    flow.verified_at = Some("then".to_string());
    finish_run(
        &mut flow,
        &[shape, skipped, replay],
        "now",
        1,
        &Shape::default(),
    );
    assert_eq!(flow.verified_at, None);
}

#[test]
fn a_routed_write_answered_with_a_5xx_is_not_an_unknown_outcome() {
    let mut req = prepared("s1r1");
    req.write = true;
    let client = block_on(http_client(None, &flow_of(json!({})))).unwrap();
    let routed = Some(RoutedResponse {
        abort: false,
        status: 503,
        body: String::new(),
    });
    let r = block_on(run_http(&client, &req, None, routed, far()));
    assert_eq!(r.stop, None, "{:?}", r.reason);
    assert_eq!(r.status, Some(503));
    assert_eq!(r.reason.as_deref(), Some("HTTP 503"));
}

#[test]
fn an_unknown_write_outcome_says_not_sent_again_once() {
    let mut req = prepared("s1r1");
    req.write = true;
    let r = tier_result(&req, Tier::Http, Instant::now(), Ok((503, String::new())));
    let msg = RunOutcome::stopped(&[r]).unwrap().message("f");
    assert_eq!(msg.matches("not sent again").count(), 1, "{msg}");
}

#[test]
fn a_failure_is_judged_by_its_own_request() {
    let flow = flow_of(json!({ "params": [{ "name": "q", "example": "kettle" }] }));
    let mut r1_http = attempt_result(Tier::Http, Some(200), "shape", true, None, None);
    r1_http.shape_changed = true;
    let r1_page = result(Tier::Page, true, Some(200), false, None);
    let mut r2_http = attempt_result(Tier::Http, Some(404), "HTTP 404", false, None, None);
    r2_http.id = "s1r2".to_string();
    let outcome = RunOutcome::failed(&[r1_http, r1_page, r2_http], &flow);
    assert!(
        matches!(
            outcome,
            RunOutcome::Failed {
                examples: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
}

#[test]
fn a_run_that_stops_after_a_shape_change_marks_the_flow_unverified() {
    let mut flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s1r1",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
    }));
    flow.verified_at = Some("then".to_string());
    let mut http = attempt_result(Tier::Http, Some(200), "shape", true, None, None);
    http.shape_changed = true;
    let limited = attempt_result(
        Tier::Page,
        Some(429),
        "HTTP 429",
        false,
        Some(Stop::RateLimited),
        None,
    );
    assert!(!unverify_on_shape_change(
        &mut flow,
        std::slice::from_ref(&limited)
    ));
    assert!(flow.verified_at.is_some());
    assert!(unverify_on_shape_change(&mut flow, &[http, limited]));
    assert_eq!(flow.verified_at, None);
}
