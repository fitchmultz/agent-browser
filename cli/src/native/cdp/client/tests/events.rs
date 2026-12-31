use super::*;
use serde_json::json;

fn tap_test_event(method: &str) -> CdpEvent {
    CdpEvent {
        method: method.to_string(),
        params: json!({}),
        session_id: None,
    }
}

fn settle_sessions(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

/// Events on a privately subscribed session reach only that receiver;
/// everything else still reaches broadcast subscribers.
#[tokio::test]
async fn private_session_events_bypass_the_broadcast() {
    let (listener, url) = bind_loopback_ws().await;
    let (ready_tx, ready_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        ready_rx.await.unwrap();
        for (method, session) in [
            ("Page.screencastFrame", Some("S-REC")),
            ("Page.screencastFrame", Some("S-PAGE")),
            ("Target.detachedFromTarget", None),
        ] {
            let mut msg = json!({ "method": method, "params": {} });
            if let Some(sid) = session {
                msg["sessionId"] = json!(sid);
            }
            send_json(&mut ws, msg).await;
        }
        // Keep the connection open until the client is done reading.
        let _ = ws.next().await;
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut broadcast_rx = client.subscribe();
    let mut private_rx = client.subscribe_session("S-REC");
    ready_tx.send(()).unwrap();

    let wait = Duration::from_secs(2);
    let first = tokio::time::timeout(wait, broadcast_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.session_id.as_deref(), Some("S-PAGE"));
    let second = tokio::time::timeout(wait, broadcast_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.method, "Target.detachedFromTarget");

    let private = tokio::time::timeout(wait, private_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(private.session_id.as_deref(), Some("S-REC"));
    assert!(
        private_rx.try_recv().is_err(),
        "only S-REC events are routed privately"
    );

    client.unsubscribe_session("S-REC");
    drop(client);
    server.abort();
}

#[tokio::test]
async fn method_tap_keeps_every_event_when_the_broadcast_lags() {
    let (listener, url) = bind_loopback_ws().await;
    let (ready_tx, ready_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        ready_rx.await.unwrap();
        for i in 0..7000 {
            let method = if i % 7 == 0 {
                "Fetch.requestPaused"
            } else {
                "Network.dataReceived"
            };
            send_json(&mut ws, json!({ "method": method, "params": { "n": i } })).await;
        }
        let _ = ws.next().await;
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut broadcast_rx = client.subscribe();
    let mut tap = client.subscribe_methods(&["Fetch.requestPaused"]);
    ready_tx.send(()).unwrap();

    let wait = Duration::from_secs(5);
    for expected in (0..7000).step_by(7) {
        let event = tokio::time::timeout(wait, tap.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.method, "Fetch.requestPaused");
        assert_eq!(event.params["n"], expected);
    }
    assert!(matches!(
        broadcast_rx.recv().await,
        Err(broadcast::error::RecvError::Lagged(_))
    ));

    drop(client);
    server.abort();
}

#[tokio::test]
async fn dropped_method_taps_are_pruned_without_matching_events() {
    let (listener, url) = bind_loopback_ws().await;
    let (send_ev_tx, send_ev_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _ = send_ev_rx.await;
        send_json(
            &mut ws,
            json!({ "method": "Runtime.consoleAPICalled", "params": {} }),
        )
        .await;
        while ws.next().await.is_some() {}
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut broadcast_rx = client.subscribe();

    for _ in 0..50 {
        let rx = client.subscribe_methods(&["Page.javascriptDialogOpening"]);
        drop(rx);
    }
    assert_eq!(client.method_taps.lock().unwrap().len(), 1);

    let _ = send_ev_tx.send(());
    let event = tokio::time::timeout(Duration::from_secs(2), broadcast_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.method, "Runtime.consoleAPICalled");
    assert_eq!(client.method_taps.lock().unwrap().len(), 0);

    client.close().await;
    server.await.unwrap();
}

/// A bounded tap keeps the first event, drops the second, and reports the
/// loss; the settle step must then never call the stream complete.
#[tokio::test]
async fn a_full_bounded_tap_flags_the_loss_and_settle_reports_unsettled() {
    let dropped = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel(1);
    let tap = MethodTapSender::Bounded(tx, Some(dropped.clone()));
    assert!(tap.deliver(tap_test_event("A")));
    assert!(!dropped.load(Ordering::Acquire));
    assert!(
        tap.deliver(tap_test_event("B")),
        "a full tap stays registered for later events"
    );
    assert!(dropped.load(Ordering::Acquire));

    let settled = crate::native::observe::settle_tap_for_test(
        crate::native::observe::ObserveNetworkTap { rx, dropped },
        settle_sessions(&[""]),
    )
    .await;
    assert!(
        !settled,
        "a tap that lost an event must never read as settled"
    );
}

/// The reader exiting drops every tap registered while the socket is still
/// live, and subscribing after shutdown immediately returns a closed tap.
#[tokio::test]
async fn a_reader_exit_ends_a_live_tap() {
    let (listener, url) = bind_loopback_ws().await;
    let (close_tx, close_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let ws = accept_ws(&listener).await;
        // Hold the WebSocket open until the client has subscribed live.
        let _ = close_rx.await;
        drop(ws);
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let (mut rx, dropped) =
        client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
    assert!(
        !rx.is_closed(),
        "tap must be registered while the reader is still live"
    );
    let _ = close_tx.send(());

    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while rx.recv().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the reader exit must close every tap");
    assert!(!dropped.load(Ordering::Acquire));

    // A tap registered after shutdown observes closure immediately and never
    // reports `settled: true`.
    let (late_rx, late_dropped) =
        client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
    assert!(late_rx.is_closed());
    assert!(
        !crate::native::observe::settle_tap_for_test(
            crate::native::observe::ObserveNetworkTap {
                rx: late_rx,
                dropped: late_dropped,
            },
            settle_sessions(&[""]),
        )
        .await
    );
    server.await.unwrap();
}

/// Closing the transport ends a live tap without waiting for the settle cap,
/// and later subscriptions on the closed client immediately return ended taps.
#[tokio::test]
async fn closing_the_transport_ends_live_and_late_taps_without_waiting_the_cap() {
    let (listener, url) = bind_loopback_ws().await;
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        while ws.next().await.is_some() {}
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let (rx, dropped) =
        client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
    client.close().await;

    let started = std::time::Instant::now();
    let settled = crate::native::observe::settle_tap_for_test(
        crate::native::observe::ObserveNetworkTap { rx, dropped },
        settle_sessions(&[""]),
    )
    .await;
    assert!(!settled);
    assert!(
        started.elapsed() < Duration::from_millis(1_000),
        "a closed tap must not wait out the cap: {:?}",
        started.elapsed()
    );

    let (mut late_rx, late_dropped) =
        client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
    assert!(!late_dropped.load(Ordering::Acquire));
    assert!(matches!(
        late_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));

    server.await.unwrap();
}
