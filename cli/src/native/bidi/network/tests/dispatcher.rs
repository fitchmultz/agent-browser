use super::super::*;
use super::request_event;
use crate::native::bidi::session::tests::{
    fake_bidi_with_replies, fake_session, FakeReply, Messages,
};

/// Runs one paused request through `resolve`, answering its releases with `replies` in order.
async fn resolve_blocked(
    phase: InterceptPhase,
    replies: Vec<FakeReply>,
) -> (NetContext, Vec<String>) {
    let replies = std::sync::Mutex::new(VecDeque::from(replies));
    let (url, _tx, calls, _) = fake_bidi_with_replies(move |_: &Value| {
        replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(FakeReply::Result(json!({})))
    })
    .await;
    let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
    let net = NetContext::default();
    let generation = net.paused.lock().await.record("req-1".to_string(), phase);
    let event = request_event(phase.event(), "req-1", "https://example.com/", true);
    resolve(
        bidi,
        net.clone(),
        "req-1".to_string(),
        generation,
        phase,
        event,
    )
    .await;
    let calls = calls.lock().unwrap().clone();
    (net, calls)
}

#[tokio::test]
async fn resolve_handles_release_fallback_and_stale_request_errors() {
    let fallback = ["network.continueRequest", "network.failRequest"];
    let cases = [
        (
            "failed release falls back to failRequest",
            vec![
                FakeReply::Error {
                    error: "unknown error",
                    message: "release failed",
                },
                FakeReply::Result(json!({})),
            ],
            fallback.as_slice(),
            None,
        ),
        (
            "failed release and failed fallback keep request paused",
            vec![
                FakeReply::Error {
                    error: "unknown error",
                    message: "release failed",
                },
                FakeReply::Error {
                    error: "unknown error",
                    message: "failing the request failed",
                },
            ],
            fallback.as_slice(),
            Some(InterceptPhase::BeforeRequestSent),
        ),
        (
            "no such request counts as released without fallback",
            vec![FakeReply::Error {
                error: "no such request",
                message: "the request is no longer blocked",
            }],
            &["network.continueRequest"],
            None,
        ),
    ];

    for (label, replies, expected_calls, expected_phase) in cases {
        let (net, calls) = resolve_blocked(InterceptPhase::BeforeRequestSent, replies).await;
        assert_eq!(calls, expected_calls, "{label}");
        assert_eq!(
            net.paused.lock().await.phase_of("req-1"),
            expected_phase,
            "{label}"
        );
        assert_eq!(
            net.paused.lock().await.is_empty(),
            expected_phase.is_none(),
            "{label}"
        );
    }
}

#[tokio::test]
async fn a_stopping_dispatcher_records_blocked_events_that_are_still_queued() {
    let (ff, tx, _) = fake_session().await;
    let mut events = subscribe_dispatcher(&ff.bidi);
    let mut received = ff.bidi.subscribe_buffered();
    for event in [
        request_event(
            "network.beforeRequestSent",
            "queued",
            "https://example.com/",
            true,
        ),
        request_event("network.authRequired", "auth", "https://example.com/", true),
        request_event(
            "network.beforeRequestSent",
            "open",
            "https://example.com/",
            false,
        ),
    ] {
        tx.send(event).unwrap();
    }
    for _ in 0..3 {
        received.recv().await.unwrap();
    }

    let net = NetContext::default();
    record_queued(&mut events.control, &net.paused).await;

    let paused = net.paused.lock().await;
    assert_eq!(
        paused.phase_of("queued"),
        Some(InterceptPhase::BeforeRequestSent)
    );
    assert_eq!(paused.phase_of("auth"), Some(InterceptPhase::AuthRequired));
    assert_eq!(paused.phase_of("open"), None);
    assert_eq!(paused.len(), 2);
}

#[test]
fn a_stale_pause_generation_never_erases_a_newer_phase() {
    let mut paused = PausedRequests::default();
    let first = paused.record("req-1".to_string(), InterceptPhase::BeforeRequestSent);
    let second = paused.record("req-1".to_string(), InterceptPhase::AuthRequired);
    paused.remove_if_gen("req-1", first);
    assert_eq!(paused.phase_of("req-1"), Some(InterceptPhase::AuthRequired));
    paused.remove_if_gen("req-1", second);
    assert!(paused.is_empty());
}

#[tokio::test]
async fn dispatcher_resolves_each_blocked_request_once() {
    let (mut ff, tx, calls) = fake_session().await;
    ff.contexts.record(&json!({"context": "popup"}));
    ff.emulation.settings.write().unwrap().user_agent = Some("Popup Agent".to_string());
    let net = NetContext::default();
    *net.domain_filter.write().await = Some(DomainFilter::new("allowed.example"));
    let _dispatcher = spawn_dispatcher(
        ff.bidi.clone(),
        net,
        subscribe_dispatcher(&ff.bidi),
        ff.emulation.clone(),
        ff.permissions.clone(),
    );
    let blocked = "network.beforeRequestSent";
    tx.send(request_event(
        blocked,
        "r1",
        "https://blocked.example/x",
        true,
    ))
    .unwrap();
    tx.send(request_event(
        blocked,
        "r2",
        "https://allowed.example/x",
        true,
    ))
    .unwrap();
    tx.send(request_event(
        blocked,
        "r3",
        "https://blocked.example/y",
        false,
    ))
    .unwrap();
    tx.send(json!({
        "type": "event",
        "method": "browsingContext.contextCreated",
        "params": {"context": "popup", "parent": null}
    }))
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut seen = calls.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        [
            "emulation.setUserAgentOverride",
            "network.continueRequest",
            "network.failRequest"
        ]
    );
}

#[tokio::test]
async fn dispatcher_separates_overlapping_downloads_with_null_navigation() {
    let (ff, tx, _) = fake_session().await;
    let net = NetContext::default();
    let downloads = net.downloads.clone();
    let _dispatcher = spawn_dispatcher(
        ff.bidi.clone(),
        net,
        subscribe_dispatcher(&ff.bidi),
        ff.emulation.clone(),
        ff.permissions.clone(),
    );
    for filename in ["first.txt", "second.txt"] {
        tx.send(json!({
            "type": "event",
            "method": "browsingContext.downloadWillBegin",
            "params": {
                "context": "ctx-active",
                "navigation": null,
                "url": "http://example.com/download",
                "suggestedFilename": filename,
            },
        }))
        .unwrap();
    }
    for filename in ["first.txt", "second.txt"] {
        tx.send(json!({
            "type": "event",
            "method": "browsingContext.downloadEnd",
            "params": {
                "context": "ctx-active",
                "navigation": null,
                "url": "http://example.com/download",
                "status": "complete",
                "filepath": format!("/downloads/{filename}"),
            },
        }))
        .unwrap();
    }
    let claimed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut claimed = Vec::new();
        loop {
            let mut ledger = downloads.lock().await;
            if let Some(record) = ledger.claim_finished_since(0, &[]) {
                claimed.push(record);
                if claimed.len() == 2 {
                    break claimed;
                }
            }
            drop(ledger);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dispatcher should record both overlapping downloads");
    assert_eq!(claimed[0].suggested_filename.as_deref(), Some("first.txt"));
    assert_eq!(claimed[1].suggested_filename.as_deref(), Some("second.txt"));
}

#[tokio::test]
async fn dispatcher_control_does_not_queue_page_logs_or_unblocked_telemetry() {
    let (ff, tx, _) = fake_session().await;
    let mut events = subscribe_dispatcher(&ff.bidi);
    for event in [
        json!({"type":"event", "method":"log.entryAdded", "params":{}}),
        request_event(
            "network.beforeRequestSent",
            "observed",
            "https://example.com/",
            false,
        ),
        request_event(
            "network.responseCompleted",
            "observed",
            "https://example.com/",
            false,
        ),
        request_event(
            "network.beforeRequestSent",
            "blocked",
            "https://example.com/",
            true,
        ),
        request_event("network.authRequired", "auth", "https://example.com/", true),
    ] {
        tx.send(event).unwrap();
    }

    tokio::time::timeout(Duration::from_secs(2), async {
        for id in ["blocked", "auth"] {
            let event = events.control.recv().await.unwrap();
            assert_eq!(event["params"]["request"]["request"], id);
        }
        let completed = events.completed.recv().await.unwrap();
        assert_eq!(completed["params"]["request"]["request"], "observed");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dispatcher_control_survives_a_burst_past_the_byte_budget() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let messages = Messages::default();
    let log = messages.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let m: Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        let event = json!({
            "type": "event",
            "method": "network.beforeRequestSent",
            "params": {
                "isBlocked": true,
                "context": "ctx",
                "padding": "x".repeat(1 << 20),
                "request": {
                    "request": "big",
                    "url": "https://allowed.example/big",
                    "method": "GET",
                    "headers": []
                }
            }
        })
        .to_string();
        for _ in 0..65 {
            ws.send(Message::Text(event.clone())).await.unwrap();
        }
        let reply = json!({"type":"success","id":m["id"],"result":{}});
        ws.send(Message::Text(reply.to_string())).await.unwrap();
        loop {
            tokio::select! {
                message = ws.next() => {
                    let Some(Ok(Message::Text(text))) = message else { break };
                    let message: Value = serde_json::from_str(&text).unwrap();
                    log.lock().unwrap().push(message.clone());
                    let reply = json!({"type":"success","id":message["id"],"result":{}});
                    ws.send(Message::Text(reply.to_string())).await.unwrap();
                }
                Some(event) = rx.recv() => {
                    ws.send(Message::Text(event.to_string())).await.unwrap();
                }
            }
        }
    });

    let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
    let net = NetContext::default();
    *net.domain_filter.write().await = Some(DomainFilter::new("allowed.example"));
    let events = subscribe_dispatcher(&bidi);
    bidi.send("barrier", json!({})).await.unwrap();
    let _dispatcher = spawn_dispatcher(bidi.clone(), net, events, Arc::default(), Arc::default());
    tx.send(request_event(
        "network.beforeRequestSent",
        "final",
        "https://blocked.example/final",
        true,
    ))
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if messages
                .lock()
                .unwrap()
                .iter()
                .any(|message| message["method"] == "network.failRequest")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn in_flight_set_ignores_websockets_and_clears_on_completion() {
    let (mut ff, tx, _) = fake_session().await;
    let mut received = ff.bidi.subscribe_buffered();
    for (id, url) in [
        ("a", "http://example.com/"),
        ("b", "ws://example.com/socket"),
    ] {
        tx.send(request_event("network.beforeRequestSent", id, url, false))
            .unwrap();
    }
    received.recv().await.unwrap();
    received.recv().await.unwrap();
    ff.drain_network_events();
    assert_eq!(ff.inflight.len(), 1);
    tx.send(request_event(
        "network.responseCompleted",
        "a",
        "http://example.com/",
        false,
    ))
    .unwrap();
    received.recv().await.unwrap();
    ff.drain_network_events();
    assert!(ff.inflight.is_empty());
}
