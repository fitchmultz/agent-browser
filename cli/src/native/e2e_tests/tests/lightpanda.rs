use futures_util::StreamExt;
use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};
use crate::test_utils::EnvGuard;

use super::super::{assert_success, get_data};
use super::{
    expect_no_stream_url, next_stream_url, seeded_stream_tabs, start_stream_navigation_server,
};

fn lightpanda_env() -> (EnvGuard<'static>, tempfile::TempDir, String) {
    let bin = std::env::var("LIGHTPANDA_BIN").expect("set LIGHTPANDA_BIN to the Lightpanda binary");
    let env = EnvGuard::new(
        &[
            &super::ENGINE_TEST_ENV_KEYS[..],
            &["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_SESSION"],
        ]
        .concat(),
    );
    for key in super::ENGINE_TEST_ENV_KEYS {
        env.remove(key);
    }
    let dir = tempfile::tempdir().unwrap();
    env.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    env.set("AGENT_BROWSER_SESSION", "lightpanda");
    (env, dir, bin)
}

async fn verify_navigation(auto_launch: bool) {
    let (env, _dir, bin) = lightpanda_env();
    if auto_launch {
        env.set("AGENT_BROWSER_ENGINE", "lightpanda");
        env.set("AGENT_BROWSER_EXECUTABLE_PATH", &bin);
    }
    let (base_url, server) = start_stream_navigation_server().await;
    let url = format!("{base_url}/child");
    let mut state = DaemonState::new();
    if !auto_launch {
        let launch = json!({"id":"launch", "action":"launch", "headless":true, "engine":"lightpanda", "executablePath":bin});
        let resp = tokio::time::timeout(
            tokio::time::Duration::from_secs(20),
            execute_command(&launch, &mut state),
        )
        .await
        .expect("Lightpanda launch timed out");
        assert_success(&resp);
        assert_eq!(get_data(&resp)["launched"], true);
    }
    let navigate = json!({"id":"nav", "action":"navigate", "url":url});
    let resp = tokio::time::timeout(
        tokio::time::Duration::from_secs(20),
        execute_command(&navigate, &mut state),
    )
    .await
    .expect("Lightpanda navigation timed out");
    assert_success(&resp);
    assert_eq!(get_data(&resp)["url"], url);
    assert_eq!(get_data(&resp)["title"], "child");
    let resp = execute_command(&json!({"id":"close","action":"close"}), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["closed"], true);
    server.abort();
}

#[tokio::test]
#[ignore = "requires LIGHTPANDA_BIN"]
async fn e2e_lightpanda_launch_can_open_page() {
    verify_navigation(false).await;
}

#[tokio::test]
#[ignore = "requires LIGHTPANDA_BIN"]
async fn e2e_lightpanda_auto_launch_can_open_page() {
    verify_navigation(true).await;
}

#[tokio::test]
#[ignore = "requires LIGHTPANDA_BIN"]
async fn e2e_lightpanda_stream_url_tracks_active_full_navigation() {
    let (_env, _dir, lightpanda_bin) = lightpanda_env();
    let (base_url, server) = start_stream_navigation_server().await;
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "lp-stream", "action": "stream_enable", "port": 0 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let port = get_data(&resp)["port"]
        .as_u64()
        .expect("stream enable should report the bound port");

    let resp = tokio::time::timeout(
        tokio::time::Duration::from_secs(20),
        execute_command(
            &json!({
                "id": "lp-launch",
                "action": "launch",
                "headless": true,
                "engine": "lightpanda",
                "executablePath": lightpanda_bin
            }),
            &mut state,
        ),
    )
    .await
    .expect("Lightpanda stream launch should not hang");
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "lp-initial",
            "action": "navigate",
            "url": format!("{base_url}/lp-initial")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("Lightpanda stream client should connect");
    while tokio::time::timeout(tokio::time::Duration::from_millis(100), ws.next())
        .await
        .is_ok()
    {}

    let active_before_background = format!("{base_url}/lp-active-before-background");
    let resp = execute_command(
        &json!({
            "id": "lp-active-before",
            "action": "navigate",
            "url": active_before_background
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(next_stream_url(&mut ws).await, active_before_background);

    let resp = execute_command(
        &json!({
            "id": "lp-child-navigation",
            "action": "evaluate",
            "script": "document.querySelector('#child').src = '/lp-forbidden-child'; 'done'"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    expect_no_stream_url(&mut ws, tokio::time::Duration::from_millis(500)).await;

    let tabs = seeded_stream_tabs(port, 0).await;
    let active = tabs
        .iter()
        .find(|tab| tab["active"].as_bool() == Some(true))
        .expect("Lightpanda reconnect should seed an active tab");
    assert_eq!(active["tabId"], "t1");
    assert_eq!(active["url"], active_before_background);

    let final_url = format!("{base_url}/lp-active-final");
    let resp = execute_command(
        &json!({
            "id": "lp-active-final",
            "action": "navigate",
            "url": final_url
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(next_stream_url(&mut ws).await, final_url);

    let resp = execute_command(&json!({ "id": "lp-close", "action": "close" }), &mut state).await;
    assert_success(&resp);
    server.abort();
}
