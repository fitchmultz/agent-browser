use super::*;
use serde_json::json;

struct ScreenshotGateServer {
    url: String,
    hold_tx: mpsc::UnboundedSender<()>,
    seen_rx: mpsc::UnboundedReceiver<u64>,
    release_tx: mpsc::UnboundedSender<()>,
    received_rx: mpsc::UnboundedReceiver<(String, Option<String>)>,
    handle: JoinHandle<()>,
}

impl ScreenshotGateServer {
    async fn start(hold_first: bool) -> Self {
        let (listener, url) = bind_loopback_ws().await;
        let (hold_tx, mut hold_rx) = mpsc::unbounded_channel();
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        let (release_tx, mut release_rx) = mpsc::unbounded_channel();
        let (received_tx, received_rx) = mpsc::unbounded_channel();

        let handle = tokio::spawn(async move {
            let mut ws = accept_ws(&listener).await;
            let mut hold_next = hold_first;
            let mut held_id: Option<u64> = None;

            loop {
                tokio::select! {
                    biased;
                    Some(()) = hold_rx.recv() => {
                        hold_next = true;
                    }
                    Some(()) = release_rx.recv() => {
                        if let Some(id) = held_id.take() {
                            send_json(&mut ws, json!({ "id": id, "result": { "data": "" } })).await;
                        }
                    }
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        let id = parsed["id"].as_u64().unwrap();
                        let method = parsed["method"].as_str().unwrap().to_string();
                        let session_id = parsed["sessionId"].as_str().map(str::to_string);
                        let _ = received_tx.send((method.clone(), session_id));

                        if method == "Page.captureScreenshot" && hold_next {
                            hold_next = false;
                            held_id = Some(id);
                            let _ = seen_tx.send(id);
                            continue;
                        }

                        send_json(&mut ws, json!({ "id": id, "result": { "data": "" } })).await;
                    }
                }
            }
        });

        Self {
            url,
            hold_tx,
            seen_rx,
            release_tx,
            received_rx,
            handle,
        }
    }

    fn hold_next_screenshot(&self) {
        self.hold_tx.send(()).unwrap();
    }

    async fn wait_for_held_screenshot(&mut self) {
        tokio::time::timeout(Duration::from_secs(2), self.seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }

    fn release_screenshot(&self) {
        self.release_tx.send(()).unwrap();
    }

    async fn next_received(&mut self) -> Option<(String, Option<String>)> {
        self.received_rx.recv().await
    }

    async fn close(self, client: &CdpClient) {
        client.close().await;
        self.handle.await.unwrap();
    }
}

#[tokio::test]
async fn capture_screenshot_does_not_gate_when_recording_inactive() {
    let mut server = ScreenshotGateServer::start(true).await;
    let client = Arc::new(CdpClient::connect(&server.url).await.unwrap());
    assert!(!client.is_screenshot_gate_active());

    let c1 = client.clone();
    let shot1 = tokio::spawn(async move {
        c1.send_command("Page.captureScreenshot", None, Some("S-1"))
            .await
    });

    server.wait_for_held_screenshot().await;
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );

    // Outside screenshot-mode recording, input and a second screenshot must not wait.
    tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command("Input.dispatchMouseEvent", None, Some("S-1")),
    )
    .await
    .expect("input must not block when no recording is active")
    .unwrap();
    assert_eq!(
        server.next_received().await,
        Some((
            "Input.dispatchMouseEvent".to_string(),
            Some("S-1".to_string())
        ))
    );

    tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command("Page.captureScreenshot", None, Some("S-1")),
    )
    .await
    .expect("screenshots must not block when no recording is active")
    .unwrap();
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );

    server.release_screenshot();
    shot1.await.unwrap().unwrap();
    server.close(&client).await;
}

#[tokio::test]
async fn capture_screenshot_gates_all_sessions_while_recording_active() {
    let mut server = ScreenshotGateServer::start(false).await;
    let client = Arc::new(CdpClient::connect(&server.url).await.unwrap());

    let lease = client.enable_screenshot_gate();
    assert!(client.is_screenshot_gate_active());

    server.hold_next_screenshot();
    let c1 = client.clone();
    let shot1 = tokio::spawn(async move {
        c1.send_command("Page.captureScreenshot", None, Some("S-1"))
            .await
    });

    server.wait_for_held_screenshot().await;
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );

    // Non-conflicting commands still proceed.
    client
        .send_command("Runtime.evaluate", None, Some("S-1"))
        .await
        .unwrap();
    assert_eq!(
        server.next_received().await,
        Some(("Runtime.evaluate".to_string(), Some("S-1".to_string())))
    );

    // Input on the main session, input on a second (iframe) session,
    // no-wait input, emulation metrics, and another screenshot must wait.
    let spawn_cmd = |method: &'static str, session: &'static str| {
        let client = client.clone();
        tokio::spawn(async move { client.send_command(method, None, Some(session)).await })
    };
    let input_mouse = spawn_cmd("Input.dispatchMouseEvent", "S-1");
    let input_iframe = spawn_cmd("Input.dispatchMouseEvent", "S-IFRAME");
    let input_no_wait = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_no_wait("Input.dispatchKeyEvent", None, Some("S-1"))
                .await
        })
    };
    let emulation = spawn_cmd("Emulation.setDeviceMetricsOverride", "S-1");
    let shot2 = spawn_cmd("Page.captureScreenshot", "S-1");

    assert!(
        tokio::time::timeout(Duration::from_millis(80), server.next_received())
            .await
            .is_err(),
        "input (including iframe sessions), emulation, and overlapping screenshots must wait while recording"
    );

    server.release_screenshot();
    shot1.await.unwrap().unwrap();
    input_mouse.await.unwrap().unwrap();
    input_iframe.await.unwrap().unwrap();
    input_no_wait.await.unwrap().unwrap();
    emulation.await.unwrap().unwrap();
    shot2.await.unwrap().unwrap();

    let mut remaining = Vec::new();
    for _ in 0..5 {
        remaining.push(server.next_received().await.unwrap());
    }
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            (
                "Emulation.setDeviceMetricsOverride".to_string(),
                Some("S-1".to_string())
            ),
            (
                "Input.dispatchKeyEvent".to_string(),
                Some("S-1".to_string())
            ),
            (
                "Input.dispatchMouseEvent".to_string(),
                Some("S-1".to_string())
            ),
            (
                "Input.dispatchMouseEvent".to_string(),
                Some("S-IFRAME".to_string())
            ),
            (
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ),
        ]
    );

    // Dropping the lease disables the gate again.
    drop(lease);
    assert!(!client.is_screenshot_gate_active());

    server.hold_next_screenshot();
    let c6 = client.clone();
    let shot3 = tokio::spawn(async move {
        c6.send_command("Page.captureScreenshot", None, Some("S-1"))
            .await
    });
    server.wait_for_held_screenshot().await;
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );

    tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command("Input.dispatchMouseEvent", None, Some("S-1")),
    )
    .await
    .expect("input must not block after the recording gate lease is dropped")
    .unwrap();
    assert_eq!(
        server.next_received().await,
        Some((
            "Input.dispatchMouseEvent".to_string(),
            Some("S-1".to_string())
        ))
    );

    server.release_screenshot();
    shot3.await.unwrap().unwrap();
    server.close(&client).await;
}

#[tokio::test]
async fn timed_out_screenshot_holds_gate_until_chrome_responds() {
    let mut server = ScreenshotGateServer::start(true).await;
    let client = Arc::new(CdpClient::connect(&server.url).await.unwrap());
    let _lease = client.enable_screenshot_gate();

    let c1 = client.clone();
    let shot = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_millis(120),
            c1.send_command("Page.captureScreenshot", None, Some("S-1")),
        )
        .await
    });

    server.wait_for_held_screenshot().await;
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );
    assert!(shot.await.unwrap().is_err());

    client
        .send_command("Runtime.evaluate", None, Some("S-1"))
        .await
        .unwrap();
    assert_eq!(
        server.next_received().await,
        Some(("Runtime.evaluate".to_string(), Some("S-1".to_string())))
    );

    let spawn_cmd = |method: &'static str, session: &'static str| {
        let client = client.clone();
        tokio::spawn(async move { client.send_command(method, None, Some(session)).await })
    };
    let input = spawn_cmd("Input.dispatchMouseEvent", "S-1");
    let input_iframe = spawn_cmd("Input.dispatchMouseEvent", "S-IFRAME");
    let shot2 = spawn_cmd("Page.captureScreenshot", "S-1");

    assert!(
        tokio::time::timeout(Duration::from_millis(120), server.next_received())
            .await
            .is_err(),
        "input and a later screenshot must wait for the timed-out capture to finish"
    );

    server.release_screenshot();
    input.await.unwrap().unwrap();
    input_iframe.await.unwrap().unwrap();
    shot2.await.unwrap().unwrap();

    let mut remaining = vec![
        server.next_received().await.unwrap(),
        server.next_received().await.unwrap(),
        server.next_received().await.unwrap(),
    ];
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            (
                "Input.dispatchMouseEvent".to_string(),
                Some("S-1".to_string())
            ),
            (
                "Input.dispatchMouseEvent".to_string(),
                Some("S-IFRAME".to_string())
            ),
            (
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ),
        ]
    );
    assert_eq!(client.pending_len().await, 0);

    server.close(&client).await;
}

#[tokio::test]
async fn transport_close_releases_abandoned_screenshot_gate() {
    let (listener, url) = bind_loopback_ws().await;
    let (seen_tx, seen_rx) = oneshot::channel::<()>();
    let (close_tx, close_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let Some(Ok(Message::Text(_))) = ws.next().await else {
            return;
        };
        let _ = seen_tx.send(());
        let _ = close_rx.await;
        let _ = ws.close(None).await;
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let _lease = client.enable_screenshot_gate();

    let c1 = client.clone();
    let shot = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_millis(120),
            c1.send_command("Page.captureScreenshot", None, Some("S-1")),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), seen_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(shot.await.unwrap().is_err());

    close_tx.send(()).unwrap();
    server.await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        while client.pending_len().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("transport close should clear the abandoned capture");

    let input = tokio::time::timeout(Duration::from_secs(1), async {
        client
            .send_command("Input.dispatchMouseEvent", None, Some("S-1"))
            .await
    })
    .await
    .expect("closed transport should not leave the screenshot gate held");
    assert_eq!(input.unwrap_err(), CONNECTION_CLOSED_ERROR);
}

#[tokio::test]
async fn dropped_lease_keeps_gate_until_timed_out_screenshot_settles() {
    let mut server = ScreenshotGateServer::start(true).await;
    let client = Arc::new(CdpClient::connect(&server.url).await.unwrap());
    let lease = client.enable_screenshot_gate();

    let c1 = client.clone();
    let shot = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_millis(120),
            c1.send_command("Page.captureScreenshot", None, Some("S-1")),
        )
        .await
    });

    server.wait_for_held_screenshot().await;
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );
    assert!(shot.await.unwrap().is_err());

    // Recording stops and drops its lease while Chrome is still capturing.
    drop(lease);
    assert!(
        client.is_screenshot_gate_active(),
        "gate must stay installed while a timed-out screenshot is still in flight"
    );

    let c2 = client.clone();
    let input = tokio::spawn(async move {
        c2.send_command("Input.dispatchMouseEvent", None, Some("S-1"))
            .await
    });

    assert!(
        tokio::time::timeout(Duration::from_millis(120), server.next_received())
            .await
            .is_err(),
        "input after lease drop must wait until Chrome answers the timed-out screenshot"
    );

    server.release_screenshot();
    input.await.unwrap().unwrap();
    assert_eq!(
        server.next_received().await,
        Some((
            "Input.dispatchMouseEvent".to_string(),
            Some("S-1".to_string())
        ))
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        while client.is_screenshot_gate_active() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("gate should clear once the retained screenshot finishes");

    server.close(&client).await;
}

#[tokio::test]
async fn new_lease_reuses_gate_while_timed_out_screenshot_is_pending() {
    let mut server = ScreenshotGateServer::start(true).await;
    let client = Arc::new(CdpClient::connect(&server.url).await.unwrap());
    let lease1 = client.enable_screenshot_gate();

    let c1 = client.clone();
    let shot1 = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_millis(120),
            c1.send_command("Page.captureScreenshot", None, Some("S-1")),
        )
        .await
    });

    server.wait_for_held_screenshot().await;
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );
    assert!(shot1.await.unwrap().is_err());

    // First recording stops and a new recording starts before Chrome replies.
    drop(lease1);
    let lease2 = client.enable_screenshot_gate();

    let c2 = client.clone();
    let shot2 = tokio::spawn(async move {
        c2.send_command("Page.captureScreenshot", None, Some("S-1"))
            .await
    });

    assert!(
        tokio::time::timeout(Duration::from_millis(120), server.next_received())
            .await
            .is_err(),
        "a new recording's screenshot must queue behind the pending screenshot"
    );

    server.release_screenshot();
    shot2.await.unwrap().unwrap();
    assert_eq!(
        server.next_received().await,
        Some((
            "Page.captureScreenshot".to_string(),
            Some("S-1".to_string())
        ))
    );

    // Second recording is still active, so the gate must stay installed until lease2 drops.
    assert!(client.is_screenshot_gate_active());
    drop(lease2);
    assert!(!client.is_screenshot_gate_active());

    server.close(&client).await;
}
