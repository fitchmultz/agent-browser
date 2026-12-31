use super::*;
use crate::native::actions::execute_command;
use crate::native::bidi::session::tests::{
    fake_bidi_with_replies, fake_session, fake_session_with, fake_session_with_replies,
    fake_session_with_trees, FakeReply,
};
use std::sync::{Arc, Mutex};

const UUID_A: &str = "8f1c2e5a-4b7d-4e2f-9a3c-1d2e3f4a5b6c";
const UUID_B: &str = "b2d4f6a8-1c3e-4a5b-8d7f-9e0a1b2c3d4e";

fn tab(tab_id: u32, context: &str, label: Option<&str>) -> Value {
    json!({
        "tabId": format_tab_id(tab_id),
        "targetId": context,
        "label": label,
        "title": context,
        "url": "https://example.com/",
        "type": "page",
        "active": false,
    })
}

fn tree_handle(contexts: Vec<Value>) -> Arc<Mutex<Vec<Value>>> {
    Arc::new(Mutex::new(contexts))
}

fn tree_reply(tree: &Arc<Mutex<Vec<Value>>>) -> Value {
    json!({"contexts": tree.lock().unwrap().clone()})
}

fn firefox_state(ff: BidiSession) -> DaemonState {
    let mut state = DaemonState::new();
    state.engine = "firefox".into();
    state.bidi = Some(ff);
    state
}

fn seed_active_ref(state: &mut DaemonState) {
    state
        .ref_map
        .add("r1".to_string(), None, "button", "submit", None);
    state
        .bidi
        .as_mut()
        .unwrap()
        .refs
        .insert(("ctx-active".into(), "s1".into(), "d1".into()), 7);
}

fn context_event(method: &str, params: Value) -> Value {
    json!({"type": "event", "method": method, "params": params})
}

#[tokio::test]
async fn stream_and_cli_lists_share_ids_labels_titles_and_active_context() {
    let (mut ff, _events, _) = fake_session_with(|request| match request["method"].as_str() {
        Some("browsingContext.getTree") => json!({"contexts": [
            {"context": "ctx-active", "url": "https://one.test/"},
            {"context": "ctx-other", "url": "https://two.test/"}
        ]}),
        Some("script.callFunction") => json!({"type": "success", "result": {
            "type": "string", "value": request["params"]["target"]["context"]
        }}),
        _ => json!({}),
    })
    .await;
    ff.contexts.record(&json!({"context": "ctx-other"}));
    ff.contexts.set_label("ctx-other", "docs");
    let mut state = firefox_state(ff);

    let cli = tab_list(&mut state).await.unwrap();
    let ff = state.bidi.as_mut().unwrap();
    let stream = stream_tabs(&ff.bidi, &ff.contexts, ff.contexts.active_tab())
        .await
        .unwrap();
    assert_eq!(cli["tabs"], json!(stream));
    assert_eq!(
        stream,
        vec![
            json!({"tabId":"t1", "targetId":"ctx-active", "label":null, "title":"ctx-active", "url":"https://one.test/", "type":"page", "active":true}),
            json!({"tabId":"t2", "targetId":"ctx-other", "label":"docs", "title":"ctx-other", "url":"https://two.test/", "type":"page", "active":false}),
        ]
    );

    ff.contexts.activate("ctx-other");
    let remaining = build_tab_list(
        &[json!({"context":"ctx-other", "url":"about:blank"})],
        &[json!("Other")],
        &ff.contexts,
        ff.contexts.active_tab(),
    );
    assert_eq!(remaining[0]["tabId"], "t2");
    assert_eq!(remaining[0]["active"], true);
    assert!(build_tab_list(&[], &[], &ff.contexts, ff.contexts.active_tab()).is_empty());
}

#[tokio::test]
async fn stream_title_fallback_is_a_string_without_changing_cli_output() {
    let (ff, _events, _) = fake_session_with(|request| match request["method"].as_str() {
        Some("browsingContext.getTree") => {
            json!({"contexts": [{"context":"ctx-active", "url":"about:blank"}]})
        }
        _ => json!({}),
    })
    .await;
    let mut state = firefox_state(ff);
    let cli = tab_list(&mut state).await.unwrap();
    assert!(cli["tabs"][0]["title"].is_null());
    let ff = state.bidi.as_mut().unwrap();
    let tabs = stream_tabs(&ff.bidi, &ff.contexts, ff.contexts.active_tab())
        .await
        .unwrap();
    assert_eq!(tabs[0]["title"], "");
}

#[tokio::test]
async fn stream_tracks_commands_and_external_context_changes() {
    use crate::native::stream::{IdleActivity, StreamServer};
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fail_first_tree = AtomicBool::new(true);
    let tree = tree_handle(vec![json!({"context":"ctx-active", "url":"about:blank"})]);
    let browser_tree = tree.clone();
    let (ff, events, _calls) = fake_session_with(move |request| match request["method"].as_str() {
        Some("browsingContext.getTree") => {
            if fail_first_tree.swap(false, Ordering::Relaxed) {
                json!({})
            } else {
                tree_reply(&browser_tree)
            }
        }
        Some("browsingContext.create") => {
            browser_tree
                .lock()
                .unwrap()
                .push(json!({"context":"ctx-new", "url":"about:blank"}));
            json!({"context":"ctx-new"})
        }
        Some("browsingContext.close") => {
            browser_tree
                .lock()
                .unwrap()
                .retain(|c| c["context"] != request["params"]["context"]);
            json!({})
        }
        Some("script.callFunction") => json!({"type":"success", "result":{
            "type":"string", "value": request["params"]["target"]["context"]
        }}),
        _ => json!({}),
    })
    .await;
    let mut seen_events = ff.bidi.subscribe_buffered();
    let activity = Arc::new(IdleActivity::new());
    let (server, slot) =
        StreamServer::start_without_client(0, "firefox-test".into(), true, activity.clone())
            .await
            .unwrap();
    let server = Arc::new(server);
    let mut state = DaemonState::new_with_stream(
        crate::session_settings::Running::defaults(),
        Arc::new(crate::session_settings::MemStore::default()),
        Some(slot),
        Some(server.clone()),
        activity,
    );
    state.engine = "firefox".into();
    state.bidi = Some(ff);

    async fn next_tabs(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        until: impl Fn(&Value) -> bool,
    ) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("timed out waiting for the dashboard tab list")
                .expect("stream ended")
                .expect("ws error");
            let Ok(text) = message.to_text() else {
                continue;
            };
            let payload: Value = serde_json::from_str(text).unwrap();
            if payload["type"] == "tabs" && until(&payload["tabs"]) {
                return payload["tabs"].clone();
            }
        }
    }

    state.update_stream_client().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}", server.port()))
        .await
        .unwrap();
    let initial = next_tabs(&mut ws, |tabs| tabs[0]["tabId"] == "t1").await;
    assert_eq!(initial[0]["active"], true);

    let created = execute_command(
        &json!({"id":"1", "action":"tab_new", "label":"docs"}),
        &mut state,
    )
    .await;
    assert_eq!(created["success"], true, "{created}");
    assert_eq!(created["data"]["tabId"], "t2");
    let tabs = next_tabs(&mut ws, |tabs| tabs[1]["label"] == "docs").await;
    assert_eq!(tabs[1]["active"], true);
    let listed = execute_command(&json!({"id":"2", "action":"tab_list"}), &mut state).await;
    assert_eq!(listed["data"]["tabs"], tabs);
    let switched = execute_command(
        &json!({"id":"3", "action":"tab_switch", "tabId":"t1"}),
        &mut state,
    )
    .await;
    assert_eq!(switched["success"], true, "{switched}");
    let tabs = next_tabs(&mut ws, |tabs| tabs[0]["active"] == true).await;
    assert_eq!(tabs[0]["active"], true);
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some("ctx-active")
    );
    let closed = execute_command(
        &json!({"id":"4", "action":"tab_close", "tabId":"docs"}),
        &mut state,
    )
    .await;
    assert_eq!(closed["success"], true, "{closed}");
    let tabs = next_tabs(&mut ws, |tabs| tabs.as_array().unwrap().len() == 1).await;
    assert_eq!(tabs.as_array().unwrap().len(), 1);

    tree.lock()
        .unwrap()
        .push(json!({"context":"ctx-external", "url":"https://external.test/"}));
    events
        .send(context_event(
            "browsingContext.contextCreated",
            json!({"context":"ctx-external", "parent":null}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();
    let tabs = next_tabs(&mut ws, |tabs| tabs[1]["url"] == "https://external.test/").await;
    assert_eq!(tabs[1]["tabId"], "t3");

    tree.lock()
        .unwrap()
        .retain(|c| c["context"] != "ctx-active");
    events
        .send(context_event(
            "browsingContext.contextDestroyed",
            json!({"context":"ctx-active", "parent":null}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();
    let tabs = next_tabs(&mut ws, |tabs| tabs[0]["tabId"] == "t3").await;
    assert_eq!(tabs.as_array().unwrap().len(), 1);
    assert_eq!(tabs[0]["active"], true);
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some("ctx-external")
    );

    tree.lock().unwrap().clear();
    events
        .send(context_event(
            "browsingContext.contextDestroyed",
            json!({"context":"ctx-external", "parent":null}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();
    assert_eq!(next_tabs(&mut ws, Value::is_array).await, json!([]));
    server.shutdown().await;
}

#[tokio::test]
async fn a_blocked_tab_new_creates_no_tab() {
    let (ff, _events, calls) = fake_session().await;
    let mut state = firefox_state(ff);
    *state.domain_filter.write().await =
        Some(crate::native::network::DomainFilter::new("example.com"));
    let error = tab_new(&json!({ "url": "https://evil.example/" }), &mut state)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Domain 'evil.example' is not in the allowed domains list"
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tab_new_returns_with_a_pending_navigation_prompt() {
    let url = "https://example.com/confirm";
    let tree = json!({"contexts": [
        {"context": "ctx-new", "url": url},
        {"context": "ctx-active", "url": "about:blank"}
    ]});
    let (ff, events, _) = fake_session_with_replies(move |v| match v["method"].as_str() {
        Some("browsingContext.navigate") => FakeReply::Silent,
        Some("browsingContext.create") => FakeReply::Result(json!({"context": "ctx-new"})),
        Some("browsingContext.getTree") => FakeReply::Result(tree.clone()),
        _ => FakeReply::Result(json!({})),
    })
    .await;
    let mut state = firefox_state(ff);
    state.active_frame_id = Some("old-frame".into());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        events
            .send(context_event(
                "browsingContext.userPromptOpened",
                json!({
                    "context":"ctx-new", "type":"confirm", "message":"sure?", "handler":"ignore"
                }),
            ))
            .unwrap();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tab_new(&json!({"url": url, "label": "new"}), &mut state),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["targetId"], "ctx-new");
    assert_eq!(result["dialogOpened"], true);
    assert_eq!(result["total"], 2);
    let contexts = &state.bidi.as_ref().unwrap().contexts;
    assert_eq!(contexts.active(), "ctx-new");
    assert_eq!(
        contexts.tab("ctx-new").unwrap().label.as_deref(),
        Some("new")
    );
    assert!(state.active_frame_id.is_none());
}

#[test]
fn resolve_tab_ref_matches_stable_ids_labels_and_context_ids() {
    let tabs = vec![tab(1, "ctx-active", Some("docs")), tab(2, UUID_A, None)];
    assert_eq!(resolve_tab_ref(&tabs, "t1").unwrap(), "ctx-active");
    assert_eq!(resolve_tab_ref(&tabs, "T2").unwrap(), UUID_A);
    assert_eq!(resolve_tab_ref(&tabs, "docs").unwrap(), "ctx-active");
    assert_eq!(resolve_tab_ref(&tabs, UUID_A).unwrap(), UUID_A);
    assert_eq!(
        resolve_tab_ref(&tabs, &UUID_A.to_uppercase()).unwrap(),
        UUID_A
    );

    let after_close = vec![tab(2, UUID_A, None), tab(3, "ctx-c", None)];
    assert_eq!(resolve_tab_ref(&after_close, "t2").unwrap(), UUID_A);
    assert_eq!(resolve_tab_ref(&after_close, "t3").unwrap(), "ctx-c");
    assert!(resolve_tab_ref(&after_close, "t1")
        .unwrap_err()
        .contains("Tab t1 not found"));
}

#[test]
fn resolve_tab_ref_reports_actionable_errors_for_unknown_and_invalid_refs() {
    let tabs = vec![tab(1, "ctx-a", Some("docs")), tab(2, UUID_A, None)];
    for (input, expected) in [
        ("t9", "Tab t9 not found"),
        ("other", "No tab with label"),
        (UUID_B, "No tab with context id"),
        ("3", "positional integers are not accepted"),
        ("", "Empty tab reference"),
    ] {
        let error = resolve_tab_ref(&tabs, input).unwrap_err();
        assert!(error.contains(expected), "{input:?}: {error}");
    }
}

#[tokio::test]
async fn tab_labels_reject_stable_id_syntax_and_reuse() {
    let (mut ff, _events, _) = fake_session().await;
    assert!(validate_tab_label(&ff, "docs").is_ok());
    for label in ["t1", "T1"] {
        assert_eq!(
            validate_tab_label(&ff, label).unwrap_err(),
            format!("Tab label `{label}` uses syntax reserved for tab IDs")
        );
    }
    ff.contexts.set_label("ctx-active", "docs");
    assert!(validate_tab_label(&ff, "docs")
        .unwrap_err()
        .contains("already used by another tab"));
    assert!(validate_tab_label(&ff, "9docs")
        .unwrap_err()
        .contains("Invalid tab label"));
}

#[tokio::test]
async fn busy_tab_title_lookup_is_bounded() {
    let (url, _tx, _, _) = fake_bidi_with_replies(|_| FakeReply::Silent).await;
    let bidi = BidiClient::connect(&url).await.unwrap();
    let title = tokio::time::timeout(Duration::from_millis(500), tab_title(&bidi, "ctx"))
        .await
        .unwrap();
    assert_eq!(title, Value::Null);
}

#[test]
fn closing_the_active_tab_selects_the_neighbor_chrome_would() {
    let tabs = vec![tab(1, "a", None), tab(2, "b", None), tab(3, "c", None)];
    assert_eq!(successor_tab(&tabs, 0).as_deref(), Some("b"));
    assert_eq!(successor_tab(&tabs, 1).as_deref(), Some("c"));
    assert_eq!(successor_tab(&tabs, 2).as_deref(), Some("b"));
    assert_eq!(successor_tab(&tabs[..1], 0), None);
}

#[tokio::test]
async fn closing_the_pinned_tab_leaves_tab_gone_without_activating_a_neighbor() {
    let tree = json!({"contexts": [
        {"context": "ctx-active", "url": "https://a.test/page?secret=1"},
        {"context": "ctx-b", "url": "https://b.test/"}
    ]});
    let (mut ff, _events, calls) = fake_session_with_trees(vec![tree.clone(), tree]).await;
    ff.set_pin(true);
    let mut state = firefox_state(ff);
    state.active_frame_id = Some("old-frame".into());

    let result = tab_close(&json!({}), &mut state).await.unwrap();
    assert_eq!(result["closed"], true);
    assert_eq!(result["targetId"], "ctx-active");
    assert!(state.active_frame_id.is_none());
    let contexts = &state.bidi.as_ref().unwrap().contexts;
    assert_eq!(contexts.active(), "");
    assert_eq!(
        contexts.pinned_gone(),
        Some(("ctx-active", "https://a.test/page"))
    );
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "browsingContext.activate"),
        "must not activate a neighbor after closing a pinned tab"
    );
}

async fn tree_session() -> (
    Arc<Mutex<Vec<Value>>>,
    DaemonState,
    tokio::sync::mpsc::UnboundedSender<Value>,
) {
    let tree = tree_handle(vec![
        json!({"context":"ctx-active", "url":"https://one.test/"}),
    ]);
    let (ff, events, _calls) = fake_session_with_replies({
        let tree = tree.clone();
        move |request| match request["method"].as_str() {
            Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
            Some("script.callFunction") => FakeReply::Result(json!({"type":"success", "result": {
                "type":"string", "value": request["params"]["target"]["context"]
            }})),
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    (tree, firefox_state(ff), events)
}

#[tokio::test]
async fn background_popup_warning_keeps_refs_valid() {
    let tree = tree_handle(vec![
        json!({"context":"ctx-active", "url":"https://one.test/"}),
    ]);
    let (ff, events, _calls) = fake_session_with_replies({
        let tree = tree.clone();
        move |request| match request["method"].as_str() {
            Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
            Some("script.callFunction" | "script.evaluate") => {
                FakeReply::Result(json!({"type":"success", "result": {
                    "type":"string", "value": "https://one.test/"
                }}))
            }
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    let mut seen_events = ff.bidi.subscribe_buffered();
    let mut state = firefox_state(ff);
    seed_active_ref(&mut state);

    tree.lock()
        .unwrap()
        .push(json!({"context":"ctx-popup", "url":"about:blank"}));
    events
        .send(context_event(
            "browsingContext.contextCreated",
            json!({"context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();

    let resp = execute_command(&json!({"id":"1", "action":"url"}), &mut state).await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(
        resp["warning"].as_str(),
        Some("New tab t2 opened in the background. Switch to it with `tab t2`.")
    );
    assert_eq!(
        state.bidi.as_ref().unwrap().contexts.active_tab(),
        "ctx-active"
    );
    assert_eq!(state.ref_map.ref_ids().len(), 1);
    assert!(state.ref_map.ref_ids().contains("r1"));
    assert_eq!(state.bidi.as_ref().unwrap().refs.len(), 1);
}

#[tokio::test]
async fn evaluate_follows_the_popup_and_clears_refs() {
    let tree = tree_handle(vec![
        json!({"context":"ctx-active", "url":"https://one.test/"}),
    ]);
    let (ff, _events, _calls) = fake_session_with_replies({
        let tree = tree.clone();
        move |request| match request["method"].as_str() {
            Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
            Some("script.callFunction" | "script.evaluate") => {
                tree.lock()
                    .unwrap()
                    .push(json!({"context":"ctx-popup", "url":"about:blank"}));
                FakeReply::EventsThenResult {
                    events: vec![context_event(
                        "browsingContext.contextCreated",
                        json!({"context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"}),
                    )],
                    result: json!({"type":"success", "result": {"type":"number", "value": 1}}),
                }
            }
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    let mut state = firefox_state(ff);
    seed_active_ref(&mut state);

    let resp = execute_command(
        &json!({"id":"2", "action":"evaluate", "script":"window.open('/popup')"}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(
        resp["warning"].as_str(),
        Some("Active tab is now t2. Refs from the previous tab were cleared; run `snapshot`.")
    );
    assert_eq!(
        state.bidi.as_ref().unwrap().contexts.active_tab(),
        "ctx-popup"
    );
    assert!(state.ref_map.ref_ids().is_empty());
    assert!(state.bidi.as_ref().unwrap().refs.is_empty());
}

#[tokio::test]
async fn popup_opened_and_closed_between_commands_emits_no_warning() {
    let (_tree, mut state, events) = tree_session().await;
    let mut seen_events = state.bidi.as_ref().unwrap().bidi.subscribe_buffered();

    events
        .send(context_event(
            "browsingContext.contextCreated",
            json!({"context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();

    events
        .send(context_event(
            "browsingContext.contextDestroyed",
            json!({"context":"ctx-popup", "parent":null}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();

    let resp = execute_command(&json!({"id":"3", "action":"tab_list"}), &mut state).await;
    assert_eq!(resp["success"], true, "{resp}");
    assert!(resp.get("warning").is_none(), "{resp}");
    assert_eq!(resp["data"]["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(resp["data"]["tabs"][0]["tabId"], "t1");
}

#[tokio::test]
async fn popup_followed_then_closed_in_one_drain_restores_the_opener() {
    let (_tree, mut state, events) = tree_session().await;
    let mut seen_events = state.bidi.as_ref().unwrap().bidi.subscribe_buffered();
    seed_active_ref(&mut state);
    state
        .bidi
        .as_mut()
        .unwrap()
        .contexts
        .set_follow_opened_tabs(true);

    events
        .send(context_event(
            "browsingContext.contextCreated",
            json!({"context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"}),
        ))
        .unwrap();
    events
        .send(context_event(
            "browsingContext.contextDestroyed",
            json!({"context":"ctx-popup", "parent":null}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();

    assert!(state.ref_map.ref_ids().is_empty());
    assert!(state.bidi.as_ref().unwrap().refs.is_empty());
    let resp = execute_command(&json!({"id":"4", "action":"tab_list"}), &mut state).await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(
        resp["warning"].as_str(),
        Some("Active tab is now t1. Refs from the previous tab were cleared; run `snapshot`.")
    );
}

#[tokio::test]
async fn child_frame_destruction_does_not_emit_an_active_tab_warning() {
    let (_tree, mut state, events) = tree_session().await;
    let mut seen_events = state.bidi.as_ref().unwrap().bidi.subscribe_buffered();
    {
        let contexts = &mut state.bidi.as_mut().unwrap().contexts;
        contexts.record(&json!({
            "context": "frame-a",
            "parent": "ctx-active",
            "children": [{"context": "frame-a-inner", "children": []}]
        }));
        contexts.activate("frame-a-inner");
    }

    events
        .send(context_event(
            "browsingContext.contextDestroyed",
            json!({"context":"frame-a", "parent":"ctx-active"}),
        ))
        .unwrap();
    seen_events.recv().await.unwrap();
    state.drain_cdp_events_background().await.unwrap();

    assert_eq!(state.bidi.as_ref().unwrap().contexts.active(), "ctx-active");
    let resp = execute_command(&json!({"id":"5", "action":"tab_list"}), &mut state).await;
    assert_eq!(resp["success"], true, "{resp}");
    assert!(resp.get("warning").is_none(), "{resp}");
}

#[tokio::test]
async fn explicit_tab_commands_emit_no_background_or_active_warnings() {
    let tree = tree_handle(vec![
        json!({"context":"ctx-active", "url":"https://one.test/"}),
    ]);
    let (ff, _events, _calls) = fake_session_with_replies({
        let tree = tree.clone();
        move |request| match request["method"].as_str() {
            Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
            Some("browsingContext.create") => {
                tree.lock()
                    .unwrap()
                    .push(json!({"context":"ctx-new", "url":"about:blank"}));
                FakeReply::Result(json!({"context":"ctx-new"}))
            }
            Some("browsingContext.activate") => FakeReply::Result(json!({})),
            Some("browsingContext.close") => {
                let context = request["params"]["context"].as_str().unwrap_or("");
                tree.lock()
                    .unwrap()
                    .retain(|entry| entry["context"] != context);
                FakeReply::Result(json!({}))
            }
            Some("script.callFunction") => FakeReply::Result(json!({"type":"success", "result": {
                "type":"string", "value": request["params"]["target"]["context"]
            }})),
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    let mut state = firefox_state(ff);

    for cmd in [
        json!({"id":"6", "action":"tab_new"}),
        json!({"id":"7", "action":"tab_switch", "tabId":"t1"}),
        json!({"id":"8", "action":"tab_close", "tabId":"t1"}),
    ] {
        let resp = execute_command(&cmd, &mut state).await;
        assert_eq!(resp["success"], true, "{resp}");
        assert!(resp.get("warning").is_none(), "{resp}");
    }
}
