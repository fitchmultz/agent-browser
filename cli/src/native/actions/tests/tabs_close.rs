use super::super::*;
use super::support::{
    isolated_state, patch_with, recording_cdp_server, setup_test_target, tab_page, IsolatedEnv,
    Recorder,
};
use crate::test_utils::EnvGuard;
use tokio::net::TcpListener;

#[test]
fn wedged_tab_replacement_follows_tab_policy() {
    let dir = tempfile::tempdir().unwrap();
    let policy_with = |body: &str| {
        let path = dir.path().join("policy.json");
        std::fs::write(&path, body).unwrap();
        ActionPolicy::load(path.to_str().unwrap()).unwrap()
    };
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert!(may_replace_wedged_tab(&state));

    state.policy = Some(policy_with(r#"{"default":"allow","deny":["tab_close"]}"#));
    assert!(!may_replace_wedged_tab(&state));

    state.policy = Some(policy_with(r#"{"default":"allow","confirm":["tab_new"]}"#));
    assert!(!may_replace_wedged_tab(&state));
    state.confirmed_policy_actions.insert("tab_new".to_string());
    assert!(may_replace_wedged_tab(&state));

    state.policy = None;
    state.confirmed_policy_actions.clear();
    state.confirm_actions = Some(ConfirmActions {
        categories: ["tab_close".to_string()].into_iter().collect(),
    });
    assert!(!may_replace_wedged_tab(&state));
}

#[test]
fn wedge_report_delivered_only_clears_its_own_request() {
    let mut state = DaemonState::new();
    let report = || crate::native::browser::WedgeReport {
        target_id: "T".to_string(),
        session_id: "S".to_string(),
        last_url: String::new(),
        replacement_target_id: None,
        kept: false,
    };
    state.undelivered_wedge = Some(("b".to_string(), report()));
    state.wedge_report_delivered("a");
    assert!(state.undelivered_wedge.is_some());
    state.wedge_report_delivered("b");
    assert!(state.undelivered_wedge.is_none());
}

/// How the mock browser answers `Target.closeTarget`.
#[derive(Clone, Copy, PartialEq)]
enum CloseReply {
    Accepted,
    Refused,
    Error,
    /// Fails with the text a hung command produces, so the timeout branch
    /// runs without waiting for the 30 second command timeout.
    TimedOut,
}

struct MockBrowser {
    targets: &'static [&'static str],
    /// Index in `targets` of the tab that starts active.
    active: usize,
    close_reply: CloseReply,
    /// Announce `Target.targetDestroyed` for these targets before
    /// answering the close, the way a real browser does.
    destroyed_events: &'static [&'static str],
    /// Announce `Target.detachedFromTarget` for these sessions too.
    detached_events: &'static [&'static str],
}

/// Daemon state attached to a mock browser that records every CDP command.
/// The env guard keeps a concurrent test's `AGENT_BROWSER_*` values from
/// pointing the dispatcher at another engine or browser.
async fn tab_close_state(mock: MockBrowser) -> (IsolatedEnv, DaemonState, Recorder) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    let recorded: Recorder = Arc::new(Mutex::new(Vec::new()));
    let recorded_task = recorded.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );
    let target_infos: Vec<Value> = mock
        .targets
        .iter()
        .map(|target| {
            json!({
                "targetId": target,
                "type": "page",
                "title": target,
                "url": format!("https://{}.test/", target.to_ascii_lowercase()),
                "attached": false,
            })
        })
        .collect();
    let close_reply = mock.close_reply;
    let destroyed_events = mock.destroyed_events;
    let detached_events = mock.detached_events;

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
                "Target.getTargets" => {
                    Some(json!({ "id": id, "result": { "targetInfos": target_infos } }).to_string())
                }
                "Target.attachToTarget" => {
                    let target = cmd["params"]["targetId"].as_str().unwrap_or("");
                    Some(respond(json!({ "sessionId": format!("S-{target}") })))
                }
                "Target.closeTarget" => {
                    for detached in detached_events {
                        let _ = tx
                            .send(Message::Text(
                                json!({
                                    "method": "Target.detachedFromTarget",
                                    "params": { "sessionId": detached },
                                })
                                .to_string(),
                            ))
                            .await;
                    }
                    for destroyed in destroyed_events {
                        let _ = tx
                            .send(Message::Text(
                                json!({
                                    "method": "Target.targetDestroyed",
                                    "params": { "targetId": destroyed },
                                })
                                .to_string(),
                            ))
                            .await;
                    }
                    Some(match close_reply {
                        CloseReply::Accepted => respond(json!({ "success": true })),
                        CloseReply::Refused => respond(json!({ "success": false })),
                        CloseReply::Error => json!({
                            "id": id,
                            "error": { "code": -32602, "message": "No target with given id found" },
                        })
                        .to_string(),
                        CloseReply::TimedOut => json!({
                            "id": id,
                            "error": { "code": -32000, "message": "CDP command timed out" },
                        })
                        .to_string(),
                    })
                }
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

    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    for (index, target) in mock.targets.iter().enumerate() {
        let page = tab_page(index as u32 + 1, target);
        if index == mock.active {
            browser.add_page(page);
        } else {
            browser.add_page_without_activation(page);
        }
    }
    let (isolated, mut state) = isolated_state();
    state.engine = "chrome".into();
    state.policy = None;
    state.confirm_actions = None;
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);
    (isolated, state, recorded)
}

/// Seeds the caller-visible state a tab close could invalidate.
fn seed_active_scope(state: &mut DaemonState, active_session: &str) {
    // A snapshot owns the ref table only once a document is observed for
    // its page, which is what a real snapshot run leaves behind.
    state
        .ref_map
        .observe_document(active_session, None, Some("LOADER-A"));
    state
        .ref_map
        .add("e1".to_string(), Some(42), "button", "Save", None);
    state.active_frame_id = Some("FRAME-A".to_string());
    state
        .iframe_sessions
        .insert("FRAME-A".to_string(), "IFRAME-A".to_string());
    state.active_iframe_sessions.insert("IFRAME-A".to_string());
    state
        .webmcp
        .insert(webmcp::InvocationRecord::pending(
            "i1".to_string(),
            "tool".to_string(),
            "FRAME-A".to_string(),
            "https://t1.test".to_string(),
        ))
        .unwrap();
}

fn closed_tab_state(state: &mut DaemonState, session_id: &str) {
    state
        .ref_map
        .observe_document(session_id, Some("FRAME-T"), Some("L1"));
    state.ref_map.set_main_frame(session_id, "FRAME-T");
    state
        .frame_contexts
        .insert((session_id.to_string(), "F1".to_string()), 7);
    state
        .webmcp
        .observations
        .insert(session_id.to_string(), Ok(()));
    state.touch_sessions.insert(session_id.to_string());
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "alert".to_string(),
        message: "hi".to_string(),
        url: "https://t1.test/".to_string(),
        default_prompt: None,
        session_id: Some(session_id.to_string()),
        owner_context: None,
    });
}

fn commands_touching(recorded: &Recorder, session: &str, target_id: &str) -> Vec<String> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, command_session, command_target)| {
            (command_session == session
                && matches!(
                    method.as_str(),
                    "Runtime.evaluate" | "Page.enable" | "Page.getFrameTree"
                ))
                || (method == "Target.activateTarget" && command_target == target_id)
        })
        .map(|(method, command_session, _)| format!("{method} on {command_session}"))
        .collect()
}

/// Closing a background tab must leave the active tab's refs, frame scope,
/// iframe sessions and WebMCP invocations intact, and must not send a
/// single renderer, domain, frame-tree, or activation command to it.
#[tokio::test]
async fn closing_a_background_tab_keeps_the_active_tab_state() {
    let (_isolated, mut state, recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    recorded.lock().unwrap().clear();

    let result = super::super::handle_tab_close(&json!({ "tabId": "t2" }), &mut state)
        .await
        .expect("closing a background tab should succeed");

    assert_eq!(result["closed"], json!(true));
    assert_eq!(result["tabId"], json!("t2"));
    assert_eq!(state.ref_map.get("e1").unwrap().backend_node_id, Some(42));
    assert_eq!(state.active_frame_id.as_deref(), Some("FRAME-A"));
    assert!(state.active_iframe_sessions.contains("IFRAME-A"));
    assert_eq!(state.webmcp.invocations["i1"].status, "pending");
    assert_eq!(state.browser.as_ref().unwrap().page_count(), 1);
    assert_eq!(
        commands_touching(&recorded, "S-T1", "T1"),
        Vec::<String>::new()
    );
}

/// Closing the active tab still invalidates the caller's refs, frame scope,
/// iframe sessions and WebMCP invocations, and enables the successor.
#[tokio::test]
async fn closing_the_active_tab_clears_the_callers_state() {
    let (_isolated, mut state, recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    recorded.lock().unwrap().clear();

    let result = super::super::handle_tab_close(&json!({ "tabId": "t1" }), &mut state)
        .await
        .expect("closing the active tab should succeed");

    assert_eq!(result["closed"], json!(true));
    assert!(state.ref_map.get("e1").is_none());
    assert!(state.active_frame_id.is_none());
    assert!(state.active_iframe_sessions.is_empty());
    let invocation = &state.webmcp.invocations["i1"];
    assert_eq!(invocation.status, "failed");
    assert!(
        invocation
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("webmcp_context_changed"),
        "{:?}",
        invocation.error
    );
    assert_eq!(state.browser.as_ref().unwrap().page_count(), 1);

    let commands = recorded.lock().unwrap().clone();
    assert!(
        commands
            .iter()
            .any(|(method, session, _)| method == "Page.enable" && session == "S-T2"),
        "the successor must have its domains enabled: {commands:?}"
    );
}

/// Chrome refusing the close must keep the tab, its keep mode, its frame
/// contexts and the caller's refs, so the same `tab close` can be retried.
#[tokio::test]
async fn a_refused_close_keeps_the_tab_and_its_state() {
    for reply in [CloseReply::Refused, CloseReply::Error] {
        let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
            targets: &["T1", "T2"],
            active: 0,
            close_reply: reply,
            destroyed_events: &[],
            detached_events: &[],
        })
        .await;
        seed_active_scope(&mut state, "S-T1");
        closed_tab_state(&mut state, "S-T2");
        state
            .browser
            .as_mut()
            .unwrap()
            .set_tab_keep(Some(2), TabKeep::Live)
            .await
            .unwrap();

        let error = super::super::handle_tab_close(&json!({ "tabId": "t2" }), &mut state)
            .await
            .expect_err("a refused close must fail");

        assert!(
            error.starts_with("Failed to close tab t2")
                || error.contains("No target with given id found"),
            "{error}"
        );
        assert_eq!(state.browser.as_ref().unwrap().page_count(), 2);
        let keep = state
            .browser
            .as_ref()
            .unwrap()
            .tab_list()
            .into_iter()
            .find(|tab| tab["targetId"] == json!("T2"))
            .map(|tab| tab["keep"].clone());
        assert_eq!(keep, Some(json!(TabKeep::Live.as_str())));
        assert!(state
            .frame_contexts
            .contains_key(&("S-T2".to_string(), "F1".to_string())));
        assert!(state.webmcp.observations.contains_key("S-T2"));
        assert_eq!(state.ref_map.main_frame("S-T2"), Some("FRAME-T"));
        assert!(state.pending_dialog.is_some());
        assert_eq!(state.ref_map.get("e1").unwrap().backend_node_id, Some(42));
        assert_eq!(state.active_frame_id.as_deref(), Some("FRAME-A"));
        assert!(state.active_iframe_sessions.contains("IFRAME-A"));
        assert_eq!(state.webmcp.invocations["i1"].status, "pending");
    }
}

/// In the pin-tab `tab_gone` state there is no current tab to close, and
/// the error must not wipe the caller's refs.
#[tokio::test]
async fn closing_the_current_tab_in_tab_gone_state_keeps_the_refs() {
    let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    let browser = state.browser.as_mut().unwrap();
    browser.set_pin_tab(true);
    assert!(browser.restore_target_binding("T1", "https://t1.test/"));
    browser.remove_page_by_target_id("T1");

    let error = super::super::handle_tab_close(&json!({}), &mut state)
        .await
        .expect_err("the current tab is gone");

    assert!(
        error.starts_with(crate::native::browser::TAB_GONE_PREFIX),
        "{error}"
    );
    assert_eq!(state.ref_map.get("e1").unwrap().backend_node_id, Some(42));
    assert_eq!(state.active_frame_id.as_deref(), Some("FRAME-A"));
}

/// The last tab cannot be closed and its refs stay valid.
#[tokio::test]
async fn closing_the_last_tab_keeps_the_refs() {
    let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    state
        .browser
        .as_mut()
        .unwrap()
        .remove_page_by_target_id("T2");

    let error = super::super::handle_tab_close(&json!({}), &mut state)
        .await
        .expect_err("the last tab must not be closed");

    assert_eq!(error, "Cannot close the last tab");
    assert_eq!(state.ref_map.get("e1").unwrap().backend_node_id, Some(42));
    assert_eq!(state.webmcp.invocations["i1"].status, "pending");
}

/// `Target.closeTarget` is browser-level, so a timeout from it must not
/// count as a strike on the active tab (and must not clear an existing
/// one), or a wedged-tab replacement could close an unrelated tab.
#[tokio::test]
async fn a_tab_close_timeout_neither_strikes_nor_probes_the_active_tab() {
    let (_isolated, mut state, recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::TimedOut,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    state
        .browser
        .as_mut()
        .unwrap()
        .seed_wedge_suspect(Some("T1"));
    recorded.lock().unwrap().clear();

    let response = execute_command(
        &json!({ "id": "close", "action": "tab_close", "tabId": "t2" }),
        &mut state,
    )
    .await;

    assert_eq!(response["success"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("CDP command timed out"),
        "{response}"
    );
    assert_ne!(
        response.get("code"),
        Some(&json!("page_wedged")),
        "{response}"
    );
    assert_eq!(
        state.browser.as_ref().unwrap().wedge_suspect(),
        Some("T1"),
        "a close timeout must not clear the active tab's strike"
    );
    assert_eq!(state.browser.as_ref().unwrap().page_count(), 2);
    assert_eq!(state.ref_map.get("e1").unwrap().backend_node_id, Some(42));
    assert_eq!(
        commands_touching(&recorded, "S-T1", "T1"),
        Vec::<String>::new()
    );
}

/// Closing a tab before the active one through the dispatcher, with the
/// browser's `Target.targetDestroyed` events arriving in the post-command
/// drain (one for the closed tab, one for another background tab that
/// proves the drain ran), must leave the active tab alone and retire the
/// closed tab's state.
#[tokio::test]
async fn a_dispatched_background_close_keeps_active_scope_and_retires_the_tab() {
    let (_isolated, mut state, recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2", "T3"],
        active: 2,
        close_reply: CloseReply::Accepted,
        destroyed_events: &["T1", "T2"],
        detached_events: &["S-T1", "IFRAME-B"],
    })
    .await;
    seed_active_scope(&mut state, "S-T3");
    closed_tab_state(&mut state, "S-T1");
    // A cross-origin iframe of the closed tab, seeded so its session is
    // tracked and can be detached by the browser.
    state
        .iframe_sessions
        .insert("FRAME-B".to_string(), "IFRAME-B".to_string());
    state
        .frame_contexts
        .insert(("IFRAME-B".to_string(), "F2".to_string()), 11);
    state
        .frame_contexts
        .insert(("S-T3".to_string(), "F3".to_string()), 9);
    recorded.lock().unwrap().clear();

    let response = execute_command(
        &json!({ "id": "close", "action": "tab_close", "tabId": "t1" }),
        &mut state,
    )
    .await;

    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["closed"], true, "{response}");
    assert_eq!(response["data"]["tabId"], "t1");

    assert_eq!(state.ref_map.get("e1").unwrap().backend_node_id, Some(42));
    assert_eq!(state.active_frame_id.as_deref(), Some("FRAME-A"));
    assert!(state.active_iframe_sessions.contains("IFRAME-A"));
    assert_eq!(state.webmcp.invocations["i1"].status, "pending");
    let browser = state.browser.as_ref().unwrap();
    assert_eq!(browser.raw_active_target_id(), Some("T3"));
    assert_eq!(
        browser.page_count(),
        1,
        "the drain must have removed the other destroyed tab"
    );
    assert_eq!(
        commands_touching(&recorded, "S-T3", "T3"),
        Vec::<String>::new()
    );

    assert!(!state.webmcp.observations.contains_key("S-T1"));
    assert!(!state.touch_sessions.contains("S-T1"));
    assert!(state.pending_dialog.is_none());
    assert!(!state
        .frame_contexts
        .contains_key(&("S-T1".to_string(), "F1".to_string())));
    assert!(state
        .frame_contexts
        .contains_key(&("S-T3".to_string(), "F3".to_string())));
    assert!(state.ref_map.main_frame("S-T1").is_none());
    assert!(
        !state.iframe_sessions.contains_key("FRAME-B"),
        "the closed tab's iframe session must be dropped"
    );
    assert!(
        !state
            .frame_contexts
            .contains_key(&("IFRAME-B".to_string(), "F2".to_string())),
        "the closed tab's iframe frame contexts must be dropped"
    );
}

/// With pin-tab, closing the bound tab enters `tab_gone` and clears the
/// caller's scope without probing or activating the neighbor.
#[tokio::test]
async fn a_dispatched_pinned_close_enters_tab_gone_without_probing_the_neighbor() {
    let (_isolated, mut state, recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &["T1"],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    {
        let browser = state.browser.as_mut().unwrap();
        browser.set_pin_tab(true);
        assert!(browser.restore_target_binding("T1", "https://t1.test/"));
    }
    recorded.lock().unwrap().clear();

    let response =
        execute_command(&json!({ "id": "close", "action": "tab_close" }), &mut state).await;

    assert_eq!(response["success"], true, "{response}");
    assert!(state.browser.as_ref().unwrap().bound_target_is_gone());
    assert!(state.ref_map.get("e1").is_none());
    assert!(state.active_iframe_sessions.is_empty());
    assert!(state.active_frame_id.is_none());
    assert_eq!(
        commands_touching(&recorded, "S-T2", "T2"),
        Vec::<String>::new()
    );
}

/// A browser this daemon launched starts with the session's pin: once the
/// bound tab is closed from outside, every command fails with `tab_gone`
/// instead of reading or closing a neighbouring tab (#2620).
#[tokio::test]
async fn a_launched_browser_inherits_the_pin_and_fails_alone_when_its_tab_goes() {
    let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    seed_active_scope(&mut state, "S-T1");
    // What a launch leaves behind: the session's setting is on, the
    // browser it just started was not told yet.
    state.pin_tab = true;
    assert!(!state.browser.as_ref().unwrap().pin_tab());

    super::super::pin_new_backend(&mut state);

    assert!(state.browser.as_ref().unwrap().pin_tab());
    // The bound tab is closed outside the session.
    state
        .browser
        .as_mut()
        .unwrap()
        .remove_page_by_target_id("T1");

    let url = execute_command(&json!({ "id": "u", "action": "url" }), &mut state).await;
    assert_eq!(url["success"], false, "{url}");
    assert_eq!(url["code"], json!("tab_gone"), "{url}");
    assert!(
        url["error"].as_str().unwrap_or_default().contains("T1"),
        "{url}"
    );

    let close = execute_command(&json!({ "id": "c", "action": "tab_close" }), &mut state).await;
    assert_eq!(close["success"], false, "{close}");
    assert_eq!(close["code"], json!("tab_gone"), "{close}");
    assert_eq!(
        state.browser.as_ref().unwrap().page_count(),
        1,
        "the neighbour must survive a ref-less close"
    );
}

/// Pinning a backend an attach already pinned must not bind the neighbour
/// it refused to adopt, or the attach's `tab_gone` state would be lost.
#[tokio::test]
async fn pinning_a_new_backend_keeps_an_attach_tab_gone_state() {
    let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
        targets: &["T1", "T2"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    state.pin_tab = true;
    {
        let browser = state.browser.as_mut().unwrap();
        browser.set_pin_tab(true);
        assert!(!browser.restore_target_binding("GONE", "https://gone.test/"));
        assert!(browser.bound_target_is_gone());
    }

    super::super::pin_new_backend(&mut state);

    assert!(state.browser.as_ref().unwrap().bound_target_is_gone());
}

/// `--no-auto-connect` is the documented way back from an attached session
/// to a local browser. The settings transition that applies it closes the
/// attached browser, so the launch it starts must not then be refused as a
/// fallback after a restart.
#[tokio::test]
async fn switching_back_to_local_with_no_auto_connect_is_allowed() {
    let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
        targets: &["T1"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    let session = state.session_id.clone();
    state.settings = Running::defaults();
    state.settings.set(Key::AutoConnect, json!(true));
    state.attached_target = Some(AttachedTarget::AutoConnect);
    super::super::record_attachment(&mut state);
    assert_eq!(
        super::super::attach_record::load(&session),
        Ok(Some(super::super::attach_record::AttachVia::AutoConnect))
    );

    let patch = patch_with(vec![(Key::AutoConnect, Requested::Default)]);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .expect("an explicit reset back to a local browser is allowed");

    assert_eq!(state.settings.connection(), Connection::Local);
    assert!(
        state.browser.is_none(),
        "the switch closes the browser the session attached to"
    );
    assert_eq!(
        super::super::attach_record::load(&session),
        Ok(None),
        "the switch ends the attachment"
    );
}

/// A command that names no target after a daemon restart is refused before
/// the backend the session attached to is closed, so a refused launch
/// never leaves it with no browser at all.
#[tokio::test]
async fn a_fallback_launch_is_refused_before_the_attached_backend_is_closed() {
    let (_isolated, mut state, _recorded) = tab_close_state(MockBrowser {
        targets: &["T1"],
        active: 0,
        close_reply: CloseReply::Accepted,
        destroyed_events: &[],
        detached_events: &[],
    })
    .await;
    let session = state.session_id.clone();
    state.settings = Running::defaults();
    state.attached_target = None;
    super::super::attach_record::save(
        &session,
        &super::super::attach_record::AttachVia::AutoConnect,
    )
    .unwrap();

    let error = auto_launch(&mut state, Vec::new()).await.unwrap_err();

    assert!(
        error.starts_with(super::super::attach_record::ATTACH_REQUIRED_PREFIX),
        "{error}"
    );
    assert!(
        state.browser.is_some(),
        "a refused launch must leave the live browser running"
    );
}

/// Fake CDP endpoint for the session setup tests. `Target.attachToTarget`
/// attaches `attach_sid`. Commands to `S-GONE` are answered with that
/// session's detach, commands to `S-SILENT` are never answered,
/// `Runtime.evaluate` in `S-THROWS` reports an exception whose text names
/// a missing session, and everything else succeeds. Returns the URL and
/// the sessions resumed.
async fn spawn_session_setup_cdp_server(
    attach_sid: &'static str,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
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
            let reply = match session {
                "S-SILENT" => continue,
                "S-THROWS" if command["method"] == "Runtime.evaluate" => json!({
                    "id": command["id"],
                    "result": {
                        "result": { "type": "object", "subtype": "error" },
                        "exceptionDetails": {
                            "text": "Uncaught",
                            "exception": {
                                "type": "object",
                                "subtype": "error",
                                "description": "Error: Session with given id not found."
                            }
                        }
                    }
                }),
                "S-GONE" => json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S-GONE", "targetId": "T-GONE" }
                }),
                _ if command["method"] == "Target.attachToTarget" => json!({
                    "id": command["id"],
                    "result": { "sessionId": attach_sid }
                }),
                _ => json!({ "id": command["id"], "result": {} }),
            };
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, resumed)
}

/// A popup page or worker that detaches while the drain prepares it is
/// dropped without closing the browser, even though network controls are
/// active. Covers every page and worker path of the drain.
#[tokio::test]
async fn page_or_worker_detached_during_setup_keeps_the_browser_open() {
    let cases: Vec<(&str, DrainedEvents)> = vec![
        (
            "attached page",
            DrainedEvents {
                attached_page_sessions: vec![(
                    setup_test_target("T-GONE", "page"),
                    "S-GONE".to_string(),
                )],
                ..DrainedEvents::default()
            },
        ),
        (
            "discovered page",
            DrainedEvents {
                new_targets: vec![TargetCreatedEvent {
                    target_info: setup_test_target("T-GONE", "page"),
                }],
                ..DrainedEvents::default()
            },
        ),
        (
            "worker",
            DrainedEvents {
                attached_worker_sessions: vec![(
                    setup_test_target("T-GONE", "service_worker"),
                    "S-GONE".to_string(),
                )],
                ..DrainedEvents::default()
            },
        ),
    ];

    for (name, drained) in cases {
        let (url, resumed) = spawn_session_setup_cdp_server("S-GONE").await;
        let mut state = DaemonState::new();
        let client = CdpClient::connect(&url).await.unwrap();
        state.browser = Some(BrowserManager::for_test(client, url.clone()));
        *state.proxy_credentials.write().await = Some(("user".into(), "pass".into()));

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            state.apply_drained_events(drained),
        )
        .await
        .unwrap_or_else(|_| panic!("{name}: a detached session must not hold up the drain"));

        assert_eq!(result, Ok(()), "{name}");
        assert!(
            state.browser.is_some(),
            "{name}: the browser must stay open"
        );
        assert!(
            !resumed.lock().unwrap().contains(&"S-GONE".to_string()),
            "{name}: a detached session is not resumed"
        );
    }
}

#[tokio::test]
async fn peer_pinned_new_target_is_registered_as_observed() {
    let sock_dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        sock_dir.path().to_str().unwrap(),
    );
    std::fs::write(
        sock_dir.path().join("peer.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    crate::native::tab_binding::save(
        "peer",
        &crate::native::tab_binding::TabBinding {
            target_id: "T-PINNED".to_string(),
            url: "https://pinned.test/".to_string(),
            pinned: true,
        },
    )
    .unwrap();

    let (url, methods, server) = recording_cdp_server("S-LEAK").await;
    let mut state = DaemonState::new();
    state.session_id = "host-a".to_string();
    let client = CdpClient::connect(&url).await.unwrap();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));

    let drained = DrainedEvents {
        new_targets: vec![TargetCreatedEvent {
            target_info: setup_test_target("T-PINNED", "page"),
        }],
        ..DrainedEvents::default()
    };
    assert_eq!(state.apply_drained_events(drained).await, Ok(()));

    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "a peer-pinned target must not be attached: {recorded:?}"
    );
    let browser = state.browser.as_ref().unwrap();
    let pages = browser.pages_list();
    assert_eq!(
        pages.len(),
        1,
        "the peer-pinned target must stay visible in `tab list`"
    );
    assert_eq!(pages[0].target_id, "T-PINNED");
    assert!(
        pages[0].session_id.is_empty(),
        "an observed page carries no CDP session"
    );
    assert!(browser.is_observed_page(&pages[0]));
    assert_eq!(browser.tab_list()[0]["active"], false);
    assert_eq!(browser.bound_target_id(), None);
    assert!(!browser.has_controlled_page());
    server.abort();
}

/// `Target.attachedToTarget` for a peer-pinned tab registers it as observed
/// and detaches, because no network controls are active.
#[tokio::test]
async fn peer_pinned_attached_page_is_observed_and_detached() {
    let sock_dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        sock_dir.path().to_str().unwrap(),
    );
    std::fs::write(
        sock_dir.path().join("peer.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    crate::native::tab_binding::save(
        "peer",
        &crate::native::tab_binding::TabBinding {
            target_id: "T-PINNED".to_string(),
            url: "https://pinned.test/".to_string(),
            pinned: true,
        },
    )
    .unwrap();

    let (url, methods, server) = recording_cdp_server("S-AUTO").await;
    let mut state = DaemonState::new();
    state.session_id = "host-a".to_string();
    let client = CdpClient::connect(&url).await.unwrap();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));

    let drained = DrainedEvents {
        attached_page_sessions: vec![(setup_test_target("T-PINNED", "page"), "S-AUTO".to_string())],
        ..DrainedEvents::default()
    };
    assert_eq!(state.apply_drained_events(drained).await, Ok(()));

    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "no attachToTarget may be issued for a peer-pinned tab: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|(method, _)| method == "Target.detachFromTarget"),
        "auto-attached session on another session's pinned tab should detach: {recorded:?}"
    );
    let browser = state.browser.as_ref().unwrap();
    let pages = browser.pages_list();
    assert_eq!(
        pages.len(),
        1,
        "the peer-pinned target must stay visible in `tab list`"
    );
    assert_eq!(pages[0].target_id, "T-PINNED");
    assert!(browser.is_observed_page(&pages[0]));
    assert_eq!(browser.bound_target_id(), None);
    assert!(browser.observed_control_sessions_is_empty());
    server.abort();
}

/// A peer-pinned tab is visible and refuses a switch while the pin holder
/// is alive; once it exits, the switch attaches to the tab and takes it.
#[tokio::test]
async fn tab_switch_locks_then_attaches_a_peer_pinned_tab() {
    let sock_dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        sock_dir.path().to_str().unwrap(),
    );
    std::fs::write(
        sock_dir.path().join("peer.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    crate::native::tab_binding::save(
        "peer",
        &crate::native::tab_binding::TabBinding {
            target_id: "T-PINNED".to_string(),
            url: "https://peer.test/".to_string(),
            pinned: true,
        },
    )
    .unwrap();

    let (url, methods, server) = recording_cdp_server("S-TAKEOVER").await;

    let mut state = DaemonState::new();
    state.session_id = "host-b".to_string();
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = BrowserManager::for_test(client, url.clone());
    let own_tab = mgr.assign_tab_id();
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: own_tab,
        label: None,
        target_id: "T-OWN".to_string(),
        session_id: "S-OWN".to_string(),
        url: "https://mine.test/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    mgr.register_observed_page(
        "T-PINNED",
        "https://peer.test/".to_string(),
        String::new(),
        "page".to_string(),
    );
    let peer_tab = mgr.tab_list()[1]["tabId"].as_str().unwrap().to_string();
    state.browser = Some(mgr);

    let locked = handle_tab_switch(&json!({ "tabId": peer_tab }), &mut state)
        .await
        .unwrap_err();
    assert!(locked.starts_with("tab_locked:"), "{locked}");
    assert_eq!(
        state.browser.as_ref().unwrap().active_target_id().unwrap(),
        "T-OWN",
        "a refused switch must leave the session on its own tab"
    );
    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "a locked switch must not attach to the peer tab: {recorded:?}"
    );

    // The pin holder exits: the pin stops counting and the tab frees up.
    std::fs::remove_file(sock_dir.path().join("peer.pid")).unwrap();

    let switched = handle_tab_switch(&json!({ "tabId": peer_tab }), &mut state)
        .await
        .unwrap();
    assert_eq!(switched["targetId"], "T-PINNED");
    let browser = state.browser.as_ref().unwrap();
    assert_eq!(browser.active_target_id().unwrap(), "T-PINNED");
    assert_eq!(browser.bound_target_id(), Some("T-PINNED"));
    let recorded = methods.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|(method, session)| method == "Target.attachToTarget" && session.is_none()),
        "the released tab must be attached lazily: {recorded:?}"
    );
    server.abort();
}

/// With controls active the daemon keeps its CDP session on the peer's tab
/// to enforce the domain filter. A later promotion must reuse that session
/// instead of attaching a second time.
#[tokio::test]
async fn controls_enabled_peer_pinned_page_reuses_the_retained_session() {
    let sock_dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        sock_dir.path().to_str().unwrap(),
    );
    std::fs::write(
        sock_dir.path().join("peer.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    crate::native::tab_binding::save(
        "peer",
        &crate::native::tab_binding::TabBinding {
            target_id: "T-PINNED".to_string(),
            url: "https://example.com/".to_string(),
            pinned: true,
        },
    )
    .unwrap();

    let (url, methods, server) = recording_cdp_server("S-DUPLICATE").await;
    let mut state = DaemonState::new();
    state.session_id = "host-d".to_string();
    *state.domain_filter.write().await = Some(DomainFilter::new("example.com"));
    let client = CdpClient::connect(&url).await.unwrap();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));

    let drained = DrainedEvents {
        attached_page_sessions: vec![(setup_test_target("T-PINNED", "page"), "S-AUTO".to_string())],
        ..DrainedEvents::default()
    };
    assert_eq!(state.apply_drained_events(drained).await, Ok(()));

    {
        let browser = state.browser.as_ref().unwrap();
        assert_eq!(
            browser.observed_control_session_for("T-PINNED"),
            Some("S-AUTO"),
            "the session enforcing controls must be retained"
        );
        assert!(browser.is_observed_page(&browser.pages_list()[0]));
        let recorded = methods.lock().unwrap().clone();
        assert!(
            !recorded
                .iter()
                .any(|(method, _)| method == "Target.attachToTarget"),
            "no attach may be issued: {recorded:?}"
        );
        assert!(
            !recorded
                .iter()
                .any(|(method, _)| method == "Target.detachFromTarget"),
            "controls keep the session: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|(method, session)| method == "Fetch.enable"
                    && session.as_deref() == Some("S-AUTO")),
            "controls must run on the retained session: {recorded:?}"
        );
    }

    // The pin holder exits: the pin stops counting and the tab frees up.
    std::fs::remove_file(sock_dir.path().join("peer.pid")).unwrap();
    let peer_tab = {
        let browser = state.browser.as_ref().unwrap();
        browser.tab_list()[0]["tabId"].as_str().unwrap().to_string()
    };

    let switched = handle_tab_switch(&json!({ "tabId": peer_tab }), &mut state)
        .await
        .unwrap();
    assert_eq!(switched["targetId"], "T-PINNED");
    let browser = state.browser.as_ref().unwrap();
    assert_eq!(browser.pages_list()[0].session_id, "S-AUTO");
    assert_eq!(browser.active_target_id().unwrap(), "T-PINNED");
    assert_eq!(
        browser.observed_control_session_for("T-PINNED"),
        None,
        "the retained session is consumed by the promotion"
    );
    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "the retained control session must be reused: {recorded:?}"
    );
    server.abort();
}

/// `tab close` enforces the live peer pin like switch and keep, then closes
/// the released tab through the browser-level `Target.closeTarget`.
#[tokio::test]
async fn tab_close_refuses_a_live_peer_pin_then_closes_the_released_tab() {
    let sock_dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
    ]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        sock_dir.path().to_str().unwrap(),
    );
    env.remove("XDG_RUNTIME_DIR");
    env.remove("AGENT_BROWSER_NAMESPACE");
    std::fs::write(
        sock_dir.path().join("peer.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    crate::native::tab_binding::save(
        "peer",
        &crate::native::tab_binding::TabBinding {
            target_id: "T-PINNED".to_string(),
            url: "https://peer.test/".to_string(),
            pinned: true,
        },
    )
    .unwrap();

    let (url, methods, server) = recording_cdp_server("S-TAKEOVER").await;
    let mut state = DaemonState::new();
    state.session_id = "host-c".to_string();
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = BrowserManager::for_test(client, url.clone());
    let own_tab = mgr.assign_tab_id();
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: own_tab,
        label: None,
        target_id: "T-OWN".to_string(),
        session_id: "S-OWN".to_string(),
        url: "https://mine.test/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    mgr.register_observed_page(
        "T-PINNED",
        "https://peer.test/".to_string(),
        String::new(),
        "page".to_string(),
    );
    let peer_tab = mgr.tab_list()[1]["tabId"].as_str().unwrap().to_string();
    state.browser = Some(mgr);

    let locked = handle_tab_close(&json!({ "tabId": peer_tab }), &mut state)
        .await
        .unwrap_err();
    assert!(locked.starts_with("tab_locked:"), "{locked}");
    {
        let recorded = methods.lock().unwrap().clone();
        assert!(
            !recorded
                .iter()
                .any(|(method, _)| method == "Target.closeTarget"),
            "a locked tab must not be closed: {recorded:?}"
        );
    }
    assert_eq!(state.browser.as_ref().unwrap().tab_list().len(), 2);

    // The pin holder exits: the pin stops counting and the tab frees up.
    std::fs::remove_file(sock_dir.path().join("peer.pid")).unwrap();

    let closed = handle_tab_close(&json!({ "tabId": peer_tab }), &mut state)
        .await
        .unwrap();
    assert_eq!(closed["targetId"], "T-PINNED");
    assert_eq!(closed["closed"], true);
    let recorded = methods.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|(method, session)| method == "Target.closeTarget" && session.is_none()),
        "the released tab must be closed from the browser endpoint: {recorded:?}"
    );
    assert_eq!(state.browser.as_ref().unwrap().tab_list().len(), 1);
    server.abort();
}

/// Every child session the drain prepares is bounded, so one that never
/// answers and never reports a detach holds the drain (and with it every
/// queued command) for the setup bound, not the 30 s CDP timeout of each
/// command it sends.
#[tokio::test]
async fn silent_session_setup_is_bounded() {
    let cases: Vec<(&str, DrainedEvents)> = vec![
        (
            "iframe",
            DrainedEvents {
                attached_iframe_sessions: vec![("F-SILENT".to_string(), "S-SILENT".to_string())],
                ..DrainedEvents::default()
            },
        ),
        (
            "attached page",
            DrainedEvents {
                attached_page_sessions: vec![(
                    setup_test_target("T-SILENT", "page"),
                    "S-SILENT".to_string(),
                )],
                ..DrainedEvents::default()
            },
        ),
        (
            "discovered page",
            DrainedEvents {
                new_targets: vec![TargetCreatedEvent {
                    target_info: setup_test_target("T-SILENT", "page"),
                }],
                ..DrainedEvents::default()
            },
        ),
    ];

    for (name, drained) in cases {
        let (url, _) = spawn_session_setup_cdp_server("S-SILENT").await;
        let mut state = DaemonState::new();
        let client = CdpClient::connect(&url).await.unwrap();
        state.browser = Some(BrowserManager::for_test(client, url.clone()));

        // Virtual time: the clock jumps to the next timer once the
        // runtime is idle, so the bound fires without a 10 s wait.
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            AUTO_ATTACHED_SETUP_TIMEOUT * 2,
            state.apply_drained_events(drained),
        )
        .await
        .unwrap_or_else(|_| panic!("{name}: setup must give up at the setup bound"));
        let elapsed = started.elapsed();
        tokio::time::resume();

        // Without network controls a failed setup is only a warning.
        assert_eq!(result, Ok(()), "{name}");
        assert!(state.browser.is_some(), "{name}");
        assert!(
            elapsed >= AUTO_ATTACHED_SETUP_TIMEOUT,
            "{name}: gave up after {elapsed:?}"
        );
    }
}

/// The background handler drops a session that detaches while it
/// installs network controls, and resumes the ones that stay attached.
#[tokio::test]
async fn background_auto_attach_drops_sessions_detached_during_setup() {
    let (url, resumed) = spawn_session_setup_cdp_server("S-GONE").await;
    let client = CdpClient::connect(&url).await.unwrap();

    for target_type in ["iframe", "page", "service_worker"] {
        for (sid, target_id, expected) in [
            ("S-LIVE", "T-LIVE", AutoAttachedSetup::Resumed),
            ("S-GONE", "T-GONE", AutoAttachedSetup::Detached),
        ] {
            let target = setup_test_target(target_id, target_type);
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                setup_auto_attached_session(&client, sid, Some(&target), true, None, true, None),
            )
            .await
            .unwrap_or_else(|_| panic!("{target_type} {sid}: setup must not stall"));
            assert_eq!(outcome, expected, "{target_type} {sid}");
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while resumed.lock().unwrap().len() < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("each live session should be resumed");
    let resumed = resumed.lock().unwrap();
    assert!(resumed.iter().all(|sid| sid == "S-LIVE"), "{resumed:?}");
}

/// A live frame or page can throw from the injected domain filter with
/// any message, including Chrome's text for a missing session. That is a
/// failure to install the filter, not a detach, so the browser still
/// closes instead of leaving the target running without its controls.
#[tokio::test]
async fn page_thrown_detach_text_still_fails_network_controls_closed() {
    let cases: Vec<(&str, DrainedEvents)> = vec![
        (
            "iframe",
            DrainedEvents {
                attached_iframe_sessions: vec![("F-THROWS".to_string(), "S-THROWS".to_string())],
                ..DrainedEvents::default()
            },
        ),
        (
            "attached page",
            DrainedEvents {
                attached_page_sessions: vec![(
                    setup_test_target("T-THROWS", "page"),
                    "S-THROWS".to_string(),
                )],
                ..DrainedEvents::default()
            },
        ),
    ];

    for (name, drained) in cases {
        let (url, resumed) = spawn_session_setup_cdp_server("S-THROWS").await;
        let mut state = DaemonState::new();
        let client = CdpClient::connect(&url).await.unwrap();
        state.browser = Some(BrowserManager::for_test(client, url.clone()));
        *state.domain_filter.write().await = Some(DomainFilter::new("example.com"));

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            state.apply_drained_events(drained),
        )
        .await
        .unwrap_or_else(|_| panic!("{name}: setup must not stall"));

        let error = result.expect_err(name);
        assert!(
            error.starts_with("Failed to install browser network controls"),
            "{name}: {error}"
        );
        assert!(state.browser.is_none(), "{name}: the browser must close");
        assert!(
            !resumed.lock().unwrap().contains(&"S-THROWS".to_string()),
            "{name}: an uncontrolled target is not resumed"
        );
    }

    let (url, resumed) = spawn_session_setup_cdp_server("S-THROWS").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let filter = DomainFilter::new("example.com");
    for target_type in ["iframe", "page"] {
        let target = setup_test_target("T-THROWS", target_type);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            setup_auto_attached_session(
                &client,
                "S-THROWS",
                Some(&target),
                false,
                Some(&filter),
                false,
                None,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("auto-attached {target_type}: setup must not stall"));
        assert_eq!(
            outcome,
            AutoAttachedSetup::Failed,
            "auto-attached {target_type}"
        );
    }
    assert!(resumed.lock().unwrap().is_empty());
}
