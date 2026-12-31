use super::*;
use serde_json::json;

fn attached_event(session_id: &str, parent: &str, target_id: &str) -> Value {
    json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": session_id,
            "targetInfo": { "targetId": target_id, "type": "iframe" },
            "waitingForDebugger": false
        },
        "sessionId": parent
    })
}

/// A command pending on a session that detaches fails at once (#1991),
/// for both response paths, while another session's command still gets
/// its answer.
#[tokio::test]
async fn detach_fails_only_that_sessions_pending_commands() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let mut commands = Vec::new();
        for _ in 0..3 {
            commands.push(next_json_command(&mut ws).await);
        }
        // Chrome detaches the frame session and never answers its commands.
        send_json(
            &mut ws,
            json!({
                "method": "Target.detachedFromTarget",
                "params": { "sessionId": "S-FRAME", "targetId": "F" },
                "sessionId": "S-PAGE"
            }),
        )
        .await;
        let page = commands
            .iter()
            .find(|command| command["sessionId"] == "S-PAGE")
            .unwrap();
        send_json(
            &mut ws,
            json!({"id": page["id"], "result": {"value": "page"}}),
        )
        .await;
        while ws.next().await.is_some() {}
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let frame = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_no_params("Page.enable", Some("S-FRAME"))
                .await
        })
    };
    let frame_raw = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_typed_raw::<_, RawNodes>(
                    "Accessibility.getFullAXTree",
                    &json!({}),
                    Some("S-FRAME"),
                )
                .await
        })
    };
    let page = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_no_params("Runtime.evaluate", Some("S-PAGE"))
                .await
        })
    };

    let wait = Duration::from_secs(2);
    let error = tokio::time::timeout(wait, frame)
        .await
        .expect("a detached session's command should fail at once")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error,
        "CDP error (Page.enable): Target closed: CDP session S-FRAME detached"
    );
    assert!(is_session_detached_error(&error));
    let raw_error = tokio::time::timeout(wait, frame_raw)
        .await
        .expect("a detached session's raw command should fail at once")
        .unwrap()
        .unwrap_err();
    assert!(is_session_detached_error(&raw_error), "{raw_error}");
    let result = tokio::time::timeout(wait, page)
        .await
        .expect("the page session's command should still be answered")
        .unwrap()
        .unwrap();
    assert_eq!(result["value"], "page");
    assert_eq!(client.pending_len().await, 0);
    assert_eq!(client.raw_pending_len().await, 0);

    client.close().await;
    server.await.unwrap();
}

/// A command to a session whose detach was already read fails without
/// being sent, since Chrome would never answer it. A session id that is
/// attached again accepts commands again.
#[tokio::test]
async fn command_to_an_already_detached_session_fails_at_send_time() {
    let (listener, url) = bind_loopback_ws().await;
    let (reattach_tx, reattach_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        send_json(
            &mut ws,
            json!({
                "method": "Target.detachedFromTarget",
                "params": { "sessionId": "S-GONE", "targetId": "F" }
            }),
        )
        .await;
        reattach_rx.await.unwrap();
        send_json(
            &mut ws,
            json!({
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": "S-GONE",
                    "targetInfo": { "targetId": "F", "type": "iframe" },
                    "waitingForDebugger": true
                }
            }),
        )
        .await;
        // The first command to reach the socket must be the one sent after the reattach.
        let command = next_json_command(&mut ws).await;
        assert_eq!(command["method"], "Runtime.enable");
        assert_eq!(command["sessionId"], "S-GONE");
        send_json(&mut ws, json!({"id": command["id"], "result": {}})).await;
        while ws.next().await.is_some() {}
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut events = client.subscribe();
    let detach = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detach.method, "Target.detachedFromTarget");

    let error = tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command_no_params("Page.enable", Some("S-GONE")),
    )
    .await
    .expect("a command to a detached session should not wait")
    .unwrap_err();
    assert_eq!(
        error,
        "CDP error (Page.enable): Target closed: CDP session S-GONE detached"
    );
    let raw_error = tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command_typed_raw::<_, RawNodes>(
            "Accessibility.getFullAXTree",
            &json!({}),
            Some("S-GONE"),
        ),
    )
    .await
    .expect("a raw command to a detached session should not wait")
    .unwrap_err();
    assert!(is_session_detached_error(&raw_error), "{raw_error}");
    assert_eq!(client.pending_len().await, 0);
    assert_eq!(client.raw_pending_len().await, 0);

    reattach_tx.send(()).unwrap();
    let attach = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attach.method, "Target.attachedToTarget");
    tokio::time::timeout(
        Duration::from_secs(2),
        client.send_command_no_params("Runtime.enable", Some("S-GONE")),
    )
    .await
    .expect("a reattached session should be answered")
    .unwrap();

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn detach_fails_pending_commands_of_the_sessions_under_it() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        for (session_id, parent, target_id) in [
            ("S-FRAME", "S-PAGE", "T-FRAME"),
            ("S-NESTED", "S-FRAME", "T-NESTED"),
            ("S-DEEP", "S-NESTED", "T-DEEP"),
            ("S-SIBLING", "S-PAGE", "T-SIBLING"),
        ] {
            send_json(&mut ws, attached_event(session_id, parent, target_id)).await;
        }
        let mut commands = Vec::new();
        for _ in 0..3 {
            commands.push(next_json_command(&mut ws).await);
        }
        send_json(
            &mut ws,
            json!({
                "method": "Target.detachedFromTarget",
                "params": { "sessionId": "S-FRAME", "targetId": "T-FRAME" },
                "sessionId": "S-PAGE"
            }),
        )
        .await;
        let sibling = commands
            .iter()
            .find(|command| command["sessionId"] == "S-SIBLING")
            .unwrap();
        send_json(
            &mut ws,
            json!({"id": sibling["id"], "result": {"value": "sibling"}}),
        )
        .await;
        while ws.next().await.is_some() {}
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let send = |session_id: &'static str| {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_no_params("Runtime.evaluate", Some(session_id))
                .await
        })
    };
    let (nested, deep, sibling) = (send("S-NESTED"), send("S-DEEP"), send("S-SIBLING"));

    let wait = Duration::from_secs(2);
    for (session_id, command) in [("S-NESTED", nested), ("S-DEEP", deep)] {
        let error = tokio::time::timeout(wait, command)
            .await
            .expect("a command under a detached session should fail at once")
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "CDP error (Runtime.evaluate): Target closed: CDP session {session_id} detached"
            )
        );
        assert!(is_session_detached_error(&error));
    }
    let result = tokio::time::timeout(wait, sibling)
        .await
        .expect("a session beside the detached one should still be answered")
        .unwrap()
        .unwrap();
    assert_eq!(result["value"], "sibling");

    let error = tokio::time::timeout(
        wait,
        client.send_command_no_params("Page.enable", Some("S-NESTED")),
    )
    .await
    .expect("a later command under a detached session should not wait")
    .unwrap_err();
    assert!(is_session_detached_error(&error), "{error}");
    assert_eq!(client.pending_len().await, 0);

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn crash_fails_renderer_commands_until_the_page_is_loaded_again() {
    for session_id in [Some("S-PAGE"), None] {
        let (listener, url) = bind_loopback_ws().await;

        let server = tokio::spawn(async move {
            let mut ws = accept_ws(&listener).await;
            let event = |method: &str| {
                let mut event = json!({ "method": method, "params": {} });
                if let Some(session_id) = session_id {
                    event["sessionId"] = json!(session_id);
                }
                event
            };
            let mut reload = None;
            for _ in 0..4 {
                let command = next_json_command(&mut ws).await;
                if command["method"] == "Page.reload" {
                    reload = Some(command["id"].clone());
                }
            }
            send_json(&mut ws, event("Inspector.targetCrashed")).await;
            send_json(&mut ws, json!({"id": reload.unwrap(), "result": {}})).await;

            let command = next_json_command(&mut ws).await;
            assert_eq!(command["method"], "Page.navigate");
            send_json(&mut ws, event("Inspector.targetReloadedAfterCrash")).await;
            send_json(
                &mut ws,
                json!({"id": command["id"], "result": {"frameId": "F"}}),
            )
            .await;

            let command = next_json_command(&mut ws).await;
            assert_eq!(command["method"], "Runtime.evaluate");
            send_json(
                &mut ws,
                json!({"id": command["id"], "result": {"value": "back"}}),
            )
            .await;
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let send = |method: &'static str, session_id: Option<&'static str>| {
            let client = client.clone();
            tokio::spawn(async move { client.send_command_no_params(method, session_id).await })
        };
        let evaluate = send("Runtime.evaluate", session_id);
        let reload = send("Page.reload", session_id);
        let other = send("Runtime.evaluate", Some("S-OTHER"));
        let raw = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_command_typed_raw::<_, RawNodes>(
                        "Accessibility.getFullAXTree",
                        &json!({}),
                        session_id,
                    )
                    .await
            })
        };

        let wait = Duration::from_secs(2);
        let error = tokio::time::timeout(wait, evaluate)
            .await
            .expect("a crashed page's command should fail at once")
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error,
            format!("CDP error (Runtime.evaluate): {TARGET_CRASHED_MESSAGE}")
        );
        assert!(is_target_crashed_error(&error));
        assert!(!is_session_detached_error(&error));
        let raw_error = tokio::time::timeout(wait, raw)
            .await
            .expect("a crashed page's raw command should fail at once")
            .unwrap()
            .unwrap_err();
        assert!(is_target_crashed_error(&raw_error), "{raw_error}");
        tokio::time::timeout(wait, reload)
            .await
            .expect("the reload of a crashed page should be answered")
            .unwrap()
            .unwrap();
        assert!(!other.is_finished(), "another page's command still waits");

        let later = tokio::time::timeout(
            wait,
            client.send_command_no_params("Page.getFrameTree", session_id),
        )
        .await
        .expect("a later command to a crashed page should not wait")
        .unwrap_err();
        assert!(is_target_crashed_error(&later), "{later}");
        let later_raw = tokio::time::timeout(
            wait,
            client.send_command_typed_raw::<_, RawNodes>(
                "Accessibility.getFullAXTree",
                &json!({}),
                session_id,
            ),
        )
        .await
        .expect("a later raw command to a crashed page should not wait")
        .unwrap_err();
        assert!(is_target_crashed_error(&later_raw), "{later_raw}");

        let navigated = tokio::time::timeout(
            wait,
            client.send_command_no_params("Page.navigate", session_id),
        )
        .await
        .expect("a navigation of a crashed page should be answered")
        .unwrap();
        assert_eq!(navigated["frameId"], "F");
        let back = tokio::time::timeout(
            wait,
            client.send_command_no_params("Runtime.evaluate", session_id),
        )
        .await
        .expect("a page loaded again should answer")
        .unwrap();
        assert_eq!(back["value"], "back");

        other.abort();
        client.close().await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn target_destroyed_fails_subtree_commands_and_clears_crash_entries() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        for (session_id, parent, target_id) in [
            ("S-FRAME", "S-PAGE", "T-FRAME"),
            ("S-NESTED", "S-FRAME", "T-NESTED"),
            ("S-SIBLING", "S-PAGE", "T-SIBLING"),
        ] {
            send_json(&mut ws, attached_event(session_id, parent, target_id)).await;
        }
        send_json(
            &mut ws,
            json!({
                "method": "Inspector.targetCrashed",
                "params": {},
                "sessionId": "S-FRAME"
            }),
        )
        .await;
        let mut commands = Vec::new();
        for _ in 0..2 {
            commands.push(next_json_command(&mut ws).await);
        }
        send_json(
            &mut ws,
            json!({
                "method": "Target.targetDestroyed",
                "params": { "targetId": "T-FRAME" }
            }),
        )
        .await;
        let sibling = commands
            .iter()
            .find(|command| command["sessionId"] == "S-SIBLING")
            .unwrap();
        send_json(
            &mut ws,
            json!({"id": sibling["id"], "result": {"value": "sibling"}}),
        )
        .await;
        while ws.next().await.is_some() {}
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let mut events = client.subscribe();
    let wait = Duration::from_secs(2);
    loop {
        let ev = tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.method == "Inspector.targetCrashed" {
            break;
        }
    }
    assert!(client
        .crashed_sessions
        .lock()
        .unwrap()
        .contains(&Some("S-FRAME".to_string())));

    let send = |session_id: &'static str| {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_no_params("Runtime.evaluate", Some(session_id))
                .await
        })
    };
    let (nested, sibling) = (send("S-NESTED"), send("S-SIBLING"));

    let error = tokio::time::timeout(wait, nested)
        .await
        .expect("a command under a destroyed target should fail at once")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error,
        "CDP error (Runtime.evaluate): Target closed: CDP session S-NESTED detached"
    );
    assert!(is_session_detached_error(&error));

    let result = tokio::time::timeout(wait, sibling)
        .await
        .expect("a sibling session should still be answered")
        .unwrap()
        .unwrap();
    assert_eq!(result["value"], "sibling");

    assert!(
        !client
            .crashed_sessions
            .lock()
            .unwrap()
            .contains(&Some("S-FRAME".to_string())),
        "crash entry for destroyed target must be cleared"
    );

    let later = tokio::time::timeout(
        wait,
        client.send_command_no_params("Page.enable", Some("S-NESTED")),
    )
    .await
    .expect("a later command under a destroyed target should not wait")
    .unwrap_err();
    assert!(is_session_detached_error(&later), "{later}");

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn main_frame_navigation_clears_crash_state_but_subframe_does_not() {
    let (listener, url) = bind_loopback_ws().await;
    let (send_main_tx, send_main_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        send_json(
            &mut ws,
            json!({
                "method": "Inspector.targetCrashed",
                "params": {},
                "sessionId": "S-PAGE"
            }),
        )
        .await;
        send_json(
            &mut ws,
            json!({
                "method": "Page.frameNavigated",
                "params": {
                    "frame": {
                        "id": "F-CHILD",
                        "parentId": "F-MAIN",
                        "url": "https://sub.test/"
                    }
                },
                "sessionId": "S-PAGE"
            }),
        )
        .await;
        let _ = send_main_rx.await;
        send_json(
            &mut ws,
            json!({
                "method": "Page.frameNavigated",
                "params": {
                    "frame": {
                        "id": "F-MAIN",
                        "url": "https://main.test/"
                    }
                },
                "sessionId": "S-PAGE"
            }),
        )
        .await;
        let command = next_json_command(&mut ws).await;
        assert_eq!(command["method"], "Runtime.evaluate");
        send_json(
            &mut ws,
            json!({"id": command["id"], "result": {"value": "recovered"}}),
        )
        .await;
        while ws.next().await.is_some() {}
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut events = client.subscribe();
    let wait = Duration::from_secs(2);
    loop {
        let ev = tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.method == "Page.frameNavigated" {
            break;
        }
    }

    let after_subframe = tokio::time::timeout(
        wait,
        client.send_command_no_params("Runtime.evaluate", Some("S-PAGE")),
    )
    .await
    .expect("subframe navigation must not clear crash state")
    .unwrap_err();
    assert!(is_target_crashed_error(&after_subframe), "{after_subframe}");

    send_main_tx.send(()).unwrap();
    loop {
        let ev = tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.method == "Page.frameNavigated" {
            break;
        }
    }

    let recovered = tokio::time::timeout(
        wait,
        client.send_command_no_params("Runtime.evaluate", Some("S-PAGE")),
    )
    .await
    .expect("main-frame navigation should allow commands again")
    .expect("main-frame navigation should clear crash state");
    assert_eq!(recovered["value"], "recovered");

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn ensure_domain_enabled_caches_and_invalidates_on_disable_and_lifecycle_events() {
    let (listener, url) = bind_loopback_ws().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_server = seen.clone();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let method = req["method"].as_str().unwrap().to_string();
            let sid = req["sessionId"].as_str().map(str::to_string);
            seen_server
                .lock()
                .unwrap()
                .push((method.clone(), sid.clone()));
            send_json(&mut ws, json!({ "id": req["id"], "result": {} })).await;
            if method == "Runtime.evaluate" {
                let event = match req["params"]["kind"].as_str() {
                    Some("crash") => json!({
                        "method": "Inspector.targetCrashed",
                        "sessionId": "S1",
                        "params": {}
                    }),
                    Some("reload") => json!({
                        "method": "Inspector.targetReloadedAfterCrash",
                        "sessionId": "S1",
                        "params": {}
                    }),
                    Some("detach") => json!({
                        "method": "Target.detachedFromTarget",
                        "params": { "sessionId": "S1" }
                    }),
                    Some("reattach") => json!({
                        "method": "Target.attachedToTarget",
                        "params": { "sessionId": "S1" }
                    }),
                    _ => continue,
                };
                send_json(&mut ws, event).await;
            }
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut lifecycle_events = client.subscribe_methods(&[
        "Inspector.targetCrashed",
        "Inspector.targetReloadedAfterCrash",
        "Target.detachedFromTarget",
        "Target.attachedToTarget",
    ]);
    async fn wait_for_event(events: &mut mpsc::UnboundedReceiver<CdpEvent>, expected: &str) {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {expected}"))
            .unwrap_or_else(|| panic!("event channel closed waiting for {expected}"));
        assert_eq!(event.method, expected);
    }

    client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .unwrap();
    client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .unwrap();
    client
        .ensure_domain_enabled("Accessibility.enable", Some("S1"))
        .await
        .unwrap();
    client
        .ensure_domain_enabled("Accessibility.enable", Some("S1"))
        .await
        .unwrap();
    client
        .ensure_domain_enabled("DOM.enable", Some("S2"))
        .await
        .unwrap();
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "DOM.enable" || m == "Accessibility.enable")
            .count(),
        3
    );

    client
        .send_command_no_params("DOM.disable", Some("S1"))
        .await
        .unwrap();
    client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .unwrap();
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(m, s)| m == "DOM.enable" && s.as_deref() == Some("S1"))
            .count(),
        2
    );

    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "kind": "crash" })),
            Some("S1"),
        )
        .await
        .unwrap();
    wait_for_event(&mut lifecycle_events, "Inspector.targetCrashed").await;
    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "kind": "reload" })),
            Some("S2"),
        )
        .await
        .unwrap();
    wait_for_event(&mut lifecycle_events, "Inspector.targetReloadedAfterCrash").await;
    client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .unwrap();
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(m, s)| m == "DOM.enable" && s.as_deref() == Some("S1"))
            .count(),
        3
    );

    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "kind": "detach" })),
            Some("S1"),
        )
        .await
        .unwrap();
    wait_for_event(&mut lifecycle_events, "Target.detachedFromTarget").await;
    assert!(client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .is_err());

    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "kind": "reattach" })),
            Some("S2"),
        )
        .await
        .unwrap();
    wait_for_event(&mut lifecycle_events, "Target.attachedToTarget").await;
    client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .unwrap();
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(m, s)| m == "DOM.enable" && s.as_deref() == Some("S1"))
            .count(),
        4
    );

    client.close().await;
    assert!(client
        .ensure_domain_enabled("DOM.enable", Some("S1"))
        .await
        .is_err());
    server.abort();
}

#[test]
fn session_parents_tracks_subtrees_and_evicts_oldest() {
    let mut parents = SessionParents::default();
    parents.insert("frame", "page", Some("T-FRAME"));
    parents.insert("nested", "frame", Some("T-NESTED"));
    parents.insert("deep", "nested", Some("T-DEEP"));
    parents.insert("worker", "page", Some("T-WORKER"));
    parents.insert("worker-child", "worker", Some("T-WORKER-CHILD"));

    assert_eq!(parents.take_subtree("frame"), ["frame", "nested", "deep"]);
    assert_eq!(parents.entries.len(), 2);
    assert_eq!(parents.order.len(), 2);
    assert_eq!(parents.take_subtree("unknown"), ["unknown"]);

    assert_eq!(parents.take_target("T-WORKER"), ["worker", "worker-child"]);
    assert!(parents.entries.is_empty());
    assert!(parents.order.is_empty());

    for index in 0..=SESSION_PARENT_LIMIT {
        parents.insert(&format!("S-{index}"), "S-PAGE", Some(&format!("T-{index}")));
    }
    parents.insert("S-1", "S-PAGE", Some("T-1"));
    assert!(!parents.entries.contains_key("S-0"));
    assert!(parents.entries.contains_key("S-1"));
    assert!(parents
        .entries
        .contains_key(&format!("S-{SESSION_PARENT_LIMIT}")));
    assert_eq!(parents.entries.len(), SESSION_PARENT_LIMIT);
    assert_eq!(parents.order.len(), SESSION_PARENT_LIMIT);

    assert_eq!(parents.take_subtree("S-1"), ["S-1"]);
    assert_eq!(parents.entries.len(), SESSION_PARENT_LIMIT - 1);
    assert_eq!(parents.order.len(), SESSION_PARENT_LIMIT - 1);
}

#[test]
fn detached_sessions_forget_the_oldest_past_the_limit() {
    let mut detached = DetachedSessions::default();
    for index in 0..=DETACHED_SESSION_LIMIT {
        detached.insert(&format!("S-{index}"));
    }
    detached.insert("S-1");
    assert!(!detached.contains("S-0"));
    assert!(detached.contains("S-1"));
    assert!(detached.contains(&format!("S-{DETACHED_SESSION_LIMIT}")));
    assert_eq!(detached.ids.len(), DETACHED_SESSION_LIMIT);
    assert_eq!(detached.order.len(), DETACHED_SESSION_LIMIT);

    detached.remove("S-1");
    assert!(!detached.contains("S-1"));
    assert_eq!(detached.order.len(), DETACHED_SESSION_LIMIT - 1);
}

#[test]
fn needs_renderer_classifies_browser_and_renderer_methods() {
    for (method, expected) in [
        ("Browser.close", false),
        ("Fetch.enable", false),
        ("IO.read", false),
        ("Security.setIgnoreCertificateErrors", false),
        ("Storage.getCookies", false),
        ("Target.closeTarget", false),
        ("Tracing.start", false),
        ("Page.bringToFront", false),
        ("Page.getNavigationHistory", false),
        ("Page.handleJavaScriptDialog", false),
        ("Page.navigate", false),
        ("Page.navigateToHistoryEntry", false),
        ("Page.reload", false),
        ("Page.screencastFrameAck", false),
        ("Page.setWebLifecycleState", false),
        ("Page.startScreencast", false),
        ("Page.stopScreencast", false),
        ("Network.clearBrowserCookies", false),
        ("Network.getAllCookies", false),
        ("Network.getCookies", false),
        ("Network.setCookies", false),
        ("Emulation.setDeviceMetricsOverride", false),
        ("Emulation.setGeolocationOverride", false),
        ("Runtime.evaluate", true),
        ("Page.captureScreenshot", true),
        ("Page.getFrameTree", true),
        ("Accessibility.getFullAXTree", true),
        ("DOM.getDocument", true),
        ("Input.dispatchMouseEvent", true),
        ("Network.enable", true),
        ("Emulation.setTimezoneOverride", true),
        ("malformed", true),
    ] {
        assert_eq!(needs_renderer(method), expected, "{method}");
    }
}

#[test]
fn page_controlled_text_is_not_a_crash() {
    for error in [
        TARGET_CRASHED_MESSAGE.to_string(),
        format!("Evaluation error: {TARGET_CRASHED_MESSAGE}"),
        format!("CDP error (Runtime.evaluate): Error: {TARGET_CRASHED_MESSAGE}"),
        format!("CDP error (Runtime.evaluate): {TARGET_CRASHED_MESSAGE}: x"),
        format!("CDP error (Error: x): {TARGET_CRASHED_MESSAGE}"),
    ] {
        assert!(!is_target_crashed_error(&error), "{error}");
    }
}

#[test]
fn session_detached_error_matching_rejects_page_controlled_text() {
    for (error, expected) in [
        (
            format!("CDP error (Page.enable): {}", session_detached_message("S")),
            true,
        ),
        (
            "CDP error (Page.enable): Session with given id not found.".to_string(),
            true,
        ),
        ("CDP command timed out: Page.enable".to_string(), false),
        // Page-thrown exceptions embedded in domain-filter errors must not spoof a detach.
        (
            "Failed to apply domain filter to the current execution context: Error: Session with given id not found"
                .to_string(),
            false,
        ),
        (
            format!(
                "Failed to apply domain filter to the current execution context: Error: {}",
                session_detached_message("S")
            ),
            false,
        ),
        (
            format!(
                "Failed to apply domain filter to the current execution context: Error: CDP error (Page.enable): {}",
                session_detached_message("S")
            ),
            false,
        ),
        (
            "Failed to apply domain filter to the current execution context: Error: CDP error (Page.enable): Session with given id not found."
                .to_string(),
            false,
        ),
        // Trailing text or malformed prefixes must not match either.
        (
            "CDP error (Runtime.evaluate): Session with given id not found. Error: x".to_string(),
            false,
        ),
        (
            "CDP error (Runtime.evaluate): Target closed: CDP session S detached: x".to_string(),
            false,
        ),
        (
            "CDP error (Runtime.evaluate): Target closed: CDP session  detached".to_string(),
            false,
        ),
        (
            "CDP error (): Session with given id not found.".to_string(),
            false,
        ),
        (
            "CDP error (Page.enable) x: Session with given id not found.".to_string(),
            false,
        ),
    ] {
        assert_eq!(is_session_detached_error(&error), expected, "{error}");
    }
}
