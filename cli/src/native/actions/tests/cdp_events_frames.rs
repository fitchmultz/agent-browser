use super::super::*;
use super::support::{mock_cdp, recording_cdp_server, setup_test_target};
use tokio::net::TcpListener;

#[derive(Clone, Copy)]
enum HistoryTestCase {
    Restore,
    Miss,
    Boundary,
    SameDocument,
    Fallback,
}

async fn history_test_state(
    case: HistoryTestCase,
) -> (DaemonState, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let server_calls = calls.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap();
            let expression = request["params"]["expression"].as_str().unwrap_or("");
            server_calls
                .lock()
                .unwrap()
                .push(if method == "Runtime.evaluate" {
                    expression.to_string()
                } else {
                    method.to_string()
                });
            let mut events = Vec::new();
            let response = match method {
                "Page.getNavigationHistory" if matches!(case, HistoryTestCase::Fallback) => {
                    json!({"id": request["id"], "error": {"code": -32601, "message": "Method not found"}})
                }
                "Page.getNavigationHistory" => json!({"id": request["id"], "result": {
                    "currentIndex": if matches!(case, HistoryTestCase::Boundary) { 0 } else { 1 },
                    "entries": [{"id": 1}, {"id": 2}, {"id": 3}]
                }}),
                "Page.navigateToHistoryEntry" => {
                    match case {
                        HistoryTestCase::Restore => events.push(json!({"method": "Page.frameNavigated", "sessionId": "session", "params": {"frame": {"id": "page", "loaderId": "loader-a"}, "type": "BackForwardCacheRestore"}})),
                        HistoryTestCase::Miss => {
                            events.push(json!({"method": "Page.backForwardCacheNotUsed", "sessionId": "session", "params": {}}));
                            events.push(json!({"method": "Page.frameNavigated", "sessionId": "session", "params": {"frame": {"id": "page", "loaderId": "loader-c"}, "type": "Navigation"}}));
                            events.push(json!({"method": "Page.loadEventFired", "sessionId": "session", "params": {}}));
                        }
                        HistoryTestCase::SameDocument => events.push(json!({"method": "Page.navigatedWithinDocument", "sessionId": "session", "params": {"frameId": "page"}})),
                        _ => {}
                    }
                    json!({"id": request["id"], "result": {}})
                }
                "Runtime.evaluate" if expression == "history.back()" => {
                    events.push(json!({"method": "Page.navigatedWithinDocument", "sessionId": "session", "params": {"frameId": "page"}}));
                    json!({"id": request["id"], "error": {"code": -32000, "message": "Inspected target navigated or closed"}})
                }
                "Runtime.evaluate" => {
                    json!({"id": request["id"], "result": {"result": {"type": "string", "value": "https://example.com/"}}})
                }
                _ => json!({"id": request["id"], "result": {}}),
            };
            for event in events {
                if ws.send(Message::Text(event.to_string())).await.is_err() {
                    return;
                }
            }
            if ws.send(Message::Text(response.to_string())).await.is_err() {
                return;
            }
        }
    });
    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    browser.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "page".to_string(),
        session_id: "session".to_string(),
        url: "https://example.com/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let mut state = DaemonState::new();
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);
    state
        .ref_map
        .observe_document("session", None, Some("loader-a"));
    state.ref_map.set_main_frame("session", "page");
    state
        .ref_map
        .add("e1".to_string(), Some(42), "button", "Save", None);
    state.ref_map.bind_document("e1", "loader-a");
    if matches!(case, HistoryTestCase::Restore | HistoryTestCase::Miss) {
        state.ref_map.on_page_leave("session");
        state
            .ref_map
            .observe_document("session", None, Some("loader-b"));
        state
            .ref_map
            .add("e2".to_string(), Some(43), "button", "Next", None);
        state.ref_map.bind_document("e2", "loader-b");
    }
    (state, calls)
}

#[tokio::test]
async fn history_bfcache_restore_reactivates_refs_without_load_event() {
    let (mut state, _) = history_test_state(HistoryTestCase::Restore).await;
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(1),
        handle_history(&mut state, -1),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["refsValid"], true);
    assert_eq!(
        state
            .ref_map
            .resolve_entry("session", "e1")
            .unwrap()
            .backend_node_id,
        Some(42)
    );
}

#[tokio::test]
async fn history_bfcache_miss_invalidates_refs_after_load() {
    let (mut state, _) = history_test_state(HistoryTestCase::Miss).await;
    let result = handle_history(&mut state, -1).await.unwrap();
    assert_eq!(result["refsValid"], false);
    assert!(state.ref_map.resolve_entry("session", "e2").is_err());
}

#[tokio::test]
async fn history_boundary_preserves_refs_without_navigation() {
    let (mut state, calls) = history_test_state(HistoryTestCase::Boundary).await;
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(1),
        handle_history(&mut state, -1),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["refsValid"], true);
    assert!(state.ref_map.resolve_entry("session", "e1").is_ok());
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call == "Page.navigateToHistoryEntry"));
}

#[tokio::test]
async fn history_same_document_forward_preserves_refs() {
    let (mut state, _) = history_test_state(HistoryTestCase::SameDocument).await;
    let result = handle_history(&mut state, 1).await.unwrap();
    assert_eq!(result["refsValid"], true);
    assert!(state.ref_map.resolve_entry("session", "e1").is_ok());
}

#[tokio::test]
async fn history_same_document_uses_frame_tree_not_target_id() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    for provide_frame_tree in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let method = request["method"].as_str().unwrap_or_default();
                let mut events = Vec::new();
                let response = match method {
                    "Page.getFrameTree" if provide_frame_tree => json!({
                        "id": request["id"],
                        "result": {
                            "frameTree": {
                                "frame": { "id": "frame-main", "loaderId": "loader-a" }
                            }
                        }
                    }),
                    "Page.getFrameTree" => json!({
                        "id": request["id"],
                        "error": { "code": -32601, "message": "Method not found" }
                    }),
                    "Page.getNavigationHistory" => json!({
                        "id": request["id"],
                        "result": {
                            "currentIndex": 1,
                            "entries": [
                                { "id": 1, "url": "https://example.com/#a" },
                                { "id": 2, "url": "https://example.com/#b" }
                            ]
                        }
                    }),
                    "Page.navigateToHistoryEntry" => {
                        if provide_frame_tree {
                            events.push(json!({
                                "method": "Page.navigatedWithinDocument",
                                "sessionId": "session",
                                "params": { "frameId": "frame-child" }
                            }));
                        }
                        events.push(json!({
                            "method": "Page.navigatedWithinDocument",
                            "sessionId": "session",
                            "params": { "frameId": "frame-main" }
                        }));
                        json!({ "id": request["id"], "result": {} })
                    }
                    "Runtime.evaluate" => json!({
                        "id": request["id"],
                        "result": { "result": { "type": "string", "value": "https://example.com/#a" } }
                    }),
                    _ => json!({ "id": request["id"], "result": {} }),
                };
                for event in events {
                    if ws.send(Message::Text(event.to_string())).await.is_err() {
                        return;
                    }
                }
                if ws.send(Message::Text(response.to_string())).await.is_err() {
                    return;
                }
            }
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let mut browser = BrowserManager::for_test(client, url);
        browser.add_page(crate::native::browser::PageInfo {
            tab_id: 1,
            label: None,
            target_id: "target-different-from-frame".to_string(),
            session_id: "session".to_string(),
            url: "https://example.com/#b".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
        let mut state = DaemonState::new();
        state.event_rx = Some(browser.client.subscribe());
        state.browser = Some(browser);

        let result = tokio::time::timeout(
            tokio::time::Duration::from_secs(1),
            handle_history(&mut state, -1),
        )
        .await
        .expect("same-document history step must not stall waiting for target id")
        .unwrap();
        assert_eq!(result["url"], "https://example.com/#a");
        if provide_frame_tree {
            assert_eq!(state.ref_map.main_frame("session"), Some("frame-main"));
        }
    }
}

#[tokio::test]
async fn history_fallback_accepts_target_navigated_error() {
    let (mut state, calls) = history_test_state(HistoryTestCase::Fallback).await;
    let result = handle_history(&mut state, -1).await.unwrap();
    assert_eq!(result["refsValid"], true);
    assert!(calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call == "history.back()"));
}

#[tokio::test]
async fn apply_drained_events_skips_targets_destroyed_in_the_same_batch() {
    let (url, methods, server) = recording_cdp_server("S-SKIP").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));

    let target_info = setup_test_target("T-GONE", "page");
    let drained = DrainedEvents {
        destroyed_targets: vec!["T-GONE".to_string()],
        attached_page_sessions: vec![(target_info.clone(), "S-GONE".to_string())],
        new_targets: vec![TargetCreatedEvent { target_info }],
        ..DrainedEvents::default()
    };

    assert_eq!(state.apply_drained_events(drained).await, Ok(()));
    let browser = state.browser.as_ref().unwrap();
    assert!(browser.pages_list().is_empty());
    assert!(state.tab_notices.is_empty());
    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "a target destroyed in the same batch must not be attached"
    );
    server.abort();
}

#[tokio::test]
async fn direct_page_events_reach_debug_and_webmcp_consumers() {
    use super::super::native_tracing::{
        profiler_start, profiler_stop, trace_start, trace_stop, TracingState,
    };
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut stream_mode = false;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let cmd: Value = serde_json::from_str(&text).unwrap();
            let events = match cmd["method"].as_str().unwrap() {
                "Runtime.evaluate" if cmd["params"]["expression"].is_string() => vec![
                    json!({"method":"Page.javascriptDialogOpening", "params":{"url":"https://page.test/", "type":"confirm", "message":"pending"}}),
                ],
                "Runtime.evaluate" => vec![
                    json!({"sessionId":"other", "method":"Runtime.consoleAPICalled", "params":{"args":[{"type":"string", "value":"wrong page"}]}}),
                    json!({"method":"Runtime.consoleAPICalled", "params":{"args":[{"type":"string", "value":"from the page"}]}}),
                    json!({"method":"Network.requestWillBeSent", "params":{"requestId":"r1", "request":{"url":"https://page.test/"}}}),
                    json!({"method":"WebMCP.toolsAdded", "params":{"tools":[{"name":"search", "frameId":"frame"}]}}),
                ],
                "Runtime.releaseObject" => vec![
                    json!({"method":"WebMCP.toolsRemoved", "params":{"tools":[{"name":"search", "frameId":"frame"}]}}),
                ],
                "Tracing.start" => {
                    stream_mode = cmd["params"]["transferMode"] == "ReturnAsStream";
                    vec![]
                }
                "Tracing.end" if stream_mode => vec![
                    json!({"sessionId":"other", "method":"Tracing.tracingComplete", "params":{}}),
                    json!({"method":"Tracing.tracingComplete", "params":{"stream":"trace"}}),
                ],
                "Tracing.end" => vec![
                    json!({"sessionId":"other", "method":"Tracing.tracingComplete", "params":{}}),
                    json!({"method":"Tracing.dataCollected", "params":{"value":[{"name":"marker"}]}}),
                    json!({"method":"Tracing.tracingComplete", "params":{}}),
                ],
                _ => vec![],
            };
            let result = if cmd["method"] == "IO.read" {
                json!({"data":"{\"traceEvents\":[{\"name\":\"marker\"}]}", "eof":true})
            } else {
                json!({})
            };
            let response = json!({"id":cmd["id"], "result":result});
            for event in events.into_iter().chain([response]) {
                ws.send(event.to_string().into()).await.unwrap();
            }
        }
    });
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::connect_cdp_direct(&url).await.unwrap());
    let client = state.browser.as_ref().unwrap().client.clone();
    state.subscribe_to_browser_events();
    state.har_recording = true;
    state.request_tracking = true;
    let (add, remove) = ("Runtime.evaluate", "Runtime.releaseObject");
    client.send_command_no_params(add, None).await.unwrap();
    state.drain_cdp_events();
    assert_eq!(state.event_tracker.console_entries().len(), 1);
    assert_eq!(
        state.event_tracker.console_entries()[0].text,
        "from the page"
    );
    assert_eq!(state.tracked_requests.len(), 1);
    assert_eq!(state.har_entries.len(), 1);
    assert_eq!(state.webmcp.tools("").unwrap()[0].name, "search");
    client.send_command_no_params(remove, None).await.unwrap();
    state.drain_cdp_events();
    assert!(state.webmcp.tools("").unwrap().is_empty());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trace.json");
    let path_str = path.to_str();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut trace = TracingState::new();
        for profile in [false, true] {
            if profile {
                profiler_start(&client, "", &mut trace, None).await.unwrap();
                profiler_stop(&client, "", &mut trace, path_str)
                    .await
                    .unwrap();
            } else {
                trace_start(&client, "", &mut trace).await.unwrap();
                trace_stop(&client, "", &mut trace, path_str).await.unwrap();
            }
            let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["traceEvents"], json!([{"name":"marker"}]));
        }
    })
    .await
    .unwrap();

    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({"expression":"setTimeout(() => confirm('pending'), 0)"})),
            None,
        )
        .await
        .unwrap();
    state.drain_cdp_events();
    assert_eq!(
        handle_dialog(&json!({"response":"status"}), &mut state)
            .await
            .unwrap(),
        json!({"hasDialog":true, "type":"confirm", "message":"pending"})
    );
    close_current_browser(&mut state).await.unwrap();
    assert_eq!(
        handle_dialog(&json!({"response":"status"}), &mut state)
            .await
            .unwrap(),
        json!({"hasDialog":false})
    );
    server.abort();
}

#[test]
fn test_iframe_network_events_are_scoped_to_active_page_sessions() {
    let active_sessions = HashSet::from(["active-iframe".to_string()]);

    assert!(is_active_iframe_network_event(
        "Network.requestWillBeSent",
        Some("active-iframe"),
        true,
        &active_sessions,
    ));
    assert!(!is_active_iframe_network_event(
        "Network.requestWillBeSent",
        Some("background-iframe"),
        true,
        &active_sessions,
    ));
    assert!(!is_active_iframe_network_event(
        "Runtime.consoleAPICalled",
        Some("active-iframe"),
        true,
        &active_sessions,
    ));
    assert!(!is_active_iframe_network_event(
        "Network.requestWillBeSent",
        Some("active-iframe"),
        false,
        &active_sessions,
    ));
}

#[test]
fn test_active_frame_scope_tracks_top_level_and_iframe_changes() {
    assert!(!active_frame_scope_may_have_changed(
        &DrainedEvents::default(),
        false,
        false
    ));

    // A page that closes in the background must not cost the unchanged
    // active tab a frame-tree probe; only a new active session does.
    let mut destroyed_page = DrainedEvents::default();
    destroyed_page
        .destroyed_targets
        .push("page-target".to_string());
    assert!(!active_frame_scope_may_have_changed(
        &destroyed_page,
        false,
        false
    ));
    assert!(active_frame_scope_may_have_changed(
        &destroyed_page,
        true,
        false
    ));

    let mut attached_iframe = DrainedEvents::default();
    attached_iframe
        .attached_iframe_sessions
        .push(("frame".to_string(), "session".to_string()));
    assert!(active_frame_scope_may_have_changed(
        &attached_iframe,
        false,
        false
    ));

    // A detached session only matters when it was part of the active
    // tab's frame scope.
    let mut detached_session = DrainedEvents::default();
    detached_session
        .detached_iframe_sessions
        .push("background-iframe".to_string());
    assert!(!active_frame_scope_may_have_changed(
        &detached_session,
        false,
        false
    ));
    assert!(active_frame_scope_may_have_changed(
        &detached_session,
        false,
        true
    ));
}

#[test]
fn drain_drops_targets_destroyed_in_the_same_batch() {
    let mut state = DaemonState::new();
    let (events, receiver) = broadcast::channel(16);
    state.event_rx = Some(receiver);

    events
        .send(CdpEvent {
            method: "Target.targetInfoChanged".to_string(),
            params: json!({"targetInfo":{"targetId":"closed","type":"page","title":"","url":"https://example.com/","attached":false}}),
            session_id: None,
        })
        .unwrap();
    events
        .send(CdpEvent {
            method: "Target.targetDestroyed".to_string(),
            params: json!({"targetId":"closed"}),
            session_id: None,
        })
        .unwrap();

    let drained = state.drain_cdp_events();
    assert!(drained.new_targets.is_empty());
    assert_eq!(drained.destroyed_targets, vec!["closed".to_string()]);
}

#[test]
fn drain_drops_sessions_detached_in_the_same_batch() {
    let mut state = DaemonState::new();
    let (events, receiver) = broadcast::channel(16);
    state.event_rx = Some(receiver);

    events
        .send(CdpEvent {
            method: "Target.attachedToTarget".to_string(),
            params: json!({"sessionId":"old","targetInfo":{"targetId":"w","type":"service_worker","title":"","url":"https://example.com/sw.js","attached":true},"waitingForDebugger":true}),
            session_id: None,
        })
        .unwrap();
    events
        .send(CdpEvent {
            method: "Target.detachedFromTarget".to_string(),
            params: json!({"sessionId":"old","targetId":"w"}),
            session_id: None,
        })
        .unwrap();
    events
        .send(CdpEvent {
            method: "Target.attachedToTarget".to_string(),
            params: json!({"sessionId":"new","targetInfo":{"targetId":"w","type":"service_worker","title":"","url":"https://example.com/sw.js","attached":true},"waitingForDebugger":true}),
            session_id: None,
        })
        .unwrap();

    let drained = state.drain_cdp_events();
    assert_eq!(drained.attached_worker_sessions.len(), 1);
    assert_eq!(drained.attached_worker_sessions[0].1, "new");
    assert_eq!(
        drained.waiting_for_debugger_sessions,
        HashSet::from(["new".to_string()])
    );
}

#[test]
fn drain_keeps_discovered_page_when_its_session_detaches() {
    let mut state = DaemonState::new();
    let (events, receiver) = broadcast::channel(16);
    state.event_rx = Some(receiver);

    events
        .send(CdpEvent {
            method: "Target.targetInfoChanged".to_string(),
            params: json!({"targetInfo":{"targetId":"p","type":"page","title":"","url":"https://example.com/","attached":false}}),
            session_id: None,
        })
        .unwrap();
    events
        .send(CdpEvent {
            method: "Target.attachedToTarget".to_string(),
            params: json!({"sessionId":"old","targetInfo":{"targetId":"p","type":"page","title":"","url":"https://example.com/","attached":true},"waitingForDebugger":true}),
            session_id: None,
        })
        .unwrap();
    events
        .send(CdpEvent {
            method: "Target.detachedFromTarget".to_string(),
            params: json!({"sessionId":"old","targetId":"p"}),
            session_id: None,
        })
        .unwrap();

    let drained = state.drain_cdp_events();
    assert!(drained.attached_page_sessions.is_empty());
    assert_eq!(drained.new_targets.len(), 1);
    assert_eq!(drained.new_targets[0].target_info.target_id, "p");
}

/// An iframe that detaches while its session is being prepared is
/// dropped without waiting out the CDP timeout and without closing the
/// browser, even with network controls active (#1991). Frames that were
/// already attached, and ones attached in the same batch, are kept.
#[tokio::test]
async fn iframe_detached_during_setup_is_dropped_without_stalling() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let resumed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let resumed_by_server = resumed.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let session = command["sessionId"].as_str().unwrap_or_default();
            if command["method"] == "Runtime.runIfWaitingForDebugger" {
                resumed_by_server.lock().unwrap().push(session.to_string());
                continue;
            }
            // The short-lived frame is gone before Chrome answers.
            let reply = if session == "S-GONE" {
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S-GONE", "targetId": "F-GONE" }
                })
            } else {
                json!({ "id": command["id"], "result": {} })
            };
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });

    let mut state = DaemonState::new();
    let client = CdpClient::connect(&url).await.unwrap();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));
    *state.proxy_credentials.write().await = Some(("user".into(), "pass".into()));
    state
        .iframe_sessions
        .insert("F-PAY".to_string(), "S-PAY".to_string());

    let drained = DrainedEvents {
        attached_iframe_sessions: vec![
            ("F-GONE".to_string(), "S-GONE".to_string()),
            ("F-NEW".to_string(), "S-NEW".to_string()),
        ],
        ..DrainedEvents::default()
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        state.apply_drained_events(drained),
    )
    .await
    .expect("a detached iframe must not hold up the drain")
    .unwrap();

    assert!(state.browser.is_some(), "the browser must stay open");
    assert_eq!(
        state.iframe_sessions,
        HashMap::from([
            ("F-PAY".to_string(), "S-PAY".to_string()),
            ("F-NEW".to_string(), "S-NEW".to_string()),
        ])
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !resumed.lock().unwrap().contains(&"S-NEW".to_string()) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the live frame should be resumed");
    assert!(!resumed.lock().unwrap().contains(&"S-GONE".to_string()));
}

#[tokio::test]
async fn non_chrome_cdp_sessions_evaluate_inside_the_selected_frame() {
    let (client, calls) = mock_cdp(|request| match request["method"].as_str() {
        Some("Page.getFrameTree") => Ok(json!({
            "frameTree": {
                "frame": { "id": "top", "url": "https://frame.test/" },
                "childFrames": [
                    { "frame": { "id": "frame-1", "parentId": "top", "url": "https://frame.test/" } }
                ]
            }
        })),
        Some("Runtime.evaluate") => Ok(json!({ "result": { "type": "number", "value": 7 } })),
        _ => Ok(json!({})),
    })
    .await;
    let mut browser = BrowserManager::for_test(client, "ws://test".to_string());
    browser.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "page".to_string(),
        session_id: "session".to_string(),
        url: "https://frame.test/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let mut state = DaemonState::new();
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);
    state.engine = "lightpanda".to_string();
    state.active_frame_id = Some("frame-1".to_string());
    state
        .frame_contexts
        .insert(("session".to_string(), "frame-1".to_string()), 7);

    let result = handle_evaluate(&json!({ "script": "6 + 1" }), &mut state)
        .await
        .unwrap();

    assert_eq!(result["result"], 7, "{result}");
    let evaluate = calls
        .lock()
        .unwrap()
        .iter()
        .find(|request| request["method"] == "Runtime.evaluate")
        .cloned()
        .expect("frame evaluation");
    assert_eq!(evaluate["params"]["contextId"], 7);
}

#[test]
fn test_iframe_frame_id_and_attribute() {
    let in_process = json!({
        "node": {
            "nodeName": "IFRAME",
            "attributes": ["id", "f1", "name", "middle", "src", "/child"],
            "contentDocument": { "frameId": "F_IN" }
        }
    });
    assert_eq!(iframe_frame_id(&in_process, "bad").unwrap(), "F_IN");
    assert_eq!(iframe_attribute(&in_process, "name"), Some("middle"));
    assert_eq!(iframe_attribute(&in_process, "id"), Some("f1"));
    assert_eq!(iframe_attribute(&in_process, "missing"), None);

    let oopif = json!({
        "node": {
            "nodeName": "IFRAME",
            "frameId": "F_OUT",
            "attributes": ["id", "cross"]
        }
    });
    assert_eq!(iframe_frame_id(&oopif, "bad").unwrap(), "F_OUT");

    let not_frame = json!({ "node": { "nodeName": "DIV", "frameId": "F_TOP" } });
    assert_eq!(
        iframe_frame_id(&not_frame, "not an iframe").unwrap_err(),
        "not an iframe"
    );
}

#[test]
fn test_is_active_iframe_console_event_filters_methods_and_sessions() {
    let active = HashSet::from(["iframe-active".to_string()]);
    assert!(is_active_iframe_console_event(
        "Runtime.consoleAPICalled",
        Some("iframe-active"),
        &active,
    ));
    assert!(is_active_iframe_console_event(
        "Runtime.exceptionThrown",
        Some("iframe-active"),
        &active,
    ));
    assert!(!is_active_iframe_console_event(
        "Runtime.consoleAPICalled",
        Some("iframe-background"),
        &active,
    ));
    assert!(!is_active_iframe_console_event(
        "Runtime.consoleAPICalled",
        None,
        &active,
    ));
    assert!(!is_active_iframe_console_event(
        "Network.requestWillBeSent",
        Some("iframe-active"),
        &active,
    ));
}

#[tokio::test]
async fn test_drain_cdp_events_prunes_frame_contexts_clears_active_frame_and_buffers_early_oopif_console(
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _ws = tokio_tungstenite::accept_async(stream).await;
            std::future::pending::<()>().await;
        }
    });
    let ws_url = format!("ws://{addr}/devtools/browser/test");
    let client = crate::native::cdp::client::CdpClient::connect(&ws_url)
        .await
        .unwrap();
    let mut mgr = crate::native::browser::BrowserManager::for_test(client, ws_url);
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "t1".to_string(),
        session_id: "s1".to_string(),
        url: "https://example.com/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let mut state = DaemonState::new();
    state.browser = Some(mgr);
    let (tx, rx) = broadcast::channel::<crate::native::cdp::types::CdpEvent>(64);
    state.event_rx = Some(rx);
    state.active_frame_id = Some("child-1".to_string());

    let send = |session_id: Option<&str>, method: &str, params: Value| {
        let _ = tx.send(crate::native::cdp::types::CdpEvent {
            method: method.to_string(),
            params,
            session_id: session_id.map(ToString::to_string),
        });
    };

    // Context created -> tracked, then executionContextDestroyed prunes it.
    send(
        Some("s1"),
        "Runtime.executionContextCreated",
        json!({ "context": { "id": 10, "auxData": { "frameId": "f1", "isDefault": true } } }),
    );
    send(
        Some("s1"),
        "Runtime.executionContextCreated",
        json!({ "context": { "id": 11, "auxData": { "frameId": "f2", "isDefault": true } } }),
    );
    let _ = state.drain_cdp_events();
    assert_eq!(
        state.frame_contexts.get(&("s1".into(), "f1".into())),
        Some(&10)
    );
    assert_eq!(
        state.frame_contexts.get(&("s1".into(), "f2".into())),
        Some(&11)
    );

    send(
        Some("s1"),
        "Runtime.executionContextDestroyed",
        json!({ "executionContextId": 10 }),
    );
    let _ = state.drain_cdp_events();
    assert!(!state
        .frame_contexts
        .contains_key(&("s1".into(), "f1".into())));
    assert_eq!(
        state.frame_contexts.get(&("s1".into(), "f2".into())),
        Some(&11)
    );

    // Page.frameDetached removes that frame's context.
    send(Some("s1"), "Page.frameDetached", json!({ "frameId": "f2" }));
    let _ = state.drain_cdp_events();
    assert!(state.frame_contexts.is_empty());

    // Runtime.executionContextsCleared wipes all contexts for that session.
    send(
        Some("s1"),
        "Runtime.executionContextCreated",
        json!({ "context": { "id": 12, "auxData": { "frameId": "f3", "isDefault": true } } }),
    );
    send(Some("s1"), "Runtime.executionContextsCleared", json!({}));
    let _ = state.drain_cdp_events();
    assert!(state.frame_contexts.is_empty());

    // Top-level Page.frameNavigated on active session clears active_frame_id.
    send(
        Some("s1"),
        "Page.frameNavigated",
        json!({ "frame": { "id": "top", "url": "https://example.com/" } }),
    );
    let _ = state.drain_cdp_events();
    assert!(state.active_frame_id.is_none());

    // Early console/exception events arriving right behind Target.attachedToTarget for an iframe are buffered.
    send(
        None,
        "Target.attachedToTarget",
        json!({
            "sessionId": "oopif-s1",
            "targetInfo": { "targetId": "oopif-f1", "type": "iframe", "title": "", "url": "https://other.test/", "attached": true }
        }),
    );
    send(
        Some("oopif-s1"),
        "Runtime.consoleAPICalled",
        json!({ "type": "log", "args": [{ "type": "string", "value": "early-log" }] }),
    );
    let drained = state.drain_cdp_events();
    assert_eq!(drained.early_iframe_console_events.len(), 1);
    assert_eq!(drained.early_iframe_console_events[0].0, "oopif-s1");
    assert_eq!(
        drained.early_iframe_console_events[0].1,
        "Runtime.consoleAPICalled"
    );
    srv.abort();
}

#[test]
fn loading_failure_text_covers_blocks_cors_and_cancellation() {
    assert_eq!(
        loading_failure(&json!({
            "errorText": "net::ERR_BLOCKED_BY_CLIENT",
            "blockedReason": "inspector"
        })),
        "net::ERR_BLOCKED_BY_CLIENT (blocked: inspector)"
    );
    assert_eq!(
        loading_failure(&json!({
            "errorText": "",
            "corsErrorStatus": { "corsError": "MissingAllowOriginHeader" }
        })),
        "Failed (MissingAllowOriginHeader)"
    );
    assert_eq!(
        loading_failure(&json!({ "errorText": "", "canceled": true })),
        "Failed (canceled)"
    );
    assert_eq!(
        loading_failure(&json!({ "errorText": "net::ERR_ABORTED", "canceled": true })),
        "net::ERR_ABORTED (canceled)"
    );
}

#[tokio::test]
async fn test_loading_failed_marks_tracked_requests_without_har_recording() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _ws = tokio_tungstenite::accept_async(stream).await;
            std::future::pending::<()>().await;
        }
    });
    let ws_url = format!("ws://{addr}/devtools/browser/test");
    let client = crate::native::cdp::client::CdpClient::connect(&ws_url)
        .await
        .unwrap();
    let mut mgr = crate::native::browser::BrowserManager::for_test(client, ws_url);
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "t1".to_string(),
        session_id: "s1".to_string(),
        url: "https://example.com/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let mut state = DaemonState::new();
    state.browser = Some(mgr);
    state.request_tracking = true;
    let (tx, rx) = broadcast::channel::<crate::native::cdp::types::CdpEvent>(64);
    state.event_rx = Some(rx);

    let send = |method: &str, params: Value| {
        let _ = tx.send(crate::native::cdp::types::CdpEvent {
            method: method.to_string(),
            params,
            session_id: Some("s1".to_string()),
        });
    };

    send(
        "Network.requestWillBeSent",
        json!({
            "requestId": "r1",
            "request": { "method": "GET", "url": "https://example.test/dead" },
        }),
    );
    let _ = state.drain_cdp_events();
    send(
        "Network.loadingFailed",
        json!({
            "requestId": "r1",
            "timestamp": 12.5,
            "errorText": "net::ERR_CONNECTION_REFUSED",
            "blockedReason": "inspector",
        }),
    );
    let _ = state.drain_cdp_events();

    let expected = "net::ERR_CONNECTION_REFUSED (blocked: inspector)";
    let tracked = &state.tracked_requests.entries()[0];
    assert_eq!(tracked.error.as_deref(), Some(expected));
    assert_eq!(tracked.status, None);
    assert!(state.har_entries.is_empty());

    srv.abort();
}

#[test]
fn a_failure_does_not_overwrite_a_finished_redirect_hop() {
    let mut tracked = RequestTracker::new();
    tracked.record_request(
        "r1",
        "https://example.test/old",
        "GET",
        json!({}),
        1,
        "Fetch",
        None,
    );
    tracked.attach_response("r1", Some(302), Some("text/html"), None);
    tracked.mark_finished("r1");
    tracked.attach_failure("r1", "net::ERR_CONNECTION_REFUSED");
    assert!(tracked.entries()[0].error.is_none());

    tracked.record_request(
        "r2",
        "https://example.test/stream",
        "GET",
        json!({}),
        2,
        "Fetch",
        None,
    );
    tracked.attach_response("r2", Some(200), Some("text/plain"), None);

    let mut entry = HarEntry {
        request_id: "r1".to_string(),
        status: Some(302),
        status_text: "Found".to_string(),
        loading_finished_timestamp: Some(2.0),
        ..HarEntry::default()
    };
    note_request_failure(
        Some(&mut entry),
        None,
        "r1",
        "net::ERR_CONNECTION_REFUSED",
        Some(5.0),
    );
    assert_eq!(entry.status, Some(302));
    assert_eq!(entry.status_text, "Found");
    assert!(entry.error.is_none());
    assert_eq!(entry.loading_finished_timestamp, Some(2.0));

    let mut mid_body = HarEntry {
        request_id: "r2".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        ..HarEntry::default()
    };
    note_request_failure(
        Some(&mut mid_body),
        Some(&mut tracked),
        "r2",
        "net::ERR_INCOMPLETE_CHUNKED_ENCODING",
        Some(5.0),
    );
    assert_eq!(mid_body.status, Some(200));
    assert_eq!(mid_body.status_text, "OK");
    assert_eq!(
        mid_body.error.as_deref(),
        Some("net::ERR_INCOMPLETE_CHUNKED_ENCODING")
    );
    assert_eq!(mid_body.loading_finished_timestamp, Some(5.0));
    assert_eq!(tracked.entries()[1].status, Some(200));
    assert_eq!(
        tracked.entries()[1].error.as_deref(),
        Some("net::ERR_INCOMPLETE_CHUNKED_ENCODING")
    );
}

#[tokio::test]
async fn test_drain_cdp_events_filtered_preserves_unrelated_events_while_suppressing_replay() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _ws = tokio_tungstenite::accept_async(stream).await;
            std::future::pending::<()>().await;
        }
    });
    let ws_url = format!("ws://{addr}/devtools/browser/test");
    let client = crate::native::cdp::client::CdpClient::connect(&ws_url)
        .await
        .unwrap();
    let mut mgr = crate::native::browser::BrowserManager::for_test(client, ws_url);
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "t1".to_string(),
        session_id: "s1".to_string(),
        url: "https://example.com/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let mut state = DaemonState::new();
    state.browser = Some(mgr);
    state.request_tracking = true;
    state.active_iframe_sessions.insert("oopif-s1".to_string());
    let (tx, rx) = broadcast::channel::<crate::native::cdp::types::CdpEvent>(64);
    state.event_rx = Some(rx);

    let send = |session_id: Option<&str>, method: &str, params: Value| {
        let _ = tx.send(crate::native::cdp::types::CdpEvent {
            method: method.to_string(),
            params,
            session_id: session_id.map(ToString::to_string),
        });
    };

    // Interleave replayed console/exception events for `s1` with unrelated events:
    // Target.attachedToTarget, Network.requestWillBeSent, Runtime.executionContextCreated,
    // and console output from another active OOPIF session.
    send(
        Some("s1"),
        "Runtime.consoleAPICalled",
        json!({ "type": "log", "args": [{ "type": "string", "value": "replayed-s1-log" }] }),
    );
    send(
        Some("s1"),
        "Runtime.exceptionThrown",
        json!({ "exceptionDetails": { "text": "replayed-s1-err", "lineNumber": 0, "columnNumber": 0 } }),
    );
    send(
        None,
        "Target.attachedToTarget",
        json!({
            "sessionId": "oopif-s2",
            "targetInfo": { "targetId": "oopif-f2", "type": "iframe", "title": "", "url": "https://other.test/", "attached": true }
        }),
    );
    send(
        Some("s1"),
        "Network.requestWillBeSent",
        json!({ "requestId": "r1", "request": { "method": "GET", "url": "https://example.com/api" } }),
    );
    send(
        Some("s1"),
        "Runtime.executionContextCreated",
        json!({ "context": { "id": 55, "auxData": { "frameId": "f-same", "isDefault": true } } }),
    );
    send(
        Some("oopif-s1"),
        "Runtime.consoleAPICalled",
        json!({ "type": "log", "args": [{ "type": "string", "value": "other-oopif-log" }] }),
    );

    let drained = state.drain_cdp_events_filtered(Some("s1"));

    // Replayed s1 console/exception were suppressed; other-oopif console was kept.
    let console = state.event_tracker.get_console_json();
    let logs: Vec<String> = console["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["text"].as_str().map(ToString::to_string))
        .collect();
    assert_eq!(logs, vec!["other-oopif-log"]);
    let errors = state.event_tracker.get_errors_json();
    assert!(errors["errors"].as_array().unwrap().is_empty());

    // Target attach, network request, and execution context were all preserved.
    assert_eq!(
        drained.attached_iframe_sessions,
        vec![("oopif-f2".to_string(), "oopif-s2".to_string())]
    );
    assert_eq!(state.tracked_requests.len(), 1);
    assert_eq!(
        state.tracked_requests.entries()[0].url,
        "https://example.com/api"
    );
    assert_eq!(
        state.frame_contexts.get(&("s1".into(), "f-same".into())),
        Some(&55)
    );
    srv.abort();
}

#[tokio::test]
async fn backend_capability_matrix() {
    let state = DaemonState::new();
    assert!(!state.supports_frame_scope());
    assert!(!state.supports_webmcp());
    assert!(!state.supports_screencast());

    for (engine, webmcp) in [
        ("chrome", true),
        ("lightpanda", false),
        ("obscura", false),
        ("custom", false),
    ] {
        let (client, _) = mock_cdp(|_| Ok(json!({}))).await;
        let mut cdp = DaemonState::new();
        cdp.browser = Some(BrowserManager::for_test(client, "ws://test".to_string()));
        cdp.engine = engine.to_string();
        assert!(cdp.supports_frame_scope(), "{engine}");
        assert_eq!(cdp.supports_webmcp(), webmcp, "{engine}");
        assert!(cdp.supports_screencast(), "{engine}");
    }

    let (ff, _, _) = crate::native::bidi::session::tests::fake_session().await;
    let mut bidi = DaemonState::new();
    bidi.bidi = Some(ff);
    bidi.engine = "firefox".to_string();
    assert!(!bidi.supports_frame_scope());
    assert!(!bidi.supports_webmcp());
    assert!(!bidi.supports_screencast());

    let mut webdriver = DaemonState::new();
    webdriver.webdriver = Some(WebDriverSession::stub());
    webdriver.engine = "chrome".to_string();
    assert!(!webdriver.supports_frame_scope());
    assert!(!webdriver.supports_webmcp());
    assert!(!webdriver.supports_screencast());
}
