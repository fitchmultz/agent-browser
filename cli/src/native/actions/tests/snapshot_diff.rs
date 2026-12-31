use super::super::*;
use crate::native::cdp::types::{AXNode, AXValue};
use tokio::net::TcpListener;

#[tokio::test]
async fn campaign_scoped_snapshot_preserves_ref_lifetime() {
    use crate::native::cdp::types::{AXNode, AXValue};
    use crate::native::element::RefMap;
    use crate::native::snapshot::{
        snapshot_from_ax_nodes, SnapshotOptions, SnapshotOutput, SnapshotRefContext,
    };
    use std::collections::HashMap;

    let ax = |id: &str, role: &str, name: &str, children: Vec<&str>, backend: i64| AXNode {
        node_id: id.to_string(),
        role: Some(AXValue {
            value_type: "role".to_string(),
            value: Some(json!(role)),
        }),
        name: Some(AXValue {
            value_type: "name".to_string(),
            value: Some(json!(name)),
        }),
        value: None,
        description: None,
        properties: None,
        child_ids: Some(children.into_iter().map(str::to_string).collect()),
        backend_d_o_m_node_id: Some(backend),
        ignored: None,
    };
    let long = "Save".to_string() + &" detail".repeat(60);
    let nodes = vec![
        ax("0", "RootWebArea", "", vec!["1"], 0),
        ax("1", "heading", &long, vec!["2"], 1),
        ax("2", "button", &long, vec![], 2),
    ];
    let node_contexts: HashMap<i64, String> = HashMap::new();
    let urls = HashMap::new();
    let cursors = HashMap::new();
    let context = || SnapshotRefContext {
        node_contexts: &node_contexts,
        session_id: "s",
        frame_id: None,
        document_is_known: true,
    };
    let hints = || |_| async { Vec::new() };

    let mut ref_map = RefMap::new();
    ref_map.observe_document("s", None, Some("loader-1"));

    let full = snapshot_from_ax_nodes(
        &nodes,
        &urls,
        &cursors,
        &SnapshotOptions::default(),
        &mut ref_map,
        context(),
        hints(),
    )
    .await;
    assert_eq!(full.refs.len(), 2, "{}", full.tree);

    let depth_zero = SnapshotOptions {
        depth: Some(0),
        ..SnapshotOptions::default()
    };
    let scoped = snapshot_from_ax_nodes(
        &nodes,
        &urls,
        &cursors,
        &depth_zero,
        &mut ref_map,
        context(),
        hints(),
    )
    .await;
    let kept = scoped.refs.clone();
    let dropped = full
        .refs
        .iter()
        .find(|ref_id| !kept.contains(ref_id))
        .expect("depth 0 hides the nested button")
        .clone();
    assert_eq!(kept, vec![full.refs[0].clone()]);
    assert!(
        ref_map.resolve_entry("s", &dropped).is_ok(),
        "an out-of-scope ref must keep resolving"
    );

    let again = snapshot_from_ax_nodes(
        &nodes,
        &urls,
        &cursors,
        &SnapshotOptions::default(),
        &mut ref_map,
        context(),
        hints(),
    )
    .await;
    assert_eq!(again.refs, full.refs, "refs keep their identity and order");

    // `snapshot_response` itself filters the refs it reports: an out-of-scope ref must not
    // reach the response while staying resolvable in the page-wide map.
    let mut state = super::super::DaemonState::new();
    state.ref_map = ref_map.clone();
    let previous_refs = state.ref_map.ref_ids();
    let scoped_full = super::super::snapshot_response(
        &json!({}),
        &mut state,
        "s".to_string(),
        &depth_zero,
        previous_refs,
        SnapshotOutput {
            tree: scoped.tree.clone(),
            refs: scoped.refs.clone(),
        },
        "u".to_string(),
    )
    .unwrap();
    let reported = scoped_full["refs"].as_object().unwrap();
    assert_eq!(reported.len(), 1, "{scoped_full}");
    assert!(reported.contains_key(&kept[0]), "{scoped_full}");
    assert!(!reported.contains_key(&dropped), "{scoped_full}");
    assert_eq!(reported[&kept[0]]["role"], json!("heading"));
    assert!(
        scoped_full["removedRefs"].as_array().unwrap().is_empty(),
        "a filtered ref is still live and must not be reported removed: {scoped_full}"
    );
    assert!(state.ref_map.resolve_entry("s", &dropped).is_ok());

    // A full response first, then the scoped view as a delta of the same options: the
    // response has to report the hidden ref as a removal and keep the visible one.
    let mut state = super::super::DaemonState::new();
    state.ref_map = ref_map.clone();
    let previous_refs = state.ref_map.ref_ids();
    let baseline = super::super::snapshot_response(
        &json!({ "delta": true, "full": true }),
        &mut state,
        "s".to_string(),
        &SnapshotOptions::default(),
        previous_refs,
        SnapshotOutput {
            tree: full.tree.clone(),
            refs: full.refs.clone(),
        },
        "u".to_string(),
    )
    .unwrap();
    assert_eq!(baseline["snapshot"]["kind"], "full", "{baseline}");
    assert_eq!(
        baseline["snapshot"]["refs"].as_object().unwrap().len(),
        full.refs.len(),
        "{baseline}"
    );
    let previous_refs = state.ref_map.ref_ids();
    let scoped_delta = super::super::snapshot_response(
        &json!({ "delta": true }),
        &mut state,
        "s".to_string(),
        &SnapshotOptions::default(),
        previous_refs,
        SnapshotOutput {
            tree: scoped.tree.clone(),
            refs: scoped.refs.clone(),
        },
        "u".to_string(),
    )
    .unwrap();
    assert_eq!(scoped_delta["snapshot"]["kind"], "delta", "{scoped_delta}");
    let changes = scoped_delta["snapshot"]["changes"].as_array().unwrap();
    assert!(
        changes
            .iter()
            .any(|change| change["op"] == "remove"
                && change["ref"] == json!(format!("@{dropped}"))),
        "{scoped_delta}"
    );
    assert!(
        !changes
            .iter()
            .any(|change| change["op"] == "remove"
                && change["ref"] == json!(format!("@{}", kept[0]))),
        "{scoped_delta}"
    );
    assert!(
        changes
            .iter()
            .filter(|change| change["ref"] == json!(format!("@{dropped}")))
            .all(|change| change["op"] == "remove"),
        "the hidden ref may only appear as a removal: {scoped_delta}"
    );
    assert!(
        scoped_delta["removedRefs"].is_null(),
        "the scoped view removed nothing from the page: {scoped_delta}"
    );
    assert!(state.ref_map.resolve_entry("s", &dropped).is_ok());

    // Repeating the same scoped view is reported as unchanged.
    let previous_refs = state.ref_map.ref_ids();
    let unchanged = super::super::snapshot_response(
        &json!({ "delta": true }),
        &mut state,
        "s".to_string(),
        &SnapshotOptions::default(),
        previous_refs,
        SnapshotOutput {
            tree: scoped.tree.clone(),
            refs: scoped.refs.clone(),
        },
        "u".to_string(),
    )
    .unwrap();
    assert_eq!(unchanged["snapshot"]["kind"], "unchanged", "{unchanged}");
}

#[tokio::test]
async fn diff_url_fails_when_url1_closes_its_tab() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let navigated_sessions =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Option<String>, String)>::new()));
    let server_navs = navigated_sessions.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let session = request
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut events = Vec::new();
            let response = match method {
                "Page.navigate" => {
                    let nav_url = request
                        .pointer("/params/url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    server_navs.lock().unwrap().push((session.clone(), nav_url));
                    events.push(json!({
                        "method": "Page.frameNavigated",
                        "sessionId": session,
                        "params": { "frame": { "id": "tab-diff", "loaderId": "loader-1" } }
                    }));
                    events.push(json!({
                        "method": "Page.loadEventFired",
                        "sessionId": session,
                        "params": { "timestamp": 1.0 }
                    }));
                    events.push(json!({
                        "method": "Target.targetDestroyed",
                        "params": { "targetId": "tab-diff" }
                    }));
                    json!({
                        "id": request["id"],
                        "result": { "frameId": "tab-diff", "loaderId": "loader-1" }
                    })
                }
                _ => json!({ "id": request["id"], "result": {} }),
            };
            for event in events {
                if ws.send(Message::Text(event.to_string())).await.is_err() {
                    return;
                }
            }
            if ws.send(Message::Text(response.to_string())).await.is_err() {
                return;
            }
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    browser.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "tab-keep".to_string(),
        session_id: "session-keep".to_string(),
        url: "https://example.com/keep".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    browser.add_page(crate::native::browser::PageInfo {
        tab_id: 2,
        label: None,
        target_id: "tab-diff".to_string(),
        session_id: "session-diff".to_string(),
        url: "https://example.com/start".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    let mut state = DaemonState::new();
    state.event_rx = Some(browser.client.subscribe());
    state.browser = Some(browser);

    let err = handle_diff_url(
        &json!({
            "url1": "https://example.com/one",
            "url2": "https://example.com/two"
        }),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("Active tab closed or changed during diff url"),
        "unexpected error: {err}"
    );
    let navs = navigated_sessions.lock().unwrap();
    assert_eq!(
        navs.len(),
        1,
        "url2 must never navigate another tab: {navs:?}"
    );
    assert_eq!(
        navs[0],
        (
            Some("session-diff".to_string()),
            "https://example.com/one".to_string()
        )
    );
}

async fn state_with_snapshot_ref() -> DaemonState {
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
                    "type": "object", "subtype": "null"
                }}}),
                "Accessibility.getFullAXTree" => json!({"id": id, "result": {"nodes": []}}),
                "Page.captureScreenshot" => json!({"id": id, "error": {
                    "code": -32000, "message": "Unable to capture screenshot"
                }}),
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
    let mut state = DaemonState::new();
    state.browser = Some(browser);
    state
        .ref_map
        .add("e1".to_string(), Some(42), "button", "Save", None);
    state
}

async fn state_with_working_screenshot() -> DaemonState {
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
                // "PNG" base64, which a png path writes unread.
                "Page.captureScreenshot" => json!({"id": id, "result": {"data": "UE5H"}}),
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
    let mut state = DaemonState::new();
    state.browser = Some(browser);
    state
}

#[tokio::test]
async fn screenshot_format_conflict_warns_only_after_a_successful_capture() {
    // A failed capture writes nothing, so it must not promise a png.
    let mut state = super::super::DaemonState::new();
    let error = super::super::handle_screenshot(
        &json!({"id": "shot", "action": "screenshot", "path": "out.png", "format": "jpeg"}),
        &mut state,
    )
    .await
    .unwrap_err();
    assert_eq!(error, "Browser not launched");
    let mut response = super::super::success_response("shot", json!({}));
    super::super::attach_action_warning(&mut response, &mut state);
    assert!(response.get("warning").is_none(), "{response}");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conflict.png");
    let path_text = path.to_string_lossy().to_string();
    let mut state = state_with_working_screenshot().await;
    let captured = super::super::handle_screenshot(
        &json!({"id": "shot", "action": "screenshot", "path": path_text, "format": "jpeg"}),
        &mut state,
    )
    .await
    .unwrap();
    assert_eq!(captured["path"], json!(path_text), "{captured}");
    assert!(path.exists(), "the capture wrote {path_text}");

    let mut response = super::super::success_response("shot", json!({}));
    super::super::attach_action_warning(&mut response, &mut state);
    let warning = response["warning"].as_str().unwrap_or_default();
    assert!(warning.contains("conflicts"), "{response}");
    assert!(warning.contains("writing png"), "{response}");
}

#[test]
fn screenshot_alternating_scopes_keep_independent_baselines() {
    let dir = tempfile::tempdir().unwrap();
    let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png.into_inner());
    let mut state = DaemonState::new();
    let scopes = [
        "selector=#a;fullPage=false",
        "selector=#b;fullPage=false",
        "selector=None;fullPage=true",
    ];
    for pass in 0..2 {
        for (index, scope) in scopes.iter().enumerate() {
            let path = dir.path().join(format!("{pass}-{index}.png"));
            let options = ScreenshotOptions {
                path: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            };
            let result = observe_screenshot(
                &mut state,
                "tab".into(),
                scope.to_string(),
                &data,
                0.0,
                &options,
            )
            .unwrap();
            assert_eq!(
                result["changed"],
                pass == 0,
                "scope {scope}, pass {pass}: {result}"
            );
            assert_eq!(result["revision"], pass + 1);
            assert_eq!(
                path.exists(),
                pass == 0,
                "suppressed screenshots must not create a file"
            );
        }
    }
}

#[test]
fn snapshot_delta_tree_splice_preserves_changes_missing_from_ref_metadata() {
    let padding = "- button \"Unchanged\" [ref=e99]\n".repeat(40);
    let before = format!("{padding}- button \"Save\" [ref=e1]\n- checkbox \"Agree\" [ref=e2]");
    let after =
        format!("{padding}- button \"Saved\" [ref=e1]\n- checkbox \"Agree\" [ref=e2] [checked]");
    let previous = SnapshotRevision {
        revision: 1, url: "about:blank".into(), options: "{}".into(), tree: before.clone(),
        refs: serde_json::from_value(json!({"e1": {"role": "button", "name": "Save"}, "e2": {"role": "checkbox", "name": "Agree"}})).unwrap(),
    };
    let mut refs = previous.refs.clone();
    refs["e1"]["name"] = json!("Saved");
    for current in [after, before.replace("[ref=e2]", "[ref=e2] [checked]")] {
        let result = snapshot_delta_response(&previous, 2, &current, &refs, &previous.url);
        assert_eq!(result["snapshot"]["kind"], "delta");
        let patch = &result["snapshot"]["treeChange"];
        let start = patch["startLine"].as_u64().unwrap() as usize;
        let count = patch["deleteCount"].as_u64().unwrap() as usize;
        let mut reconstructed: Vec<&str> = before.split('\n').collect();
        reconstructed.splice(
            start..start + count,
            patch["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap()),
        );
        assert_eq!(reconstructed.join("\n"), current);
    }
}

#[test]
fn test_snapshot_delta_unchanged_is_tiny() {
    let previous = SnapshotRevision {
        revision: 4,
        url: "https://example.com".to_string(),
        options: "{}".to_string(),
        tree: "- button \"Save\" [ref=e1]".to_string(),
        refs: serde_json::from_value(json!({"e1": {"role": "button", "name": "Save"}})).unwrap(),
    };
    let result =
        snapshot_delta_response(&previous, 5, &previous.tree, &previous.refs, &previous.url);
    assert_eq!(result["snapshot"]["kind"], "unchanged");
    assert_eq!(result["snapshot"]["baseRevision"], 4);
    assert!(result["snapshot"].get("tree").is_none());
}

#[test]
fn test_snapshot_delta_reports_replacements_and_removals() {
    let previous = SnapshotRevision {
        revision: 1,
        url: "https://example.com".to_string(),
        options: "{}".to_string(),
        tree: format!("{}\nold", "x".repeat(1000)),
        refs: serde_json::from_value(json!({
            "e1": {"role": "button", "name": "Save"},
            "e2": {"role": "alert", "name": "Old"}
        }))
        .unwrap(),
    };
    let refs = serde_json::from_value(json!({
        "e1": {"role": "button", "name": "Saved"},
        "e3": {"role": "status", "name": "Done"}
    }))
    .unwrap();
    let result = snapshot_delta_response(
        &previous,
        2,
        &format!("{}\nnew", "x".repeat(1000)),
        &refs,
        &previous.url,
    );
    assert_eq!(result["snapshot"]["kind"], "delta");
    let changes = result["snapshot"]["changes"].as_array().unwrap();
    assert!(changes
        .iter()
        .any(|change| change["op"] == "replace" && change["ref"] == "@e1"));
    assert!(changes
        .iter()
        .any(|change| change["op"] == "remove" && change["ref"] == "@e2"));
    assert!(changes
        .iter()
        .any(|change| change["op"] == "add" && change["ref"] == "@e3"));
}

#[test]
fn test_snapshot_delta_distant_two_edits_stays_delta_with_two_hunks() {
    let before_lines: Vec<String> = (0..400)
        .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
        .collect();
    let mut after_lines = before_lines.clone();
    after_lines[10] = "- row \"Changed One\" [ref=e10]".to_string();
    after_lines[60] = "- row \"Changed Two\" [ref=e60]".to_string();
    let before = before_lines.join("\n");
    let after = after_lines.join("\n");

    let previous_refs: serde_json::Map<String, Value> = (0..400)
        .map(|i| {
            (
                format!("e{i}"),
                json!({"role": "row", "name": format!("Row {i}")}),
            )
        })
        .collect();
    let previous = SnapshotRevision {
        revision: 1,
        url: "https://example.com".to_string(),
        options: "{}".to_string(),
        tree: before.clone(),
        refs: previous_refs.clone(),
    };
    let mut refs = previous_refs;
    refs["e10"]["name"] = json!("Changed One");
    refs["e60"]["name"] = json!("Changed Two");

    let result = snapshot_delta_response(&previous, 2, &after, &refs, &previous.url);
    assert_eq!(result["snapshot"]["kind"], "delta");
    let hunks: Vec<diff::LineHunk> =
        serde_json::from_value(result["snapshot"]["hunks"].clone()).unwrap();
    assert_eq!(hunks.len(), 2);
    assert_eq!(diff::apply_line_hunks(&before, &hunks), after);

    let hunk_lines: Vec<&str> = hunks
        .iter()
        .flat_map(|hunk| hunk.removed.iter().chain(&hunk.added))
        .map(String::as_str)
        .collect();
    for change in result["snapshot"]["changes"].as_array().unwrap() {
        let ref_id = change["ref"].as_str().unwrap();
        let expected = format!("[ref={}]", ref_id.trim_start_matches('@'));
        assert!(
            hunk_lines.iter().any(|line| line.contains(&expected)),
            "{ref_id} is missing from the hunks"
        );
    }
}

#[test]
fn test_snapshot_delta_large_reorder_falls_back_to_full() {
    let before_lines: Vec<String> = (0..300)
        .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
        .collect();
    let mut after_lines = before_lines.clone();
    after_lines.reverse();
    let before = before_lines.join("\n");
    let after = after_lines.join("\n");
    let previous = SnapshotRevision {
        revision: 1,
        url: "https://example.com".to_string(),
        options: "{}".to_string(),
        tree: before,
        refs: serde_json::Map::new(),
    };

    let result =
        snapshot_delta_response(&previous, 2, &after, &serde_json::Map::new(), &previous.url);
    assert_eq!(result["snapshot"]["kind"], "full");
    assert_eq!(result["snapshot"]["revision"], 2);
    assert_eq!(result["snapshot"]["tree"].as_str(), Some(after.as_str()));
}

fn snapshot_revision(tree: &str, refs: serde_json::Map<String, Value>) -> SnapshotRevision {
    SnapshotRevision {
        revision: 1,
        url: "https://example.com".to_string(),
        options: "{}".to_string(),
        tree: tree.to_string(),
        refs,
    }
}

fn replay_tree_change(before: &str, patch: &Value) -> String {
    let start = patch["startLine"].as_u64().unwrap() as usize;
    let count = patch["deleteCount"].as_u64().unwrap() as usize;
    let mut lines: Vec<&str> = before.split('\n').collect();
    lines.splice(
        start..start + count,
        patch["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap()),
    );
    lines.join("\n")
}

fn assert_lossless_delta(before: &str, after: &str, result: &Value) {
    assert_eq!(result["snapshot"]["kind"], "delta", "{before:?}");
    // Hunks are omitted when the bounded diff is skipped for very large
    // trees; the splice alone must still reconstruct them.
    if let Some(hunks) = result["snapshot"].get("hunks") {
        let hunks: Vec<diff::LineHunk> = serde_json::from_value(hunks.clone()).unwrap();
        assert_eq!(diff::apply_line_hunks(before, &hunks), after);
    }
    assert_eq!(
        replay_tree_change(before, &result["snapshot"]["treeChange"]),
        after
    );
}

fn assert_delta_never_larger_than_full(
    previous: &SnapshotRevision,
    after: &str,
    refs: &serde_json::Map<String, Value>,
) {
    let result = snapshot_delta_response(previous, 2, after, refs, &previous.url);
    let full_size = serde_json::to_vec(&json!({
        "kind": "full",
        "revision": 2,
        "tree": after,
        "refs": refs,
    }))
    .unwrap()
    .len();
    match result["snapshot"]["kind"].as_str() {
        Some("delta") => {
            let delta_size = serde_json::to_vec(&result["snapshot"]).unwrap().len();
            assert!(
                delta_size < full_size,
                "delta {delta_size} B is not smaller than full {full_size} B"
            );
            assert_lossless_delta(&previous.tree, after, &result);
        }
        Some("full") => {
            assert_eq!(result["snapshot"]["tree"].as_str(), Some(after));
            assert_eq!(result["snapshot"]["revision"], 2);
        }
        other => panic!("unexpected snapshot kind {other:?}"),
    }
}

#[test]
fn test_snapshot_delta_edge_empty_and_trailing_newline() {
    for (before, after) in [
        ("", "a\n"),
        ("a\n", ""),
        ("a", "a\n"),
        ("", "\n"),
        ("\n", ""),
    ] {
        let previous = snapshot_revision(before, serde_json::Map::new());
        let result =
            snapshot_delta_response(&previous, 2, after, &serde_json::Map::new(), &previous.url);
        // A tiny new tree costs more as a patch than as `full`, so the
        // transition is lossless without carrying a hunk set.
        assert_eq!(
            result["snapshot"]["kind"], "full",
            "{before:?} -> {after:?}"
        );
        assert_eq!(result["snapshot"]["revision"], 2);
        assert_eq!(result["snapshot"]["tree"].as_str(), Some(after));
    }
}

#[test]
fn test_snapshot_delta_padded_edits_replay_hunks_and_tree_change() {
    let pad = |count: usize| {
        (0..count)
            .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
            .collect::<Vec<_>>()
    };

    // CRLF line endings keep their carriage returns.
    let before_crlf = pad(40).join("\r\n");
    let mut after_crlf_lines = pad(40);
    after_crlf_lines[20] = "- row \"Changed\" [ref=e20]".to_string();
    let after_crlf = after_crlf_lines.join("\r\n");

    // Multibyte text stays byte-identical.
    let utf8 = |changed: bool| {
        (0..40)
            .map(|i| {
                if changed && i == 30 {
                    "- row \"héllo 日本語 changed\" [ref=e30]".to_string()
                } else {
                    format!("- row \"héllo 日本語 {i}\" [ref=e{i}]")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Deletions at the start and at the end of the tree.
    let lines = pad(40);
    let full = lines.join("\n");
    let without_head = lines[1..].join("\n");
    let without_tail = lines[..39].join("\n");

    for (before, after) in [
        (before_crlf, after_crlf),
        (utf8(false), utf8(true)),
        (full, without_head),
        (lines.join("\n"), without_tail),
    ] {
        let previous = snapshot_revision(&before, serde_json::Map::new());
        let result =
            snapshot_delta_response(&previous, 2, &after, &serde_json::Map::new(), &previous.url);
        assert_lossless_delta(&before, &after, &result);
    }
}

#[test]
fn test_snapshot_delta_size_cutoff_straddles_seventy_percent() {
    let edit_before = "x".repeat(80);
    let edit_after = "y".repeat(80);
    let build = |padding: usize| {
        (
            format!("{}{edit_before}", "line\n".repeat(padding)),
            format!("{}{edit_after}", "line\n".repeat(padding)),
        )
    };
    // Both payloads the response may emit, plus the tree it replaces.
    let payload = |padding: usize| {
        let (before, after) = build(padding);
        let hunks = diff::line_hunks(&before, &after);
        let before_lines: Vec<&str> = before.split('\n').collect();
        let after_lines: Vec<&str> = after.split('\n').collect();
        let prefix = before_lines
            .iter()
            .zip(&after_lines)
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = before_lines[prefix..]
            .iter()
            .rev()
            .zip(after_lines[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let tree_change = json!({
            "startLine": prefix,
            "deleteCount": before_lines.len() - prefix - suffix,
            "lines": after_lines[prefix..after_lines.len() - suffix],
        });
        let splice = serde_json::to_vec(&json!({
            "kind": "delta",
            "baseRevision": 1,
            "revision": 2,
            "changes": Vec::<Value>::new(),
            "treeChange": tree_change,
        }))
        .unwrap()
        .len();
        let readable = serde_json::to_vec(&json!({
            "kind": "delta",
            "baseRevision": 1,
            "revision": 2,
            "changes": Vec::<Value>::new(),
            "treeChange": tree_change,
            "hunks": hunks,
        }))
        .unwrap()
        .len();
        (readable, splice, after.len())
    };
    let fits = |size: usize, tree_len: usize| size * 10 < tree_len * 7;
    let first_fit = |index: fn(&(usize, usize, usize)) -> usize| {
        (0..500)
            .find(|&padding| {
                let (readable, splice, tree_len) = payload(padding);
                fits(index(&(readable, splice, tree_len)), tree_len)
            })
            .expect("payload was never cheaper than 70% of a padded tree")
    };
    let splice_padding = first_fit(|sizes| sizes.1);
    let readable_padding = first_fit(|sizes| sizes.0);
    assert!(splice_padding > 0);
    assert!(readable_padding > splice_padding);
    let (_, previous_splice, previous_len) = payload(splice_padding - 1);
    assert!(previous_splice * 10 >= previous_len * 7);
    let (previous_readable, _, readable_len) = payload(readable_padding - 1);
    assert!(previous_readable * 10 >= readable_len * 7);

    let respond = |padding: usize| {
        let (before, after) = build(padding);
        let previous = snapshot_revision(&before, serde_json::Map::new());
        let result =
            snapshot_delta_response(&previous, 2, &after, &serde_json::Map::new(), &previous.url);
        (before, after, result)
    };

    // Below the splice threshold even the smallest delta costs too much.
    let (_, smaller_after, result) = respond(splice_padding - 1);
    assert_eq!(result["snapshot"]["kind"], "full");
    assert_eq!(result["snapshot"]["revision"], 2);
    assert_eq!(
        result["snapshot"]["tree"].as_str(),
        Some(smaller_after.as_str())
    );

    // The splice fits but the duplicated hunks do not: ship the splice only.
    let (before, after, result) = respond(splice_padding);
    assert_eq!(result["snapshot"]["kind"], "delta");
    assert!(result["snapshot"].get("hunks").is_none());
    assert_lossless_delta(&before, &after, &result);

    // Near the readable threshold the splice remains the cheaper payload.
    let (before, after, result) = respond(readable_padding - 1);
    assert_eq!(result["snapshot"]["kind"], "delta");
    assert!(result["snapshot"].get("hunks").is_none());
    assert_lossless_delta(&before, &after, &result);

    // Past it both fields fit and the readable hunk diff ships.
    let (before, after, result) = respond(readable_padding);
    assert_eq!(result["snapshot"]["kind"], "delta");
    assert!(result["snapshot"].get("hunks").is_some());
    assert_lossless_delta(&before, &after, &result);
}

#[test]
fn test_snapshot_delta_separated_edits_never_exceed_full_size() {
    // ctate's repro: an 80-row tree edited at rows 1 and 78 sent a 2612 B
    // delta where `full` was 2277 B, because the cutoff measured `hunks` and
    // `treeChange` separately instead of the combined payload.
    let before_lines: Vec<String> = (0..80)
        .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
        .collect();
    let mut after_lines = before_lines.clone();
    after_lines[1] = "- row \"Changed One\" [ref=e1]".to_string();
    after_lines[78] = "- row \"Changed Two\" [ref=e78]".to_string();
    let before = before_lines.join("\n");
    let after = after_lines.join("\n");
    let refs = serde_json::Map::new();

    let previous = snapshot_revision(&before, refs.clone());
    assert_delta_never_larger_than_full(&previous, &after, &refs);
    let result = snapshot_delta_response(&previous, 2, &after, &refs, &previous.url);
    assert_eq!(result["snapshot"]["kind"], "full");
    assert_eq!(result["snapshot"]["tree"].as_str(), Some(after.as_str()));

    // The same invariant across deltas of different shapes.
    let one_edit_rows: Vec<String> = (0..300)
        .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
        .collect();
    let mut one_edit = one_edit_rows.clone();
    one_edit[150] = "- row \"Changed\" [ref=e150]".to_string();
    let previous = snapshot_revision(&one_edit_rows.join("\n"), refs.clone());
    assert_delta_never_larger_than_full(&previous, &one_edit.join("\n"), &refs);
}

#[test]
fn test_snapshot_delta_beyond_hunk_limits_keeps_small_tree_change_delta() {
    // A 303 KB tree edited in one row returned `full` once the bounded hunk
    // diff hit its byte limit, dropping the cheap splice the base shipped.
    let padded: Vec<String> = (0..6_000)
        .map(|i| format!("- row \"Row {i} {}\" [ref=e{i}]", "x".repeat(32)))
        .collect();
    let many_lines: Vec<String> = (0..21_000).map(|i| format!("- row {i}")).collect();
    for (before_lines, edit_index) in [(padded, 3_000), (many_lines, 10_000)] {
        let mut after_lines = before_lines.clone();
        after_lines[edit_index] = format!("{} changed", after_lines[edit_index]);
        let before = before_lines.join("\n");
        let after = after_lines.join("\n");
        assert!(
            diff::line_hunks_bounded(&before, &after).is_none(),
            "fixture must exceed the bounded hunk diff limits"
        );

        let refs = serde_json::Map::new();
        let previous = snapshot_revision(&before, refs.clone());
        let result = snapshot_delta_response(&previous, 2, &after, &refs, &previous.url);
        assert_eq!(result["snapshot"]["kind"], "delta");
        assert!(
            result["snapshot"].get("hunks").is_none(),
            "hunks are only shipped when the bounded diff ran"
        );
        let delta_size = serde_json::to_vec(&result["snapshot"]).unwrap().len();
        assert!(
            delta_size < 1_024,
            "single-row edit delta grew to {delta_size} B"
        );
        assert!(
            (delta_size as u128) * 10 < (after.len() as u128) * 7,
            "single-row edit delta must stay under the cutoff"
        );
        assert_eq!(
            replay_tree_change(&before, &result["snapshot"]["treeChange"]),
            after
        );
    }
}

#[test]
fn test_bare_diff_snapshot_inherits_and_checks_snapshot_options() {
    let stored = SnapshotScope {
        selector: Some("h1".to_string()),
        interactive: true,
        ..SnapshotScope::default()
    };
    // Nothing named: the baseline's options are reused.
    assert_eq!(
        implicit_baseline_scope(&json!({}), &stored),
        Ok(stored.clone())
    );
    // Naming the same options is fine.
    let same = json!({ "selector": "h1", "interactive": true });
    assert_eq!(implicit_baseline_scope(&same, &stored), Ok(stored.clone()));
    // Naming different ones is refused.
    for cmd in [
        json!({ "selector": "p" }),
        json!({ "compact": true }),
        json!({ "maxDepth": 2 }),
        json!({ "urls": true }),
    ] {
        let err = implicit_baseline_scope(&cmd, &stored).unwrap_err();
        assert_eq!(
            crate::native::browser::precondition_code(&err),
            Some("baseline_mismatch"),
            "{cmd}"
        );
    }
}

#[tokio::test]
async fn failed_snapshot_or_annotated_screenshot_keeps_previous_refs() {
    let mut snapshot_state = state_with_snapshot_ref().await;
    let err = handle_snapshot(&json!({ "selector": "#nope" }), &mut snapshot_state)
        .await
        .unwrap_err();
    assert_eq!(err, "Selector '#nope' did not match any element");
    assert_eq!(
        snapshot_state.ref_map.get("e1").unwrap().backend_node_id,
        Some(42)
    );

    let mut shot_state = state_with_snapshot_ref().await;
    let err = handle_screenshot(&json!({ "annotate": true }), &mut shot_state)
        .await
        .unwrap_err();
    assert!(err.contains("Unable to capture screenshot"), "{err}");
    assert_eq!(
        shot_state.ref_map.get("e1").unwrap().backend_node_id,
        Some(42)
    );
}

#[test]
fn screenshot_pixel_ratio_cases() {
    let previous = ScreenshotObservation {
        revision: 1,
        signature: "viewport".to_string(),
        decoded_hash: 0,
        width: 2,
        height: 1,
        rgba: vec![0, 0, 0, 255, 255, 255, 255, 255],
    };
    let current = vec![0, 0, 0, 255, 255, 0, 255, 255];
    assert_eq!(changed_pixel_ratio(&previous, 2, 1, &current), 0.5);

    let single = ScreenshotObservation {
        revision: 1,
        signature: "viewport".to_string(),
        decoded_hash: 0,
        width: 1,
        height: 1,
        rgba: vec![0, 0, 0, 255],
    };
    assert_eq!(changed_pixel_ratio(&single, 2, 1, &[0; 8]), 1.0);
}
