use super::*;

fn in_ms(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

#[test]
fn authorizer_output_is_interpreted() {
    assert_eq!(
        interpret_output(true, "{\"signed_in\":true}\n", "bc_1"),
        Ok(true)
    );
    assert_eq!(
        interpret_output(true, "noise\n{\"signed_in\":false}", "bc_1"),
        Ok(false)
    );
    assert_eq!(
        interpret_output(false, "{\"error\":\"insufficient_scope\"}", "bc_1").unwrap_err(),
        "poppy:insufficient_scope: The authorizer reported an error"
    );
}

#[test]
fn malformed_authorizer_output_is_authorizer_failed() {
    for (success, stdout) in [
        (true, ""),
        (true, "{\"signed_in\":\"yes\"}"),
        (false, ""),
        (false, "not json"),
        (false, "{\"error\":\"\"}"),
        (false, "{\"error\":\"leak_bc_1\"}"),
    ] {
        let err = interpret_output(success, stdout, "bc_1").unwrap_err();
        assert!(
            err.starts_with("poppy:authorizer_failed: "),
            "{stdout}: {err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_authorizer_gets_one_json_line_in_its_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("marker"), "").unwrap();
    let script = "read line; case \"$line\" in *bc_1*) [ -f marker ] && \
                      echo '{\"signed_in\":true}' || echo '{\"signed_in\":false}';; esac";
    let cwd = dir.path().to_str().unwrap();
    let input = json!({ "code": "bc_1" });
    assert_eq!(
        run_authorizer(script, Some(cwd), &input, "bc_1", in_ms(5_000)).await,
        Ok(true)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_slow_authorizer_is_stopped_at_the_timeout() {
    let started = std::time::Instant::now();
    let err = run_authorizer("sleep 5", None, &json!({}), "bc_1", in_ms(100))
        .await
        .unwrap_err();
    assert!(
        err.contains("did not finish before the join timed out"),
        "{err}"
    );
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn same_resource_ignores_fragments() {
    assert!(same_resource("http://h/a#x", "http://h/a"));
    assert!(!same_resource("http://h/", "http://h/a"));
}

fn landing_params(status: Option<i64>, url: &str, resource: &str, frame: &str) -> Value {
    let mut params = json!({
        "frameId": frame,
        "resourceType": resource,
        "request": { "url": url },
    });
    if let Some(status) = status {
        params["responseStatusCode"] = json!(status);
    }
    params
}

fn armed_landing() -> LandingState {
    LandingState::Armed {
        session_id: "S1".to_string(),
        frame_id: "F1".to_string(),
        endpoint: "https://example.com/join".to_string(),
    }
}

#[test]
fn landing_decision_unguards_only_the_armed_main_frame_document() {
    let armed = armed_landing();
    assert_eq!(
        landing_decision(
            &armed,
            "S1",
            &landing_params(Some(200), "https://example.com/done", "Document", "F1")
        ),
        LandingDecision::Unguard
    );
    assert_eq!(
        landing_decision(
            &armed,
            "S1",
            &landing_params(Some(200), "https://example.com/other", "Script", "F1")
        ),
        LandingDecision::Ignore
    );
    assert_eq!(
        landing_decision(
            &armed,
            "S1",
            &landing_params(Some(200), "https://example.com/done", "Document", "F2")
        ),
        LandingDecision::Ignore
    );
    assert_eq!(
        landing_decision(
            &armed,
            "S2",
            &landing_params(Some(200), "https://example.com/done", "Document", "F1")
        ),
        LandingDecision::Ignore
    );
}

#[test]
fn landing_decision_ignores_redirects_empty_responses_and_other_schemes() {
    let armed = armed_landing();
    for status in [302, 204, 205] {
        assert_eq!(
            landing_decision(
                &armed,
                "S1",
                &landing_params(Some(status), "https://example.com/done", "Document", "F1")
            ),
            LandingDecision::Ignore,
            "{status}"
        );
    }
    assert_eq!(
        landing_decision(
            &armed,
            "S1",
            &landing_params(Some(200), "data:text/html,landed", "Document", "F1")
        ),
        LandingDecision::Ignore
    );
}

#[test]
fn landing_decision_disarms_on_an_error_or_the_endpoint_itself() {
    let armed = armed_landing();
    let mut error = landing_params(Some(200), "https://example.com/done", "Document", "F1");
    error["responseErrorReason"] = json!("Aborted");
    assert_eq!(
        landing_decision(&armed, "S1", &error),
        LandingDecision::Disarm
    );
    assert_eq!(
        landing_decision(
            &armed,
            "S1",
            &landing_params(Some(200), "https://example.com/join#form", "Document", "F1")
        ),
        LandingDecision::Disarm
    );
}

#[test]
fn landing_decision_ignores_every_state_that_is_not_armed() {
    let params = landing_params(Some(200), "https://example.com/done", "Document", "F1");
    for state in [
        LandingState::Idle,
        LandingState::Unguarding,
        LandingState::Unguarded,
        LandingState::Disarmed,
    ] {
        assert_eq!(
            landing_decision(&state, "S1", &params),
            LandingDecision::Ignore,
            "{state:?}"
        );
    }
}

#[tokio::test]
async fn a_public_join_refuses_a_response_from_a_non_public_address() {
    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    guard.record_remote_address(
        "s1",
        &json!({ "requestId": "n1", "response": { "remoteIPAddress": "127.0.0.1" } }),
    );
    // No address-space report arrives, so the connected address decides.
    assert!(!guard.admits_response("s1", "n1", Some(200)).await);
    assert!(guard.blocked().is_some());

    let guard = JoinGuard::new("s2", false, in_ms(5_000));
    guard.record_remote_address(
        "s2",
        &json!({ "requestId": "n2", "response": { "remoteIPAddress": "93.184.216.34" } }),
    );
    assert!(guard.admits_response("s2", "n2", Some(200)).await);
    assert!(guard.blocked().is_none());

    // Another session's evidence never answers for this one.
    let guard = JoinGuard::new("s3", false, in_ms(5_000));
    guard.record_remote_address(
        "other",
        &json!({ "requestId": "n3", "response": { "remoteIPAddress": "127.0.0.1" } }),
    );
    assert!(guard.admits_response("s3", "n3", Some(200)).await);
}

fn response_event(
    url: &str,
    remote: &str,
    port: u64,
    extra: Value,
) -> super::super::cdp::types::CdpEvent {
    let mut response = json!({
        "url": url,
        "remoteIPAddress": remote,
        "remotePort": port,
        "status": 200,
    });
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            response[key] = value.clone();
        }
    }
    super::super::cdp::types::CdpEvent {
        method: "Network.responseReceived".to_string(),
        params: json!({ "requestId": "n1", "type": "Document", "response": response }),
        session_id: Some("s1".to_string()),
    }
}

/// A public join reaches every destination through its egress proxy, so a
/// response delivered by a plain network hop fails the join. A proxied
/// connection, a cached response, and a local join are not refused.
#[tokio::test]
async fn checkpoint_refuses_a_response_that_skipped_the_egress_proxy() {
    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
    tx.try_send(response_event(
        "https://example.com/collect?code=bc_secret",
        "203.0.113.5",
        443,
        json!({}),
    ))
    .unwrap();
    let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
    assert!(err.starts_with("poppy:request_blocked: "), "{err}");
    assert!(err.contains("https://example.com"), "{err}");
    assert!(
        !err.contains("collect") && !err.contains("bc_secret"),
        "the refusal must not carry the path or query: {err}"
    );

    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    guard.set_proxy_port(43210);
    let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
    tx.try_send(response_event(
        "https://example.com/done",
        "127.0.0.1",
        43210,
        json!({}),
    ))
    .unwrap();
    assert!(guard.checkpoint(&mut rx, None).await.is_ok());

    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
    tx.try_send(response_event(
        "https://example.com/done",
        "203.0.113.5",
        443,
        json!({ "fromDiskCache": true }),
    ))
    .unwrap();
    assert!(guard.checkpoint(&mut rx, None).await.is_ok());

    let guard = JoinGuard::new("s1", true, in_ms(5_000));
    let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
    tx.try_send(response_event(
        "https://example.com/done",
        "203.0.113.5",
        443,
        json!({}),
    ))
    .unwrap();
    assert!(guard.checkpoint(&mut rx, None).await.is_ok());

    // A redirect hop reported on Network.requestWillBeSent that skipped the
    // egress proxy must also block the join without leaking query/path.
    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    guard.set_proxy_port(43210);
    let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
    tx.try_send(super::super::cdp::types::CdpEvent {
        method: "Network.requestWillBeSent".to_string(),
        params: json!({
            "redirectResponse": {
                "url": "https://example.com/hop?code=bc_secret",
                "remoteIPAddress": "203.0.113.5",
                "remotePort": 443,
            }
        }),
        session_id: Some("s1".to_string()),
    })
    .unwrap();
    let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
    assert!(err.starts_with("poppy:request_blocked: "), "{err}");
    assert!(!err.contains("bc_secret"), "{err}");
}

#[test]
fn landing_decision_ignores_attachment_downloads() {
    let state = LandingState::Armed {
        session_id: "s1".to_string(),
        frame_id: "f1".to_string(),
        endpoint: "https://example.com/join".to_string(),
    };
    let params = json!({
        "frameId": "f1",
        "resourceType": "Document",
        "responseStatusCode": 200,
        "request": { "url": "https://example.com/download" },
        "responseHeaders": [
            { "name": "Content-Disposition", "value": "attachment; filename=\"a.bin\"" }
        ]
    });
    assert_eq!(
        landing_decision(&state, "s1", &params),
        LandingDecision::Ignore
    );
}

fn binding_event(payload: String) -> super::super::cdp::types::CdpEvent {
    super::super::cdp::types::CdpEvent {
        method: "Runtime.bindingCalled".to_string(),
        params: json!({ "name": POPPY_NET_BINDING, "payload": payload }),
        session_id: Some("s1".to_string()),
    }
}

fn websocket_binding(url: &str) -> super::super::cdp::types::CdpEvent {
    binding_event(json!({ "api": "WebSocket", "url": url }).to_string())
}

#[tokio::test]
async fn checkpoint_stops_at_the_first_blocked_request() {
    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    tx.try_send(websocket_binding("ws://127.0.0.1:8000/ws"))
        .unwrap();
    tx.try_send(websocket_binding("ws://127.0.0.1:8001/ws"))
        .unwrap();
    let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
    assert!(err.starts_with("poppy:request_blocked: "), "{err}");
    assert_eq!(rx.len(), 1, "the remaining event was left queued");
}

#[tokio::test]
async fn checkpoint_blocks_excessive_and_oversized_binding_events() {
    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
    for _ in 0..=MAX_BINDING_EVENTS {
        tx.try_send(websocket_binding("wss://93.184.216.34/ws"))
            .unwrap();
    }
    let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
    assert!(
        err.contains("exceeded the network guard event limit"),
        "{err}"
    );

    let guard = JoinGuard::new("s1", false, in_ms(5_000));
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    tx.try_send(binding_event("x".repeat(MAX_BINDING_PAYLOAD_BYTES + 1)))
        .unwrap();
    let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
    assert!(err.contains("oversized network guard event"), "{err}");
}

/// Fake CDP endpoint that accepts one connection and answers every command.
async fn spawn_idle_cdp_server() -> String {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(command) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let reply = json!({ "id": command["id"], "result": {} });
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    url
}

#[cfg(unix)]
#[tokio::test]
async fn a_confirmed_kill_clears_the_guard_after_a_failed_join() {
    let url = spawn_idle_cdp_server().await;
    let client = super::super::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut state = DaemonState::new();
    state.browser = Some(
        super::super::browser::BrowserManager::for_test_with_process(
            client,
            url,
            super::super::browser::BrowserProcess::Chrome(
                super::super::cdp::chrome::ChromeProcess::for_test(child),
            ),
        ),
    );
    let guard = JoinGuard::for_test("s1");
    *state.poppy_guard.write().await = Some(guard.clone());

    guard.begin_teardown().await;
    let closed = super::super::actions::close_browser_after_failed_join(&mut state).await;
    let err =
        finish_failed_join_cleanup(&mut state, &guard, closed, Err(fail("join_failed", "boom")))
            .await
            .unwrap_err();

    assert!(
        !crate::connection::is_pid_alive(pid),
        "the browser must be dead and reaped"
    );
    assert!(state.browser.is_none());
    assert!(
        state.poppy_guard.read().await.is_none(),
        "the guard clears once the kill is confirmed"
    );
    assert_eq!(guard.phase(), GuardPhase::Released);
    assert!(
        err.contains("closed the browser because a join page did not unload"),
        "{err}"
    );
}

#[tokio::test]
async fn an_unconfirmed_kill_keeps_the_guard_in_teardown() {
    let mut state = DaemonState::new();
    let guard = JoinGuard::for_test("s1");
    *state.poppy_guard.write().await = Some(guard.clone());
    guard.begin_teardown().await;

    let err = finish_failed_join_cleanup(
        &mut state,
        &guard,
        Err("the process would not die".to_string()),
        Err(fail("join_failed", "boom")),
    )
    .await
    .unwrap_err();

    assert_eq!(guard.phase(), GuardPhase::TearingDown);
    assert!(
        state.poppy_guard.read().await.is_some(),
        "the guard stays while the process is not confirmed dead"
    );
    assert!(err.contains("the process would not die"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn join_refuses_unverified_webrtc_before_creating_a_context() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut commands = Vec::new();
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message {
                commands.push(text);
            }
        }
        commands
    });
    let client = super::super::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(
        super::super::browser::BrowserManager::for_test_with_process(
            client,
            url,
            super::super::browser::BrowserProcess::Chrome(
                super::super::cdp::chrome::ChromeProcess::for_test(child),
            ),
        ),
    );
    let deadline = in_ms(5_000);
    let guard = JoinGuard::pending(false, deadline);
    let mut proxy = super::super::poppy_proxy::PoppyProxy::start(
        false,
        state.domain_filter.clone(),
        guard.clone(),
        deadline,
    )
    .await
    .unwrap();
    let refused = handle_join(
        &json!({
            "authorizer": "true",
            "url": "http://127.0.0.1:1/",
        }),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(
        refused.contains("verified WebRTC UDP confinement"),
        "{refused}"
    );
    assert!(state.browser.is_some());
    let result = prepare_join_tab(&mut state, &proxy, &guard, deadline).await;
    let (context, error) = match result {
        Err(error) => error,
        Ok(_) => panic!("unverified WebRTC must not be admitted"),
    };
    assert!(context.is_none());
    assert!(error.contains("verified WebRTC UDP confinement"), "{error}");
    proxy.stop();
    state.browser.as_ref().unwrap().client.close().await;
    drop(state);
    let commands = server.await.unwrap();
    assert!(commands.is_empty(), "unexpected CDP setup: {commands:?}");
}

#[tokio::test]
async fn require_preloading_disabled_accepts_disabled_and_rejects_enabled() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    for (session_id, disabled, error) in [
        ("S-1", true, None),
        ("S-1", false, Some("speculative preloading is enabled")),
        (
            "FOREIGN",
            true,
            Some("Timed out verifying that Chrome speculative preloading is disabled"),
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                if command["method"] == "Preload.enable" {
                    let event = json!({
                        "method": "Preload.preloadEnabledStateUpdated",
                        "params": { "disabledByPreference": disabled },
                        "sessionId": session_id,
                    });
                    ws.send(Message::Text(event.to_string())).await.unwrap();
                    let reply = json!({ "id": command["id"], "result": {} });
                    ws.send(Message::Text(reply.to_string())).await.unwrap();
                }
            }
        });
        let client = super::super::cdp::client::CdpClient::connect(&format!("ws://{addr}"))
            .await
            .unwrap();
        let result = require_preloading_disabled(&client, "S-1", in_ms(1_000)).await;
        client.close().await;
        server.await.unwrap();
        if let Some(expected) = error {
            let err = result.unwrap_err();
            assert!(err.contains(expected), "unexpected error: {err}");
        } else {
            result.expect("disabledByPreference=true must be accepted");
        }
    }
}

#[test]
fn a_blocked_other_session_is_excluded_from_guarded_sessions() {
    // Marking an `other` session removes it from normal page/worker
    // sessions so success withdrawal never sends Runtime/Network cleanup.
    let guard = JoinGuard::for_test("s1");
    assert_eq!(guard.adopt("s-other"), AdoptOutcome::Active);
    guard.mark_blocked_other_session("s-other", "T-OTHER");
    assert!(!guard.guards("s-other"));
    assert!(guard.is_blocked_other_session("s-other"));
    assert_eq!(
        guard.blocked_other_target_ids(),
        vec!["T-OTHER".to_string()]
    );
}
