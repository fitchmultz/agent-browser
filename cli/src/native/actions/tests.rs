mod attach_pinning;
mod auth_login;
mod cdp_events_frames;
mod containment_domains;
mod downloads_recording_stream;
mod firefox_routing;
mod flow_capture;
mod flow_passive;
mod har_network;
mod input_dialog;
mod locators_wait;
mod policy_confirm;
mod poppy_join;
mod providers_webdriver;
mod restore_state;
mod session_settings_live;
mod session_settings_persist;
mod session_setup_offline;
mod snapshot_diff;
mod support;
mod tabs_close;

use super::*;
pub(crate) use support::mock_cdp;
use support::{isolated_state, recording_cdp_server};

#[tokio::test]
async fn close_current_browser_clears_tab_notices_and_follow_state() {
    let (url, _methods, server) = recording_cdp_server("S-CLOSE").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::for_test(client, url.clone()));
    state.tab_notices.push(TabNotice::Background(2));
    state.set_follow_opened_tabs(true);

    close_current_browser(&mut state).await.unwrap();

    assert!(state.browser.is_none());
    assert!(state.tab_notices.is_empty());
    assert!(!state.follow_opened_tabs);
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn test_close_current_browser_closes_active_provider_plugin_session() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let request_path = dir.path().join("browser-close-request.json");
    let plugin_path = dir.path().join("mock-provider-plugin");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
cat > "$1"
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"data":{}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();

    let mut state = DaemonState::new();
    state.active_provider_connection = true;
    state.active_provider_session = Some(ActiveProviderSession {
        session: providers::ProviderSession {
            provider: "plugin:cloud-browser".to_string(),
            session_id: r#"{"sessionId":"s1"}"#.to_string(),
        },
        plugins: vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            args: vec![request_path.to_string_lossy().to_string()],
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }],
        trust: crate::tls::TrustOptions::default(),
    });

    close_current_browser(&mut state).await.unwrap();

    assert!(state.active_provider_session.is_none());
    assert!(!state.active_provider_connection);
    let request = fs::read_to_string(request_path).unwrap();
    assert!(request.contains(r#""type":"browser.close""#));
    assert!(request.contains(r#""sessionId":"s1""#));
}

#[tokio::test]
async fn test_close_current_browser_clears_iframe_sessions() {
    let mut state = DaemonState::new();
    state
        .iframe_sessions
        .insert("frame-1".to_string(), "session-1".to_string());
    state.active_iframe_sessions.insert("session-1".to_string());

    close_current_browser(&mut state).await.unwrap();

    assert!(state.iframe_sessions.is_empty());
    assert!(state.active_iframe_sessions.is_empty());
}

#[tokio::test]
async fn test_execute_close_without_browser() {
    let (_env, mut state) = isolated_state();
    let cmd = json!({ "action": "close", "id": "test-3" });
    let result = execute_command(&cmd, &mut state).await;
    assert_eq!(result["success"], true);
    assert_eq!(result["data"]["closed"], true);
}

#[tokio::test]
async fn test_close_current_browser_clears_active_frame_and_contexts() {
    let mut state = DaemonState::new();
    state.active_frame_id = Some("frame-1".to_string());
    state
        .frame_contexts
        .insert(("session-1".to_string(), "frame-1".to_string()), 42);

    close_current_browser(&mut state).await.unwrap();

    assert!(state.active_frame_id.is_none());
    assert!(state.frame_contexts.is_empty());
}
