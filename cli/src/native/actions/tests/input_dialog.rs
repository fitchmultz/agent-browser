use super::super::*;
use super::support::isolated_state;
use crate::test_utils::EnvGuard;

#[tokio::test]
#[ignore]
async fn e2e_failed_wheel_dispatch_preserves_pointer() {
    let mut state = DaemonState::new();
    let response =
        execute_command(&json!({ "action": "launch", "headless": true }), &mut state).await;
    assert_eq!(response["success"], true, "{response}");
    state.mouse_state = MouseState {
        x: 50.0,
        y: 60.0,
        buttons: 1,
        modifiers: 0,
    };
    let mgr = state.browser.as_ref().unwrap();
    mgr.client
        .send_command(
            "Target.detachFromTarget",
            Some(json!({ "sessionId": mgr.active_session_id().unwrap() })),
            None,
        )
        .await
        .unwrap();
    let result = handle_wheel(&json!({ "x": 200, "y": 300, "deltaY": 40 }), &mut state).await;
    let pointer = state.mouse_state;
    close_current_browser(&mut state).await.unwrap();

    assert!(
        result.is_err(),
        "detached session accepted wheel: {result:?}"
    );
    assert_eq!((pointer.x, pointer.y, pointer.buttons), (50.0, 60.0, 1));
}

/// Serves CDP without ever answering `Runtime.evaluate`, and optionally emits
/// one `Page.javascriptDialogOpening` for `dialog_type`, so the settle
/// barrier has something to race against.
async fn settle_server(dialog_type: Option<&'static str>) -> String {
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
            let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let Some(dialog_type) = dialog_type.filter(|_| request["method"] == "Runtime.evaluate")
            else {
                continue;
            };
            let event = json!({
                "method": "Page.javascriptDialogOpening",
                "params": { "type": dialog_type, "message": "sure?", "url": "" },
                "sessionId": "S-PAGE",
            });
            if ws.send(Message::Text(event.to_string())).await.is_err() {
                return;
            }
        }
    });
    url
}

/// Serves CDP for key presses: each `triggers` entry ("keyDown:a") opens a
/// `confirm` and withholds that event's ack; everything else is acked.
/// Records every request it was sent.
async fn press_server(triggers: Vec<&'static str>) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let mut triggers: std::collections::VecDeque<&'static str> = triggers.into();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            recorded.lock().unwrap().push(request.clone());
            let trigger = format!(
                "{}:{}",
                request["params"]["type"].as_str().unwrap_or(""),
                request["params"]["key"].as_str().unwrap_or(""),
            );
            let opens_dialog = request["method"] == "Input.dispatchKeyEvent"
                && triggers
                    .front()
                    .is_some_and(|next| *next == trigger.as_str());
            if opens_dialog {
                triggers.pop_front();
                let event = json!({
                    "method": "Page.javascriptDialogOpening",
                    "params": { "type": "confirm", "message": "sure?", "url": "" },
                    "sessionId": "S-PAGE",
                });
                if ws.send(Message::Text(event.to_string())).await.is_err() {
                    return;
                }
                // The blocked event never gets an ack.
                continue;
            }
            let reply = json!({ "id": request["id"], "result": {} });
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, seen)
}

fn sent_key_events(seen: &Arc<std::sync::Mutex<Vec<Value>>>) -> Vec<(String, String)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|request| request["method"] == "Input.dispatchKeyEvent")
        .map(|request| {
            (
                request["params"]["type"].as_str().unwrap_or("").to_string(),
                request["params"]["key"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

fn sent_methods(seen: &Arc<std::sync::Mutex<Vec<Value>>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|request| request["method"].as_str().unwrap_or("").to_string())
        .collect()
}

fn key_up_params(key: &str) -> crate::native::cdp::types::DispatchKeyEventParams {
    crate::native::cdp::types::DispatchKeyEventParams {
        event_type: "keyUp".to_string(),
        key: Some(key.to_string()),
        code: Some("KeyA".to_string()),
        text: None,
        unmodified_text: None,
        windows_virtual_key_code: Some(65),
        modifiers: None,
        location: None,
        commands: None,
    }
}

fn key_debt(session: &str, target: &str, dialog: Option<&str>) -> interaction::PendingKeyReleases {
    interaction::PendingKeyReleases {
        session_id: session.to_string(),
        target_id: Some(target.to_string()),
        dialog_session: dialog.map(str::to_string),
        releases: vec![key_up_params("a")],
    }
}

async fn press_with_dialog_race(
    client: &CdpClient,
    key: &str,
    chord: i32,
) -> interaction::PressOutcome {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        interaction::press_key_with_chord_and_held(
            client,
            "S-PAGE",
            key,
            chord,
            0,
            Some("T-PAGE".to_string()),
            interaction::PressOptions {
                target_macos: false,
                auto_dialog: true,
            },
        ),
    )
    .await
    .expect("a dialog must not hold the press open")
    .unwrap()
}

#[tokio::test]
async fn campaign_press_dialog_race_keeps_only_unsent_releases() {
    let (url, seen) = press_server(vec!["keyDown:a"]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let outcome = press_with_dialog_race(&client, "a", 4).await;
    assert!(outcome.dialog_opened);
    let mut pending = outcome
        .pending_releases
        .expect("the key and its chord modifier are still owed");
    assert_eq!(pending.dialog_session.as_deref(), Some("S-PAGE"));
    assert_eq!(pending.target_id.as_deref(), Some("T-PAGE"));

    // The press stopped on the blocked keyDown, so nothing was released yet.
    assert_eq!(
        sent_key_events(&seen),
        [
            ("keyDown".to_string(), "Meta".to_string()),
            ("keyDown".to_string(), "a".to_string()),
        ]
    );

    // Once the dialog is gone the owed releases go out, key first.
    assert_eq!(
        pending.flush(&client, true).await,
        interaction::KeyRecovery::Done
    );
    assert!(pending.releases.is_empty());
    assert_eq!(
        &sent_key_events(&seen)[2..],
        [
            ("keyUp".to_string(), "a".to_string()),
            ("keyUp".to_string(), "Meta".to_string()),
        ]
    );
}

#[tokio::test]
async fn campaign_press_skips_phantom_keyups() {
    // The dialog opens on the chord modifier's keyDown, so the key itself
    // never went down and must not get a release.
    let (url, seen) = press_server(vec!["keyDown:Meta"]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let outcome = press_with_dialog_race(&client, "a", 4).await;
    let pending = outcome.pending_releases.expect("the modifier is owed");
    assert_eq!(pending.releases.len(), 1);
    assert_eq!(pending.releases[0].event_type, "keyUp");
    assert_eq!(pending.releases[0].key.as_deref(), Some("Meta"));
    assert_eq!(
        sent_key_events(&seen),
        [("keyDown".to_string(), "Meta".to_string())]
    );

    // With two modifiers, a dialog on the first one owes only that one.
    let (url, _) = press_server(vec!["keyDown:Control"]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let outcome = press_with_dialog_race(&client, "a", 2 | 8).await;
    let pending = outcome.pending_releases.expect("the modifier is owed");
    let keys: Vec<&str> = pending
        .releases
        .iter()
        .filter_map(|params| params.key.as_deref())
        .collect();
    assert_eq!(keys, ["Control"]);
}

#[tokio::test]
async fn campaign_press_recovery_survives_second_dialog() {
    let (url, seen) = press_server(vec!["keyDown:a", "keyUp:a"]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let outcome = press_with_dialog_race(&client, "a", 4).await;
    let mut pending = outcome.pending_releases.expect("two releases are owed");
    assert_eq!(pending.releases.len(), 2);

    // The first release goes out and opens a second confirm: recovery stops
    // quickly and keeps only the release that never reached the wire.
    let started = std::time::Instant::now();
    assert_eq!(
        pending.flush(&client, true).await,
        interaction::KeyRecovery::Interrupted(Some("S-PAGE".to_string()))
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "recovery must not block on the second dialog: {:?}",
        started.elapsed()
    );
    assert_eq!(pending.releases.len(), 1);
    assert_eq!(pending.releases[0].key.as_deref(), Some("Meta"));

    // When that dialog is gone the remaining release goes out, and the wire
    // never sees the same keyUp twice.
    assert_eq!(
        pending.flush(&client, true).await,
        interaction::KeyRecovery::Done
    );
    assert!(pending.releases.is_empty());
    assert_eq!(
        &sent_key_events(&seen)[2..],
        [
            ("keyUp".to_string(), "a".to_string()),
            ("keyUp".to_string(), "Meta".to_string()),
        ]
    );
}

/// Records every request and never answers any of them, so each key event
/// waits for an ack that never comes.
async fn silent_key_server() -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            recorded.lock().unwrap().push(request);
        }
    });
    (url, seen)
}

#[tokio::test]
async fn campaign_key_recovery_stops_at_the_deadline() {
    let (url, seen) = silent_key_server().await;
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&url).await.unwrap(),
        url.clone(),
    ));
    state
        .pending_key_releases
        .push(key_debt("S-OWNER", "T-OWNER", Some("S-OWNER")));

    // One unacknowledged release ends the flush at its deadline; the daemon
    // must not retry it in the same call, or the lock never comes back.
    let started = std::time::Instant::now();
    state.flush_key_releases_for_owner("S-OWNER").await;
    let elapsed = started.elapsed();
    assert!(
        elapsed + std::time::Duration::from_millis(20) >= interaction::KEY_RECOVERY_DEADLINE
            && elapsed < std::time::Duration::from_secs(2),
        "a silent ack must end the flush once, at its deadline: {elapsed:?}"
    );
    // The keyUp was written but never acknowledged, so it is not retried.
    assert_eq!(sent_key_events(&seen).len(), 1);
    assert!(state.pending_key_releases.is_empty());
}

#[tokio::test]
async fn campaign_key_recovery_never_repeats_a_key_up() {
    let (url, seen) = press_server(vec!["keyDown:a", "keyUp:a"]).await;
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&url).await.unwrap(),
        url.clone(),
    ));
    let client = state.browser.as_ref().unwrap().client.clone();
    let outcome = press_with_dialog_race(&client, "a", 4).await;
    state.owe_key_releases(outcome.pending_releases);
    assert_eq!(state.pending_key_releases.len(), 1);

    // Recovery writes the key's release once, which opens a second confirm.
    state.flush_key_releases_for_owner("S-PAGE").await;
    assert_eq!(state.pending_key_releases.len(), 1);
    assert_eq!(state.pending_key_releases[0].releases.len(), 1);

    // The next close sends the remaining modifier release.
    state.flush_key_releases_for_dialog(Some("S-PAGE")).await;
    assert!(state.pending_key_releases.is_empty());

    let ups: Vec<String> = sent_key_events(&seen)
        .into_iter()
        .filter(|(event_type, _)| event_type == "keyUp")
        .map(|(_, key)| key)
        .collect();
    assert_eq!(ups, ["a", "Meta"]);
}

#[tokio::test]
async fn campaign_silent_ack_does_not_strand_the_modifier_on_a_closed_dialog() {
    let (url, seen) = silent_key_server().await;
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&url).await.unwrap(),
        url.clone(),
    ));
    // A `Meta+a` press owed both releases, and the first one timed out with
    // no new dialog, so no close event will ever name this debt again.
    state
        .pending_key_releases
        .push(interaction::PendingKeyReleases {
            session_id: "S-OWNER".to_string(),
            target_id: Some("T-OWNER".to_string()),
            dialog_session: Some("S-OWNER".to_string()),
            releases: vec![key_up_params("a"), key_up_params("Meta")],
        });

    state.flush_key_releases_for_dialog(Some("S-OWNER")).await;

    // The Meta release still reaches the wire, and the debt does not stay
    // parked on a dialog that already closed.
    let ups: Vec<String> = sent_key_events(&seen)
        .into_iter()
        .map(|(_, key)| key)
        .collect();
    assert_eq!(ups, ["a", "Meta"]);
    assert!(state.pending_key_releases.is_empty());
}

/// Serves CDP for a dismissal whose deferred keyUp opens a second dialog:
/// `Page.handleJavaScriptDialog` closes dialog 1, the `a` keyUp emits
/// dialog 2 and stays unacknowledged, and every other command is acked.
/// Records every request; the returned sender injects later events.
async fn second_dialog_server() -> (
    String,
    Arc<std::sync::Mutex<Vec<Value>>>,
    tokio::sync::mpsc::UnboundedSender<Value>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let (events, mut injected) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        loop {
            tokio::select! {
                message = ws.next() => {
                    let Some(Ok(Message::Text(text))) = message else {
                        break;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    recorded.lock().unwrap().push(request.clone());
                    if request["method"] == "Page.handleJavaScriptDialog" {
                        let closed = json!({
                            "method": "Page.javascriptDialogClosed",
                            "params": {},
                            "sessionId": "S-PAGE",
                        });
                        if ws.send(Message::Text(closed.to_string())).await.is_err() {
                            break;
                        }
                    } else if request["method"] == "Input.dispatchKeyEvent"
                        && request["params"]["type"] == "keyUp"
                        && request["params"]["key"] == "a"
                    {
                        // The blocked press opens dialog 2; its keyUp never
                        // gets an ack.
                        let opened = json!({
                            "method": "Page.javascriptDialogOpening",
                            "params": { "type": "confirm", "message": "again?", "url": "" },
                            "sessionId": "S-PAGE",
                        });
                        if ws.send(Message::Text(opened.to_string())).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let reply = json!({ "id": request["id"], "result": {} });
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
                Some(event) = injected.recv() => {
                    if ws.send(Message::Text(event.to_string())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    (url, seen, events)
}

#[tokio::test]
async fn campaign_dialog_close_before_a_newer_opening_keeps_its_debt() {
    let (url, seen, events) = second_dialog_server().await;
    let mut state = DaemonState::new();
    let mut browser =
        BrowserManager::for_test(CdpClient::connect(&url).await.unwrap(), url.clone());
    browser.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "T-PAGE".to_string(),
        session_id: "S-PAGE".to_string(),
        url: "https://example.test/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "confirm".to_string(),
        message: "sure?".to_string(),
        url: String::new(),
        default_prompt: None,
        session_id: Some("S-PAGE".to_string()),
        owner_context: None,
    });
    state
        .pending_key_releases
        .push(interaction::PendingKeyReleases {
            session_id: "S-PAGE".to_string(),
            target_id: Some("T-PAGE".to_string()),
            dialog_session: Some("S-PAGE".to_string()),
            releases: vec![key_up_params("a"), key_up_params("Meta")],
        });

    // Dismissing dialog 1 sends the `a` release, which opens dialog 2, so
    // only the Meta release stays owed and now waits on dialog 2.
    handle_dialog(&json!({ "response": "accept" }), &mut state)
        .await
        .unwrap();
    assert_eq!(state.pending_key_releases.len(), 1);
    let debt = &state.pending_key_releases[0];
    assert_eq!(debt.releases.len(), 1, "Meta is still owed");
    assert_eq!(debt.releases[0].key.as_deref(), Some("Meta"));
    assert_eq!(debt.dialog_session.as_deref(), Some("S-PAGE"));

    // The drained batch has dialog 1's close and dialog 2's opening, so the
    // close must not replay against dialog 2's debt.
    state.drain_cdp_events_background().await.unwrap();
    assert_eq!(
        sent_key_events(&seen)
            .into_iter()
            .filter(|(_, key)| key == "Meta")
            .count(),
        0,
        "Meta must wait for dialog 2, not go into a blocked page: {:?}",
        sent_key_events(&seen)
    );
    assert_eq!(state.pending_key_releases.len(), 1);

    // Dialog 2 closing releases it.
    events
        .send(json!({
            "method": "Page.javascriptDialogClosed",
            "params": {},
            "sessionId": "S-PAGE",
        }))
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    state.drain_cdp_events_background().await.unwrap();

    assert_eq!(
        sent_key_events(&seen)
            .into_iter()
            .filter(|(_, key)| key == "Meta")
            .count(),
        1,
        "dialog 2 closing must release Meta: {:?}",
        sent_key_events(&seen)
    );
    assert!(state.pending_key_releases.is_empty());
}

#[tokio::test]
async fn campaign_settle_survives_a_dialog_in_a_background_tab() {
    let (url, seen) = press_server(Vec::new()).await;
    let mut state = DaemonState::new();
    let mut browser =
        BrowserManager::for_test(CdpClient::connect(&url).await.unwrap(), url.clone());
    for (tab_id, target_id, session_id, active) in
        [(1, "T-FG", "S-FG", true), (2, "T-BG", "S-BG", false)]
    {
        let page = crate::native::browser::PageInfo {
            tab_id,
            label: None,
            target_id: target_id.to_string(),
            session_id: session_id.to_string(),
            url: "https://example.test/".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        };
        if active {
            browser.add_page(page);
        } else {
            browser.add_page_without_activation(page);
        }
    }
    state.browser = Some(browser);
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "confirm".to_string(),
        message: "sure?".to_string(),
        url: String::new(),
        default_prompt: None,
        session_id: Some("S-BG".to_string()),
        owner_context: None,
    });

    // A dialog in the background tab must not disable the settle on the
    // tab being driven.
    handle_inserttext(&json!({ "text": "x" }), &state)
        .await
        .unwrap();
    assert!(
        sent_methods(&seen)
            .iter()
            .any(|method| method == "Runtime.evaluate"),
        "the foreground settle must still run: {:?}",
        sent_methods(&seen)
    );

    // The dialog on the tab being driven still holds the settle back.
    state.pending_dialog.as_mut().unwrap().session_id = Some("S-FG".to_string());
    seen.lock().unwrap().clear();
    handle_inserttext(&json!({ "text": "x" }), &state)
        .await
        .unwrap();
    assert!(
        !sent_methods(&seen)
            .iter()
            .any(|method| method == "Runtime.evaluate"),
        "a dialog on the active tab must keep the settle barrier: {:?}",
        sent_methods(&seen)
    );
}

#[tokio::test]
async fn campaign_key_releases_are_per_owner_and_tab() {
    let (url, seen) = press_server(Vec::new()).await;
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&url).await.unwrap(),
        url.clone(),
    ));
    state
        .pending_key_releases
        .push(key_debt("S-A", "T-A", Some("S-A")));
    state
        .pending_key_releases
        .push(key_debt("S-B", "T-B", Some("S-B")));

    // Dismissing B's dialog never flushes A's unrelated debt.
    state.flush_key_releases_for_owner("S-B").await;
    assert_eq!(sent_key_events(&seen).len(), 1);
    assert_eq!(state.pending_key_releases.len(), 1);
    assert_eq!(state.pending_key_releases[0].session_id, "S-A");

    // A dialog that closes in another tab is not A's dialog either.
    state.flush_key_releases_for_dialog(Some("S-B")).await;
    assert_eq!(sent_key_events(&seen).len(), 1);
    assert_eq!(state.pending_key_releases.len(), 1);

    // A's own dialog close sends A's release and clears the debt.
    state.flush_key_releases_for_dialog(Some("S-A")).await;
    assert_eq!(sent_key_events(&seen).len(), 2);
    assert!(state.pending_key_releases.is_empty());

    // An explicit tab close or detach drops that owner's debt only.
    state
        .pending_key_releases
        .push(key_debt("S-A", "T-A", Some("S-A")));
    state
        .pending_key_releases
        .push(interaction::PendingKeyReleases {
            dialog_session: None,
            ..key_debt("S-C", "T-C", None)
        });
    state.clear_key_releases_for(Some("S-A"), None);
    assert_eq!(state.pending_key_releases.len(), 1);
    assert_eq!(state.pending_key_releases[0].session_id, "S-C");
    state.clear_key_releases_for(None, Some("T-C"));
    assert!(state.pending_key_releases.is_empty());

    // A direct-page session is addressed by its empty session id, and its
    // dismissal must reach the debt that press left behind.
    state
        .pending_key_releases
        .push(interaction::PendingKeyReleases {
            session_id: String::new(),
            target_id: None,
            dialog_session: None,
            releases: vec![key_up_params("a")],
        });
    state.flush_key_releases_for_owner("").await;
    assert!(state.pending_key_releases.is_empty());
}

/// Answers `Browser.getVersion` with `user_agent`, or never answers at all
/// when `answer` is false, on every connection, recording the methods sent.
async fn platform_server(
    user_agent: &'static str,
    answer: bool,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    recorded
                        .lock()
                        .unwrap()
                        .push(request["method"].as_str().unwrap_or("").to_string());
                    if !answer {
                        continue;
                    }
                    let reply = json!({
                        "id": request["id"],
                        "result": { "product": "Chrome/130.0.0.0", "userAgent": user_agent },
                    });
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, seen)
}

fn platform_probes(seen: &Arc<std::sync::Mutex<Vec<String>>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|method| *method == "Browser.getVersion")
        .count()
}

#[tokio::test]
async fn campaign_meta_select_all_platform_probe_is_lazy() {
    let (url, seen) = platform_server(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/130.0.0.0",
        true,
    )
    .await;
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&url).await.unwrap(),
        url.clone(),
    ));

    // An ordinary key never asks the browser what platform it runs on.
    assert!(!meta_select_all_target_macos(&mut state, "Enter", 0, 0).await);
    assert_eq!(platform_probes(&seen), 0);

    // The one press that depends on macOS asks once and caches the answer.
    assert!(meta_select_all_target_macos(&mut state, "a", 4, 0).await);
    assert_eq!(platform_probes(&seen), 1);
    assert!(meta_select_all_target_macos(&mut state, "a", 4, 0).await);
    assert_eq!(platform_probes(&seen), 1);

    // The same URL on a new connection is a new browser: probe it again.
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&url).await.unwrap(),
        url.clone(),
    ));
    assert!(meta_select_all_target_macos(&mut state, "a", 4, 0).await);
    assert_eq!(platform_probes(&seen), 2);

    // A probe that never answers gives up at its deadline, never hangs.
    let (slow, _) = platform_server("", false).await;
    state.browser = Some(BrowserManager::for_test(
        CdpClient::connect(&slow).await.unwrap(),
        slow,
    ));
    let started = std::time::Instant::now();
    assert!(!meta_select_all_target_macos(&mut state, "a", 4, 0).await);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "a silent probe must stop at its deadline: {:?}",
        started.elapsed()
    );
}

/// Sends one `Page.javascriptDialogOpening` as soon as a client connects,
/// then acks every command, recording what it was sent.
async fn eager_dialog_server() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let event = json!({
            "method": "Page.javascriptDialogOpening",
            "params": { "type": "confirm", "message": "sure?", "url": "" },
            "sessionId": "S-PAGE",
        });
        if ws.send(Message::Text(event.to_string())).await.is_err() {
            return;
        }
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            recorded
                .lock()
                .unwrap()
                .push(request["method"].as_str().unwrap_or("").to_string());
            let reply =
                json!({ "id": request["id"], "result": { "result": { "type": "undefined" } } });
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, seen)
}

#[tokio::test]
async fn campaign_settle_skips_when_a_dialog_is_already_queued() {
    let (url, seen) = eager_dialog_server().await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut events = client.subscribe();
    // Let the dialog event reach the subscription before the barrier runs.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let started = std::time::Instant::now();
    settle_after_input(&client, "S-PAGE", true, &mut events).await;
    assert!(
        started.elapsed() < std::time::Duration::from_millis(150),
        "a queued dialog must end the settle at once: {:?}",
        started.elapsed()
    );
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "Runtime.evaluate"),
        "the settle must not evaluate on a blocked page: {:?}",
        seen.lock().unwrap()
    );
}

#[tokio::test]
async fn campaign_keyboard_settle_deadline() {
    // The barrier waits for one frame plus a macrotask, strictly bounded.
    assert!(INPUT_SETTLE_DEADLINE >= std::time::Duration::from_millis(250));
    assert!(INPUT_SETTLE_DEADLINE <= std::time::Duration::from_millis(500));

    // A page that never runs the frame frees the command at the deadline.
    let client = CdpClient::connect(&settle_server(None).await)
        .await
        .unwrap();
    let mut events = client.subscribe();
    let started = std::time::Instant::now();
    settle_after_input(&client, "S-PAGE", true, &mut events).await;
    let stalled = started.elapsed();
    assert!(
        stalled + std::time::Duration::from_millis(20) >= INPUT_SETTLE_DEADLINE
            && stalled < std::time::Duration::from_secs(2),
        "settle must stop at its deadline, took {stalled:?}"
    );

    // A manual dialog ends it at once; an auto-handled one does not.
    let client = CdpClient::connect(&settle_server(Some("confirm")).await)
        .await
        .unwrap();
    let mut events = client.subscribe();
    let started = std::time::Instant::now();
    settle_after_input(&client, "S-PAGE", true, &mut events).await;
    assert!(
        started.elapsed() < INPUT_SETTLE_DEADLINE,
        "a confirm must end the settle early, took {:?}",
        started.elapsed()
    );

    let client = CdpClient::connect(&settle_server(Some("alert")).await)
        .await
        .unwrap();
    let mut events = client.subscribe();
    let started = std::time::Instant::now();
    settle_after_input(&client, "S-PAGE", true, &mut events).await;
    assert!(
        started.elapsed() + std::time::Duration::from_millis(20) >= INPUT_SETTLE_DEADLINE,
        "an auto-dismissed alert must not cut the settle short, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn mouse_move_duration_includes_cdp_response_latency() {
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut positions = Vec::new();
        for _ in 0..4 {
            let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(&message).unwrap();
            assert_eq!(command["method"], "Input.dispatchMouseEvent");
            assert_eq!(command["params"]["buttons"], 1);
            positions.push((
                command["params"]["x"].as_f64().unwrap(),
                command["params"]["y"].as_f64().unwrap(),
            ));
            tokio::time::sleep(Duration::from_millis(200)).await;
            ws.send(Message::Text(
                json!({ "id": command["id"], "result": {} }).to_string(),
            ))
            .await
            .unwrap();
        }
        positions
    });
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mouse = MouseState::default();
    let history = Arc::new(std::sync::Mutex::new(
        recording::RecordingCursorHistory::default(),
    ));
    let started = tokio::time::Instant::now();
    move_mouse_interpolated(
        &client,
        "page",
        &mut mouse,
        400.0,
        200.0,
        &PointerMoveOptions {
            mode: "human".into(),
            seed: 42,
            duration_ms: 1000,
            steps: Some(4),
        },
        1,
        (0.0, 0.0),
        &history,
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(1000));
    assert!(
        elapsed < Duration::from_millis(1600),
        "response latency was added to the movement duration: {elapsed:?}"
    );
    let positions = server.await.unwrap();
    assert_eq!(positions.last(), Some(&(400.0, 200.0)));
    assert_eq!((mouse.x, mouse.y), (400.0, 200.0));
}

#[test]
fn test_mouse_event_params_preserve_position_and_buttons() {
    let mut mouse_state = MouseState::default();

    let move_params = build_mouse_event_params(
        &mut mouse_state,
        "mouseMoved",
        Some(120.0),
        Some(240.0),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(move_params.x, 120.0);
    assert_eq!(move_params.y, 240.0);
    assert_eq!(move_params.buttons, Some(0));

    let down_params = build_mouse_event_params(
        &mut mouse_state,
        "mousePressed",
        None,
        None,
        Some("left"),
        None,
        Some(1),
        None,
        None,
        None,
    );
    assert_eq!(down_params.x, 120.0);
    assert_eq!(down_params.y, 240.0);
    assert_eq!(down_params.button.as_deref(), Some("left"));
    assert_eq!(down_params.buttons, Some(1));
    assert_eq!(mouse_state.buttons, 1);

    let drag_move_params = build_mouse_event_params(
        &mut mouse_state,
        "mouseMoved",
        Some(150.0),
        Some(260.0),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(drag_move_params.buttons, Some(1));
    assert_eq!(drag_move_params.button.as_deref(), Some("left"));
    assert_eq!(mouse_state.x, 150.0);
    assert_eq!(mouse_state.y, 260.0);

    let up_params = build_mouse_event_params(
        &mut mouse_state,
        "mouseReleased",
        None,
        None,
        Some("left"),
        None,
        Some(1),
        None,
        None,
        None,
    );
    assert_eq!(up_params.x, 150.0);
    assert_eq!(up_params.y, 260.0);
    assert_eq!(up_params.buttons, Some(0));
    assert_eq!(mouse_state.buttons, 0);
}

#[test]
fn test_reset_input_state_clears_mouse_state() {
    let mut state = DaemonState::new();
    state.mouse_state.x = 12.0;
    state.mouse_state.y = 34.0;
    state.mouse_state.buttons = 1;
    state.pending_pointer_release = Some(crate::native::interaction::PendingRelease {
        session_id: "session".into(),
        owner_tab: None,
        blocked: true,
        owner_position: (12.0, 34.0),
        x: 12.0,
        y: 34.0,
        button: Some(crate::native::pointer::MouseButton::Left),
        click_count: 1,
        modifiers: crate::native::pointer::Modifiers::default(),
    });
    state.mouse_state.modifiers = 8;

    state.reset_input_state();

    assert_eq!(state.mouse_state.x, 0.0);
    assert_eq!(state.mouse_state.y, 0.0);
    assert_eq!(state.mouse_state.buttons, 0);
    assert!(state.pending_pointer_release.is_none());
    assert_eq!(state.mouse_state.modifiers, 0);
}

#[test]
fn test_mouse_event_params_carry_held_modifiers() {
    let mut mouse_state = MouseState {
        modifiers: 1 | 8,
        ..MouseState::default()
    };
    let held = build_mouse_event_params(
        &mut mouse_state,
        "mouseMoved",
        Some(1.0),
        Some(1.0),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(held.modifiers, Some(9));

    let explicit = build_mouse_event_params(
        &mut mouse_state,
        "mouseMoved",
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(2),
    );
    assert_eq!(explicit.modifiers, Some(2));

    mouse_state.modifiers = 0;
    let none = build_mouse_event_params(
        &mut mouse_state,
        "mouseMoved",
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(none.modifiers, None);
}

#[test]
fn a_relaunch_releases_shift_for_keys_recorded_into_a_secret_field() {
    let secret = crate::native::flow::FieldTraits::from_value(&json!({ "type": "password" }));
    let press = |state: &mut DaemonState, key: &str| {
        let held = state.mouse_state.modifiers;
        state.flow.begin(
            "press",
            &json!({ "action": "press", "key": key }),
            &RefMap::new(),
            None,
            Some(&secret),
            held,
        );
    };
    let mut state = DaemonState::new();
    state.flow.begin_capture(None);
    state.mouse_state.modifiers = 8;
    press(&mut state, "a");
    assert_eq!(state.flow.key_buffer(), "A");
    state.reset_input_state();
    assert_eq!(state.mouse_state.modifiers, 0);
    press(&mut state, "b");
    assert_eq!(state.flow.key_buffer(), "Ab");
}

#[tokio::test]
async fn input_mode_session_default_and_override() {
    let (_env, mut state) = isolated_state();
    // Even a rejected command must not leak a per-command override.
    let _ = execute_command(
        &json!({ "action": "cdp_url", "inputMode": "human" }),
        &mut state,
    )
    .await;
    assert_eq!(state.input_mode, "instant");

    let _ = execute_command(
        &json!({ "action": "cdp_url", "defaultInputMode": "smooth", "inputMode": "human" }),
        &mut state,
    )
    .await;
    assert_eq!(state.input_mode, "smooth");
    let _ = execute_command(&json!({ "action": "cdp_url" }), &mut state).await;
    assert_eq!(state.input_mode, "smooth");
}

#[test]
fn mouse_path_interpolation_and_steps() {
    assert_eq!(
        interpolated_mouse_point(0.0, 0.0, 100.0, 0.0, 0.0, 1.0, 10.0, 1, 2),
        (50.0, 10.0)
    );
    assert_eq!(
        interpolated_mouse_point(0.0, 0.0, 100.0, 0.0, 0.0, 1.0, 10.0, 2, 2),
        (100.0, 0.0)
    );
    assert_eq!(interpolated_mouse_steps(10.0, 100, None, true), 7);
    assert_eq!(interpolated_mouse_steps(10.0, 100, None, false), 1);
    assert_eq!(interpolated_mouse_steps(10.0, 100, Some(3), true), 3);
}

#[test]
fn parse_key_chord_cases() {
    for (input, expected_key, expected_mods) in [
        ("a", "a", None),
        ("Enter", "Enter", None),
        ("Control+a", "a", Some(2)),
        ("Ctrl+c", "c", Some(2)),
        ("Shift+Enter", "Enter", Some(8)),
        ("Control+Shift+a", "a", Some(2 | 8)),
        ("Meta+a", "a", Some(4)),
        ("Alt+Tab", "Tab", Some(1)),
        ("+", "+", None),
    ] {
        assert_eq!(
            parse_key_chord(input),
            (expected_key.to_string(), expected_mods),
            "{input}"
        );
    }
}

#[test]
fn auto_dialog_env_flag_cases() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_NO_AUTO_DIALOG"]);
    for (value, expected) in [
        (None, true),
        (Some("1"), false),
        (Some("true"), false),
        (Some("no"), true),
    ] {
        match value {
            Some(v) => guard.set("AGENT_BROWSER_NO_AUTO_DIALOG", v),
            None => guard.remove("AGENT_BROWSER_NO_AUTO_DIALOG"),
        }
        assert_eq!(DaemonState::new().auto_dialog, expected, "{value:?}");
    }
}
