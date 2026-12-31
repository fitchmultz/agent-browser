use super::*;
use tokio::time::sleep;

fn cdp_event(method: &str, session_id: &str, params: Value) -> CdpEvent {
    CdpEvent {
        method: method.to_string(),
        params,
        session_id: Some(session_id.to_string()),
    }
}

/// Regression test for #846: when no network events arrive at all (e.g.
/// page fully served from cache), poll_network_idle must NOT return
/// instantly.  It should observe at least 500 ms of idle before resolving.
#[tokio::test(start_paused = true)]
async fn test_network_idle_no_events_does_not_return_instantly() {
    let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
    let session = "s1";

    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        poll_network_idle(session, &mut rx, Duration::from_secs(5)),
    )
    .await
    .expect("outer timeout should not fire");

    assert!(result.is_ok());
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(500),
        "network idle returned in {:?}, expected >= 500ms",
        elapsed
    );

    drop(tx);
}

/// A new request between quiet periods must keep the wait pending through
/// the first window. Both successful and failed requests leave the pending set.
#[tokio::test(start_paused = true)]
async fn test_network_idle_resets_on_new_request() {
    let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
    let events = async {
        for (delay, method, request) in [
            (0, "Network.requestWillBeSent", "first"),
            (100, "Network.loadingFinished", "first"),
            (200, "Network.requestWillBeSent", "second"),
            (700, "Network.loadingFailed", "second"),
        ] {
            sleep(Duration::from_millis(delay)).await;
            tx.send(cdp_event(method, "s1", json!({ "requestId": request })))
                .unwrap();
        }
    };

    let start = tokio::time::Instant::now();
    let (result, ()) = tokio::join!(
        poll_network_idle("s1", &mut rx, Duration::from_secs(3)),
        events
    );
    result.expect("both requests finished and the page became idle");
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1500),
        "must wait another 500ms after the second request ended at 1000ms, got {elapsed:?}"
    );
}

fn lifecycle_tap() -> (
    tokio::sync::mpsc::UnboundedSender<CdpEvent>,
    tokio::sync::mpsc::UnboundedReceiver<CdpEvent>,
) {
    tokio::sync::mpsc::unbounded_channel()
}

/// A completion event that arrives a little late still ends the wait.
#[tokio::test]
async fn a_late_load_event_ends_the_wait() {
    let (tx, mut events) = lifecycle_tap();
    tokio::spawn(async move {
        sleep(Duration::from_millis(300)).await;
        let _ = tx.send(cdp_event("Page.loadEventFired", "s1", json!({})));
    });

    wait_for_lifecycle_event(
        "Page.loadEventFired",
        "s1",
        None,
        &mut events,
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .expect("the wait should last until the event arrives");
}

/// A deadline that passes without the event stops the wait.
#[tokio::test]
async fn a_short_deadline_stops_the_wait() {
    let (_tx, mut events) = lifecycle_tap();

    let started = Instant::now();
    let error = wait_for_lifecycle_event(
        "Page.domContentEventFired",
        "s1",
        None,
        &mut events,
        Instant::now() + Duration::from_millis(150),
    )
    .await
    .unwrap_err();

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "wait should stop at the caller budget, took {:?}",
        started.elapsed()
    );
    assert_eq!(error, LifecycleWaitError::TimedOut);
}

/// A load event from the document being replaced must not end the wait for
/// the navigation that replaces it.
#[tokio::test]
async fn a_load_event_from_the_replaced_document_does_not_end_the_wait() {
    let (tx, mut events) = lifecycle_tap();
    tx.send(cdp_event("Page.loadEventFired", "s1", json!({})))
        .unwrap();
    tx.send(cdp_event(
        "Page.frameNavigated",
        "s1",
        json!({ "frame": { "id": "main", "loaderId": "loader-2" } }),
    ))
    .unwrap();
    tokio::spawn(async move {
        sleep(Duration::from_millis(200)).await;
        let _ = tx.send(cdp_event("Page.loadEventFired", "s1", json!({})));
    });

    let started = Instant::now();
    wait_for_lifecycle_event(
        "Page.loadEventFired",
        "s1",
        Some(("main", "loader-2")),
        &mut events,
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .expect("the new document's load event ends the wait");

    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "the replaced document's load event ended the wait"
    );
}

/// Only the navigation's own commit arms the wait: a load from the document
/// it replaces cannot end it, and a superseding commit still ends on the
/// document the frame holds afterwards.
#[tokio::test]
async fn a_commit_from_another_document_does_not_arm_the_wait() {
    let (tx, mut events) = lifecycle_tap();
    let commit = |loader: &str| {
        cdp_event(
            "Page.frameNavigated",
            "s1",
            json!({ "frame": { "id": "main", "loaderId": loader } }),
        )
    };
    tx.send(commit("loader-1")).unwrap();
    tx.send(cdp_event("Page.loadEventFired", "s1", json!({})))
        .unwrap();
    tx.send(commit("loader-2")).unwrap();
    tokio::spawn(async move {
        sleep(Duration::from_millis(150)).await;
        let _ = tx.send(cdp_event("Page.loadEventFired", "s1", json!({})));
    });

    let started = Instant::now();
    wait_for_lifecycle_event(
        "Page.loadEventFired",
        "s1",
        Some(("main", "loader-2")),
        &mut events,
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .expect("the wait follows the frame's newest document");

    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "a load from the replaced document ended the wait"
    );
}

/// A heavy page's event volume cannot drop the lifecycle event a wait needs.
///
/// The client sends a command first, so its tap exists before the flood.
#[tokio::test]
async fn a_flood_of_unrelated_events_does_not_drop_the_lifecycle_event() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let event = |method: &str, params: Value| {
            json!({ "method": method, "params": params, "sessionId": "s1" }).to_string()
        };
        if let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let reply = json!({ "id": command["id"], "result": {} });
            let _ = ws.send(Message::Text(reply.to_string())).await;
        }
        for _ in 0..5000 {
            let _ = ws
                .send(Message::Text(event("Network.dataReceived", json!({}))))
                .await;
        }
        let _ = ws
            .send(Message::Text(event(
                "Page.frameNavigated",
                json!({ "frame": { "id": "main", "loaderId": "loader-2" } }),
            )))
            .await;
        let _ = ws
            .send(Message::Text(event("Page.loadEventFired", json!({}))))
            .await;
        sleep(Duration::from_secs(5)).await;
    });

    let client = CdpClient::connect(&format!("ws://{}", addr)).await.unwrap();
    let mut events = client.subscribe_methods(NAVIGATION_EVENTS);
    let wait = tokio::spawn(async move {
        wait_for_lifecycle_event(
            "Page.loadEventFired",
            "s1",
            Some(("main", "loader-2")),
            &mut events,
            Instant::now() + Duration::from_secs(5),
        )
        .await
    });

    let _ = client
        .send_command_no_params("Browser.getVersion", None)
        .await;
    wait.await
        .unwrap()
        .expect("filtered taps keep the lifecycle event");
    server.abort();
}

/// Network idle honors its budget while requests keep arriving.
#[tokio::test(start_paused = true)]
async fn network_idle_stops_at_the_budget_while_requests_arrive() {
    let (tx, mut rx) = broadcast::channel::<CdpEvent>(16);
    tokio::spawn(async move {
        for i in 0u64.. {
            let sent = tx.send(cdp_event(
                "Network.requestWillBeSent",
                "s1",
                json!({ "requestId": format!("r{}", i) }),
            ));
            if sent.is_err() {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    });

    let start = tokio::time::Instant::now();
    poll_network_idle("s1", &mut rx, Duration::from_millis(300))
        .await
        .expect_err("a page that keeps requesting is not idle");
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "wait should stop at the caller budget, took {:?}",
        start.elapsed()
    );
}

/// The reported message keeps the configured budget and the state name.
#[test]
fn test_lifecycle_wait_error_names_state_and_budget() {
    assert_eq!(
        lifecycle_wait_error(
            WaitUntil::NetworkIdle,
            Duration::from_millis(30000),
            LifecycleWaitError::TimedOut,
        ),
        "Timed out after 30000ms waiting for load state 'networkidle'"
    );
    assert_eq!(
        lifecycle_wait_error(
            WaitUntil::Load,
            Duration::from_secs(1),
            LifecycleWaitError::StreamClosed,
        ),
        "Event stream closed"
    );
}

/// A probe that never answers draws from the same budget instead of
/// buying the following lifecycle wait a fresh full timeout.
#[tokio::test]
async fn test_wait_for_lifecycle_external_stops_at_budget_when_probe_stalls() {
    let manager = test_manager(Vec::new()).await;

    let start = Instant::now();
    let error = manager
        .wait_for_lifecycle_external(WaitUntil::Load, "session-1", 300)
        .await
        .unwrap_err();

    assert!(
        start.elapsed() < Duration::from_secs(5),
        "probe and wait should share one 300ms budget, took {:?}",
        start.elapsed()
    );
    assert_eq!(error, "Timed out after 300ms waiting for load state 'load'");
}

/// A slow probe that answers "not reached" must leave only the remainder of
/// the budget, not restart it. Regression test for the review note on
/// #2251: a 500ms probe inside an 800ms budget must end near 800ms, not
/// near 1300ms.
#[tokio::test]
async fn test_wait_for_lifecycle_external_shares_budget_after_slow_probe() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        if let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let id = command["id"].clone();
            // Answer the ready-state probe late with "not reached".
            sleep(Duration::from_millis(500)).await;
            let reply = json!({
                "id": id,
                "result": { "result": { "type": "boolean", "value": false } }
            });
            let _ = ws.send(Message::Text(reply.to_string())).await;
            // Stay connected without a load event so the wait must expire.
            sleep(Duration::from_secs(5)).await;
        }
    });

    let client = CdpClient::connect(&format!("ws://{}", addr)).await.unwrap();
    let manager = test_manager_from(client, format!("ws://{}", addr), Vec::new());

    let start = Instant::now();
    let error = manager
        .wait_for_lifecycle_external(WaitUntil::Load, "session-1", 800)
        .await
        .unwrap_err();
    let elapsed = start.elapsed();
    server.abort();

    assert_eq!(error, "Timed out after 800ms waiting for load state 'load'");
    assert!(
        elapsed >= Duration::from_millis(700),
        "wait ended before its budget, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1150),
        "probe restarted the budget, wait took {elapsed:?}"
    );
}
