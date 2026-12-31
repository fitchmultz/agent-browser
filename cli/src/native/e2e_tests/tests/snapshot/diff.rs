use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data, native_test_fixture_url};

#[tokio::test]
#[ignore]
async fn e2e_diff_snapshot() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": native_test_fixture_url("snapshot_diff_probe")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Take a snapshot and use it as baseline for diff
    let resp = execute_command(&json!({ "id": "3", "action": "snapshot" }), &mut state).await;
    assert_success(&resp);
    let baseline = get_data(&resp)["snapshot"].as_str().unwrap().to_string();
    assert!(baseline.starts_with("- button \"Primary action\" [ref=e1]"));
    let baseline_dir = tempfile::tempdir().unwrap();
    let baseline_path = baseline_dir.path().join("baseline.txt");
    std::fs::write(&baseline_path, format!("{}\n", baseline)).unwrap();

    // A failed diff must preserve the refs from the last successful snapshot.
    let resp = execute_command(
        &json!({
            "id": "4",
            "action": "diff_snapshot",
            "baseline": baseline_path,
            "selector": "#missing"
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false);
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("did not match any element"));

    let resp = execute_command(
        &json!({ "id": "5", "action": "click", "selector": "e1" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Repeated diffs preserve document refs and report no content changes.
    for id in ["6", "7"] {
        let resp = execute_command(
            &json!({ "id": id, "action": "diff_snapshot", "baseline": baseline_path }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        let data = get_data(&resp);
        assert_eq!(data["changed"], false);
        assert_eq!(data["additions"], 0);
        assert_eq!(data["removals"], 0);
        assert_eq!(data["diff"], "");
    }

    // Modify the page
    let resp = execute_command(
        &json!({
            "id": "8",
            "action": "evaluate",
            "script": "document.querySelector('#primary-action').textContent = 'Updated action'"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Diff against baseline
    let resp = execute_command(
        &json!({ "id": "9", "action": "diff_snapshot", "baseline": baseline_path }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let data = get_data(&resp);
    assert_eq!(
        data["changed"], true,
        "Diff should detect the button change"
    );
    assert_eq!(data["additions"], 1);
    assert_eq!(data["removals"], 1);
    assert!(data["diff"].as_str().unwrap().contains("Updated action"));

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_diff_url_aligns_refs_after_snapshot() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let stale_url = "data:text/html,<button id='stale-action'>Stale action</button>";
    let url = native_test_fixture_url("snapshot_diff_probe");
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": stale_url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Populate refs that must be invalidated once the URL diff starts navigating.
    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "snapshot",
            "selector": "#stale-action"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert!(state.ref_map.get("e1").is_some());

    let resp = execute_command(
        &json!({
            "id": "4",
            "action": "diff_url",
            "url1": url,
            "url2": "http://[invalid"
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false);
    assert!(state.ref_map.entries_sorted().is_empty());

    let resp = execute_command(
        &json!({
            "id": "5",
            "action": "evaluate",
            "script": "document.querySelector('#primary-action')?.textContent"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], "Primary action");

    let resp = execute_command(
        &json!({ "id": "6", "action": "click", "selector": "e1" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false);
    assert!(resp["error"].as_str().unwrap().contains("Unknown ref: e1"));

    // Populate the session ref map before comparing the same URL to itself.
    let resp = execute_command(&json!({ "id": "7", "action": "snapshot" }), &mut state).await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "8",
            "action": "diff_url",
            "url1": url,
            "url2": url
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let data = get_data(&resp);
    assert_eq!(data["diff"]["identical"], true);
    assert_eq!(data["diff"]["changed"], false);
    assert_eq!(data["diff"]["additions"], 0);
    assert_eq!(data["diff"]["removals"], 0);
    assert_ne!(
        data["snapshot1"], data["snapshot2"],
        "Replaced documents must not recycle actionable IDs"
    );
    assert_eq!(
        crate::native::diff::snapshot_comparison_text(data["snapshot1"].as_str().unwrap()),
        crate::native::diff::snapshot_comparison_text(data["snapshot2"].as_str().unwrap())
    );
    let primary_ref = state
        .ref_map
        .entries_sorted()
        .into_iter()
        .find(|(_, entry)| entry.name == "Primary action")
        .unwrap()
        .0;
    let next = execute_command(&json!({"id": "9", "action": "snapshot"}), &mut state).await;
    assert_success(&next);
    assert_eq!(
        get_data(&next)["refs"][&primary_ref]["name"],
        "Primary action"
    );
    assert_success(
        &execute_command(
            &json!({"id": "10", "action": "click", "selector": primary_ref}),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_diff_snapshot_without_baseline_uses_last_snapshot() {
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
            &json!({ "id": "2", "action": "navigate", "url": native_test_fixture_url("snapshot_diff_probe") }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(&json!({ "id": "3", "action": "diff_snapshot" }), &mut state).await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(resp["code"], "no_baseline", "{resp}");

    assert_success(&execute_command(&json!({ "id": "4", "action": "snapshot" }), &mut state).await);
    let resp = execute_command(&json!({ "id": "5", "action": "diff_snapshot" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["changed"], false, "{resp}");
    assert_eq!(get_data(&resp)["additions"], 0);

    assert_success(
        &execute_command(
            &json!({
                "id": "6",
                "action": "evaluate",
                "script": "document.querySelector('#primary-action').textContent = 'Updated action'"
            }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(&json!({ "id": "7", "action": "diff_snapshot" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["changed"], true, "{resp}");

    // The diff itself becomes the next baseline.
    let resp = execute_command(&json!({ "id": "8", "action": "diff_snapshot" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["changed"], false, "{resp}");

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_bare_diff_snapshot_is_kept_per_tab() {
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
            &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<h1>Tab A</h1>" }),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&json!({ "id": "3", "action": "snapshot" }), &mut state).await);
    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "tab_new", "url": "data:text/html,<h1>Tab B</h1>" }),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&json!({ "id": "5", "action": "snapshot" }), &mut state).await);
    assert_eq!(state.tracked_snapshot_tabs(), 2);

    assert_success(
        &execute_command(
            &json!({ "id": "6", "action": "tab_switch", "tabId": "t1" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(&json!({ "id": "7", "action": "diff_snapshot" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["changed"], false, "{resp}");

    // Closing a tab drops its baseline at the next snapshot.
    assert_success(
        &execute_command(
            &json!({ "id": "8", "action": "tab_close", "tabId": "t2" }),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&json!({ "id": "9", "action": "snapshot" }), &mut state).await);
    assert_eq!(state.tracked_snapshot_tabs(), 1);

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_diff_url_reports_snapshot_and_screenshot_diffs() {
    let mut state = DaemonState::new();

    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    let url_a = "data:text/html,<h1>Page A</h1><button>Alpha</button>";
    let url_b = "data:text/html,<h1>Page B</h1><button>Alpha</button><button>Beta</button>";

    let resp = execute_command(
        &json!({ "id": "2", "action": "diff_url", "url1": url_a, "url2": url_b }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let data = get_data(&resp);
    assert_eq!(data["snapshot"]["changed"], true, "{resp}");
    assert!(data["snapshot"]["diff"].as_str().unwrap().contains("Beta"));
    assert!(data.get("screenshot").is_none(), "{resp}");

    let resp = execute_command(
        &json!({ "id": "3", "action": "diff_url", "url1": url_a, "url2": url_b, "screenshot": true, "fullPage": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let shot = &get_data(&resp)["screenshot"];
    assert!(shot["totalPixels"].as_u64().unwrap() > 0, "{resp}");

    // --selector scopes both snapshots.
    let resp = execute_command(
        &json!({ "id": "4", "action": "diff_url", "url1": url_a, "url2": url_b, "selector": "h1" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let diff = get_data(&resp)["snapshot"]["diff"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!diff.contains("Beta"), "{diff}");

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_bare_diff_snapshot_reuses_snapshot_options_and_frame() {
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
            &json!({ "id": "2", "action": "navigate", "url": native_test_fixture_url("snapshot_diff_probe") }),
            &mut state,
        )
        .await,
    );

    let mut n = 10;
    let mut run = |cmd: Value| {
        n += 1;
        let mut cmd = cmd;
        cmd["id"] = json!(n.to_string());
        cmd
    };
    for snapshot in [
        json!({ "action": "snapshot", "interactive": true }),
        json!({ "action": "snapshot", "selector": "#target" }),
        json!({ "action": "snapshot", "compact": true, "maxDepth": 1 }),
    ] {
        assert_success(&execute_command(&run(snapshot), &mut state).await);
        let resp = execute_command(&run(json!({ "action": "diff_snapshot" })), &mut state).await;
        assert_success(&resp);
        assert_eq!(get_data(&resp)["changed"], false, "{resp}");
    }

    // An option the baseline lacks is refused instead of diffing mismatched trees.
    let resp = execute_command(
        &run(json!({ "action": "diff_snapshot", "selector": "#primary-action" })),
        &mut state,
    )
    .await;
    assert_eq!(resp["code"], "baseline_mismatch", "{resp}");

    // A missing baseline file is an error, not a literal baseline.
    let resp = execute_command(
        &run(json!({ "action": "diff_snapshot", "baseline": "/nonexistent/baseline.txt" })),
        &mut state,
    )
    .await;
    assert_eq!(resp["code"], "file_not_found", "{resp}");

    // Frame: a snapshot taken inside a frame is the baseline only for that frame.
    assert_success(
        &execute_command(
            &run(json!({ "action": "navigate", "url": "data:text/html,<iframe id='child' srcdoc='<button>Inner</button>'></iframe>" })),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &run(json!({ "action": "frame", "selector": "#child" })),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&run(json!({ "action": "snapshot" })), &mut state).await);
    let resp = execute_command(&run(json!({ "action": "diff_snapshot" })), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["changed"], false, "{resp}");
    assert_success(&execute_command(&run(json!({ "action": "mainframe" })), &mut state).await);
    let resp = execute_command(&run(json!({ "action": "diff_snapshot" })), &mut state).await;
    assert_eq!(resp["code"], "baseline_mismatch", "{resp}");

    assert_success(&execute_command(&run(json!({ "action": "close" })), &mut state).await);
}
