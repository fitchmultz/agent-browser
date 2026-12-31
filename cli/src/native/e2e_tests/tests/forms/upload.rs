use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data, native_test_fixture_url};
use super::super::{binding_test_env, launch_binding_host};

#[tokio::test]
#[ignore]
async fn e2e_upload_with_ref_selector() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": native_test_fixture_url("upload_probe") }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(&json!({ "id": "3", "action": "snapshot" }), &mut state).await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();

    // Match by label text, not by role which may vary across Chrome versions
    let file_input_ref = snapshot
        .lines()
        .filter_map(|line| {
            if line.contains("Choose file") && line.contains("ref=") {
                let start = line.find("ref=")? + 4;
                let end = line[start..].find(']')? + start;
                Some(line[start..end].to_string())
            } else {
                None
            }
        })
        .next()
        .expect("Snapshot should contain the file input with a ref");

    let tmp = std::env::temp_dir().join(format!("ab-upload-ref-{}.txt", std::process::id()));
    std::fs::write(&tmp, "test").unwrap();

    let resp = execute_command(
        &json!({ "id": "4", "action": "upload", "selector": file_input_ref, "files": [tmp.to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["uploaded"], 1);

    let _ = std::fs::remove_file(&tmp);
    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_upload_with_css_selector() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": native_test_fixture_url("upload_probe") }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let tmp = std::env::temp_dir().join(format!("ab-upload-css-{}.txt", std::process::id()));
    std::fs::write(&tmp, "test").unwrap();

    let resp = execute_command(
        &json!({ "id": "3", "action": "upload", "selector": "#fileInput", "files": [tmp.to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["uploaded"], 1);

    let _ = std::fs::remove_file(&tmp);
    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_upload_rejects_unmet_preconditions() {
    let mut state = DaemonState::new();

    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": native_test_fixture_url("upload_probe") }),
            &mut state,
        )
        .await,
    );

    let missing = std::env::temp_dir().join(format!("ab-upload-ghost-{}.txt", std::process::id()));
    let resp = execute_command(
        &json!({ "id": "3", "action": "upload", "selector": "#fileInput", "files": [missing.to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(resp["code"], "file_not_found", "{resp}");

    let real = std::env::temp_dir().join(format!("ab-upload-real-{}.txt", std::process::id()));
    std::fs::write(&real, "test").unwrap();
    let resp = execute_command(
        &json!({ "id": "4", "action": "upload", "selector": "#result", "files": [real.to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(resp["code"], "not_file_input", "{resp}");

    let _ = std::fs::remove_file(&real);
    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_upload_attaches_content_and_directories() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    let page = "data:text/html,<input type=file id=f><input type=file id=d webkitdirectory>";
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": page }),
            &mut state,
        )
        .await,
    );

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("real.txt");
    std::fs::write(&file, "hello world\n").unwrap();
    let resp = execute_command(
        &json!({ "id": "3", "action": "upload", "selector": "#f", "files": [file.to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "4", "action": "evaluate", "script": "document.querySelector('#f').files[0].size" }),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], 12, "{resp}");

    let resp = execute_command(
        &json!({ "id": "5", "action": "upload", "selector": "#d", "files": [dir.path().to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "6", "action": "wait", "function": "document.querySelector('#d').files.length === 1", "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "7", "action": "evaluate", "script": "document.querySelector('#d').files.length" }),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], 1, "{resp}");

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

/// A session whose `--cdp` setting names a non-local browser treats it as
/// remote: a path missing on this host only warns.
#[tokio::test]
#[ignore]
async fn e2e_upload_over_cdp_setting_treats_non_local_browser_as_remote() {
    let (guard, _dir) = binding_test_env();
    let (mut host, ws_url) = launch_binding_host(&guard).await;
    let ws_url = ws_url.replacen("127.0.0.1", "0.0.0.0", 1);
    assert!(ws_url.contains("0.0.0.0"), "{ws_url}");

    guard.set("AGENT_BROWSER_SESSION", "e2e-upload-cdp-client");
    let mut state = DaemonState::new();
    let page = "data:text/html,<input type=file id=f>";
    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "navigate",
            "url": page,
            "settings": { "cdp": ws_url }
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let missing =
        std::env::temp_dir().join(format!("ab-upload-cdp-ghost-{}.txt", std::process::id()));
    let resp = execute_command(
        &json!({ "id": "2", "action": "upload", "selector": "#f", "files": [missing.to_string_lossy()] }),
        &mut state,
    )
    .await;
    assert_ne!(resp["code"], "file_not_found", "{resp}");
    assert!(resp["warning"].is_string(), "{resp}");

    let _ = execute_command(&json!({ "id": "98", "action": "close" }), &mut state).await;
    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut host).await;
}
