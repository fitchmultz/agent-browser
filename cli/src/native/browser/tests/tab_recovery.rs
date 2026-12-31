use super::*;

// -----------------------------------------------------------------------
// Discarded-tab revival tests (#1528)
// -----------------------------------------------------------------------

/// Mock CDP endpoint with two page targets; the second mimics a
/// Memory-Saver-discarded tab: its session exists but renderer-bound
/// commands get no response until Target.activateTarget revives it (when
/// `revivable`).
async fn start_mock_cdp_browser_with_discarded_tab(revivable: bool) -> String {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        let mut revived = false;

        while let Some(Ok(msg)) = rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Ping(p) => {
                    let _ = tx.send(Message::Pong(p)).await;
                    continue;
                }
                _ => continue,
            };
            let cmd: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let method = cmd["method"].as_str().unwrap_or("");
            let session = cmd["sessionId"].as_str().unwrap_or("");
            let respond = |result: Value| json!({ "id": id, "result": result }).to_string();

            let reply = match method {
                "Target.setDiscoverTargets" | "Target.setAutoAttach" => Some(respond(json!({}))),
                "Target.getTargets" => Some(respond(json!({
                    "targetInfos": [
                        {
                            "targetId": "T-ALIVE",
                            "type": "page",
                            "title": "alive",
                            "url": "https://alive.test/",
                            "attached": false,
                        },
                        {
                            "targetId": "T-DISCARDED",
                            "type": "page",
                            "title": "discarded",
                            "url": "https://discarded.test/",
                            "attached": false,
                        },
                    ]
                }))),
                "Target.attachToTarget" => {
                    let target = cmd["params"]["targetId"].as_str().unwrap_or("");
                    Some(respond(json!({ "sessionId": format!("S-{}", target) })))
                }
                // The browser answers Target.activateTarget even when the
                // renderer is gone, and activating a discarded tab reloads
                // and respawns it.
                "Target.activateTarget" => {
                    if cmd["params"]["targetId"].as_str() == Some("T-DISCARDED") && revivable {
                        revived = true;
                    }
                    Some(respond(json!({})))
                }
                // Renderer-bound commands on the discarded session never
                // get any response until the tab is revived.
                _ if session == "S-T-DISCARDED" && !revived => None,
                "Runtime.evaluate" => Some(respond(
                    json!({ "result": { "type": "string", "value": "https://discarded.test/" } }),
                )),
                _ => Some(respond(json!({}))),
            };
            if let Some(r) = reply {
                let _ = tx.send(Message::Text(r)).await;
            }
        }
    });

    url
}

/// Regression test for #1528: switching to a discarded tab must revive it
/// via Target.activateTarget instead of hanging until the CDP command
/// timeout (and wedging the daemon behind the held state lock), and report
/// the revival.
#[tokio::test]
async fn test_tab_switch_revives_discarded_tab() {
    let url = start_mock_cdp_browser_with_discarded_tab(true).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);
    assert_eq!(mgr.active_page_index, 0);

    let result = tokio::time::timeout(Duration::from_secs(20), mgr.tab_switch(1, None))
        .await
        .expect("tab_switch must not hang on a discarded tab")
        .expect("switching to a discarded tab should revive it");

    assert_eq!(result["tabId"], json!("t2"));
    assert_eq!(
        result["revived"],
        json!(true),
        "a revived tab must report revived:true so the recovery is not silent"
    );
    assert_eq!(mgr.active_page_index, 1);
}

/// Regression test for #1528: when the dead tab cannot be revived, the
/// switch must fail fast with a clear error and must NOT leave
/// active_page_index pointing at the dead tab, which would wedge every
/// subsequent command (and the periodic autosave) against it.
#[tokio::test]
async fn test_tab_switch_to_dead_tab_fails_without_poisoning_active_tab() {
    let url = start_mock_cdp_browser_with_discarded_tab(false).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");

    let err = tokio::time::timeout(Duration::from_secs(25), mgr.tab_switch(1, None))
        .await
        .expect("tab_switch must not hang on a dead tab")
        .expect_err("switching to an unrevivable tab should fail");

    assert!(err.contains("not responding"), "unexpected error: {}", err);
    assert_eq!(
        mgr.active_page_index, 0,
        "a failed switch must not leave the active tab pointing at a dead renderer"
    );
}

async fn start_mock_cdp_browser_with_crashed_tab() -> String {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        let event = |method: &str| {
            json!({ "method": method, "params": {}, "sessionId": "S-T-CRASHED" }).to_string()
        };

        while let Some(Ok(msg)) = rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Ping(p) => {
                    let _ = tx.send(Message::Pong(p)).await;
                    continue;
                }
                _ => continue,
            };
            let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let target = cmd["params"]["targetId"].as_str().unwrap_or("");
            let mut reloads = false;
            let result = match cmd["method"].as_str().unwrap_or("") {
                "Target.getTargets" => json!({
                    "targetInfos": [
                        { "targetId": "T-ALIVE", "type": "page", "title": "alive",
                          "url": "https://alive.test/", "attached": false },
                        { "targetId": "T-CRASHED", "type": "page", "title": "crashed",
                          "url": "https://crashed.test/", "attached": false },
                    ]
                }),
                "Target.attachToTarget" => {
                    if target == "T-CRASHED" {
                        let crashed = event("Inspector.targetCrashed");
                        let _ = tx.send(Message::Text(crashed)).await;
                    }
                    json!({ "sessionId": format!("S-{}", target) })
                }
                "Target.activateTarget" if target == "T-CRASHED" => {
                    reloads = true;
                    json!({})
                }
                "Runtime.evaluate" => {
                    json!({ "result": { "type": "string", "value": "https://crashed.test/" } })
                }
                _ => json!({}),
            };
            let reply = json!({ "id": id, "result": result }).to_string();
            let _ = tx.send(Message::Text(reply)).await;
            if reloads {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let reloaded = event("Inspector.targetReloadedAfterCrash");
                let _ = tx.send(Message::Text(reloaded)).await;
            }
        }
    });

    url
}

#[tokio::test]
async fn test_tab_switch_revives_tab_that_crashed_in_the_background() {
    let url = start_mock_cdp_browser_with_crashed_tab().await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);

    let result = tokio::time::timeout(Duration::from_secs(5), mgr.tab_switch(1, None))
        .await
        .expect("tab_switch must not wait out the liveness probe")
        .expect("switching to a crashed tab should revive it");

    assert_eq!(result["revived"], json!(true));
    assert_eq!(mgr.active_page_index, 1);
}

// -----------------------------------------------------------------------
// Regression tests for the #1528 review notes.
// -----------------------------------------------------------------------

/// Record the CDP calls used to initialize and switch tabs.
async fn start_mock_cdp_browser_responsive(
    existing_tabs: bool,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    let commands = Arc::new(Mutex::new(Vec::new()));
    let recorded = commands.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();

        while let Some(Ok(msg)) = rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Ping(p) => {
                    let _ = tx.send(Message::Pong(p)).await;
                    continue;
                }
                _ => continue,
            };
            let cmd: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let method = cmd["method"].as_str().unwrap_or("");
            let respond = |result: Value| json!({ "id": id, "result": result }).to_string();

            recorded.lock().unwrap().push(cmd.clone());

            let reply = match method {
                "Target.createTarget" => Some(respond(json!({"targetId":"T-NEW"}))),
                "Target.getTargets" if !existing_tabs => Some(respond(json!({"targetInfos":[]}))),
                "Target.getTargets" => Some(respond(json!({
                    "targetInfos": [
                        { "targetId": "T-ONE", "type": "page", "title": "one",
                          "url": "https://one.test/", "attached": false },
                        { "targetId": "T-TWO", "type": "page", "title": "two",
                          "url": "https://two.test/", "attached": false },
                    ]
                }))),
                "Target.attachToTarget" => {
                    let target = cmd["params"]["targetId"].as_str().unwrap_or("");
                    Some(respond(json!({ "sessionId": format!("S-{}", target) })))
                }
                "Runtime.evaluate" => Some(respond(
                    json!({ "result": { "type": "string", "value": "https://two.test/" } }),
                )),
                _ => Some(respond(json!({}))),
            };
            if let Some(r) = reply {
                let _ = tx.send(Message::Text(r)).await;
            }
        }
    });

    (url, commands)
}

#[tokio::test]
async fn background_creation_and_switch_only_focus_on_request() {
    for existing_tabs in [false, true] {
        let (url, calls) = start_mock_cdp_browser_responsive(existing_tabs).await;
        let mut mgr = BrowserManager::connect_cdp_with_tls(&url, &Default::default(), true)
            .await
            .unwrap();
        if existing_tabs {
            assert!(mgr.tab_keep.is_empty());
            mgr.tab_new(Some("about:blank"), None).await.unwrap();
        }
        assert_eq!(mgr.tab_keep_of("T-NEW"), TabKeep::Live);
        mgr.set_tab_keep(None, TabKeep::Throttled).await.unwrap();
        mgr.tab_switch(0, None).await.unwrap();
        let selected = mgr.active_target_id().unwrap().to_string();
        assert_eq!(mgr.bound_target_id.as_deref(), Some(selected.as_str()));
        assert_eq!(mgr.tab_keep_of("T-NEW"), TabKeep::Throttled);
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c["method"] == "Page.bringToFront"));
        mgr.bring_to_front().await.unwrap();
        let calls = calls.lock().unwrap();
        let creates: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "Target.createTarget")
            .collect();
        assert_eq!(creates.len(), 1);
        assert_eq!(
            creates[0]["params"],
            json!({"url":"about:blank","background":true})
        );
        let live: Vec<_> = calls
            .iter()
            .filter(|c| {
                c["method"] == "Emulation.setFocusEmulationEnabled"
                    && c["params"]["enabled"] == true
            })
            .collect();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["sessionId"], "S-T-NEW");
        assert_eq!(calls.last().unwrap()["method"], "Page.bringToFront");
        assert_eq!(
            calls.last().unwrap()["sessionId"],
            mgr.active_session_id().unwrap()
        );
    }
}

#[tokio::test]
async fn background_discarded_tab_error_preserves_selection() {
    let (url, activations) =
        super::attach::start_mock_cdp_connect(vec![("LIVE", true), ("DISCARDED", false)], true)
            .await;
    let mut mgr = BrowserManager::connect_cdp_with_tls(&url, &Default::default(), true)
        .await
        .unwrap();
    mgr.tab_switch(0, None).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(6), mgr.tab_switch(1, None))
        .await
        .expect("background switch must stop after the responsiveness probe")
        .unwrap_err();
    assert!(
        error.contains("DISCARDED") && error.contains("bringtofront"),
        "{error}"
    );
    assert_eq!(activations.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(mgr.active_target_id().unwrap(), "LIVE");
    assert_eq!(mgr.bound_target_id.as_deref(), Some("LIVE"));
}

/// A responsive tab must not be reactivated: recovery only runs when the
/// liveness probe gets no answer, so a healthy tab keeps its state and is
/// never touched by Target.activateTarget (#1528).
#[tokio::test]
async fn test_tab_switch_does_not_revive_responsive_tab() {
    let (url, commands) = start_mock_cdp_browser_responsive(true).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);

    let result = tokio::time::timeout(Duration::from_secs(20), mgr.tab_switch(1, None))
        .await
        .expect("tab_switch must not hang")
        .expect("switching to a responsive tab should succeed");

    assert!(
        result.get("revived").is_none(),
        "a responsive tab must not be marked revived"
    );
    assert!(!commands
        .lock()
        .unwrap()
        .iter()
        .any(|cmd| cmd["method"] == "Target.activateTarget"));
}

/// A liveness probe that times out (discarded tab never answers) must not
/// leave its CDP request behind in the pending map after the switch (#1528).
#[tokio::test]
async fn test_tab_switch_cancelled_probe_leaves_no_pending_request() {
    let url = start_mock_cdp_browser_with_discarded_tab(true).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");

    let _ = tokio::time::timeout(Duration::from_secs(20), mgr.tab_switch(1, None))
        .await
        .expect("tab_switch must not hang")
        .expect("switching to a discarded tab should revive it");

    // Cleanup runs on the guard's drop via a spawned task; let it settle.
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        mgr.client.pending_len().await,
        0,
        "a cancelled probe left an orphaned CDP request in the pending map"
    );
}

/// Mock CDP endpoint whose second tab is alive but blocked by a JavaScript
/// dialog: it never answers Runtime.evaluate (its main thread is paused)
/// but still answers domain-enable and other browser-served commands.
/// Returns a counter of Target.activateTarget calls so a test can assert a
/// blocked tab is treated as live without reactivation.
async fn start_mock_cdp_browser_with_dialog_blocked_tab(
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::Message;

    let activations = Arc::new(AtomicUsize::new(0));
    let activations_task = activations.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();

        while let Some(Ok(msg)) = rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Ping(p) => {
                    let _ = tx.send(Message::Pong(p)).await;
                    continue;
                }
                _ => continue,
            };
            let cmd: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let method = cmd["method"].as_str().unwrap_or("");
            let session = cmd["sessionId"].as_str().unwrap_or("");
            let respond = |result: Value| json!({ "id": id, "result": result }).to_string();

            if method == "Target.activateTarget" {
                activations_task.fetch_add(1, Ordering::SeqCst);
            }

            let reply = match method {
                "Target.getTargets" => Some(respond(json!({
                    "targetInfos": [
                        { "targetId": "T-ALIVE", "type": "page", "title": "alive",
                          "url": "https://alive.test/", "attached": false },
                        { "targetId": "T-BLOCKED", "type": "page", "title": "blocked",
                          "url": "https://blocked.test/", "attached": false },
                    ]
                }))),
                "Target.attachToTarget" => {
                    let target = cmd["params"]["targetId"].as_str().unwrap_or("");
                    Some(respond(json!({ "sessionId": format!("S-{}", target) })))
                }
                // The blocked tab's main thread is paused, so evaluation
                // never answers, but the tab is alive: everything else does.
                "Runtime.evaluate" if session == "S-T-BLOCKED" => None,
                "Runtime.evaluate" => Some(respond(
                    json!({ "result": { "type": "string", "value": "https://alive.test/" } }),
                )),
                _ => Some(respond(json!({}))),
            };
            if let Some(r) = reply {
                let _ = tx.send(Message::Text(r)).await;
            }
        }
    });

    (url, activations)
}

/// A live tab blocked by a JavaScript dialog must not be misread as
/// discarded: the probe times out because the main thread is paused, but
/// when a dialog is known to be open on that tab the switch must succeed
/// without reactivation and without hanging on script evaluation.
#[tokio::test]
async fn test_tab_switch_does_not_misclassify_dialog_blocked_tab() {
    let (url, activations) = start_mock_cdp_browser_with_dialog_blocked_tab().await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        mgr.tab_switch(1, Some("S-T-BLOCKED")),
    )
    .await
    .expect("tab_switch must not hang on a dialog-blocked tab")
    .expect("switching to a dialog-blocked live tab should succeed");

    assert!(
        result.get("revived").is_none(),
        "a dialog-blocked live tab must not be marked revived"
    );
    assert_eq!(
        result["dialogBlocked"],
        json!(true),
        "a dialog-blocked switch must surface the block so the agent resolves it"
    );
    assert_eq!(
        activations.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a dialog-blocked live tab must not be reactivated"
    );
    assert_eq!(mgr.active_page_index, 1);
}

/// Closing the active tab must not hang when the tab that becomes active is
/// itself discarded: the successor is revived before domains are enabled,
/// rather than enable_domains blocking on a dead renderer.
#[tokio::test]
async fn test_tab_close_revives_discarded_successor() {
    let url = start_mock_cdp_browser_with_discarded_tab(true).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);
    assert_eq!(mgr.active_page_index, 0);

    // Close the live active tab; the discarded tab becomes the successor.
    let result = tokio::time::timeout(Duration::from_secs(20), mgr.tab_close(Some(0), None))
        .await
        .expect("tab_close must not hang on a discarded successor")
        .expect("closing a tab with a discarded successor should succeed");

    assert_eq!(result["closed"], json!(true));
    assert_eq!(
        result["activeTabRevived"],
        json!(true),
        "a reloaded successor must be surfaced, mirroring tab switch"
    );
    assert_eq!(mgr.pages.len(), 1);
}

/// Once the close has committed, a successor that cannot revive must not
/// turn the completed close into a reported failure: the closed tab is
/// already gone, so reporting an error would leave the caller unable to
/// retry.
#[tokio::test]
async fn test_tab_close_succeeds_even_if_successor_unrevivable() {
    let url = start_mock_cdp_browser_with_discarded_tab(false).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);

    let result = tokio::time::timeout(Duration::from_secs(25), mgr.tab_close(Some(0), None))
        .await
        .expect("tab_close must not hang")
        .expect("a committed close must report success even if the successor is dead");

    assert_eq!(result["closed"], json!(true));
    assert!(
        result.get("activeTabRevived").is_none(),
        "an unrevivable successor must not be marked revived"
    );
    assert_eq!(mgr.pages.len(), 1);
}

/// Every command a mock browser received, as
/// `(method, sessionId, params.targetId)`.
type Recorder = std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

/// How a mock browser answers `Target.closeTarget`.
#[derive(Clone, Copy, PartialEq)]
enum CloseReply {
    Accepted,
    Refused,
    Error,
}

/// Two live tabs plus a recorder of every command the manager sends, as
/// `(method, sessionId, params.targetId)`. Used to prove a background tab
/// close never touches the unchanged active tab.
async fn start_mock_cdp_tab_close(close_reply: CloseReply) -> (String, Recorder) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_task = recorded.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();

        while let Some(Ok(msg)) = rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Ping(p) => {
                    let _ = tx.send(Message::Pong(p)).await;
                    continue;
                }
                _ => continue,
            };
            let cmd: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let method = cmd["method"].as_str().unwrap_or("").to_string();
            let session = cmd["sessionId"].as_str().unwrap_or("").to_string();
            let target = cmd["params"]["targetId"].as_str().unwrap_or("").to_string();
            recorded_task
                .lock()
                .unwrap()
                .push((method.clone(), session, target));
            let respond = |result: Value| json!({ "id": id, "result": result }).to_string();

            let reply = match method.as_str() {
                "Target.getTargets" => Some(respond(json!({
                    "targetInfos": [
                        {
                            "targetId": "T1",
                            "type": "page",
                            "title": "one",
                            "url": "https://one.test/",
                            "attached": false,
                        },
                        {
                            "targetId": "T2",
                            "type": "page",
                            "title": "two",
                            "url": "https://two.test/",
                            "attached": false,
                        },
                    ]
                }))),
                "Target.attachToTarget" => {
                    let target = cmd["params"]["targetId"].as_str().unwrap_or("");
                    Some(respond(json!({ "sessionId": format!("S-{target}") })))
                }
                "Target.closeTarget" => Some(match close_reply {
                    CloseReply::Accepted => respond(json!({ "success": true })),
                    CloseReply::Refused => respond(json!({ "success": false })),
                    CloseReply::Error => json!({
                        "id": id,
                        "error": {
                            "code": -32602,
                            "message": "No target with given id found",
                        },
                    })
                    .to_string(),
                }),
                "Runtime.evaluate" => Some(respond(json!({
                    "result": { "type": "string", "value": "1" }
                }))),
                _ => Some(respond(json!({}))),
            };
            if let Some(r) = reply {
                let _ = tx.send(Message::Text(r)).await;
            }
        }
    });

    (url, recorded)
}

fn sent(recorded: &Recorder) -> Vec<(String, String, String)> {
    recorded.lock().unwrap().clone()
}

/// Closing a background tab must not probe or re-enable the unchanged
/// active tab: no `Runtime.evaluate`, no `Page.enable`, no reactivation.
#[tokio::test]
async fn test_tab_close_background_tab_leaves_active_tab_alone() {
    let (url, recorded) = start_mock_cdp_tab_close(CloseReply::Accepted).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.pages.len(), 2);
    assert_eq!(mgr.active_page_index, 0);
    recorded.lock().unwrap().clear();

    let result = tokio::time::timeout(Duration::from_secs(10), mgr.tab_close(Some(1), None))
        .await
        .expect("closing a background tab must not hang")
        .expect("closing a background tab should succeed");

    assert_eq!(result["closed"], json!(true));
    assert_eq!(result["tabId"], json!("t2"));
    assert_eq!(result["targetId"], json!("T2"));
    assert!(result.get("activeTabRevived").is_none());
    assert_eq!(mgr.pages.len(), 1);
    assert_eq!(mgr.raw_active_target_id(), Some("T1"));

    let commands = sent(&recorded);
    assert!(
        commands
            .iter()
            .any(|(method, _, target)| method == "Target.closeTarget" && target == "T2"),
        "the closed tab must be closed: {commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|(method, _, target)| method == "Target.activateTarget" && target == "T1"),
        "a background close must not reactivate the active tab: {commands:?}"
    );
    for (method, session, _) in &commands {
        assert_ne!(
            (method.as_str(), session.as_str()),
            ("Runtime.evaluate", "S-T1"),
            "a background close must not re-probe the active tab"
        );
        assert_ne!(
            (method.as_str(), session.as_str()),
            ("Page.enable", "S-T1"),
            "a background close must not re-enable domains on the active tab"
        );
    }
}

/// Closing the active tab still revives and enables its successor.
#[tokio::test]
async fn test_tab_close_active_tab_probes_successor() {
    let (url, recorded) = start_mock_cdp_tab_close(CloseReply::Accepted).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    assert_eq!(mgr.active_page_index, 0);
    recorded.lock().unwrap().clear();

    let result = tokio::time::timeout(Duration::from_secs(10), mgr.tab_close(Some(0), None))
        .await
        .expect("closing the active tab must not hang")
        .expect("closing the active tab should succeed");

    assert_eq!(result["closed"], json!(true));
    assert_eq!(mgr.pages.len(), 1);
    assert_eq!(mgr.raw_active_target_id(), Some("T2"));

    let commands = sent(&recorded);
    assert!(
        commands
            .iter()
            .any(|(method, session, _)| method == "Page.enable" && session == "S-T2"),
        "the successor must have its domains enabled: {commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|(method, session, _)| method == "Page.enable" && session == "S-T1"),
        "the closed tab must not be re-enabled: {commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|(method, _, target)| method == "Target.activateTarget" && target == "T1"),
        "the closed tab must not be reactivated: {commands:?}"
    );
}

/// A CDP error from `Target.closeTarget` must fail the close and leave the
/// local tab list, the active index and the binding untouched, so the
/// caller can retry.
#[tokio::test]
async fn test_tab_close_cdp_error_keeps_tab() {
    let (url, _recorded) = start_mock_cdp_tab_close(CloseReply::Error).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding("T1", "https://one.test/"));

    let err = mgr
        .tab_close(Some(1), None)
        .await
        .expect_err("a CDP error must fail the close");

    assert!(err.contains("No target with given id found"), "{err}");
    assert_eq!(mgr.pages.len(), 2);
    assert_eq!(mgr.raw_active_target_id(), Some("T1"));
    assert_eq!(mgr.bound_target_id(), Some("T1"));
    assert!(!mgr.bound_target_is_gone());
}

/// `{"success": false}` is Chrome refusing the close even though the
/// command itself succeeded; it must also fail without mutating state.
#[tokio::test]
async fn test_tab_close_refused_keeps_tab() {
    let (url, _recorded) = start_mock_cdp_tab_close(CloseReply::Refused).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");

    let err = mgr
        .tab_close(Some(1), None)
        .await
        .expect_err("a refused close must fail");

    assert_eq!(err, "Failed to close tab t2");
    assert_eq!(mgr.pages.len(), 2);
    assert_eq!(mgr.raw_active_target_id(), Some("T1"));
    assert_eq!(mgr.tab_list().len(), 2);
}

/// Closing the last remaining tab is refused before any CDP traffic.
#[tokio::test]
async fn test_tab_close_last_tab_is_refused() {
    let (url, recorded) = start_mock_cdp_tab_close(CloseReply::Accepted).await;
    let mut mgr = BrowserManager::connect_cdp(&url).await.expect("connect");
    mgr.remove_page_by_target_id("T2");
    assert_eq!(mgr.pages.len(), 1);
    recorded.lock().unwrap().clear();

    let err = mgr
        .tab_close(Some(0), None)
        .await
        .expect_err("the last tab must not be closed");

    assert_eq!(err, "Cannot close the last tab");
    assert_eq!(mgr.pages.len(), 1);
    assert!(
        !sent(&recorded)
            .iter()
            .any(|(method, _, _)| method == "Target.closeTarget"),
        "a refused close must not reach the browser"
    );
}
