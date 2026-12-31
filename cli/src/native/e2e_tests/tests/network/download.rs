use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::evaluate_value;
use super::e2e_fixture_site;

#[tokio::test]
#[ignore]
async fn e2e_wait_download_claims_a_finished_download_and_moves_it() {
    let dir = tempfile::tempdir().unwrap();
    let download_dir = dir.path().join("downloads");
    let dest = dir.path().join("out").join("report.bin");
    let mut state = DaemonState::new();

    for cmd in [
        json!({ "id": "1", "action": "launch", "headless": true,
                "downloadPath": download_dir.to_string_lossy() }),
        json!({ "id": "2", "action": "navigate", "url":
                "data:text/html,<a id=dl download=report.bin href='data:application/octet-stream,report'>dl</a>" }),
        json!({ "id": "3", "action": "evaluate", "script": "document.getElementById('dl').click()" }),
    ] {
        assert_success(&execute_command(&cmd, &mut state).await);
    }

    // Let the download finish before the wait arrives, which used to time out.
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

    let resp = execute_command(
        &json!({ "id": "4", "action": "waitfordownload", "path": dest.to_string_lossy(), "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["path"], json!(dest.to_string_lossy()));
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "report");
    assert!(!saved.exists(), "the file is moved, not copied");

    let resp = execute_command(
        &json!({ "id": "5", "action": "waitfordownload", "timeout": 1000 }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "a download is claimed only once");

    execute_command(&json!({ "id": "6", "action": "close" }), &mut state).await;
}

/// A PDF the allowlist permits opens in Chrome's viewer, both directly and from
/// a link on an allowed page, and the list still blocks every other domain
/// (#2715).
#[tokio::test]
#[ignore]
async fn e2e_pdf_navigation_loads_under_allowed_domains() {
    let site = e2e_fixture_site().await;
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "1", "action": "launch", "headless": true,
                "allowedDomains": ["127.0.0.1"],
            }),
            &mut state,
        )
        .await,
    );

    // Direct navigation to the PDF.
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": format!("{}/cat.pdf", site.origin) }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let mut content_type = Value::Null;
    for _ in 0..50 {
        content_type = evaluate_value(&mut state, "document.contentType").await;
        if content_type == json!("application/pdf") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        content_type,
        json!("application/pdf"),
        "the PDF viewer must load the document: {}",
        serde_json::to_string_pretty(&resp).unwrap_or_default()
    );
    assert_eq!(
        evaluate_value(&mut state, "location.pathname").await,
        json!("/cat.pdf"),
        "the tab must stay on the PDF instead of falling back to about:blank"
    );
    assert!(site.hits("/cat.pdf") > 0, "the browser fetched the PDF");

    // Clicking a PDF link on an allowed page opens it too.
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "navigate", "url": format!("{}/", site.origin) }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "click", "selector": "#p" }),
            &mut state,
        )
        .await,
    );
    let mut content_type = Value::Null;
    for _ in 0..50 {
        content_type = evaluate_value(&mut state, "document.contentType").await;
        if content_type == json!("application/pdf")
            && evaluate_value(&mut state, "location.pathname").await == json!("/cat.pdf")
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(content_type, json!("application/pdf"));
    assert_eq!(
        evaluate_value(&mut state, "location.pathname").await,
        json!("/cat.pdf")
    );

    // The allowlist is still enforced: a host outside it cannot be navigated to.
    let refused = execute_command(
        &json!({ "id": "5", "action": "navigate", "url": "http://localhost:1/blocked" }),
        &mut state,
    )
    .await;
    let error = serde_json::to_string(&refused).unwrap_or_default();
    assert_eq!(refused["success"], false, "{error}");
    assert!(
        error.contains("is not in the allowed domains list"),
        "{error}"
    );

    // ... nor fetched from an allowed page.
    assert_success(
        &execute_command(
            &json!({
                "id": "6", "action": "evaluate",
                "script": "window.__probe = 'pending'; fetch('http://localhost:1/x').then(\
                           function () { window.__probe = 'allowed'; }, \
                           function () { window.__probe = 'blocked'; });"
            }),
            &mut state,
        )
        .await,
    );
    let mut probe = Value::Null;
    for _ in 0..50 {
        probe = evaluate_value(&mut state, "window.__probe").await;
        if probe != json!("pending") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        probe,
        json!("blocked"),
        "the allowlist must block the fetch"
    );

    execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    site.server.abort();
}
