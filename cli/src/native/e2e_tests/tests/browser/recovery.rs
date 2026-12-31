use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data, start_echo_server};

#[tokio::test]
#[ignore]
async fn e2e_wedged_page_is_replaced_and_session_recovers() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<title>spin</title>spin" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let tabs_before = state.browser.as_ref().unwrap().tab_list().len();

    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": "while(true){}" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "wedging eval must fail: {}", resp);
    assert_eq!(resp["code"], "page_wedged", "got: {}", resp);
    assert_eq!(resp["data"]["replaced"], false, "first strike only reports");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(40),
        "wedge must surface within one CDP timeout plus probe, took {:?}",
        started.elapsed()
    );

    // Second strike on the same tab replaces it.
    let resp = execute_command(&json!({ "id": "3b", "action": "url" }), &mut state).await;
    assert_eq!(
        resp["data"]["replaced"], true,
        "second strike replaces: {}",
        resp
    );
    assert_eq!(
        state.browser.as_ref().unwrap().tab_list().len(),
        tabs_before
    );

    // The client's read timeout can expire before the replacement finishes.
    // A retry of the same request gets the report, not the blank tab's URL.
    let resp = execute_command(&json!({ "id": "3b", "action": "url" }), &mut state).await;
    assert_eq!(
        resp["code"], "page_wedged",
        "retry replays the report: {}",
        resp
    );

    // A different command runs on the replacement and carries the report once.
    let started = std::time::Instant::now();
    let resp = execute_command(&json!({ "id": "4", "action": "url" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["url"], "about:blank");
    assert!(resp["warning"]
        .as_str()
        .unwrap_or("")
        .starts_with("page_wedged:"));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let resp = execute_command(&json!({ "id": "5", "action": "url" }), &mut state).await;
    assert!(
        resp.get("warning").is_none(),
        "report is shown once: {}",
        resp
    );

    let resp = execute_command(
        &json!({ "id": "6", "action": "navigate", "url": "data:text/html,<title>ok</title>ok" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

async fn launch_wedge_session(state: &mut DaemonState) {
    for cmd in [
        json!({ "id": "1", "action": "launch", "headless": true }),
        json!({ "id": "2", "action": "navigate", "url": "data:text/html,<title>spin</title>spin" }),
    ] {
        assert_success(&execute_command(&cmd, state).await);
    }
}

/// Diagnostics do not touch the renderer, so they must not clear a strike.
#[tokio::test]
#[ignore]
async fn e2e_diagnostics_between_wedge_strikes_keep_the_strike() {
    let mut state = DaemonState::new();
    launch_wedge_session(&mut state).await;
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": "while(true){}" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["data"]["replaced"], false, "first strike: {}", resp);
    for (id, action) in [("4", "tab_list"), ("5", "session_info")] {
        assert_success(&execute_command(&json!({ "id": id, "action": action }), &mut state).await);
    }
    let resp = execute_command(&json!({ "id": "6", "action": "url" }), &mut state).await;
    assert_eq!(
        resp["data"]["replaced"], true,
        "second strike replaces: {}",
        resp
    );
    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

/// A timeout whose probe answers is a slow command, not a wedge, so it
/// clears the earlier strike.
#[tokio::test]
#[ignore]
async fn e2e_responsive_probe_clears_an_earlier_strike() {
    let mut state = DaemonState::new();
    launch_wedge_session(&mut state).await;
    let cdp_ms = crate::native::cdp::client::cdp_command_timeout().as_millis() as u64;
    let probe_ms = crate::native::browser::renderer_probe_timeout_ms();
    let extra_ms = (cdp_ms / 10).clamp(400, 3_000);
    let busy_ms = cdp_ms + probe_ms + extra_ms;
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate",
                 "script": format!("const t = Date.now() + {busy_ms}; while (Date.now() < t) {{}}") }),
        &mut state,
    )
    .await;
    assert_eq!(resp["data"]["replaced"], false, "first strike: {}", resp);
    tokio::time::sleep(std::time::Duration::from_millis(extra_ms + 1_000)).await;
    // Times out while the renderer answers.
    let resp = execute_command(
        &json!({ "id": "4", "action": "evaluate", "script": "new Promise(() => {})" }),
        &mut state,
    )
    .await;
    assert_ne!(
        resp["code"], "page_wedged",
        "a responsive page is not wedged: {}",
        resp
    );
    let resp = execute_command(
        &json!({ "id": "5", "action": "evaluate", "script": "while(true){}" }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp["data"]["replaced"], false,
        "a new hang starts over: {}",
        resp
    );
    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_wedged_page_replacement_keeps_session_network_controls() {
    let (base_url, server) = start_echo_server().await;
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({
            "id": "2", "action": "navigate",
            "url": format!("{}/first", base_url),
            "headers": { "X-Test": "scoped" },
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": "while(true){}" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["code"], "page_wedged", "got: {}", resp);
    let resp = execute_command(&json!({ "id": "3b", "action": "url" }), &mut state).await;
    assert_eq!(resp["data"]["replaced"], true, "got: {}", resp);

    let resp = execute_command(
        &json!({ "id": "4", "action": "navigate", "url": format!("{}/second", base_url) }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({
            "id": "5", "action": "evaluate",
            "script": "JSON.parse(document.body.innerText)",
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"]["headers"]["X-Test"],
        "scoped",
        "the replacement tab must carry the session's origin headers"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
    server.abort();
}

async fn crash_active_page(state: &DaemonState) -> String {
    let mgr = state.browser.as_ref().unwrap();
    let client = mgr.client.clone();
    let session_id = mgr.active_session_id().unwrap().to_string();
    let running = {
        let (client, session_id) = (client.clone(), session_id.clone());
        tokio::spawn(async move {
            client
                .send_command(
                    "Runtime.evaluate",
                    Some(json!({ "expression": "new Promise(() => {})", "awaitPromise": true })),
                    Some(&session_id),
                )
                .await
        })
    };
    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "expression": "1" })),
            Some(&session_id),
        )
        .await
        .unwrap();
    client
        .send_command_no_wait("Page.crash", None, Some(&session_id))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("a command pending on a crashed page must fail at once")
        .unwrap()
        .unwrap_err()
}

#[tokio::test]
#[ignore]
async fn e2e_crashed_page_fails_at_once_and_loads_again() {
    let url = "data:text/html,<title>live</title><button>Live</button>";
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    for recovery in ["reload", "navigate"] {
        let resp = execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        let error = crash_active_page(&state).await;
        assert!(error.contains("Target crashed"), "{recovery}: {error}");

        for action in [
            json!({ "id": "3", "action": "snapshot" }),
            json!({ "id": "4", "action": "evaluate", "script": "1" }),
            json!({ "id": "5", "action": "click", "selector": "button" }),
        ] {
            let started = std::time::Instant::now();
            let resp = execute_command(&action, &mut state).await;
            assert_eq!(resp["success"], false, "{recovery}: {resp}");
            assert!(
                resp["error"].as_str().unwrap().contains("Target crashed"),
                "{recovery}: {resp}"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{recovery}: {action} took {:?}",
                started.elapsed()
            );
        }

        let resp = execute_command(
            &json!({ "id": "6", "action": recovery, "url": url }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        let resp = execute_command(
            &json!({ "id": "7", "action": "evaluate", "script": "document.title" }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert_eq!(get_data(&resp)["result"], "live", "{recovery}");
    }

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_dialog_blocked_tab_is_not_treated_as_wedged() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<title>live</title>live" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let target_before = state
        .browser
        .as_ref()
        .unwrap()
        .active_target_id()
        .unwrap()
        .to_string();

    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": "confirm('keep me')" }),
        &mut state,
    )
    .await;
    assert_ne!(
        resp["code"], "page_wedged",
        "a dialog is not a wedge: {}",
        resp
    );
    assert_eq!(
        state.browser.as_ref().unwrap().active_target_id().unwrap(),
        target_before,
        "the dialog-blocked tab must survive"
    );

    let resp = execute_command(
        &json!({ "id": "4", "action": "dialog", "response": "dismiss" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(&json!({ "id": "5", "action": "title" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["title"], "live");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_slow_finite_script_keeps_its_tab() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<title>slow</title>slow" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let target_before = state
        .browser
        .as_ref()
        .unwrap()
        .active_target_id()
        .unwrap()
        .to_string();

    let cdp_ms = crate::native::cdp::client::cdp_command_timeout().as_millis() as u64;
    let probe_ms = crate::native::browser::renderer_probe_timeout_ms();
    let extra_ms = (cdp_ms / 10).clamp(400, 3_000);
    let busy_ms = cdp_ms + probe_ms + extra_ms;
    let resp = execute_command(
        &json!({
            "id": "3", "action": "evaluate",
            "script": format!("const t = Date.now(); while (Date.now() - t < {busy_ms}) {{}}"),
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["code"], "page_wedged", "got: {}", resp);
    assert_eq!(resp["data"]["replaced"], false);

    let resp = execute_command(&json!({ "id": "4", "action": "title" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["title"], "slow");
    assert_eq!(
        state.browser.as_ref().unwrap().active_target_id().unwrap(),
        target_before,
        "a page that recovers on its own keeps its tab"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
