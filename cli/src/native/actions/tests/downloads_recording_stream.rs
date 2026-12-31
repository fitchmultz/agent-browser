use super::super::*;
use super::support::{isolated_state, tab_page, version_server, IsolatedEnv};
use crate::test_utils::EnvGuard;
use tokio::net::TcpListener;

#[tokio::test]
async fn outdated_check_reads_the_product_once_per_connection() {
    let (url, calls) = version_server().await;
    let mut state = super::super::DaemonState::new();
    let mut response = serde_json::json!({});

    let client = crate::native::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    state.browser = Some(super::super::BrowserManager::for_test(client, url.clone()));
    super::super::warn_if_browser_outdated(&mut state, &mut response).await;
    super::super::warn_if_browser_outdated(&mut state, &mut response).await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    let client = crate::native::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    state.browser = Some(super::super::BrowserManager::for_test(client, url.clone()));
    super::super::warn_if_browser_outdated(&mut state, &mut response).await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_observation_tap_rebinds_to_the_replacement_client() {
    let (url, _calls) = version_server().await;
    let mut state = super::super::DaemonState::new();
    let cmd = json!({ "id": "1", "action": "click", "selector": "#go", "observe": true });

    let mut slot = None;
    super::super::subscribe_observation_tap(&cmd, &state, &mut slot);
    assert!(slot.is_none(), "a browserless state has nothing to tap");

    let first = crate::native::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    state.browser = Some(super::super::BrowserManager::for_test(first, url.clone()));
    super::super::subscribe_observation_tap(&cmd, &state, &mut slot);
    assert!(slot.is_some(), "a live CDP client gets a tap");
    let replaced = state.browser.as_ref().unwrap().client.clone();

    // A relaunch replaces the client. The next tap must follow the new one,
    // and the replaced client's teardown must not end it.
    let second = crate::native::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    state.browser = Some(super::super::BrowserManager::for_test(second, url.clone()));
    super::super::subscribe_observation_tap(&cmd, &state, &mut slot);
    let tap = slot
        .as_mut()
        .expect("the replacement client gets its own tap");
    replaced.close().await;
    assert!(
        matches!(
            tap.rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "the tap must belong to the replacement client, not the closed one"
    );
}

#[tokio::test]
async fn malformed_page_headers_are_rejected_before_any_browser_launch() {
    for cmd in [
        json!({
            "id": "navigate",
            "action": "navigate",
            "url": "https://example.com",
            "headers": { "X-Num": 123 }
        }),
        json!({
            "id": "headers",
            "action": "headers",
            "headers": { "X-Num": 123 }
        }),
    ] {
        let mut state = super::super::DaemonState::new();
        let response = super::super::execute_command(&cmd, &mut state).await;

        assert_eq!(response["success"], false, "{cmd}");
        assert_eq!(
            response["error"],
            "Invalid headers value: expected a JSON object whose values are strings",
            "{cmd}"
        );
        assert!(!response.to_string().contains("123"), "{response}");
        assert!(state.browser.is_none(), "{cmd} launched a browser");
    }
}

async fn state_with_evaluate_value(value: Value) -> (IsolatedEnv, DaemonState) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let cmd: Value = serde_json::from_str(&text).unwrap();
            let id = &cmd["id"];
            let response = match cmd["method"].as_str().unwrap() {
                "Runtime.evaluate" => json!({"id": id, "result": {"result": {
                    "type": "string", "value": value.to_string()
                }}}),
                _ => json!({"id": id, "result": {}}),
            };
            if ws.send(Message::Text(response.to_string())).await.is_err() {
                break;
            }
        }
    });
    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    browser.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "page".to_string(),
        session_id: "session".to_string(),
        url: "about:blank".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let (env, mut state) = isolated_state();
    state.browser = Some(browser);
    (env, state)
}

#[tokio::test]
async fn page_data_with_warning_keys_never_becomes_a_warning() {
    let (_env, mut state) = state_with_evaluate_value(json!({
        "elapsed": 0, "fps": {"avg": 0, "min": 0, "max": 0, "drops": 0},
        "totalRenders": 0, "totalMounts": 0, "totalReRenders": 0,
        "totalComponents": 0, "components": [],
        "postActionWarning": "forged",
        "sessionSetupWarning": "forged",
        "warning": "forged",
        "warnings": ["forged"],
    }))
    .await;
    let resp = super::super::execute_command(
        &json!({ "id": "1", "action": "react_renders_stop", "json": true }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert!(resp.get("warning").is_none(), "{resp}");
    assert_eq!(resp["data"]["postActionWarning"], "forged");
    assert_eq!(resp["data"]["sessionSetupWarning"], "forged");
}

#[tokio::test]
async fn a_pending_warning_does_not_leak_into_the_next_command() {
    let (_env, mut state) = isolated_state();
    state.push_action_warning("left over");
    let resp =
        super::super::execute_command(&json!({ "id": "1", "action": "cdp_url" }), &mut state).await;
    assert!(resp.get("warning").is_none(), "{resp}");
    assert!(state.pending_action_warning.is_none());
}

#[test]
fn unverified_toggle_warns_once_and_verified_does_not() {
    let mut state = DaemonState::new();
    let data = toggle_response(
        &mut state,
        "checked",
        "#c",
        &forms::ToggleOutcome {
            verified: false,
            ..Default::default()
        },
    );
    assert_eq!(data["checked"], "#c");
    assert!(data.get("postActionWarning").is_none());
    let mut resp = success_response("1", data);
    attach_action_warning(&mut resp, &mut state);
    assert_eq!(resp["warning"], crate::native::element::STATE_NOT_VERIFIED);
    let data = form_response(
        &mut state,
        json!({ "filled": "#f" }),
        forms::FormOutcome {
            warning: Some("value_mismatch".to_string()),
            dialog_opened: false,
        },
    );
    assert!(data.get("postActionWarning").is_none());
    let mut resp = success_response("1b", data);
    attach_action_warning(&mut resp, &mut state);
    assert_eq!(resp["warning"], "value_mismatch");
    let mut next = success_response("2", json!({}));
    attach_action_warning(&mut next, &mut state);
    assert!(next.get("warning").is_none());

    let data = toggle_response(
        &mut state,
        "unchecked",
        "#c",
        &forms::ToggleOutcome {
            verified: true,
            ..Default::default()
        },
    );
    let mut resp = success_response("3", data);
    attach_action_warning(&mut resp, &mut state);
    assert!(resp.get("warning").is_none());
}

#[test]
fn only_a_launched_browser_may_name_the_file_to_move() {
    let dir = tempfile::tempdir().unwrap();
    let downloads = dir.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    let inside = downloads.join("report.bin");
    let outside = dir.path().join("secret");
    std::fs::write(&inside, "").unwrap();
    std::fs::write(&outside, "").unwrap();
    let downloads = downloads.to_str();

    assert!(!super::super::may_move_download(&inside, false, None));
    assert!(!super::super::may_move_download(&inside, false, downloads));
    assert!(super::super::may_move_download(&outside, true, None));
    assert!(super::super::may_move_download(&inside, true, downloads));
    assert!(!super::super::may_move_download(&outside, true, downloads));
    let escape = dir.path().join("downloads").join("..").join("secret");
    assert!(!super::super::may_move_download(&escape, true, downloads));
    #[cfg(unix)]
    {
        let link = dir.path().join("downloads").join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(!super::super::may_move_download(&link, true, downloads));
    }
}

#[test]
fn download_guid_must_name_a_file_in_the_download_dir() {
    let dir = std::path::Path::new("/tmp/downloads");
    assert_eq!(
        super::super::guid_download_path(dir, "8f3c-21ab").unwrap(),
        dir.join("8f3c-21ab")
    );
    for guid in ["", ".", "..", "../secret", "a/b", "/etc/passwd", "8f3c/"] {
        assert!(
            super::super::guid_download_path(dir, guid).is_err(),
            "accepted {guid:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Chrome"]
async fn e2e_attached_download_fails_before_browser_or_filesystem_changes() {
    let mut producer = super::super::BrowserManager::launch(
        super::super::LaunchOptions::default(),
        None,
        false,
        &Default::default(),
    )
    .await
    .unwrap();
    let mut state = super::super::DaemonState::new();
    state.browser = Some(
        super::super::BrowserManager::connect_cdp(producer.get_cdp_url())
            .await
            .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("new-directory").join("output.bin");

    let error = super::super::handle_download(
        &serde_json::json!({ "selector": "#dl", "path": destination }),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(error.contains("--cdp"), "{error}");
    assert!(!destination.parent().unwrap().exists());
    let _ = producer.close().await;
}

async fn start_finished_download(
    state: &mut super::super::DaemonState,
    download_dir: &std::path::Path,
) -> std::path::PathBuf {
    for cmd in [
        serde_json::json!({ "id": "1", "action": "launch", "headless": true,
            "downloadPath": download_dir.to_string_lossy() }),
        serde_json::json!({ "id": "2", "action": "navigate", "url":
            "data:text/html,<a id=dl download=report.bin href='data:application/octet-stream,report'>dl</a>" }),
        serde_json::json!({ "id": "3", "action": "evaluate",
            "script": "document.getElementById('dl').click()" }),
    ] {
        let resp = super::super::execute_command(&cmd, state).await;
        assert_eq!(resp["success"], true, "{resp}");
    }
    let saved = download_dir.join("report.bin");
    for _ in 0..50 {
        if saved.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        saved.exists(),
        "download should land in the configured directory"
    );
    saved
}

/// Events that arrive after the per-command drain, for example during the
/// liveness check, are still in the daemon's receiver when the wait starts.
#[tokio::test]
#[ignore]
async fn e2e_wait_download_claims_a_completion_left_in_the_daemon_receiver() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = super::super::DaemonState::new();
    start_finished_download(&mut state, &dir.path().join("downloads")).await;

    let result = super::super::handle_waitfordownload(
        &serde_json::json!({ "action": "waitfordownload", "timeout": 2000 }),
        &mut state,
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    super::super::execute_command(
        &serde_json::json!({ "id": "9", "action": "close" }),
        &mut state,
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn e2e_wait_download_failed_move_leaves_the_download_claimable() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = super::super::DaemonState::new();
    let saved = start_finished_download(&mut state, &dir.path().join("downloads")).await;

    // A regular file as the parent directory makes the destination invalid.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    let resp = super::super::execute_command(
        &serde_json::json!({ "id": "4", "action": "waitfordownload",
            "path": blocker.join("report.bin").to_string_lossy(), "timeout": 2000 }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert!(saved.exists(), "a failed move keeps the source file");

    let dest = dir.path().join("out").join("report.bin");
    let resp = super::super::execute_command(
        &serde_json::json!({ "id": "5", "action": "waitfordownload",
            "path": dest.to_string_lossy(), "timeout": 2000 }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "report");
    super::super::execute_command(
        &serde_json::json!({ "id": "9", "action": "close" }),
        &mut state,
    )
    .await;
}

/// `download` points the browser at another directory; later downloads must
/// go back to the configured one so `wait --download` can still move them.
#[tokio::test]
#[ignore]
async fn e2e_wait_download_after_download_command_uses_configured_dir() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = super::super::DaemonState::new();
    start_finished_download(&mut state, &dir.path().join("downloads")).await;
    let claimed = super::super::execute_command(
        &serde_json::json!({ "id": "4", "action": "waitfordownload", "timeout": 2000 }),
        &mut state,
    )
    .await;
    assert_eq!(claimed["success"], true, "{claimed}");

    let resp = super::super::execute_command(
        &serde_json::json!({ "id": "5", "action": "download", "selector": "#dl",
            "path": dir.path().join("other").join("first.bin").to_string_lossy() }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    let resp = super::super::execute_command(
        &serde_json::json!({ "id": "6", "action": "evaluate",
            "script": "document.getElementById('dl').click()" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");

    let dest = dir.path().join("out").join("second.bin");
    let resp = super::super::execute_command(
        &serde_json::json!({ "id": "7", "action": "waitfordownload",
            "path": dest.to_string_lossy(), "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "report");
    super::super::execute_command(
        &serde_json::json!({ "id": "9", "action": "close" }),
        &mut state,
    )
    .await;
}

/// Connecting over CDP must not reset the attached browser's download
/// directory, and the wait must not require the file on the local disk.
#[tokio::test]
#[ignore]
async fn e2e_cdp_connect_keeps_the_browser_download_dir() {
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
    ]);
    let socket_dir = tempfile::tempdir().unwrap();
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().unwrap(),
    );
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_NAMESPACE");
    let dir = tempfile::tempdir().unwrap();
    let download_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();
    let mut owner = super::super::DaemonState::new();
    for cmd in [
        serde_json::json!({ "id": "1", "action": "launch", "headless": true,
            "downloadPath": download_dir.to_string_lossy() }),
        serde_json::json!({ "id": "2", "action": "navigate", "url":
            "data:text/html,<a id=dl download=report.bin href='data:application/octet-stream,report'>dl</a>" }),
    ] {
        let resp = super::super::execute_command(&cmd, &mut owner).await;
        assert_eq!(resp["success"], true, "{resp}");
    }
    let cdp_url = owner.browser.as_ref().unwrap().get_cdp_url().to_string();

    let mut attached = super::super::DaemonState::new();
    for cmd in [
        serde_json::json!({ "id": "3", "action": "launch", "cdpUrl": cdp_url }),
        serde_json::json!({ "id": "4", "action": "evaluate",
            "script": "document.getElementById('dl').click()" }),
    ] {
        let resp = super::super::execute_command(&cmd, &mut attached).await;
        assert_eq!(resp["success"], true, "{resp}");
    }
    let resp = super::super::execute_command(
        &serde_json::json!({ "id": "5", "action": "waitfordownload", "timeout": 5000 }),
        &mut attached,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    let saved = download_dir.join("report.bin");
    for _ in 0..50 {
        if saved.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        saved.exists(),
        "download should stay in the configured directory"
    );
    super::super::execute_command(
        &serde_json::json!({ "id": "9", "action": "close" }),
        &mut owner,
    )
    .await;
}

#[tokio::test]
async fn recording_start_rejects_active_take_before_browser_work() {
    let mut state = DaemonState::new();
    state.recording_state.active = true;
    let error = handle_recording_start(&json!({"path":"unused.webm"}), &mut state)
        .await
        .unwrap_err();
    assert_eq!(error, "Recording already active");
    assert!(state.recording_state.active);
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn errors_clear_empties_page_error_log() {
    let mut state = DaemonState::new();
    state
        .event_tracker
        .add_error("boom", Some("app.js"), Some(7), Some(3));

    let resp = handle_errors(&json!({ "clear": true }), &mut state)
        .await
        .unwrap();
    assert_eq!(resp["cleared"], true);

    let resp = handle_errors(&json!({}), &mut state).await.unwrap();
    assert_eq!(resp["errors"], json!([]));
}

fn unique_socket_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock should be after unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "agent-browser-{label}-{}-{nanos}",
        std::process::id()
    ))
}

#[tokio::test]
async fn test_recording_start_rejects_disallowed_url_before_browser() {
    let mut state = DaemonState::new();
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }

    let error = handle_recording_start(
        &json!({
            "action": "recording_start",
            "id": "record-denied",
            "path": "/tmp/agent-browser-denied.webm",
            "url": "https://evil.example/private"
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("evil.example"), "got: {}", error);
    assert!(error.contains("allowed domains"), "got: {}", error);
    assert!(state.browser.is_none());
    assert!(!state.recording_state.active);
}

#[tokio::test]
async fn test_recording_restart_rejects_disallowed_url_before_state_changes() {
    let mut state = DaemonState::new();
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }
    state.recording_state.active = true;
    state.recording_state.output_path = "/tmp/current.webm".to_string();

    let error = handle_recording_restart(
        &json!({
            "action": "recording_restart",
            "id": "record-restart-denied",
            "path": "/tmp/next.webm",
            "url": "https://evil.example/private"
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("evil.example"), "got: {}", error);
    assert!(error.contains("allowed domains"), "got: {}", error);
    assert!(state.recording_state.active);
    assert_eq!(state.recording_state.output_path, "/tmp/current.webm");
}

/// A browser-side attachment failure happens before ffmpeg opens the
/// destination, so an existing recording must remain untouched.
#[tokio::test]
#[ignore]
async fn e2e_recording_attach_failure_preserves_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let output_path = dir.path().join("existing.webm");
    fs::write(&output_path, b"existing recording").unwrap();

    let mut state = DaemonState::new();
    handle_launch(&json!({ "action": "launch", "headless": true }), &mut state)
        .await
        .expect("browser should launch");

    recording::recording_start(
        &mut state.recording_state,
        output_path.to_str().unwrap(),
        recording::RecordingOptions::default(),
    )
    .unwrap();
    let client = state.browser.as_ref().unwrap().client.clone();
    let error = state
        .start_recording_task(client, "invalid-recording-session".to_string())
        .await
        .expect_err("invalid session should fail attachment");
    let contents_after_failure = fs::read(&output_path);

    let _ = close_current_browser(&mut state).await;

    assert!(error.to_ascii_lowercase().contains("session"), "{error}");
    assert_eq!(
        contents_after_failure.unwrap(),
        b"existing recording",
        "a failed start must preserve the previous destination"
    );
}

/// A failed ffmpeg preflight preserves both the active recording and the
/// status published to stream and dashboard clients.
#[tokio::test]
#[ignore]
async fn e2e_recording_failed_restart_preserves_active_recording() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let guard = EnvGuard::new(&["PATH", "AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_SESSION"]);
    let original_path = std::env::var("PATH").unwrap_or_default();
    let socket_dir = tempfile::tempdir().unwrap();
    let empty_path = tempfile::tempdir().unwrap();
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().unwrap(),
    );
    guard.set("AGENT_BROWSER_SESSION", "failed-record-restart");

    let mut state = DaemonState::new();
    handle_launch(&json!({ "action": "launch", "headless": true }), &mut state)
        .await
        .expect("browser should launch");
    let status = handle_stream_enable(&json!({ "port": 0 }), &mut state)
        .await
        .expect("stream should start");
    let port = status["port"].as_u64().unwrap() as u16;
    let previous_path = socket_dir.path().join("previous.webm");
    handle_recording_start(
        &json!({
            "action": "recording_start",
            "path": previous_path.to_string_lossy()
        }),
        &mut state,
    )
    .await
    .expect("initial recording should start");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let restarted_path = socket_dir.path().join("restarted.webm");
    guard.set("PATH", empty_path.path().to_str().unwrap());
    let error = handle_recording_restart(
        &json!({
            "action": "recording_restart",
            "path": restarted_path.to_string_lossy()
        }),
        &mut state,
    )
    .await;
    let error = error.expect_err("restart should fail without ffmpeg");
    let active_after_failure = state.recording_state.active;

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("stream client should connect");
    let reported_recording = loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("status should arrive")
            .expect("stream should stay open")
            .expect("status should be readable");
        if let Message::Text(text) = message {
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "status" {
                break value["recording"].as_bool().unwrap();
            }
        }
    };

    guard.set("PATH", &original_path);
    let stop = handle_recording_stop(&mut state)
        .await
        .expect("preserved recording should still stop normally");
    let _ = ws.close(None).await;
    let _ = handle_stream_disable(&mut state).await;
    let _ = close_current_browser(&mut state).await;
    let _ = fs::remove_file(previous_path);

    assert!(error.contains("ffmpeg"), "{error}");
    assert!(
        active_after_failure,
        "failed replacement must leave the current recording active"
    );
    assert!(
        reported_recording,
        "stream clients must still see the preserved recording"
    );
    assert!(
        stop["frames"].as_u64().unwrap_or(0) > 0,
        "preserved recording should keep capturing frames"
    );
    assert!(
        !restarted_path.exists(),
        "failed preflight must not create the replacement output"
    );
}

#[tokio::test]
async fn test_stream_enable_disable_and_status_without_browser() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_SESSION"]);
    let socket_dir = unique_socket_dir("stream-runtime");
    fs::create_dir_all(&socket_dir).expect("socket dir should be created");
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.to_str().expect("socket dir should be utf-8"),
    );
    guard.set("AGENT_BROWSER_SESSION", "stream-runtime-session");

    let mut state = DaemonState::new();

    let disabled_status = handle_stream_status(&state)
        .await
        .expect("status should work before enable");
    assert_eq!(disabled_status["enabled"], false);
    assert_eq!(disabled_status["port"], Value::Null);
    assert_eq!(disabled_status["connected"], false);
    assert_eq!(disabled_status["screencasting"], false);

    let null_port_err = handle_stream_enable(&json!({ "port": null }), &mut state)
        .await
        .expect_err("an explicit null port should be rejected");
    assert!(
        null_port_err.contains("Invalid stream port"),
        "got: {null_port_err}"
    );
    assert!(state.stream_server.is_none());

    let enabled_status = handle_stream_enable(&json!({ "port": 0 }), &mut state)
        .await
        .expect("stream enable should succeed");
    let port = enabled_status["port"]
        .as_u64()
        .expect("runtime stream should report a bound port");
    assert!(port > 0, "runtime stream should bind a non-zero port");
    assert_eq!(enabled_status["enabled"], true);
    assert_eq!(enabled_status["connected"], false);
    assert_eq!(enabled_status["screencasting"], false);

    let stream_path = socket_dir.join("stream-runtime-session.stream");
    let port_file = fs::read_to_string(&stream_path).expect("stream metadata file should exist");
    assert_eq!(port_file.trim(), port.to_string());

    let running_server = state
        .stream_server
        .clone()
        .expect("stream server should be running");
    for cmd in [json!({}), json!({ "port": 0 }), json!({ "port": port })] {
        let repeated = handle_stream_enable(&cmd, &mut state)
            .await
            .unwrap_or_else(|err| panic!("repeated enable {cmd} should be idempotent: {err}"));
        assert_eq!(repeated["enabled"], true);
        assert_eq!(repeated["port"], port);
        assert!(
            Arc::ptr_eq(
                &running_server,
                state
                    .stream_server
                    .as_ref()
                    .expect("stream server should stay running")
            ),
            "repeated enable {cmd} should not rebind the stream server"
        );
        assert_eq!(
            fs::read_to_string(&stream_path)
                .expect("stream metadata should survive repeated enable")
                .trim(),
            port.to_string()
        );
    }

    let conflicting_port = if port == u64::from(u16::MAX) {
        port - 1
    } else {
        port + 1
    };
    let conflict_err = handle_stream_enable(&json!({ "port": conflicting_port }), &mut state)
        .await
        .expect_err("conflicting port should fail");
    assert!(
        conflict_err.contains(&format!("already running on port {}", port)),
        "got: {conflict_err}"
    );
    assert!(conflict_err.contains("disable first to change port"));

    for malformed in [
        json!({ "port": null }),
        json!({ "port": -1 }),
        json!({ "port": "8080" }),
        json!({ "port": 1.5 }),
        json!({ "port": 70000 }),
    ] {
        let err = handle_stream_enable(&malformed, &mut state)
            .await
            .expect_err("malformed port should fail");
        assert!(err.contains("Invalid stream port"), "got: {err}");
        assert!(
            Arc::ptr_eq(
                &running_server,
                state
                    .stream_server
                    .as_ref()
                    .expect("a rejected port should not disturb the running server")
            ),
            "rejected port {malformed} should not rebind the stream server"
        );
    }

    let status = handle_stream_status(&state)
        .await
        .expect("status should work after enable");
    assert_eq!(status["enabled"], true);
    assert_eq!(status["port"], port);

    let disabled = handle_stream_disable(&mut state)
        .await
        .expect("stream disable should succeed");
    assert_eq!(disabled["disabled"], true);
    assert!(
        !stream_path.exists(),
        "disabling runtime stream should remove the metadata file"
    );
    assert!(state.stream_server.is_none());
    assert!(state.stream_client.is_none());

    let final_status = handle_stream_status(&state)
        .await
        .expect("status should work after disable");
    assert_eq!(final_status["enabled"], false);
    assert_eq!(final_status["port"], Value::Null);

    let disable_err = handle_stream_disable(&mut state)
        .await
        .expect_err("duplicate disable should fail");
    assert!(disable_err.contains("not enabled"));

    let reenabled = handle_stream_enable(&json!({}), &mut state)
        .await
        .expect("stream enable should succeed again after disable");
    let reenabled_port = reenabled["port"]
        .as_u64()
        .expect("re-enabled runtime stream should report a bound port");
    assert!(reenabled_port > 0);
    assert_eq!(reenabled["enabled"], true);
    assert_eq!(
        fs::read_to_string(&stream_path)
            .expect("re-enabling should rewrite the stream metadata")
            .trim(),
        reenabled_port.to_string()
    );

    let reenabled_disable = handle_stream_disable(&mut state)
        .await
        .expect("stream disable should succeed after re-enable");
    assert_eq!(reenabled_disable["disabled"], true);
    assert!(state.stream_server.is_none());
    assert!(state.stream_client.is_none());
    assert!(!stream_path.exists());

    let _ = fs::remove_dir_all(&socket_dir);
}

#[tokio::test]
async fn test_stream_disable_preserves_existing_screencast_state() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_SESSION"]);
    let socket_dir = unique_socket_dir("stream-preserve-screencast");
    fs::create_dir_all(&socket_dir).expect("socket dir should be created");
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.to_str().expect("socket dir should be utf-8"),
    );
    guard.set(
        "AGENT_BROWSER_SESSION",
        "stream-preserve-screencast-session",
    );

    let mut state = DaemonState::new();
    handle_stream_enable(&json!({ "port": 0 }), &mut state)
        .await
        .expect("stream enable should succeed");
    state.screencasting = true;

    let disabled = handle_stream_disable(&mut state)
        .await
        .expect("stream disable should succeed");
    assert_eq!(disabled["disabled"], true);
    assert!(
        state.screencasting,
        "stream disable should not clear an independently managed screencast state"
    );

    let _ = fs::remove_dir_all(&socket_dir);
}

#[tokio::test]
async fn test_stream_disable_clears_state_when_stream_file_removal_fails() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_SESSION"]);
    let socket_dir = unique_socket_dir("stream-disable-cleanup");
    fs::create_dir_all(&socket_dir).expect("socket dir should be created");
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.to_str().expect("socket dir should be utf-8"),
    );
    guard.set("AGENT_BROWSER_SESSION", "stream-disable-cleanup-session");

    let mut state = DaemonState::new();
    handle_stream_enable(&json!({ "port": 0 }), &mut state)
        .await
        .expect("stream enable should succeed");

    let stream_path = socket_dir.join("stream-disable-cleanup-session.stream");
    fs::remove_file(&stream_path).expect("stream metadata file should exist");
    fs::create_dir(&stream_path).expect("directory should force remove_stream_file failure");

    let err = handle_stream_disable(&mut state)
        .await
        .expect_err("stream disable should surface file removal failure");
    assert!(err.contains("Failed to remove stream metadata"));
    assert!(
        state.stream_server.is_none(),
        "stream disable should clear stream_server even when metadata cleanup fails"
    );
    assert!(
        state.stream_client.is_none(),
        "stream disable should clear stream_client even when metadata cleanup fails"
    );

    let _ = fs::remove_dir_all(&socket_dir);
}

#[tokio::test]
async fn test_stream_enable_port_conflict_returns_error() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_SESSION"]);
    let socket_dir = unique_socket_dir("stream-port-conflict");
    fs::create_dir_all(&socket_dir).expect("socket dir should be created");
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.to_str().expect("socket dir should be utf-8"),
    );
    guard.set("AGENT_BROWSER_SESSION", "stream-port-conflict-session");

    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("test should reserve an ephemeral port");
    let port = listener
        .local_addr()
        .expect("listener should have local addr")
        .port();

    let mut state = DaemonState::new();
    let err = handle_stream_enable(&json!({ "port": port }), &mut state)
        .await
        .expect_err("conflicting port should fail");
    assert!(err.contains("Failed to bind stream server"));
    assert!(state.stream_server.is_none());
    assert!(state.stream_client.is_none());
    assert!(
        !socket_dir
            .join("stream-port-conflict-session.stream")
            .exists(),
        "failed enable should not leave stale metadata behind"
    );

    drop(listener);
    let _ = fs::remove_dir_all(&socket_dir);
}

fn webmcp_tool(name: &str, origin: &str) -> webmcp::ToolRecord {
    webmcp::ToolRecord {
        name: name.to_string(),
        description: String::new(),
        input_schema: json!({}),
        annotations: json!({}),
        origin: origin.to_string(),
        frame_id: "frame-1".to_string(),
        backend_node_id: None,
    }
}

#[test]
fn test_browser_responses_include_current_webmcp_tools() {
    let tools = vec![webmcp_tool("search", "https://example.com")];
    for action in [
        "launch",
        "navigate",
        "click",
        "fill",
        "snapshot",
        "evaluate",
        "wait",
        "back",
        "reload",
        "tab_new",
        "tab_switch",
        "webmcp_invoke",
        "webmcp_result",
    ] {
        let mut resp = success_response("cmd", json!({"text": "unchanged"}));
        attach_webmcp_availability_from_tools(
            &mut resp,
            action,
            &tools,
            None,
            &mut webmcp::RuntimeState::default(),
            "session",
        );
        assert_eq!(resp["data"]["webmcp"]["toolCount"], 1, "{action}");
        assert_eq!(
            resp["data"]["webmcp"]["tools"][0]["name"], "search",
            "{action}"
        );
        assert!(resp["data"]["webmcp"]["tools"][0]
            .get("inputSchema")
            .is_none());
        assert_eq!(resp["data"]["text"], "unchanged");
    }
}

#[test]
fn test_empty_catalog_replaces_stale_tools_even_after_action_error() {
    let mut resp = error_response("cmd", "click failed");
    let mut runtime = webmcp::RuntimeState::default();
    runtime.context_update("session", &[webmcp_tool("search", "https://example.com")]);
    attach_webmcp_availability_from_tools(&mut resp, "click", &[], None, &mut runtime, "session");
    let mut subsequent = error_response("cmd", "click failed");
    let original = subsequent.clone();
    attach_webmcp_availability_from_tools(
        &mut subsequent,
        "click",
        &[],
        None,
        &mut runtime,
        "session",
    );
    assert_eq!(subsequent, original);
    assert_eq!(resp["success"], false);
    assert_eq!(resp["error"], "click failed");
    assert_eq!(resp["data"]["webmcp"]["status"], "ready");
    assert_eq!(resp["data"]["webmcp"]["available"], false);
    assert_eq!(resp["data"]["webmcp"]["tools"], json!([]));
}

#[test]
fn test_administrative_responses_do_not_discover_page_tools() {
    for action in [
        "close",
        "auth_list",
        "state_show",
        "read",
        "session_info",
        "webmcp_list",
        "deny",
    ] {
        let mut resp = success_response("cmd", json!({}));
        let expected = resp.clone();
        attach_webmcp_availability_from_tools(
            &mut resp,
            action,
            &[],
            None,
            &mut webmcp::RuntimeState::default(),
            "session",
        );
        assert_eq!(resp, expected, "{action}");
    }
}

#[test]
fn test_proactive_catalog_excludes_disallowed_origins() {
    let mut resp = success_response("cmd", json!({}));
    let tools = vec![
        webmcp_tool("search", "https://allowed.example"),
        webmcp_tool("secret", "https://blocked.example"),
    ];
    let mut runtime = webmcp::RuntimeState::default();
    runtime.update_main_frame("session", "frame-1", "https://allowed.example");
    attach_webmcp_availability_from_tools(
        &mut resp,
        "snapshot",
        &tools,
        Some(&DomainFilter::new("allowed.example")),
        &mut runtime,
        "session",
    );
    assert_eq!(resp["data"]["webmcp"]["toolCount"], 1);
    assert!(!resp.to_string().contains("secret"));
    assert!(!resp.to_string().contains("blocked.example"));
}

#[test]
fn test_proactive_catalog_excludes_unverified_frames_under_an_allowlist() {
    let mut runtime = webmcp::RuntimeState::default();
    runtime.update_main_frame("session", "frame-1", "https://allowed.example");
    // The child frame never appears in a frame tree, so its tool only has
    // the page origin for display.
    runtime.apply_tools_added(
        "session",
        &json!({"tools": [
            {"name": "top", "frameId": "frame-1"},
            {"name": "child", "frameId": "child-frame"},
        ]}),
        "https://allowed.example",
    );
    let tools = runtime.tools("session").unwrap();
    assert_eq!(
        tools
            .iter()
            .find(|tool| tool.name == "child")
            .unwrap()
            .origin,
        "https://allowed.example"
    );

    let mut resp = success_response("cmd", json!({}));
    attach_webmcp_availability_from_tools(
        &mut resp,
        "snapshot",
        &tools,
        Some(&DomainFilter::new("allowed.example")),
        &mut runtime,
        "session",
    );

    assert_eq!(resp["data"]["webmcp"]["toolCount"], 1);
    assert_eq!(resp["data"]["webmcp"]["tools"][0]["name"], "top");
    assert!(
        !resp.to_string().contains("child"),
        "an unverified frame must not be advertised under an allowlist"
    );
}

/// A mock external browser that serves the `collect_webmcp_tools` path:
/// page context, an optional frame tree, and the WebMCP handshake.
struct WebmcpMock {
    /// When false, `Page.getFrameTree` fails.
    frame_tree_ok: std::sync::Arc<std::sync::Mutex<bool>>,
    /// How long `WebMCP.enable` takes to answer, for a busy renderer.
    enable_delay: std::sync::Arc<std::sync::Mutex<Option<std::time::Duration>>>,
    methods: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl WebmcpMock {
    fn count(&self, method: &str) -> usize {
        self.methods
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.as_str() == method)
            .count()
    }

    fn fail_frame_tree(&self) {
        *self.frame_tree_ok.lock().unwrap() = false;
    }

    fn delay_enable(&self, delay: std::time::Duration) {
        *self.enable_delay.lock().unwrap() = Some(delay);
    }
}

async fn webmcp_collect_state() -> (IsolatedEnv, DaemonState, WebmcpMock) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    let methods: Arc<Mutex<Vec<String>>> = Arc::default();
    let frame_tree_ok = Arc::new(Mutex::new(true));
    let enable_delay: Arc<Mutex<Option<std::time::Duration>>> = Arc::new(Mutex::new(None));
    let recorded = methods.clone();
    let tree_ok = frame_tree_ok.clone();
    let enable_delay_for_server = enable_delay.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());

    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut tx, mut rx) = ws.split();
        while let Some(message) = rx.next().await {
            let text = match message {
                Ok(Message::Text(text)) => text,
                Ok(Message::Ping(payload)) => {
                    let _ = tx.send(Message::Pong(payload)).await;
                    continue;
                }
                _ => continue,
            };
            let Ok(command) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(id) = command["id"].as_u64() else {
                continue;
            };
            let method = command["method"].as_str().unwrap_or("").to_string();
            let session = command["sessionId"].as_str().unwrap_or("").to_string();
            recorded.lock().unwrap().push(method.clone());
            let reply = match method.as_str() {
                "Target.getTargets" => json!({
                    "id": id,
                    "result": { "targetInfos": [{
                        "targetId": "T1",
                        "type": "page",
                        "title": "T1",
                        "url": "https://example.test/",
                        "attached": true,
                    }]},
                }),
                "Target.attachToTarget" => {
                    json!({ "id": id, "result": { "sessionId": "S-T1" } })
                }
                "Runtime.evaluate" => json!({
                    "id": id,
                    "result": { "result": { "type": "string", "value": "https://example.test/" } },
                }),
                "Page.getFrameTree" => {
                    if *tree_ok.lock().unwrap() {
                        json!({
                            "id": id,
                            "result": { "frameTree": {
                                "frame": { "id": "F-TOP", "url": "https://example.test/" },
                            }},
                        })
                    } else {
                        json!({
                            "id": id,
                            "error": { "code": -32000, "message": "frame tree unavailable" },
                        })
                    }
                }
                "WebMCP.enable" => {
                    // A busy renderer answers late; the explicit discovery
                    // window must outlast the optional probe window.
                    let delay = *enable_delay_for_server.lock().unwrap();
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    }
                    // Announce one tool in the page frame and one in a child
                    // frame no frame tree confirms, then answer the handshake.
                    for frame_id in ["F-TOP", "F-CHILD"] {
                        let event = json!({
                            "method": "WebMCP.toolsAdded",
                            "params": { "tools": [{ "name": frame_id.to_ascii_lowercase(), "frameId": frame_id }] },
                            "sessionId": session,
                        });
                        let _ = tx.send(Message::Text(event.to_string())).await;
                    }
                    json!({ "id": id, "result": {} })
                }
                _ => json!({ "id": id, "result": {} }),
            };
            let _ = tx.send(Message::Text(reply.to_string())).await;
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    browser.add_page(tab_page(1, "T1"));
    let (isolated, mut state) = isolated_state();
    state.engine = "chrome".into();
    state.policy = None;
    state.confirm_actions = None;
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);
    (
        isolated,
        state,
        WebmcpMock {
            frame_tree_ok,
            enable_delay,
            methods,
        },
    )
}

#[tokio::test]
async fn collect_webmcp_tools_probes_once_then_fails_closed() {
    let (_isolated, mut state, mock) = webmcp_collect_state().await;

    // (a) The first call runs the probe: frame tree plus handshake.
    let tools = super::super::collect_webmcp_tools(&mut state)
        .await
        .unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["f-child", "f-top"],
        "the probe path collects both tools"
    );
    assert_eq!(mock.count("WebMCP.enable"), 1, "the probe enables WebMCP");
    assert_eq!(mock.count("Page.getFrameTree"), 1);
    assert_eq!(
        state.webmcp.observations.get("S-T1"),
        Some(&Ok(())),
        "the session is observed as enabled"
    );

    // (b) An observed session skips the handshake and only refreshes the tree.
    let tools = super::super::collect_webmcp_tools(&mut state)
        .await
        .unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(
        mock.count("WebMCP.enable"),
        1,
        "an enabled session must not re-run the short probe"
    );
    assert_eq!(mock.count("Page.getFrameTree"), 2);

    // (c) An allowlist trusts only a frame origin a tree confirmed. The child
    // tool's displayed origin is the page origin, but no tree lists it.
    *state.domain_filter.write().await = Some(DomainFilter::new("example.test"));
    let tools = super::super::collect_webmcp_tools(&mut state)
        .await
        .unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["f-top"],
        "an unverified child frame is dropped from list and invoke"
    );

    // (d) No fresh tree means nothing is verified: fail closed.
    mock.fail_frame_tree();
    let tools = super::super::collect_webmcp_tools(&mut state)
        .await
        .unwrap();
    assert!(
        tools.is_empty(),
        "a failed frame tree must not keep stale verified origins trusted: {tools:?}"
    );
    assert!(
        !state.webmcp.has_verified_origin("S-T1", "F-TOP", "f-top"),
        "the cached frame origin is cleared"
    );
}

/// A busy renderer that answers `WebMCP.enable` after the optional 1s init
/// window still exposes the domain on an explicit `webmcp list`.
#[tokio::test]
async fn collect_webmcp_tools_outlasts_a_busy_renderer() {
    let (_isolated, mut state, mock) = webmcp_collect_state().await;
    mock.delay_enable(std::time::Duration::from_millis(1_200));

    let started = std::time::Instant::now();
    let tools = super::super::collect_webmcp_tools(&mut state)
        .await
        .expect("a slow handshake on webmcp list must not read as unsupported");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(1_200),
        "the probe must wait for the delayed handshake: {:?}",
        started.elapsed()
    );
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["f-child", "f-top"],
        "a handshake slower than the init window still exposes WebMCP"
    );
    assert_eq!(
        state.webmcp.observations.get("S-T1"),
        Some(&Ok(())),
        "the slow session is observed as enabled"
    );
}

#[tokio::test]
async fn test_navigation_does_not_advertise_when_webmcp_is_disabled() {
    let mut state = DaemonState::new();
    state.engine = "chrome".to_string();
    state.webmcp_enabled = false;
    let mut resp = success_response("cmd-webmcp", json!({"url": "https://example.com"}));
    let expected = resp.clone();

    attach_webmcp_availability(&mut resp, "navigate", &mut state).await;

    assert_eq!(resp, expected);
}

#[test]
fn unsupported_event_group_is_a_precondition_code() {
    let error = "unsupported_event_group: the browser did not accept a subscription to log.entryAdded; console messages cannot be captured";
    assert_eq!(
        crate::native::browser::precondition_code(error),
        Some("unsupported_event_group")
    );
    let response = error_response("1", error);
    assert_eq!(response["success"], false);
    assert_eq!(response["code"], "unsupported_event_group");
}

#[test]
fn test_check_upload_files_by_browser_location() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.txt");
    std::fs::write(&real, "x").unwrap();
    let real = real.to_string_lossy().into_owned();
    let ghost = dir.path().join("ghost.txt").to_string_lossy().into_owned();
    let folder = dir.path().to_string_lossy().into_owned();

    assert_eq!(
        check_upload_files(std::slice::from_ref(&real), false),
        Ok(None)
    );
    // A directory is a valid `webkitdirectory` upload.
    assert_eq!(check_upload_files(&[folder], false), Ok(None));
    let err = check_upload_files(&[real.clone(), ghost.clone()], false).unwrap_err();
    assert_eq!(
        crate::native::browser::precondition_code(&err),
        Some("file_not_found")
    );
    let warning = check_upload_files(&[real, ghost.clone()], true)
        .unwrap()
        .unwrap();
    assert!(warning.contains(&ghost));
}
