use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::{binding_test_env, launch_binding_host};
use super::attach_pinned_session;

#[tokio::test]
#[ignore]
async fn e2e_tabs() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<h1>Tab 1</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Tab list should show 1 tab with tabId 1
    let resp = execute_command(&json!({ "id": "3", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0]["active"], true);
    assert_eq!(tabs[0]["tabId"], "t1", "First tab should have tabId t1");

    // Open new tab
    let resp = execute_command(
        &json!({ "id": "4", "action": "tab_new", "url": "data:text/html,<h1>Tab 2</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["tabId"],
        "t2",
        "New tab should have tabId t2"
    );
    assert_eq!(get_data(&resp)["total"], 2);

    // Tab list should show 2 tabs with distinct, incrementing tabIds
    let resp = execute_command(&json!({ "id": "5", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[1]["active"], true);
    assert_eq!(tabs[0]["tabId"], "t1", "First tab should keep tabId t1");
    assert_eq!(tabs[1]["tabId"], "t2", "Second tab should have tabId t2");

    // Switch to first tab
    let resp = execute_command(
        &json!({ "id": "6", "action": "tab_switch", "tabId": "t1" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "7", "action": "evaluate", "script": "document.querySelector('h1').textContent" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], "Tab 1");

    // Close second tab
    let resp = execute_command(
        &json!({ "id": "8", "action": "tab_close", "tabId": "t2" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Should have 1 tab left
    let resp = execute_command(&json!({ "id": "9", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 1);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// A live tab keeps its timers running behind another tab, and goes back to
/// the browser's throttling when asked.
#[tokio::test]
#[ignore]
async fn e2e_tab_keep_live() {
    let mut state = DaemonState::new();
    let ticker = "data:text/html,<script>var ticks=0;setInterval(()=>ticks++,100)</script>";
    let mut run = async |action: &str, mut cmd: Value| {
        cmd["id"] = json!(action);
        cmd["action"] = json!(action);
        let resp = execute_command(&cmd, &mut state).await;
        assert_success(&resp);
        resp
    };
    run("launch", json!({ "headless": true })).await;
    run("navigate", json!({ "url": ticker })).await;

    let resp = run("tab_keep", json!({ "keep": "live" })).await;
    assert_eq!(get_data(&resp)["tabId"], "t1");
    run("evaluate", json!({ "script": "ticks = 0" })).await;
    run("tab_new", json!({})).await;
    let resp = run("tab_list", json!({})).await;
    assert_eq!(get_data(&resp)["tabs"][0]["keep"], "live");
    assert_eq!(get_data(&resp)["tabs"][1]["keep"], "throttled");
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    run("tab_switch", json!({ "tabId": "t1" })).await;
    let resp = run("evaluate", json!({ "script": "ticks" })).await;
    let ticks = get_data(&resp)["result"].as_f64().unwrap_or_default();
    assert!(
        ticks >= 20.0,
        "a live tab ticks about 30 times in 3s, got {ticks}"
    );

    run("tab_keep", json!({ "keep": "throttled" })).await;
    let resp = run("tab_list", json!({})).await;
    assert_eq!(get_data(&resp)["tabs"][0]["keep"], "throttled");
    run("close", json!({})).await;
}

/// A page that records the longest gap between two 100 ms ticks.
const GAP_PAGE: &str = "data:text/html,<script>var ticks=0,gap=0,last=performance.now();setInterval(()=>{var n=performance.now();gap=Math.max(gap,n-last);last=n;ticks++},100)</script>";

/// The active tab cannot be frozen. A frozen tab stops, and the daemon
/// unfreezes it when closing a popup makes it the active tab while Chrome
/// shows the opener.
#[tokio::test]
#[ignore]
async fn e2e_tab_keep_frozen() {
    let mut state = DaemonState::new();
    let mut run = async |action: &str, mut cmd: Value| {
        cmd["id"] = json!(action);
        cmd["action"] = json!(action);
        execute_command(&cmd, &mut state).await
    };
    let ok = |resp: Value| {
        assert_success(&resp);
        resp
    };
    ok(run("launch", json!({ "headless": true })).await);
    ok(run("navigate", json!({ "url": "data:text/html,<p>opener</p>" })).await);
    ok(run("tab_new", json!({ "url": GAP_PAGE })).await);
    let resp = run("tab_keep", json!({ "keep": "frozen" })).await;
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(error.contains("Cannot freeze the active tab"), "{resp}");

    ok(run("tab_switch", json!({ "tabId": "t1" })).await);
    ok(run(
        "evaluate",
        json!({ "script": "window.open('about:blank'), 0" }),
    )
    .await);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    ok(run("tab_keep", json!({ "keep": "frozen", "tabId": "t2" })).await);
    let resp = ok(run("tab_list", json!({})).await);
    assert_eq!(get_data(&resp)["tabs"][1]["keep"], "frozen");
    assert_eq!(get_data(&resp)["tabs"][2]["active"], true, "{resp}");

    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    ok(run("tab_close", json!({})).await);
    let script = "new Promise(r => setTimeout(() => r([gap, document.visibilityState]), 50))";
    let resp = ok(run("evaluate", json!({ "script": script })).await);
    let result = &get_data(&resp)["result"];
    assert!(result[0].as_f64().unwrap_or_default() >= 2000.0, "{resp}");
    assert_eq!(result[1], "hidden", "Chrome should still show the opener");
    let resp = ok(run("tab_list", json!({})).await);
    assert_eq!(get_data(&resp)["tabs"][1]["keep"], "throttled");
    ok(run("close", json!({})).await);
}

/// A session attached to a running browser unfreezes the tabs it froze when
/// it closes, because a frozen page stays frozen after the session disconnects.
#[tokio::test]
#[ignore]
async fn e2e_tab_keep_frozen_ends_with_an_attached_session() {
    let (guard, _dir) = binding_test_env();
    let (mut host, ws_url) = launch_binding_host(&guard).await;
    let mut session = attach_pinned_session(&guard, "e2e-keep-frozen", &ws_url, GAP_PAGE).await;
    let mut run = async |action: &str, mut cmd: Value| {
        cmd["id"] = json!(action);
        cmd["action"] = json!(action);
        let resp = execute_command(&cmd, &mut session).await;
        assert_success(&resp);
        resp
    };
    let resp = run("tab_list", json!({})).await;
    let tabs = get_data(&resp)["tabs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let ticker = tabs
        .iter()
        .find(|tab| tab["active"] == true)
        .expect("an active tab");
    let ticker = ticker["targetId"].as_str().unwrap_or_default().to_string();
    run("tab_new", json!({})).await;
    run("tab_keep", json!({ "keep": "frozen", "tabId": ticker })).await;
    run("close", json!({})).await;

    assert_success(&execute_command(&json!({ "id": "1", "action": "tab_list" }), &mut host).await);
    let browser = host.browser.as_ref().expect("host browser");
    let pages = browser.pages_list();
    let page = pages
        .iter()
        .find(|page| page.target_id == ticker)
        .expect("the tab left behind");
    let mut ticks = Vec::new();
    for _ in 0..2 {
        let params = json!({ "expression": "ticks", "returnByValue": true });
        let result =
            browser
                .client
                .send_command("Runtime.evaluate", Some(params), Some(&page.session_id));
        ticks.push(result.await.expect("the tab should answer")["result"]["value"].as_f64());
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    }
    assert!(
        ticks[1] > ticks[0],
        "the tab should tick again after the session closed: {ticks:?}"
    );
    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut host).await);
}

#[tokio::test]
#[ignore]
async fn e2e_tab_ids_not_reused() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // First tab gets tabId 1
    let resp = execute_command(&json!({ "id": "2", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();
    assert_eq!(tabs[0]["tabId"], "t1");

    // Open tab 2 and tab 3
    let resp = execute_command(
        &json!({ "id": "3", "action": "tab_new", "url": "data:text/html,<h1>Tab 2</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["tabId"], "t2");

    let resp = execute_command(
        &json!({ "id": "4", "action": "tab_new", "url": "data:text/html,<h1>Tab 3</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["tabId"], "t3");

    // Close tab 2
    let resp = execute_command(
        &json!({ "id": "5", "action": "tab_close", "tabId": "t2" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Open a new tab — should get tabId 4, NOT 2
    let resp = execute_command(
        &json!({ "id": "6", "action": "tab_new", "url": "data:text/html,<h1>Tab 4</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["tabId"],
        "t4",
        "Tab IDs must not be reused after closing"
    );

    // Verify final state: tabs t1, t3, t4
    let resp = execute_command(&json!({ "id": "7", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 3);
    let ids: Vec<String> = tabs
        .iter()
        .map(|t| t["tabId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec!["t1", "t3", "t4"]);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// `tab_close` with an explicit `tabId` must close that tab regardless of
/// whether it's active, and leave the remaining tab active without leaking
/// per-tab state (refs, iframe sessions, frame id) from the closed tab.
#[tokio::test]
#[ignore]
async fn e2e_tab_close_with_tab_id_closes_active_tab() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<title>A</title>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "tab_new", "url": "data:text/html,<title>B</title>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "4", "action": "tab_close", "tabId": "t2" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(&json!({ "id": "5", "action": "title" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["title"], "A");
    assert!(state.ref_map.get("e1").is_none());
    assert!(state.iframe_sessions.is_empty());
    assert!(state.active_frame_id.is_none());

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Tabs can be opened with a user-assigned label and then addressed by that
/// label anywhere a `t<N>` id is accepted (switch, close, and JSON `tabId`
/// on `tab_switch` / `tab_close`). Labels are the agent-friendly way to
/// write multi-tab workflows without memorizing ids.
#[tokio::test]
#[ignore]
async fn e2e_tab_new_with_label_can_be_switched_and_closed() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<title>Home</title>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    for (index, label) in ["t1", "T1", "t0", "T0", "t01", "T01", "T4294967296"]
        .iter()
        .enumerate()
    {
        let resp = execute_command(
            &json!({
                "id": format!("reserved-{index}"),
                "action": "tab_new",
                "url": "about:blank",
                "label": label,
            }),
            &mut state,
        )
        .await;
        assert_eq!(
            resp.get("success").and_then(Value::as_bool),
            Some(false),
            "reserved label `{label}` should be rejected: {}",
            serde_json::to_string_pretty(&resp).unwrap_or_default()
        );
        assert!(
            resp.get("error")
                .and_then(Value::as_str)
                .is_some_and(|error| error.contains("reserved for tab IDs")),
            "reserved label `{label}` should report the reserved-ID error: {}",
            serde_json::to_string_pretty(&resp).unwrap_or_default()
        );

        let resp = execute_command(
            &json!({ "id": format!("reserved-list-{index}"), "action": "tab_list" }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert_eq!(get_data(&resp)["tabs"].as_array().unwrap().len(), 1);
    }

    // Open a labeled tab and verify the response echoes the label and a
    // `t<N>` style tabId.
    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "tab_new",
            "url": "data:text/html,<title>Docs</title>",
            "label": "docs",
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["tabId"], "t2");
    assert_eq!(get_data(&resp)["label"], "docs");

    // tab_list exposes the label alongside the id.
    let resp = execute_command(&json!({ "id": "4", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();
    let docs = tabs
        .iter()
        .find(|t| t["tabId"] == "t2")
        .expect("docs tab should be present");
    assert_eq!(docs["label"], "docs");

    // tab_switch accepts the label.
    let resp = execute_command(
        &json!({ "id": "5", "action": "tab_switch", "tabId": "t1" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.browser.as_ref().unwrap().active_tab_id(), Some(1));

    let resp = execute_command(
        &json!({ "id": "6", "action": "tab_switch", "tabId": "docs" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.browser.as_ref().unwrap().active_tab_id(), Some(2));

    // Once switched, the active tab is the labeled one and normal commands
    // work against it.
    let resp = execute_command(&json!({ "id": "7", "action": "title" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["title"], "Docs");

    // tab_close accepts the label.
    let resp = execute_command(
        &json!({ "id": "8", "action": "tab_close", "tabId": "docs" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["label"], "docs");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_rejected_tab_label_preserves_refs_and_frame() {
    let mut state = DaemonState::new();
    for command in [
        json!({ "action": "launch", "headless": true }),
        json!({ "action": "navigate", "url": "data:text/html,<iframe id='child' srcdoc='<button>Preserved</button>'></iframe>" }),
        json!({ "action": "frame", "selector": "#child" }),
    ] {
        assert_success(&execute_command(&command, &mut state).await);
    }
    let snapshot = execute_command(&json!({ "action": "snapshot" }), &mut state).await;
    assert_success(&snapshot);
    let button_ref = get_data(&snapshot)["refs"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, node)| node["name"] == "Preserved")
        .unwrap()
        .0
        .clone();
    let frame_id = state.active_frame_id.clone().unwrap();

    let response =
        execute_command(&json!({ "action": "tab_new", "label": "t1" }), &mut state).await;
    assert_eq!(response["success"], false);
    assert!(state.ref_map.get(&button_ref).is_some());
    assert_eq!(state.active_frame_id.as_deref(), Some(frame_id.as_str()));

    for command in [
        json!({ "action": "click", "selector": format!("@{button_ref}") }),
        json!({ "action": "close" }),
    ] {
        assert_success(&execute_command(&command, &mut state).await);
    }
}

/// Duplicate labels must be rejected so agents can treat a label as a unique
/// handle. The first tab keeps the label; the second tab's creation errors.
#[tokio::test]
#[ignore]
async fn e2e_tab_new_with_duplicate_label_errors() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "tab_new", "url": "about:blank", "label": "docs" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "tab_new", "url": "about:blank", "label": "docs" }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp.get("success").and_then(|v| v.as_bool()),
        Some(false),
        "duplicate label should error: {}",
        serde_json::to_string_pretty(&resp).unwrap_or_default()
    );
    let err = resp.get("error").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        err.contains("already used"),
        "error should explain the collision: {}",
        err
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Positional integers passed as `tabId` on tab-switch / tab-close must be
/// rejected by the daemon-layer parser, not silently coerced. The error
/// should teach the user the correct form (`t<N>`).
#[tokio::test]
#[ignore]
async fn e2e_tab_switch_rejects_bare_integer() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "tab_switch", "tabId": "2" }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp.get("success").and_then(|v| v.as_bool()),
        Some(false),
        "bare integer tabId on tab_switch should error: {}",
        serde_json::to_string_pretty(&resp).unwrap_or_default()
    );
    let err = resp.get("error").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        err.contains("t2") && err.contains("positional integers"),
        "error should teach `t<N>` convention: {}",
        err
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

// ---------------------------------------------------------------------------
// Regression: externally opened tabs must appear in tab_list (#1037)
//
// When connected to Chrome (launched or via --cdp), a tab opened outside of
// agent-browser (e.g. by the user or another CDP client) should be detected
// and listed. Previously, chrome://newtab/ was filtered by
// is_internal_chrome_target, and Target.targetInfoChanged for untracked
// targets was silently ignored.
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore]
async fn e2e_externally_opened_tab_detected() {
    let mut state = DaemonState::new();

    // Launch headless Chrome
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Verify initial tab count
    let resp = execute_command(&json!({ "id": "2", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let initial_count = get_data(&resp)["tabs"].as_array().unwrap().len();

    // Simulate an external client opening a new tab via the browser-level CDP
    // session (no sessionId). This mirrors what happens when a user manually
    // opens a tab while agent-browser is connected via --cdp.
    let browser = state.browser.as_ref().expect("browser should be launched");
    let _: Value = browser
        .client
        .send_command(
            "Target.createTarget",
            Some(json!({ "url": "data:text/html,<h1>External Tab</h1>" })),
            None, // browser-level session
        )
        .await
        .expect("Target.createTarget should succeed");

    // Give Chrome a moment to fire targetCreated / targetInfoChanged events
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Drain events by issuing tab_list — this triggers execute_command's
    // drain_cdp_events path which processes new and changed targets.
    let resp = execute_command(&json!({ "id": "3", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let tabs = get_data(&resp)["tabs"].as_array().unwrap();

    assert_eq!(
        tabs.len(),
        initial_count + 1,
        "Externally opened tab should appear in tab_list, got: {:?}",
        tabs,
    );

    // Verify the new tab's URL is the data URL we navigated to
    let new_tab = tabs.iter().find(|t| {
        t["url"]
            .as_str()
            .is_some_and(|u| u.starts_with("data:text/html"))
    });
    assert!(
        new_tab.is_some(),
        "Should find the externally opened tab by URL, tabs: {:?}",
        tabs,
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
