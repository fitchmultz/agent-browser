use super::*;

#[test]
fn page_fetch_leaves_browser_headers_to_the_browser() {
    let script = page_fetch_script(&prepared("s1r1"), Duration::from_secs(20));
    assert!(script.contains("country"));
    assert!(!script.contains("User-Agent"));
    assert!(!script.contains("sec-ch-ua"));
}

#[test]
fn a_failed_in_page_read_is_transport_and_keeps_the_tier() {
    let flow = flow_of(json!({
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
    }));
    let req = prepare_all(&flow, &[]).unwrap().remove(0);
    for value in [
        Err("Execution context was destroyed".to_string()),
        Ok(json!({})),
    ] {
        let r = page::page_result(&HostPolicy::of(&flow), &req, Instant::now(), value);
        assert!(
            r.transport && !r.drift && r.stop.is_none(),
            "{:?}",
            r.reason
        );
    }
    let write = PreparedRequest {
        write: true,
        method: "POST".to_string(),
        ..req
    };
    for value in [Err("gone".to_string()), Ok(json!({}))] {
        let r = page::page_result(&HostPolicy::of(&flow), &write, Instant::now(), value);
        assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
    }
}

#[test]
fn the_page_tier_never_follows_a_redirect() {
    let flow = flow_of(json!({
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
    }));
    let req = prepare_all(&flow, &[]).unwrap().remove(0);
    // The browser stops at the 3xx, so no hop is sent before a check.
    assert!(page_fetch_script(&req, Duration::from_secs(20)).contains(r#""redirect":"manual""#));
    let r = page::page_result(
        &HostPolicy::of(&flow),
        &req,
        Instant::now(),
        Ok(json!({ "status": 302, "redirected": true, "url": "", "text": "" })),
    );
    // A read goes on to the next tier without moving the tier memory.
    assert!(r.skipped && !r.drift && r.stop.is_none(), "{:?}", r.reason);
    let write = PreparedRequest {
        write: true,
        method: "POST".to_string(),
        ..req
    };
    assert!(page_fetch_script(&write, Duration::from_secs(20)).contains(r#""redirect":"manual""#));
}

#[test]
fn the_page_tier_without_a_tab_on_the_site_is_skipped() {
    let flow = flow_of(json!({
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
    }));
    let req = prepare_all(&flow, &[]).unwrap().remove(0);
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
    browser.tab = None;
    let result = block_on(page::send(&flow, &mut browser, &req, far()));
    assert!(!result.ok);
    assert!(result.skipped, "{:?}", result.reason);
    assert!(browser.last_eval.is_none());
    // Skipping a tier says nothing about the site.
    assert!(!result.drift);
}

#[test]
fn a_write_is_never_retried_by_the_in_page_fetch() {
    let write = PreparedRequest {
        method: "POST".to_string(),
        expect: Expect::default(),
        write: true,
        ..prepared("s1r1")
    };
    let script = page_fetch_script(&write, Duration::from_secs(20));
    assert!(!script.contains("catch"), "{script}");
    assert_eq!(script.matches("fetch(").count(), 1, "{script}");
    let read = page_fetch_script(&prepared("s1r1"), Duration::from_secs(20));
    assert!(read.contains("catch"));
    let clamped = page_fetch_script(&prepared("s1r1"), Duration::from_secs(u64::MAX / 1000));
    assert!(clamped.contains(&i32::MAX.to_string()), "{clamped}");
}

#[test]
fn the_page_tier_needs_a_tab_on_the_flows_site() {
    let flow = flow_of(json!({ "startUrl": "https://example.com/" }));
    for (tab, ok) in [
        (None, false),
        (Some("https://evil.test/"), false),
        (Some("https://app.example.com/x"), true),
    ] {
        assert_eq!(tab_on_site(&flow, tab).is_ok(), ok, "{tab:?}");
    }
    let err = tab_on_site(&flow, None).unwrap_err();
    assert!(
        err.contains("example.com") && err.contains("open the flow's site"),
        "{err}"
    );
}

#[test]
fn an_in_page_read_redirected_off_the_site_is_refused() {
    let flow = click_flow();
    let req = PreparedRequest {
        url: "https://a.test/items".to_string(),
        ..prepared("s1r1")
    };
    let answer = |url: &str| {
        let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).answering_in_page(
            json!({ "status": 200, "text": r#"{"data":[{"id":1}]}"#, "url": url }),
        );
        block_on(page::send(&flow, &mut browser, &req, far()))
    };
    for off in ["https://evil.test/x", "not a url"] {
        let r = answer(off);
        assert!(
            !r.ok && !r.drift && r.stop.is_none(),
            "{off}: {:?}",
            r.reason
        );
        assert_eq!(r.status, Some(200));
        assert!(
            r.reason.as_deref().unwrap_or("").contains(off),
            "{:?}",
            r.reason
        );
    }
    // The site's own hosts, and no URL at all (an opaque redirect), pass.
    for ok in ["https://a.test/items", "https://api.a.test/v2/items", ""] {
        let r = answer(ok);
        assert!(r.ok, "{ok}: {:?}", r.reason);
    }
}

#[test]
fn a_replay_with_a_poll_after_every_command_ends_by_the_run_deadline() {
    let flow = flow_of(json!({ "steps": [
            { "command": { "action": "click", "selector": "#a" } },
            { "command": { "action": "click", "selector": "#b" } },
            { "command": { "action": "click", "selector": "#c" } }
        ] }));
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).polling("https://api.a.test/poll");
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_millis(400),
        started + Duration::from_millis(1000),
    ))
    .ok()
    .unwrap();
    // Four commands at 400ms each would be 1600ms.
    assert!(
        started.elapsed() < Duration::from_millis(1300),
        "{:?}",
        started.elapsed()
    );
    assert!(run.failure.is_some());
}

#[test]
fn a_replayed_command_cannot_outlast_the_run_deadline() {
    let flow = click_flow();
    // Each command takes 5s; the run has 400ms.
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).slow(Duration::from_secs(5));
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(20),
        soon(400),
    ))
    .ok()
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(run.out_of_time(), "{:?}", run.failure);
}

#[test]
fn a_replayed_wait_is_stamped_with_the_time_left() {
    let flow = flow_of(json!({ "steps": [
            { "command": { "action": "wait", "selector": "#late", "timeout": 60000 } },
            { "command": { "action": "wait", "selector": "#other" } }
        ] }));
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
    block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(20),
        soon(5000),
    ))
    .ok()
    .unwrap();
    let waits: Vec<_> = browser
        .ran
        .iter()
        .filter(|cmd| cmd["action"] == "wait")
        .collect();
    assert_eq!(waits.len(), 2, "{:?}", browser.ran);
    for cmd in waits {
        assert!(matches!(cmd["timeout"].as_u64(), Some(1..=5000)), "{cmd}");
    }
}

#[test]
fn a_read_that_runs_out_of_time_is_not_drift() {
    let flow = click_flow();
    let req = PreparedRequest {
        url: "https://a.test/items".to_string(),
        ..prepared("s1r1")
    };
    let ledger = WriteLedger::default();
    let ctx = SendCtx {
        ledger: &ledger,
        wanted: &[],
    };
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).polling("https://api.a.test/poll");
    let mut run = None;
    let r = block_on(replay::send(
        &flow,
        &[],
        &mut browser,
        &mut run,
        &req,
        &ctx,
        soon(300),
    ));
    assert!(!r.ok && !r.drift && !r.skipped, "{:?}", r.reason);
    assert!(
        r.reason.as_deref().unwrap_or("").contains("time is up"),
        "{:?}",
        r.reason
    );
    let mut flow = flow;
    flow.verified_at = Some("then".to_string());
    let results = [r];
    assert!(!unverify_on_shape_change(&mut flow, &results));
    let outcome = RunOutcome::failed(&results, &flow);
    assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
}

#[test]
fn the_page_tier_cannot_outlast_the_run_deadline() {
    let flow = click_flow();
    let req = PreparedRequest {
        url: "https://a.test/items".to_string(),
        ..prepared("s1r1")
    };
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new())
        .answering_in_page(json!({ "status": 200, "text": "{}" }))
        .slow(Duration::from_secs(5));
    let started = Instant::now();
    let r = block_on(page::send(&flow, &mut browser, &req, soon(300)));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(!r.ok && !r.drift, "{:?}", r.reason);
    // A write that may have gone out is unknown.
    let write = PreparedRequest {
        write: true,
        method: "POST".to_string(),
        ..req
    };
    let r = block_on(page::send(&flow, &mut browser, &write, soon(300)));
    assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
}

#[test]
fn the_http_tier_cannot_outlast_the_run_deadline() {
    use crate::native::test_wire::{spawn_http, HttpReply};

    block_on(async {
        let server = spawn_http(|_| HttpReply::Hang).await;
        let url = format!("http://127.0.0.1:{}/x", server.port);
        let flow = flow_of(json!({ "startUrl": url }));
        let client = http_client(None, &flow).await.unwrap();
        let req = PreparedRequest {
            url,
            ..prepared("s1r1")
        };

        let started = Instant::now();
        let result = run_http(&client, &req, None, None, soon(400)).await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(!result.ok && !result.drift, "{:?}", result.reason);
        assert_eq!(server.requests().len(), 1);

        let result = run_http(&client, &req, None, None, Instant::now()).await;
        assert!(!result.ok && !result.drift, "{:?}", result.reason);
        assert!(
            result
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("time is up"),
            "{:?}",
            result.reason
        );
        assert_eq!(server.requests().len(), 1);
    });
}

#[test]
fn http_preflight_obeys_the_run_deadline_before_sending() {
    block_on(async {
        let flow = flow_of(json!({}));
        let client = http_client(None, &flow).await.unwrap();
        for lookup in ["cookies", "routes"] {
            for write in [false, true] {
                let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
                browser.preflight_hangs = Some(lookup);
                let req = PreparedRequest {
                    write,
                    method: if write { "POST" } else { "GET" }.to_string(),
                    ..prepared("s1r1")
                };
                let result = tokio::time::timeout(
                    Duration::from_secs(1),
                    http::send(&client, &mut browser, &req, soon(20)),
                )
                .await
                .expect("HTTP preflight must stop at the run deadline");
                assert!(!result.ok && !result.drift && !result.transport);
                assert_eq!(result.status, None);
                assert_eq!(result.stop, None, "write was never sent");
                assert!(result.reason.unwrap().contains("time is up"));
            }
        }
    });
}

#[test]
fn page_send_aborts_in_page_fetch_at_run_budget() {
    block_on(async {
        let flow = flow_of(json!({}));
        for write in [false, true] {
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).answering_in_page(
                    json!({ "status": 200, "redirected": false, "url": "https://a.test/", "text": "{}" }),
                );
            let req = PreparedRequest {
                write,
                method: if write { "POST" } else { "GET" }.to_string(),
                ..prepared("s1r1")
            };
            let _ = page::send(&flow, &mut browser, &req, soon(500)).await;
            let script = browser.last_eval.expect("page::send must evaluate fetch");
            assert!(script.contains("AbortController"), "{script}");
            assert!(script.contains("controller.abort"), "{script}");
            assert!(script.contains("clearTimeout"), "{script}");
            assert!(script.contains("signal: controller.signal"), "{script}");
            if !write {
                assert!(script.contains("controller.signal.aborted"), "{script}");
            }
        }
    });
}

#[test]
fn reading_the_tab_url_cannot_outlast_the_run_deadline() {
    let flow = click_flow();
    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).hanging_tab();
    let started = Instant::now();
    let run = block_on(replay::capture(
        &flow,
        &[],
        &mut browser,
        &[],
        Duration::from_secs(20),
        soon(300),
    ))
    .ok()
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(run.out_of_time(), "{:?}", run.failure);
    // The page tier reads the tab first.
    let req = PreparedRequest {
        url: "https://a.test/items".to_string(),
        ..prepared("s1r1")
    };
    let started = Instant::now();
    let r = block_on(page::send(&flow, &mut browser, &req, soon(300)));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(!r.ok && !r.drift, "{:?}", r.reason);
}

/// Serve headers and part of a body, then leave the socket open until the
/// client's attempt ends. Dropping the serving future closes the socket.
async fn request_with_stalled_body(write: bool) -> (Flow, TierResult) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/x", listener.local_addr().unwrap());
    let flow = flow_of(json!({ "startUrl": url }));
    let client = http_client(None, &flow).await.unwrap();
    let req = PreparedRequest {
        url,
        write,
        method: if write { "POST" } else { "GET" }.to_string(),
        ..prepared("s1r1")
    };
    let mut started_body = false;
    let result = tokio::select! {
        result = run_http(&client, &req, None, None, soon(500)) => result,
        () = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            assert_ne!(stream.read(&mut buf).await.unwrap(), 0);
            stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"a\"",
            ).await.unwrap();
            started_body = true;
            std::future::pending::<()>().await;
        } => unreachable!(),
    };
    assert!(
        started_body,
        "the timeout must occur after the response begins"
    );
    (flow, result)
}

#[test]
fn a_body_that_stalls_past_the_run_deadline_is_not_drift() {
    let started = Instant::now();
    let (mut flow, r) = block_on(request_with_stalled_body(false));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(!r.ok && !r.drift, "{:?}", r.reason);
    flow.verified_at = Some("then".to_string());
    finish_run(&mut flow, &[r], "now", 1, &Shape::default());
    assert_eq!(flow.verified_at.as_deref(), Some("then"));
}

#[test]
fn a_write_body_that_stalls_is_unknown() {
    let (_, r) = block_on(request_with_stalled_body(true));
    assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
}
