use super::super::*;
use super::support::{isolated_state, tab_page, IsolatedEnv, Recorder};
use crate::native::cdp::types::{AXNode, AXValue};
use tokio::net::TcpListener;

/// `type`, `focus`, and `uncheck` are real standalone commands but were
/// never wired into `execute_subaction`, so they used to reach here and
/// fail with "Browser not launched" (masking the real problem) or a bare
/// "Unknown subaction: type". No prior test caught this:
/// `test_all_documented_actions_are_handled` only covers top-level
/// `action` values, not `find`'s nested `subaction`.
#[tokio::test]
async fn execute_subaction_rejects_undocumented_actions_before_requiring_a_browser() {
    let mut state = DaemonState::new();
    assert!(state.browser.is_none());

    for bogus in ["type", "focus", "uncheck", "drag", ""] {
        assert!(
            !FIND_ACTIONS.contains(&bogus),
            "test fixture '{bogus}' must not overlap the real accepted set"
        );
        let cmd = json!({ "subaction": bogus });
        let err = execute_subaction(&cmd, &mut state, "@e1")
            .await
            .expect_err(&format!(
                "'{bogus}' is not a find action and must be rejected"
            ));
        assert_eq!(
            err,
            format!(
                "Unknown action '{}' for find. Valid actions: {}.",
                bogus,
                FIND_ACTIONS.join(", ")
            )
        );
    }
}

/// The dispatch-level validation must reject an unsupported `find`
/// action for every find-family command, before any browser launch or
/// locator resolution. Without it, a missing element fails the locator
/// step first and masks the invalid action with "element not found"
/// (after paying for a browser launch to say it).
#[test]
fn validate_find_subaction_rejects_before_any_browser_work() {
    for command in FIND_SUBACTION_COMMANDS {
        let err = validate_find_subaction(command, &json!({ "subaction": "type" }))
            .expect_err(&format!("'{command}' must validate its find action"));
        assert_eq!(
            err,
            format!(
                "Unknown action 'type' for find. Valid actions: {}.",
                FIND_ACTIONS.join(", ")
            )
        );
    }

    // The default subaction and every accepted action pass.
    assert!(validate_find_subaction("getbyrole", &json!({})).is_ok());
    for accepted in FIND_ACTIONS {
        assert!(validate_find_subaction("getbytext", &json!({ "subaction": accepted })).is_ok());
    }

    // Commands outside the find family carry no subaction contract.
    assert!(validate_find_subaction("click", &json!({ "subaction": "type" })).is_ok());
}

/// Every entry in `FIND_ACTIONS` must actually dispatch in
/// `execute_subaction`'s match, not just pass the guard; this is the
/// real lock the guard alone can't provide, since the guard and the
/// match arms are two separate lists that Rust can't check against each
/// other at compile time.
#[tokio::test]
#[ignore]
async fn e2e_execute_subaction_dispatches_every_find_action() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert!(resp.get("success").and_then(|v| v.as_bool()) == Some(true));

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": "data:text/html,<input id='i' role='textbox' value='x'><button>Go</button><input type='checkbox' role='checkbox'>"
        }),
        &mut state,
    )
    .await;
    assert!(resp.get("success").and_then(|v| v.as_bool()) == Some(true));

    for action in FIND_ACTIONS {
        let mut cmd = json!({
            "id": "3",
            "action": "getbyrole",
            "role": match *action {
                "fill" => "textbox",
                "check" => "checkbox",
                _ => "button",
            },
            "subaction": action,
        });
        if *action == "fill" {
            cmd["value"] = json!("y");
        }
        let resp = execute_command(&cmd, &mut state).await;
        // success == true is the only assertion that proves the action
        // reached a real handler AND that handler worked: a guard-only
        // check ("not Unknown action") stays green when an entry added
        // to FIND_ACTIONS falls through to the internal-error fallback.
        let error = resp.get("error").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            resp.get("success").and_then(|v| v.as_bool()) == Some(true),
            "action '{action}' must dispatch to a working handler: {error}"
        );
    }

    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

fn ax_value(value: &str) -> AXValue {
    AXValue {
        value_type: "string".to_string(),
        value: Some(Value::String(value.to_string())),
    }
}

fn ax_node(role: &str, name: &str, backend_node_id: Option<i64>, ignored: bool) -> AXNode {
    AXNode {
        node_id: format!("node-{}", name),
        role: Some(ax_value(role)),
        name: Some(ax_value(name)),
        value: None,
        description: None,
        properties: None,
        child_ids: None,
        backend_d_o_m_node_id: backend_node_id,
        ignored: Some(ignored),
    }
}

/// Chrome prunes role="none"/"presentation" elements from the AX tree
/// (divs, uls, imgs vanish; tables survive only as ignored nodes), so
/// these queries must resolve through the DOM-attribute fallback, not
/// `find_ax_node_by_role`. Regression test for the review finding on
/// #1552: the AX rewrite broke `find role none` / `find role
/// presentation`, which the old CSS path matched.
#[tokio::test]
#[ignore]
async fn e2e_presentational_roles_resolve_through_dom_fallback() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert!(resp.get("success").and_then(|v| v.as_bool()) == Some(true));

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": "data:text/html,<div role='none'>alpha</div><div role='presentation'>beta</div><h2>gamma</h2>"
        }),
        &mut state,
    )
    .await;
    assert!(resp.get("success").and_then(|v| v.as_bool()) == Some(true));

    for (role, expected) in [
        ("none", "alpha"),
        ("presentation", "beta"),
        ("heading", "gamma"),
    ] {
        let resp = execute_command(
            &json!({ "id": "3", "action": "getbyrole", "role": role, "subaction": "text" }),
            &mut state,
        )
        .await;
        assert!(
            resp.get("success").and_then(|v| v.as_bool()) == Some(true),
            "find role {role} text must succeed: {resp}"
        );
        let text = resp
            .get("data")
            .and_then(|d| d.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("");
        assert_eq!(text, expected, "find role {role} text");
    }

    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

// Only a lookup the browser rejects as invalid syntax ends a wait at once.
// The state predicate is caught on its own and counted as a miss, so an
// element that is briefly unreadable keeps the wait polling (#2405).
#[test]
fn test_wait_selector_probe_fails_fast_only_on_an_invalid_lookup() {
    use super::super::{selector_probe_expression, INVALID_SELECTOR_KEY};

    let probe = selector_probe_expression("@invalid[", "visible");
    assert!(probe.contains("let waitElement;"), "{probe}");
    assert!(
        probe.contains("call(document, 'querySelector', \"@invalid[\")"),
        "{probe}"
    );
    // The predicate binds its own `el` from the probe's local, so the
    // looked-up element is never shadowed by a self-referencing binding.
    assert!(probe.contains("const el = waitElement;"), "{probe}");
    // Chrome and Firefox report a bad CSS or XPath lookup under these names.
    assert!(probe.contains("e.name === 'SyntaxError'"), "{probe}");
    assert!(
        probe.contains("e.name === 'InvalidExpressionError'"),
        "{probe}"
    );
    assert_eq!(probe.matches(INVALID_SELECTOR_KEY).count(), 1, "{probe}");

    // The lookup is caught before the predicate runs, and the predicate's
    // own catch reports a miss instead of an invalid selector.
    let (lookup, predicate) = probe
        .split_once(INVALID_SELECTOR_KEY)
        .map(|(before, after)| (before.to_string(), after.to_string()))
        .expect("a lookup catch");
    assert!(lookup.contains("let waitElement;"), "{probe}");
    assert!(!lookup.contains("getBoundingClientRect"), "{probe}");
    assert!(predicate.contains("{ matched: false }"), "{probe}");

    // XPath lookups get the same split, so a predicate throw cannot pass as
    // a bad expression.
    let xpath = selector_probe_expression("xpath=//a[", "hidden");
    assert!(xpath.contains("call(document, 'evaluate'"), "{xpath}");
    assert!(xpath.contains("InvalidExpressionError"), "{xpath}");
    assert!(xpath.contains("{ matched: false }"), "{xpath}");
}

// A poll that lost its frame or session is retried; anything else fails.
#[test]
fn test_wait_transient_errors_cover_a_frame_between_contexts() {
    use super::super::is_transient_wait_error;

    assert!(is_transient_wait_error(
        "Could not resolve the selected frame's execution context"
    ));
    assert!(is_transient_wait_error(
        "CDP error (Runtime.evaluate): Execution context was destroyed."
    ));
    assert!(is_transient_wait_error(
        "CDP error (Runtime.evaluate): Session with given id not found"
    ));
    assert!(is_transient_wait_error(
        "CDP error (Runtime.evaluate): No frame for given id found"
    ));
    assert!(!is_transient_wait_error(
        "CDP error (Runtime.evaluate): Cannot read properties of null"
    ));
}

#[test]
fn test_wait_guarded_match_expression_treats_throws_as_misses() {
    use super::super::guarded_match_expression;

    let expression = guarded_match_expression("!!(window.appReady)");
    assert!(
        expression.contains("!!(!!(window.appReady))"),
        "{expression}"
    );
    assert!(expression.contains("matched: false"), "{expression}");
}

#[test]
fn test_wait_element_state_expression_covers_each_state() {
    use super::super::element_state_expression;

    assert_eq!(element_state_expression("el", "attached"), "!!(el)");
    assert_eq!(element_state_expression("el", "detached"), "!(el)");

    let hidden = element_state_expression("el", "hidden");
    assert!(hidden.contains("if (!el) return true;"), "{hidden}");
    assert!(hidden.contains("parseFloat(s.opacity) === 0"), "{hidden}");

    let visible = element_state_expression("el", "visible");
    assert!(visible.contains("if (!el) return false;"), "{visible}");
    assert!(visible.contains("getBoundingClientRect"), "{visible}");
}

// Ref state polls run against the resolved element, so the state applies to
// the ref rather than to a selector string parsed as CSS (#2405).
#[test]
fn test_wait_ref_state_function_binds_the_resolved_element() {
    use super::super::ref_state_function;

    assert_eq!(
        ref_state_function("attached"),
        "function() { return true; }"
    );
    assert_eq!(
        ref_state_function("detached"),
        "function() { return false; }"
    );
    for state in ["visible", "hidden"] {
        let function = ref_state_function(state);
        assert!(function.starts_with("function() { return "), "{function}");
        assert!(function.contains("const el = this;"), "{function}");
    }
}

#[test]
fn test_wait_ref_gone_errors_match_a_removed_element() {
    use super::super::ref_is_gone;

    assert!(ref_is_gone("Element not found: @e1"));
    assert!(ref_is_gone(
        "Ref @e1 is from a document that is no longer loaded (the page navigated or the frame was removed). Take a new snapshot and use a fresh ref."
    ));
    assert!(ref_is_gone("Frame f1 not found in active tab"));
    assert!(ref_is_gone(
        "Could not locate element with role=button name=Outer"
    ));
    assert!(ref_is_gone(
        "Stale ref for role=button name=Outer cannot be recovered: the snapshot had several matching elements. Run snapshot again and use a fresh ref."
    ));
    // An unknown ref is a typo, not a detached element: it must fail fast.
    assert!(!ref_is_gone("Unknown ref: e9"));
    // A session that detached took the frame, and with it the element.
    assert!(ref_is_gone(
        "CDP error (Runtime.callFunctionOn): Target closed: CDP session S-FRAME detached"
    ));
    assert!(ref_is_gone(
        "CDP error (Runtime.evaluate): Session with given id not found"
    ));
}

/// A frame that moves between the page's process and its own out-of-process
/// target mid-wait keeps its logical frame id, so the wait re-resolves the
/// session and context hosting it instead of failing on the old session
/// (#2842).
#[tokio::test]
async fn test_wait_scope_rebinds_a_frame_that_moves_between_processes() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://{}/devtools/browser/test",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let session = command["sessionId"].as_str().unwrap_or_default();
            let frame_tree = match session {
                "top" => json!({
                    "frame": { "id": "top", "url": "https://top.test/" },
                    "childFrames": [{
                        "frame": { "id": "f1", "parentId": "top", "url": "https://frame.test/" }
                    }]
                }),
                "oopif-sid" => json!({
                    "frame": { "id": "f1", "url": "https://frame.test/live" }
                }),
                _ => json!({}),
            };
            let reply = json!({ "id": command["id"], "result": { "frameTree": frame_tree } });
            ws.send(Message::Text(reply.to_string())).await.unwrap();
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));
    state
        .iframe_sessions
        .insert("f1".to_string(), "oopif-sid".to_string());

    let mut scope = super::super::WaitScope::resolve(&state, "top", Some("f1"))
        .await
        .expect("the selected frame resolves");
    let frame_scope = |scope: &super::super::WaitScope| match scope {
        super::super::WaitScope::Frame {
            top_session_id,
            frame_id,
            host_session_id,
            dedicated,
            context_id,
        } => (
            top_session_id.clone(),
            frame_id.clone(),
            host_session_id.clone(),
            *dedicated,
            *context_id,
        ),
        super::super::WaitScope::Page { .. } => panic!("a frame selection must be a frame scope"),
    };
    assert_eq!(
        frame_scope(&scope),
        (
            "top".to_string(),
            "f1".to_string(),
            "oopif-sid".to_string(),
            true,
            None
        )
    );

    // A navigation moves the frame into the page's process: the same wait
    // re-resolves to the page session and the frame's own context.
    state.iframe_sessions.clear();
    state
        .frame_contexts
        .insert(("top".to_string(), "f1".to_string()), 42);
    assert!(
        scope.rebind(&mut state).await,
        "the frame is still attached"
    );
    assert_eq!(
        frame_scope(&scope),
        (
            "top".to_string(),
            "f1".to_string(),
            "top".to_string(),
            false,
            Some(42)
        )
    );

    // And back to its own out-of-process target, where the frame is the
    // session's top document and carries no context id.
    state
        .iframe_sessions
        .insert("f1".to_string(), "oopif-sid".to_string());
    assert!(scope.rebind(&mut state).await);
    assert_eq!(
        frame_scope(&scope),
        (
            "top".to_string(),
            "f1".to_string(),
            "oopif-sid".to_string(),
            true,
            None
        )
    );

    server.abort();
}

/// A frame that left the page cannot be re-bound, so the wait keeps polling
/// to its deadline instead of erroring on the frame it started with.
#[tokio::test]
async fn test_wait_scope_rebind_reports_a_frame_that_left_the_page() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://{}/devtools/browser/test",
        listener.local_addr().unwrap()
    );
    // The page frame tree lists the frame while it is attached, then stops.
    let trees = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
        vec![
            json!({
                "frame": { "id": "top", "url": "https://top.test/" },
                "childFrames": [{
                    "frame": { "id": "f1", "parentId": "top", "url": "https://frame.test/" }
                }]
            }),
            json!({ "frame": { "id": "top", "url": "https://top.test/" } }),
        ],
    )));
    let served = trees.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let session = command["sessionId"].as_str().unwrap_or_default();
            let frame_tree = if session == "oopif-sid" {
                json!({ "frame": { "id": "f1", "url": "https://frame.test/" } })
            } else {
                let mut trees = served.lock().unwrap();
                if trees.len() > 1 {
                    trees.pop_front().unwrap()
                } else {
                    trees.front().cloned().unwrap_or_default()
                }
            };
            let reply = json!({ "id": command["id"], "result": { "frameTree": frame_tree } });
            ws.send(Message::Text(reply.to_string())).await.unwrap();
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));
    state
        .iframe_sessions
        .insert("f1".to_string(), "oopif-sid".to_string());
    let mut scope = super::super::WaitScope::resolve(&state, "top", Some("f1"))
        .await
        .expect("the oopif resolves from the page frame tree");

    state.iframe_sessions.clear();
    assert!(!scope.rebind(&mut state).await);

    server.abort();
}

/// Serves the CDP traffic one `find` click needs and records every command.
/// `mousePressed` is answered with a dialog event instead of a reply, the
/// way a page whose click handler opens a confirm() behaves.
async fn semantic_locator_dialog_state() -> (IsolatedEnv, DaemonState, Recorder) {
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
            let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let method = cmd["method"].as_str().unwrap_or("").to_string();
            let session = cmd["sessionId"].as_str().unwrap_or("").to_string();
            recorded_task.lock().unwrap().push((
                method.clone(),
                session.clone(),
                cmd["params"]["type"].as_str().unwrap_or("").to_string(),
            ));
            let function = cmd["params"]["functionDeclaration"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let reply = match method.as_str() {
                "Page.getFrameTree" => Some(json!({
                    "id": id,
                    "result": { "frameTree": { "frame": { "id": "FRAME-ROOT", "loaderId": "LOADER-1" } } },
                })),
                "Runtime.evaluate" => Some(json!({
                    "id": id,
                    "result": { "result": { "type": "object", "objectId": "OBJ-LOCATED" } },
                })),
                "DOM.describeNode" => Some(json!({
                    "id": id,
                    "result": { "node": { "backendNodeId": 42, "frameId": "FRAME-ROOT", "localName": "button" } },
                })),
                "DOM.resolveNode" => Some(json!({
                    "id": id,
                    "result": { "object": { "type": "object", "objectId": "OBJ-PRESSED" } },
                })),
                "Runtime.callFunctionOn" if function.contains("isConnected") => Some(json!({
                    "id": id,
                    "result": { "result": { "type": "object", "value": {
                        "connected": true, "x": 10, "y": 10, "reason": null
                    } } },
                })),
                "Runtime.callFunctionOn" => Some(json!({
                    "id": id,
                    "result": { "result": { "type": "boolean", "value": false } },
                })),
                "DOM.getContentQuads" => Some(json!({
                    "id": id,
                    "result": { "quads": [[0, 0, 20, 0, 20, 20, 0, 20]] },
                })),
                "Page.getLayoutMetrics" => Some(json!({
                    "id": id,
                    "result": { "visualViewport": { "pageX": 0, "pageY": 0 } },
                })),
                "DOM.getNodeForLocation" => Some(json!({
                    "id": id,
                    "result": { "frameId": "FRAME-ROOT", "backendNodeId": 42 },
                })),
                "Input.dispatchMouseEvent"
                    if cmd["params"]["type"].as_str() == Some("mousePressed") =>
                {
                    let _ = tx
                        .send(Message::Text(
                            json!({
                                "method": "Page.javascriptDialogOpening",
                                "params": {
                                    "url": "https://page.test/",
                                    "type": "confirm",
                                    "message": "Sure?",
                                    "hasBrowserHandler": false,
                                    "defaultPrompt": "",
                                },
                                "sessionId": session,
                            })
                            .to_string(),
                        ))
                        .await;
                    None
                }
                _ => Some(json!({ "id": id, "result": {} })),
            };
            if let Some(reply) = reply {
                let _ = tx.send(Message::Text(reply.to_string())).await;
            }
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    browser.add_page(tab_page(1, "TAB"));
    let (isolated, mut state) = isolated_state();
    state.engine = "chrome".into();
    state.policy = None;
    state.confirm_actions = None;
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);
    (isolated, state, recorded)
}

#[tokio::test]
async fn campaign_semantic_locator_releases_its_object_before_the_subaction_runs() {
    let (_isolated, mut state, recorded) = semantic_locator_dialog_state().await;
    let result = run_semantic_locator_subaction(
        &json!({ "action": "getbytext", "text": "Save", "subaction": "click" }),
        &mut state,
        "(root) => root.firstElementChild",
        "No element found by text 'Save'".to_string(),
    )
    .await
    .expect("the click must come back once the dialog opens");
    assert_eq!(result["dialogOpened"], true, "{result}");

    let commands = recorded.lock().unwrap().clone();
    let names: Vec<&str> = commands
        .iter()
        .map(|(method, _, _)| method.as_str())
        .collect();
    let release = names
        .iter()
        .rposition(|method| *method == "Runtime.releaseObject")
        .expect("the locator object must be released");
    assert_eq!(
        names[release - 1],
        "DOM.describeNode",
        "the object must be released right after its node id is read: {names:?}"
    );
    let press = names
        .iter()
        .position(|method| *method == "Input.dispatchMouseEvent")
        .expect("the subaction must press");
    assert!(
        release < press,
        "the locator object must be released before the subaction runs: {names:?}"
    );
    assert_eq!(
        names[press..]
            .iter()
            .filter(|method| **method == "Runtime.releaseObject")
            .count(),
        0,
        "no Runtime call may follow the dialog: {names:?}"
    );
}

#[test]
fn role_locator_reads_dom_through_prototype_accessors() {
    let js = build_presentational_role_locator_js("dialog", Some("Filters"), false, None);
    assert!(js.contains(crate::native::dom_walk::DOM_ACCESS_JS));
    assert!(!js.contains("el.getAttribute("));
    assert!(!js.contains("root.getElementById("));
    assert!(!js.contains("el.textContent"));
}

#[test]
fn ax_role_normalization_and_presentational_roles() {
    assert_eq!(normalize_ax_role("RootWebArea"), "document");
    assert_eq!(normalize_ax_role("document"), "document");

    for (role, expected) in [
        ("none", true),
        ("presentation", true),
        ("None", true),
        ("PRESENTATION", true),
        ("heading", false),
        ("generic", false),
    ] {
        assert_eq!(is_presentational_role(role), expected, "{role}");
    }
}

#[test]
fn find_ax_node_by_role_matching_cases() {
    let implicit = vec![
        ax_node("RootWebArea", "Fixture", Some(1), false),
        ax_node("link", "Services", Some(42), false),
        ax_node("heading", "SKILLS", Some(43), false),
        ax_node("image", "Logo", Some(51), false),
        ax_node("button", "Save   changes", Some(52), false),
        ax_node("button", "Submit form", Some(7), false),
    ];

    for (role, name, exact, expected_id, expected_name) in [
        ("link", Some("Services"), true, 42, "Services"),
        ("heading", None, false, 43, "SKILLS"),
        ("Heading", None, false, 43, "SKILLS"),
        ("heading", Some("Skills"), false, 43, "SKILLS"),
        ("heading", Some("kill"), false, 43, "SKILLS"),
        ("heading", Some("SKILLS"), true, 43, "SKILLS"),
        ("img", Some("Logo"), false, 51, "Logo"),
        ("image", Some("Logo"), false, 51, "Logo"),
        ("button", Some("Save changes"), true, 52, "Save   changes"),
        ("button", Some("save  changes"), false, 52, "Save   changes"),
        ("button", Some("submit"), false, 7, "Submit form"),
    ] {
        let (backend_id, actual_name) = find_ax_node_by_role(&implicit, role, name, exact, None)
            .unwrap_or_else(|e| {
                panic!("expected match for ({role:?}, {name:?}, exact={exact}): {e}")
            });
        assert_eq!(
            (backend_id, actual_name.as_str()),
            (expected_id, expected_name)
        );
    }

    let case_err =
        find_ax_node_by_role(&implicit, "heading", Some("Skills"), true, None).unwrap_err();
    assert!(case_err.contains("Names seen: \"SKILLS\""), "{case_err}");
    let sub_err =
        find_ax_node_by_role(&implicit, "button", Some("Submit"), true, None).unwrap_err();
    assert!(sub_err.contains("Names seen: \"Submit form\""), "{sub_err}");

    let unactionable = vec![
        ax_node("link", "Services", Some(1), true),
        ax_node("link", "Services", None, false),
    ];
    let missing_err =
        find_ax_node_by_role(&unactionable, "link", Some("Services"), true, None).unwrap_err();
    assert!(missing_err.contains("no live DOM element"), "{missing_err}");

    let later_actionable = vec![
        ax_node("link", "Services", None, false),
        ax_node("link", "Services", Some(42), false),
    ];
    assert_eq!(
        find_ax_node_by_role(&later_actionable, "link", Some("Services"), true, None).unwrap(),
        (42, "Services".to_string())
    );

    let duplicates = vec![
        ax_node("button", "Delete", Some(41), false),
        ax_node("button", "Delete", Some(42), false),
        ax_node("button", "Delete", Some(43), false),
    ];
    assert_eq!(
        find_ax_node_by_role(&duplicates, "button", Some("Delete"), true, Some(1))
            .unwrap()
            .0,
        42
    );
    assert_eq!(
        find_ax_node_by_role(&duplicates, "button", Some("Delete"), true, Some(-1))
            .unwrap()
            .0,
        43
    );
    assert_eq!(
        find_ax_node_by_role(&duplicates, "button", Some("Delete"), true, None)
            .unwrap()
            .0,
        41
    );
    let oob_err =
        find_ax_node_by_role(&duplicates, "button", Some("Delete"), true, Some(3)).unwrap_err();
    assert!(oob_err.contains("No element at index 3"), "{oob_err}");
}

#[test]
fn find_ax_node_by_role_error_diagnostics() {
    let distinct = vec![
        ax_node("heading", "Skills", Some(43), false),
        ax_node("heading", "Experience", Some(44), false),
    ];
    let err = find_ax_node_by_role(&distinct, "heading", Some("Nope"), false, None).unwrap_err();
    assert!(err.contains("2 elements have role \"heading\""));
    assert!(err.contains("Nope"));
    assert!(err.contains("\"Skills\""));
    assert!(err.contains("\"Experience\""));

    let repeated = vec![
        ax_node("heading", "Skills", Some(43), false),
        ax_node("heading", "Skills", Some(44), false),
        ax_node("heading", "Skills", Some(45), false),
    ];
    let err = find_ax_node_by_role(&repeated, "heading", Some("Nope"), false, None).unwrap_err();
    assert!(err.contains("3 elements have role \"heading\""), "{err}");
    assert_eq!(err.matches("\"Skills\"").count(), 1, "{err}");

    let no_role = vec![ax_node("button", "Submit", Some(7), false)];
    let err = find_ax_node_by_role(&no_role, "heading", Some("Nope"), false, None).unwrap_err();
    assert!(err.contains("getByRole('heading'"));
    assert!(err.contains("Nope"));
}

#[test]
fn wait_selector_expression_handles_css_xpath_and_text() {
    let xpath = selector_state_expression("xpath=//a[@href]", "attached");
    assert!(xpath.contains("call(document, 'evaluate'"), "{xpath}");
    assert!(xpath.contains("//a[@href]"), "{xpath}");
    assert!(!xpath.contains("querySelector"), "{xpath}");

    let text = selector_state_expression("text=Sign in", "visible");
    assert!(text.contains("const needle = \"Sign in\""), "{text}");
    assert!(text.contains(".includes(needle)"), "{text}");
    assert!(!text.contains("querySelector(\"text="), "{text}");
    assert!(selector_state_expression("text=Sign in", "detached").starts_with("!("));

    let css = selector_state_expression("#ready", "attached");
    assert!(
        css.contains("call(document, 'querySelector', \"#ready\")"),
        "{css}"
    );

    for state in ["attached", "detached", "hidden", "visible"] {
        let blank = selector_state_expression("text=   ", state);
        assert!(
            !blank.contains("querySelector(\"text="),
            "blank text= must not fall through to CSS in {state}: {blank}"
        );
    }
    assert_eq!(selector_state_expression("text=", "attached"), "!!(null)");
}

#[test]
fn semantic_locator_codegen_invariants() {
    let text_body = semantic_locator_body("text", "Save", false);
    let children_pos = text_body.find("stack.push(children[i])").unwrap();
    let shadow_pos = text_body
        .find("stack.push(get(node, 'shadowRoot'))")
        .unwrap();
    assert!(
        children_pos < shadow_pos,
        "shadow root must be popped before light children"
    );

    for strategy in ["text", "label", "placeholder", "alttext", "title", "testid"] {
        let body = semantic_locator_body(strategy, "x", false);
        assert!(!body.contains("data-agent-browser-located"), "{strategy}");
        assert!(!body.contains("setAttribute"), "{strategy}");
    }

    let label_body = semantic_locator_body("label", "Name", false);
    assert!(label_body.contains("call(el, 'getRootNode') || get(el, 'ownerDocument')"));
    assert!(label_body.contains("call(own, 'getElementById'"));
    assert!(!label_body.contains("root.getElementById"));

    let escaped = semantic_locator_body("testid", "a\"b</script>", false);
    assert!(escaped.contains(r#""a\"b</script>""#), "{escaped}");
    assert!(!escaped.contains("=== a\"b"));
}
