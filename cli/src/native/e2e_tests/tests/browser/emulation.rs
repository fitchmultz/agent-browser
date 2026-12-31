use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::binding_test_env;

#[tokio::test]
#[ignore]
async fn e2e_viewport_scale_factor() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "about:blank" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Default devicePixelRatio should be 1
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": "window.devicePixelRatio" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let default_dpr = get_data(&resp)["result"].as_f64().unwrap();
    assert_eq!(default_dpr, 1.0, "Default devicePixelRatio should be 1");

    // Set viewport with 2x scale factor
    let resp = execute_command(
        &json!({ "id": "4", "action": "viewport", "width": 1920, "height": 1080, "deviceScaleFactor": 2.0 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["width"], 1920);
    assert_eq!(get_data(&resp)["height"], 1080);
    assert_eq!(get_data(&resp)["deviceScaleFactor"], 2.0);

    // devicePixelRatio should now be 2
    let resp = execute_command(
        &json!({ "id": "5", "action": "evaluate", "script": "window.devicePixelRatio" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let new_dpr = get_data(&resp)["result"].as_f64().unwrap();
    assert_eq!(
        new_dpr, 2.0,
        "devicePixelRatio should be 2 after setting scale factor"
    );

    // CSS viewport width should still be 1920 (not 3840)
    let resp = execute_command(
        &json!({ "id": "6", "action": "evaluate", "script": "window.innerWidth" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let css_width = get_data(&resp)["result"].as_i64().unwrap();
    assert_eq!(css_width, 1920, "CSS width should remain 1920 at 2x scale");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Runtime session settings survive an implicit relaunch and reach the new
/// browser's page, and a window-sizing launch argument drops the viewport.
#[tokio::test]
#[ignore]
async fn e2e_relaunch_keeps_session_setup() {
    let mut state = DaemonState::new();
    let run = |id: &str, cmd: Value| {
        let mut cmd = cmd;
        cmd["id"] = json!(id);
        cmd
    };

    let resp = execute_command(
        &run("1", json!({ "action": "launch", "headless": true })),
        &mut state,
    )
    .await;
    assert_success(&resp);
    for cmd in [
        json!({ "action": "device", "name": "iPhone 14" }),
        json!({ "action": "timezone", "timezoneId": "Asia/Tokyo" }),
    ] {
        let resp = execute_command(&run("2", cmd), &mut state).await;
        assert_success(&resp);
    }

    // A launch setting that is not part of the session setup relaunches.
    let resp = execute_command(
        &run(
            "3",
            json!({ "action": "launch", "headless": true, "allowFileAccess": true }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["relaunchedBrowser"], true);

    let resp = execute_command(
        &run(
            "4",
            json!({ "action": "navigate", "url": "data:text/html,<h1>x</h1>" }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &run(
            "5",
            json!({
                "action": "evaluate",
                "script": "[innerWidth, navigator.maxTouchPoints, 'ontouchstart' in window, /iPhone/.test(navigator.userAgent), Intl.DateTimeFormat().resolvedOptions().timeZone]",
            }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        json!([980, 5, true, true, "Asia/Tokyo"])
    );

    // Explicit window sizing in the launch arguments wins over the viewport.
    let resp = execute_command(
        &run(
            "6",
            json!({ "action": "launch", "headless": true, "args": ["--window-size=1100,700"] }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.session_setup.viewport, None);
    assert_eq!(state.session_setup.timezone.as_deref(), Some("Asia/Tokyo"));

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// An attached browser starts without the session setup of the browser it
/// replaces.
#[tokio::test]
#[ignore]
async fn e2e_attach_starts_without_the_local_session_setup() {
    let (guard, _sock_dir) = binding_test_env();
    guard.set("AGENT_BROWSER_SESSION", "attach-setup-host");
    let mut external = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut external,
    )
    .await;
    assert_success(&resp);
    let port: u64 = external
        .browser
        .as_ref()
        .unwrap()
        .chrome_host_port()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    guard.set("AGENT_BROWSER_SESSION", "attach-setup-client");
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "2", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "3", "action": "device", "name": "iPhone 14" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert!(state.session_setup.viewport.is_some());

    let resp = execute_command(
        &json!({ "id": "4", "action": "launch", "cdpPort": port }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert!(state.session_setup.viewport.is_none());
    assert!(state.session_setup.user_agent.is_none());

    let resp = execute_command(&json!({ "id": "98", "action": "close" }), &mut state).await;
    assert_success(&resp);
    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut external).await;
    assert_success(&resp);
}

/// A relaunch that fails after the browser started keeps the previous session
/// setup, including a viewport the relaunch's window sizing would have dropped.
#[tokio::test]
#[ignore]
async fn e2e_failed_relaunch_keeps_the_remembered_viewport() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "2", "action": "viewport", "width": 800, "height": 600 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let before = format!("{:?}", state.session_setup);

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "launch",
            "headless": true,
            "args": ["--window-size=1100,700"],
            "storageState": "/nonexistent/state.json",
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");

    assert_eq!(format!("{:?}", state.session_setup), before);
    assert!(state.session_setup.viewport.is_some());

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_viewport_emulation() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<h1>Viewport</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Get initial width
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": "window.innerWidth" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let initial_width = get_data(&resp)["result"].as_i64().unwrap();

    // Set viewport to a different size
    let resp = execute_command(
        &json!({ "id": "4", "action": "viewport", "width": 375, "height": 812, "deviceScaleFactor": 3.0, "mobile": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["width"], 375);
    assert_eq!(get_data(&resp)["height"], 812);
    assert_eq!(get_data(&resp)["mobile"], true);

    // Reload to apply viewport change
    let resp = execute_command(&json!({ "id": "5", "action": "reload" }), &mut state).await;
    assert_success(&resp);

    // Width should differ from default (setDeviceMetricsOverride applied)
    let resp = execute_command(
        &json!({ "id": "6", "action": "evaluate", "script": "window.innerWidth" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let new_width = get_data(&resp)["result"].as_i64().unwrap();
    assert!(
        new_width != initial_width || new_width == 375,
        "Viewport should change from {} after setDeviceMetricsOverride (got {})",
        initial_width,
        new_width
    );

    // Set user agent
    let resp = execute_command(
        &json!({ "id": "5", "action": "user_agent", "userAgent": "TestBot/1.0" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "6", "action": "evaluate", "script": "navigator.userAgent" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], "TestBot/1.0");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
