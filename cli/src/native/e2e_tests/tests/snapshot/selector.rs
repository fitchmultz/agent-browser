use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data};
use super::snapshot_line_has_ref;

/// Test that a selector-scoped snapshot of a web component includes the
/// content of its shadow root.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_selector_includes_shadow_root() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html =
        "data:text/html,<my-card><span>Slotted</span></my-card><button>Outside</button><script>\
        customElements.define('my-card', class extends HTMLElement { constructor() { \
        super(); this.attachShadow({ mode: 'open' }).innerHTML = \
        '<button>Inside shadow</button><slot></slot>'; } });</script>";

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "selector": "my-card" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();

    assert!(
        snapshot.contains("button \"Inside shadow\""),
        "Snapshot should contain the shadow root button: {}",
        snapshot
    );
    assert!(
        snapshot.contains("Slotted"),
        "Snapshot should contain the slotted text: {}",
        snapshot
    );
    assert!(
        !snapshot.contains("Outside"),
        "Snapshot should not contain content outside the selector: {}",
        snapshot
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// `snapshot -s` lists matches in page order, whatever the AX tree order is.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_selector_lists_matches_in_page_order() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = "data:text/html,<div><div><div class='k'><button>K1</button></div></div></div>\
        <div class='k'><button>K2</button></div>\
        <ul><li class='k'><button>K3</button></li></ul>\
        <div class='k'><button>K4</button></div>";
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "selector": ".k" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    let order: Vec<&str> = ["K1", "K2", "K3", "K4"]
        .into_iter()
        .filter(|l| snapshot.contains(l))
        .collect();
    assert_eq!(order.len(), 4, "{snapshot}");
    let pos = |l: &str| snapshot.find(l).unwrap();
    assert!(
        pos("K1") < pos("K2") && pos("K2") < pos("K3") && pos("K3") < pos("K4"),
        "matches out of page order:\n{snapshot}"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// The `snapshot -s` match list leaves out matches nested in another match.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_selector_matches_skip_nested() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = "data:text/html,<div class='n'><div class='n'><div class='n'>\
        <button>Deep</button></div></div></div><div class='n'><button>Sibling</button></div>";
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let script = format!(
        "{}.length",
        crate::native::snapshot::outermost_matches_expression(".n")
    );
    assert_evaluate(&mut state, "3", &script, json!(2)).await;

    let resp = execute_command(
        &json!({ "id": "4", "action": "snapshot", "selector": ".n" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    assert!(snapshot_line_has_ref(snapshot, "Deep"), "{snapshot}");
    assert!(snapshot_line_has_ref(snapshot, "Sibling"), "{snapshot}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Runs the shared walker in the page realm and returns `role|name|properties|value` per node.
async fn walked_lines(state: &mut DaemonState, id: &str) -> String {
    let script = format!(
        r#"(() => {{
            const out = (function() {{{}}}).call(null, null, false, [], [], null, false, null, false);
            return out.nodes.map((n) => n[1] + '|' + n[2] + '|' + (n[4] ? JSON.stringify(n[4]) : '') + '|' + (n[5] || '')).join('\n');
        }})()"#,
        crate::native::dom_walk::classic_script()
    );
    let resp = execute_command(
        &json!({ "id": id, "action": "evaluate", "script": script }),
        state,
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["result"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Controls named after DOM properties must not break the walker, and a custom element's own
/// `value` and `checked` stay readable.
#[tokio::test]
#[ignore]
async fn e2e_dom_walk_reads_controls_named_after_dom_properties() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = r#"<!doctype html><title>Page</title>
        <form id="f"><input name="title" value="t"><input name="hidden" value="h"><input name="getAttribute" value="g"><input name="parentElement" value="p"><input name="disabled" value="d"><button>Send</button></form>
        <x-field role="textbox" aria-label="Custom field"></x-field>
        <x-check role="checkbox" aria-label="Custom check"></x-check>
        <script>
          customElements.define('x-field', class extends HTMLElement { constructor() { super(); this.value = 'own-value'; } });
          customElements.define('x-check', class extends HTMLElement { constructor() { super(); this.checked = true; } });
        </script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let lines = walked_lines(&mut state, "3").await;
    for expected in [
        "form|||",
        "textbox|||t",
        "textbox|||h",
        "textbox|||g",
        "textbox|||p",
        "textbox|||d",
        "button|Send||",
        "textbox|Custom field||own-value",
        "checkbox|Custom check|{\"checked\":\"true\"}|",
    ] {
        assert!(lines.contains(expected), "missing {expected}: {lines}");
    }

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Named elements on the document must not hide the page from the walker.
#[tokio::test]
#[ignore]
async fn e2e_dom_walk_survives_named_document_elements() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = r#"<!doctype html><title>Page</title>
        <form name="title"></form><form name="body"></form>
        <img name="documentElement" alt="logo" src="data:image/gif;base64,R0lGODlhAQABAAAAACw=">
        <button>Outside</button>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let lines = walked_lines(&mut state, "3").await;
    assert!(lines.contains("RootWebArea|Page||"), "{lines}");
    assert!(lines.contains("button|Outside||"), "{lines}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_snapshot_selector_scopes_to_all_matches() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = "data:text/html,<div class='item'><button>First</button></div>\
        <div class='item'><button>Second</button></div>\
        <div class='item'><button>Third</button></div>\
        <button>Outside</button>";
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "selector": ".item" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    for label in ["First", "Second", "Third"] {
        assert!(
            snapshot_line_has_ref(snapshot, label),
            "Expected {label:?} in the scoped snapshot:\n{snapshot}"
        );
    }
    assert!(!snapshot.contains("Outside"), "{snapshot}");

    // A hidden first match does not fail the snapshot.
    let html = "data:text/html,<div class='drop' style='display:none'>\
        <button>Closed</button></div><div class='drop'><button>Open</button></div>";
    let resp = execute_command(
        &json!({ "id": "4", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "5", "action": "snapshot", "selector": ".drop" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    assert!(snapshot_line_has_ref(snapshot, "Open"), "{snapshot}");

    let resp = execute_command(
        &json!({ "id": "6", "action": "snapshot", "selector": ".missing" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{}", resp);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Test that InlineTextBox nodes are filtered from snapshot output while preserving
/// the actual text content from parent elements.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_continuous_static_text() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Simple HTML with text content that would generate InlineTextBox nodes and sperate to multiple StaticText nodes
    let html =
        "data:text/html,<html><body><div><span>Hello</span> <span>World</span></div></body></html>";

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Take snapshot to capture full output and verify InlineTextBox filtering and StaticText aggregation
    let start = std::time::Instant::now();
    let resp = execute_command(&json!({ "id": "3", "action": "snapshot" }), &mut state).await;
    assert_success(&resp);
    let elapsed = start.elapsed();

    let snapshot_output = get_data(&resp)["snapshot"].as_str().unwrap();

    // Verify that InlineTextBox does not appear in the output
    assert!(
        !snapshot_output.contains("InlineTextBox"),
        "Snapshot output should not contain InlineTextBox: {}",
        snapshot_output
    );

    // Verify that the actual text content is preserved
    assert!(
        snapshot_output.contains("Hello World"),
        "Snapshot should contain 'Hello World': {}",
        snapshot_output
    );

    // Must complete quickly
    assert!(
        elapsed.as_secs() < 5,
        "snapshot with InlineTextBox filtering took {:?}, expected < 5s",
        elapsed,
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Test that a selector-scoped snapshot renders each element once when plain
/// wrapper elements (ignored in the AX tree) sit between the matched element
/// and its descendants.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_selector_no_duplicates() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = "data:text/html,<main><div><div><button>Save</button></div></div>\
        <select><option>Small</option><option>Large</option></select></main>\
        <footer><button>Outside</button></footer>";

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "selector": "main" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();

    for name in ["button \"Save\"", "option \"Small\"", "option \"Large\""] {
        assert_eq!(
            snapshot.matches(name).count(),
            1,
            "{} should appear once: {}",
            name,
            snapshot
        );
    }
    assert!(
        !snapshot.contains("Outside"),
        "Snapshot should not contain content outside the selector: {}",
        snapshot
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
