use super::*;
use crate::native::test_wire::{spawn_ws, MockServer};
use serde_json::json;

fn ax(id: &str, role: &str, name: &str, children: &[&str], backend: i64) -> Value {
    json!({
        "nodeId": id,
        "role": {"type": "role", "value": role},
        "name": {"type": "computedString", "value": name},
        "childIds": children,
        "backendDOMNodeId": backend,
    })
}

// 0 RootWebArea > 1 generic > [2 StaticText "Hello ", 3 StaticText "World", 4 Iframe]
fn page_capture() -> Value {
    json!({"nodes": [
        ax("0", "RootWebArea", "", &["1"], 1),
        ax("1", "generic", "", &["2", "3", "4"], 10),
        ax("2", "StaticText", "Hello ", &[], 20),
        ax("3", "StaticText", "World", &[], 30),
        ax("4", "Iframe", "", &[], 400),
    ]})
}

fn child_capture() -> Value {
    json!({"nodes": [
        ax("10", "RootWebArea", "", &["11"], 900),
        ax("11", "button", "Inner", &[], 901),
    ]})
}

// 0 RootWebArea > 1 generic #card > [2 StaticText "Hello ", 3 StaticText "World",
// 4 button "Submit" > 5 StaticText "Submit"]
fn card_capture() -> Value {
    json!({"nodes": [
        ax("0", "RootWebArea", "", &["1"], 1),
        ax("1", "generic", "", &["2", "3", "4"], 10),
        ax("2", "StaticText", "Hello ", &[], 20),
        ax("3", "StaticText", "World", &[], 30),
        ax("4", "button", "Submit", &["5"], 40),
        ax("5", "StaticText", "Submit", &[], 41),
    ]})
}

async fn mock_cdp_with(main: Value) -> (MockServer, Arc<CdpClient>) {
    let server = spawn_ws(move |request| {
        let method = request["method"].as_str().unwrap_or_default();
        let params = &request["params"];
        let result = match method {
            "Page.getFrameTree" => json!({"frameTree": {
                "frame": {"id": "main", "loaderId": "L1"},
                "childFrames": [{"frame": {"id": "child", "loaderId": "C1"}}],
            }}),
            "Accessibility.getFullAXTree" => {
                if params["frameId"] == json!("child") {
                    child_capture()
                } else {
                    main.clone()
                }
            }
            "DOM.describeNode" => json!({"node": {
                "backendNodeId": params["backendNodeId"].clone(),
                "contentDocument": {"frameId": "child"},
            }}),
            _ => json!({}),
        };
        Some(json!({"id": request["id"], "result": result}))
    })
    .await;
    let url = format!("ws://127.0.0.1:{}", server.port);
    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    (server, client)
}

async fn mock_cdp() -> (MockServer, Arc<CdpClient>) {
    mock_cdp_with(page_capture()).await
}

async fn snapshot_inner(
    client: &Arc<CdpClient>,
    options: &SnapshotOptions,
    selector_backend_ids: Option<&HashMap<i64, usize>>,
) -> (SnapshotOutput, RefMap) {
    let mut ref_map = RefMap::new();
    let mut visited = HashSet::new();
    let lines = take_snapshot_inner(
        &SnapshotContext {
            client,
            session_id: "session",
            iframe_sessions: &HashMap::new(),
        },
        "session",
        options,
        selector_backend_ids,
        &mut ref_map,
        None,
        &mut visited,
    )
    .await
    .unwrap();
    (finish_snapshot(lines, options), ref_map)
}

fn ref_named(ref_map: &RefMap, name: &str) -> String {
    ref_map
        .entries_sorted()
        .into_iter()
        .find(|(_, entry)| entry.name == name)
        .map(|(ref_id, _)| ref_id)
        .unwrap_or_else(|| panic!("no ref named {name}"))
}

fn child_captures(server: &MockServer) -> usize {
    server
        .messages()
        .into_iter()
        .filter(|request| {
            request["method"] == "Accessibility.getFullAXTree"
                && request["params"]["frameId"] == "child"
        })
        .count()
}

/// Verifies iframe expansion, depth-budget clipping, and selector pruning while
/// keeping page-wide iframe and child refs resolvable in the ref table.
#[tokio::test]
async fn take_snapshot_inner_iframe_depth_and_selector_scoping() {
    let cases = [
        ("depth 3 expands iframe", Some(3), None, true, true),
        ("depth 1 hides child block", Some(1), None, true, false),
        (
            "depth 0 hides iframe and child",
            Some(0),
            None,
            false,
            false,
        ),
        (
            "selector outside iframe prunes both",
            None,
            Some(HashMap::from([(30_i64, 0_usize)])),
            false,
            false,
        ),
    ];

    for (label, depth, scope, expect_iframe, expect_inner) in cases {
        let (server, client) = mock_cdp().await;
        let options = SnapshotOptions {
            depth,
            ..SnapshotOptions::default()
        };
        let (output, ref_map) = snapshot_inner(&client, &options, scope.as_ref()).await;

        assert_eq!(
            output.tree.contains("- Iframe"),
            expect_iframe,
            "{label}: {}",
            output.tree
        );
        assert_eq!(
            output.tree.contains("Inner"),
            expect_inner,
            "{label}: {}",
            output.tree
        );
        assert_eq!(
            child_captures(&server),
            1,
            "{label}: child frame should be captured once"
        );

        let iframe = ref_map
            .entries_sorted()
            .into_iter()
            .find(|(_, entry)| entry.role == "Iframe")
            .map(|(ref_id, _)| ref_id)
            .expect("the iframe still takes a page-wide ref");
        let inner = ref_named(&ref_map, "Inner");
        assert_eq!(
            output.refs.contains(&iframe),
            expect_iframe,
            "{label}: {:?}",
            output.refs
        );
        assert_eq!(
            output.refs.contains(&inner),
            expect_inner,
            "{label}: {:?}",
            output.refs
        );
        assert!(ref_map.resolve_entry("session", &iframe).is_ok());
        assert!(ref_map.resolve_entry("session", &inner).is_ok());

        client.close().await;
    }
}

/// A CDP selector keeps the selected inline text root from being merged into its siblings.
#[tokio::test]
async fn take_snapshot_inner_protects_selected_inline_text() {
    let (_server, client) = mock_cdp().await;
    let full = snapshot_inner(&client, &SnapshotOptions::default(), None)
        .await
        .0;
    assert!(full.tree.contains("Hello World"), "{}", full.tree);
    client.close().await;

    let (_server, client) = mock_cdp().await;
    let scope = HashMap::from([(30_i64, 0_usize)]);
    let scoped = snapshot_inner(&client, &SnapshotOptions::default(), Some(&scope))
        .await
        .0;
    assert_eq!(scoped.tree.trim(), "- StaticText \"World\"");
    client.close().await;
}

/// Selecting a container scopes the render without freezing text merging inside it, so
/// inline text still stitches together and a label is not printed twice.
#[tokio::test]
async fn take_snapshot_inner_merges_inline_text_inside_a_selected_container() {
    let (_server, client) = mock_cdp_with(card_capture()).await;
    let full = snapshot_inner(&client, &SnapshotOptions::default(), None)
        .await
        .0;
    assert!(full.tree.contains("Hello World"), "{}", full.tree);
    assert_eq!(full.tree.matches("Submit").count(), 1, "{}", full.tree);
    client.close().await;

    let (_server, client) = mock_cdp_with(card_capture()).await;
    let scope = HashMap::from([(10_i64, 0_usize), (20, 0), (30, 0), (40, 0), (41, 0)]);
    let scoped = snapshot_inner(&client, &SnapshotOptions::default(), Some(&scope))
        .await
        .0;
    assert_eq!(scoped.tree, full.tree);
    client.close().await;
}
