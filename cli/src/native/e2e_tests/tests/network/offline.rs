use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::evaluate_value;
use super::e2e_fixture_site;

/// `set offline on` fails an `<a download>` the way it fails `fetch`: the server
/// never sees the request and nothing is saved. Turning offline off lets the
/// same click download normally (#2882).
#[tokio::test]
#[ignore]
async fn e2e_offline_blocks_anchor_downloads() {
    let site = e2e_fixture_site().await;
    let dir = tempfile::tempdir().unwrap();
    let download_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "1", "action": "launch", "headless": true,
                "downloadPath": download_dir.to_string_lossy()
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", site.origin) }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "offline", "offline": true }),
            &mut state,
        )
        .await,
    );
    let before = site.hits("/file.txt");
    assert_success(
        &execute_command(
            &json!({
                "id": "4", "action": "evaluate",
                "script": "document.getElementById('d').click()"
            }),
            &mut state,
        )
        .await,
    );

    // The click's own fetch proves offline emulation really is on.
    let mut status = Value::Null;
    for _ in 0..50 {
        status = evaluate_value(&mut state, "document.getElementById('s').textContent").await;
        if status == json!("fetch failed") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(status, json!("fetch failed"), "offline mode is on");

    assert!(
        !download_dir.join("file.txt").exists(),
        "an offline download must not be saved"
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        site.hits("/file.txt"),
        before,
        "an offline download must never reach the server"
    );
    assert!(!download_dir.join("file.txt").exists());

    assert_success(
        &execute_command(
            &json!({ "id": "6", "action": "offline", "offline": false }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "7", "action": "evaluate",
                "script": "document.getElementById('d').click()"
            }),
            &mut state,
        )
        .await,
    );

    let saved = download_dir.join("file.txt");
    for _ in 0..50 {
        if saved.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        saved.exists(),
        "the download must be saved once offline is off"
    );
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "secret-bytes\n");
    assert!(
        site.hits("/file.txt") > before,
        "the server must see the download once offline is off"
    );

    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    site.server.abort();
}

/// `set offline on` reaches every tab the session controls: both tabs lose
/// `fetch` and `<a download>`, and one `set offline off` from the second tab
/// restores both (#2882).
#[tokio::test]
#[ignore]
async fn e2e_offline_applies_to_every_tab() {
    let site = e2e_fixture_site().await;
    let dir = tempfile::tempdir().unwrap();
    let download_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "1", "action": "launch", "headless": true,
                "downloadPath": download_dir.to_string_lossy()
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", site.origin) }),
            &mut state,
        )
        .await,
    );
    let opened = execute_command(
        &json!({ "id": "3", "action": "tab_new", "url": format!("{}/", site.origin) }),
        &mut state,
    )
    .await;
    assert_success(&opened);
    assert_eq!(get_data(&opened)["tabId"], json!("t2"));

    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "offline", "offline": true }),
            &mut state,
        )
        .await,
    );

    for tab in ["t1", "t2"] {
        assert_success(
            &execute_command(
                &json!({ "id": format!("switch-{tab}"), "action": "tab_switch", "tabId": tab }),
                &mut state,
            )
            .await,
        );
        let before = site.hits("/file.txt");
        let clicked = execute_command(
            &json!({
                "id": format!("click-{tab}"), "action": "evaluate",
                "script": "document.getElementById('d').click()"
            }),
            &mut state,
        )
        .await;
        assert_success(&clicked);
        let mut status = Value::Null;
        for _ in 0..50 {
            status = evaluate_value(&mut state, "document.getElementById('s').textContent").await;
            if status == json!("fetch failed") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(status, json!("fetch failed"), "tab {tab} is offline");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            site.hits("/file.txt"),
            before,
            "tab {tab} must not download while offline"
        );
    }
    assert!(
        !download_dir.join("file.txt").exists(),
        "neither tab may save a download while offline"
    );

    // Turning offline off from the second tab has to restore the first one too.
    assert_success(
        &execute_command(
            &json!({ "id": "back", "action": "tab_switch", "tabId": "t2" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "5", "action": "offline", "offline": false }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "6", "action": "tab_switch", "tabId": "t1" }),
            &mut state,
        )
        .await,
    );

    let before = site.hits("/file.txt");
    assert_success(
        &execute_command(
            &json!({
                "id": "7", "action": "evaluate",
                "script": "document.getElementById('d').click()"
            }),
            &mut state,
        )
        .await,
    );
    let saved = download_dir.join("file.txt");
    for _ in 0..50 {
        if saved.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        saved.exists(),
        "the first tab downloads again once both tabs are back online"
    );
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "secret-bytes\n");
    assert!(site.hits("/file.txt") > before);

    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    site.server.abort();
}

/// A mocked route answers a download before offline mode can fail it, so the
/// mocked file still saves with no server hit, while an unmocked download on
/// the same page fails (#2882).
#[tokio::test]
#[ignore]
async fn e2e_offline_keeps_mocked_downloads_and_fails_unmocked_ones() {
    let site = e2e_fixture_site().await;
    let dir = tempfile::tempdir().unwrap();
    let download_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "1", "action": "launch", "headless": true,
                "downloadPath": download_dir.to_string_lossy()
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", site.origin) }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "3", "action": "route", "url": "*/file.txt",
                "response": { "status": 200, "body": "mocked-file" }
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "offline", "offline": true }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({
                "id": "5", "action": "evaluate",
                "script": "document.getElementById('d').click()"
            }),
            &mut state,
        )
        .await,
    );
    let mocked = download_dir.join("file.txt");
    for _ in 0..50 {
        if mocked.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(mocked.exists(), "the mocked download still saves offline");
    assert_eq!(std::fs::read_to_string(&mocked).unwrap(), "mocked-file");
    assert_eq!(
        site.hits("/file.txt"),
        0,
        "a mocked download never reaches the server"
    );

    assert_success(
        &execute_command(
            &json!({
                "id": "6", "action": "evaluate",
                "script": "document.getElementById('u').click()"
            }),
            &mut state,
        )
        .await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !download_dir.join("unmocked.txt").exists(),
        "an unmocked download must fail offline"
    );
    assert_eq!(site.hits("/unmocked.txt"), 0);

    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    site.server.abort();
}

/// A popup the page opens while offline starts offline: it is its own tab, and
/// its download is failed instead of reaching the server (#2882).
#[tokio::test]
#[ignore]
async fn e2e_offline_blocks_a_page_opened_popup_download() {
    let site = e2e_fixture_site().await;
    let dir = tempfile::tempdir().unwrap();
    let download_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "1", "action": "launch", "headless": true,
                "downloadPath": download_dir.to_string_lossy()
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", site.origin) }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "offline", "offline": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "4", "action": "evaluate",
                "script": "document.getElementById('o').click()"
            }),
            &mut state,
        )
        .await,
    );

    // The popup is a tab of its own. It opens blank because it opened offline.
    let mut popup = String::new();
    for _ in 0..50 {
        let listed = execute_command(&json!({ "id": "5", "action": "tab_list" }), &mut state).await;
        assert_success(&listed);
        let tabs = get_data(&listed)["tabs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(other) = tabs
            .iter()
            .find(|tab| tab["tabId"] != json!("t1"))
            .and_then(|tab| tab["tabId"].as_str())
        {
            popup = other.to_string();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(!popup.is_empty(), "the page opened a second tab");

    assert_success(
        &execute_command(
            &json!({ "id": "6", "action": "tab_switch", "tabId": &popup }),
            &mut state,
        )
        .await,
    );
    let click = format!(
        "document.body.innerHTML = '<a id=\"d\" href=\"{}/file.txt\" download=\"file.txt\">get</a>'; \
         document.getElementById('d').click(); 'clicked'",
        site.origin
    );
    assert_success(
        &execute_command(
            &json!({ "id": "7", "action": "evaluate", "script": click }),
            &mut state,
        )
        .await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !download_dir.join("file.txt").exists(),
        "the popup must not download while offline"
    );
    assert_eq!(
        site.hits("/file.txt"),
        0,
        "the popup's offline download must never reach the server"
    );

    // The same click downloads once the session is back online.
    assert_success(
        &execute_command(
            &json!({ "id": "8", "action": "offline", "offline": false }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "9", "action": "evaluate",
                "script": "document.getElementById('d').click()"
            }),
            &mut state,
        )
        .await,
    );
    let saved = download_dir.join("file.txt");
    for _ in 0..50 {
        if saved.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(saved.exists(), "the popup downloads once online");
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "secret-bytes\n");

    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    site.server.abort();
}
