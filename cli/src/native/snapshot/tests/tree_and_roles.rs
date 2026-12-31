use super::*;

fn cursor_entry(native: bool) -> CursorElementInfo {
    CursorElementInfo {
        kind: "clickable".to_string(),
        hints: Vec::new(),
        text: String::new(),
        hidden_input_kind: None,
        hidden_input_checked: None,
        native,
    }
}

fn hidden_input_cursor(
    hidden_kind: Option<HiddenInputKind>,
    hidden_checked: Option<&str>,
    text: &str,
) -> CursorElementInfo {
    CursorElementInfo {
        kind: "clickable".to_string(),
        hints: vec!["cursor:pointer".to_string()],
        text: text.to_string(),
        hidden_input_kind: hidden_kind,
        hidden_input_checked: hidden_checked.map(str::to_string),
        native: false,
    }
}

fn indent_level(line: &str) -> usize {
    (line.len() - line.trim_start().len()) / 2
}

fn parse_rendered_lines(lines: &[&str]) -> Vec<RenderedLine> {
    lines
        .iter()
        .map(|line| RenderedLine {
            indent: indent_level(line),
            text: line.trim_start().to_string(),
            ref_id: None,
            iframe_ref: None,
            iframe_parent: None,
        })
        .collect()
}

/// The original quadratic ancestor walk, kept as the reference that the
/// linear-stack `compact_lines` implementation must reproduce exactly.
fn compact_lines_reference<'a>(lines: &[&'a str], interactive: bool) -> Vec<&'a str> {
    let mut keep = vec![false; lines.len()];
    for (i, line) in lines.iter().enumerate() {
        if line.contains("ref=") || line.contains(": ") || (!interactive && line.contains(" \"")) {
            keep[i] = true;
            let mut my_indent = indent_level(line);
            for j in (0..i).rev() {
                let ancestor_indent = indent_level(lines[j]);
                if ancestor_indent < my_indent {
                    keep[j] = true;
                    my_indent = ancestor_indent;
                    if ancestor_indent == 0 {
                        break;
                    }
                }
            }
        }
    }
    lines
        .iter()
        .enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, line)| *line)
        .collect()
}

#[test]
fn loader_replaced_detects_a_document_swapped_during_capture() {
    let tree = serde_json::json!({
        "frame": { "id": "main", "loaderId": "L2" },
        "childFrames": [{ "frame": { "id": "child", "loaderId": "C1" } }]
    });
    assert!(loader_replaced("L1", &tree, None));
    assert!(!loader_replaced("L2", &tree, None));
    assert!(!loader_replaced("C1", &tree, Some("child")));
    assert!(loader_replaced("C0", &tree, Some("child")));
    // A frame that is gone no longer shows the recorded document.
    assert!(loader_replaced("C1", &tree, Some("removed")));
}

#[test]
fn normalize_snapshot_name_preserves_word_boundaries() {
    assert_eq!(
        normalize_snapshot_name("Capital\u{00A0}Federal"),
        "Capital Federal"
    );
    assert_eq!(normalize_snapshot_name("zero\u{200B}width"), "zerowidth");
}

#[test]
fn cursor_scan_keeps_native_tags_without_interactive_role() {
    let nodes = [
        make_node("button", "", Some(1)),
        make_node("menu", "", Some(2)),
        make_node("DisclosureTriangle", "", Some(3)),
        make_node("generic", "", Some(4)),
        make_node("ColorWell", "", Some(7)),
    ];
    let mut entries: HashMap<i64, CursorElementInfo> =
        (1..=5).map(|bid| (bid, cursor_entry(true))).collect();
    entries.insert(6, cursor_entry(false));
    entries.insert(7, cursor_entry(true));
    entries.insert(1, cursor_entry(false));
    drop_natively_interactive(&mut entries, &nodes);

    // Native entries on interactive AX roles are dropped; everything else stays.
    assert!(!entries.contains_key(&3));
    assert!(!entries.contains_key(&7));
    assert!(entries.contains_key(&2));
    assert!(entries.contains_key(&4));
    assert!(entries.contains_key(&5));
    assert!(entries.contains_key(&6));
    // A non-native entry is kept even when its AX role is interactive.
    assert!(entries.contains_key(&1));
}

#[test]
fn compact_lines_retains_content_ancestors_and_empty_fallback() {
    let basic_tree = "\
- navigation
  - link \"Home\" [ref=e1]
  - link \"About\" [ref=e2]
- main
  - heading \"Title\"
  - paragraph
    - text: Hello
- status
  - StaticText \"Saved successfully\"
- empty
  - paragraph";

    let compact_text = |tree: &str, interactive: bool| -> String {
        let lines: Vec<&str> = tree.lines().collect();
        finish_snapshot(
            parse_rendered_lines(&lines),
            &SnapshotOptions {
                compact: true,
                interactive,
                ..SnapshotOptions::default()
            },
        )
        .tree
    };

    let non_interactive = compact_text(basic_tree, false);
    assert!(non_interactive.contains("[ref=e1]"));
    assert!(non_interactive.contains("[ref=e2]"));
    assert!(non_interactive.contains("Hello"));
    assert!(non_interactive.contains("- status\n  - StaticText \"Saved successfully\""));
    assert!(!non_interactive.contains("- empty"));

    let interactive = compact_text(basic_tree, true);
    assert!(!interactive.contains("Saved successfully"));
    assert!(interactive.contains("[ref=e1]"));
    assert!(interactive.contains("Hello"));

    // Direct ancestors only, dropping empty sibling and trailing branches.
    for (is_interactive, content) in [
        (false, "StaticText \"Saved successfully\""),
        (true, "button \"Save\" [ref=e1]"),
    ] {
        let tree = format!(
            "- main\n  - empty-section\n    - empty-paragraph\n  - section\n    - empty-paragraph\n    - paragraph\n      - {content}\n  - trailing-section\n- empty-root"
        );
        assert_eq!(
            compact_text(&tree, is_interactive),
            format!("- main\n  - section\n    - paragraph\n      - {content}")
        );
    }

    // Radio/checkbox lines carry attributes before ref (e.g. [checked=false, ref=e1]).
    let form_tree = "\
- form
  - radio \"Single unit\" [checked=false, ref=e1]
  - checkbox \"I agree\" [checked=false, ref=e2]
  - button \"Submit\" [ref=e3]";
    assert_eq!(compact_text(form_tree, true), form_tree);

    assert_eq!(compact_text("- generic", true), "(no interactive elements)");
    assert_eq!(compact_text("- generic", false), "(empty page)");
}

#[test]
fn compact_lines_matches_reference_on_generated_trees() {
    // Successive rounds shuffle indents, empty branches and kept lines so
    // the stack path is compared against the ancestor walk on many shapes.
    let lines = [
        "- root",
        "  - empty-section",
        "    - empty-paragraph",
        "  - section",
        "    - paragraph",
        "      - StaticText \"Saved\"",
        "      - text: Hello",
        "        - deeper",
        "  - button \"Save\" [ref=e1]",
        "    - StaticText \"Save\"",
        "- other-root",
        "",
        "      - jump",
        "        - jump-deeper",
        "          - checkbox [checked=false, ref=e2]",
        "- trailing",
    ];
    for len in 0..=lines.len() {
        for rotation in 0..4 {
            let mut rotated: Vec<&str> = lines[..len].to_vec();
            rotated.rotate_left(rotation % len.max(1));
            for interactive in [false, true] {
                let actual: Vec<String> =
                    compact_lines(parse_rendered_lines(&rotated), interactive)
                        .into_iter()
                        .map(|line| format!("{}{}", "  ".repeat(line.indent), line.text))
                        .collect();
                let expected = compact_lines_reference(&rotated, interactive);
                assert_eq!(
                    actual, expected,
                    "lines: {rotated:?}, interactive: {interactive}"
                );
            }
        }
    }
}

#[test]
fn role_name_tracker_counts_duplicates_by_role_and_name() {
    let mut tracker = RoleNameTracker::new();
    assert_eq!(tracker.track("button", "Submit", 0), 0);
    assert_eq!(tracker.track("button", "Submit", 1), 1);
    assert_eq!(tracker.track("button", "Cancel", 2), 0);

    let dups = tracker.get_duplicates();
    assert!(dups.contains_key("button:Submit"));
    assert!(!dups.contains_key("button:Cancel"));
}

// Issue #925 regression guard: cross-origin iframes use a dedicated session
// without frameId; same-origin iframes use the parent session with frameId.
#[test]
fn resolve_ax_session_routes_main_same_origin_and_cross_origin_frames() {
    let parent = "parent-session";
    let iframe_sessions = HashMap::from([(
        "cross-origin-frame".to_string(),
        "cross-origin-session".to_string(),
    )]);

    let cases = [
        (
            Some("cross-origin-frame"),
            "cross-origin-session",
            serde_json::json!({}),
        ),
        (
            Some("same-origin-frame"),
            parent,
            serde_json::json!({ "frameId": "same-origin-frame" }),
        ),
        (None, parent, serde_json::json!({})),
    ];

    for (frame_id, expected_session, expected_params) in cases {
        let (params, session) = resolve_ax_session(frame_id, parent, &iframe_sessions);
        assert_eq!(session, expected_session, "frame_id: {frame_id:?}");
        assert_eq!(params, expected_params, "frame_id: {frame_id:?}");
    }
}

#[test]
fn promote_hidden_inputs_promotes_and_preserves_labels() {
    let mut nodes = vec![
        make_node("LabelText", "", Some(1)),
        make_node("LabelText", "", Some(2)),
        make_node("LabelText", "AX Name", Some(3)),
        make_node("LabelText", "", Some(4)),
        make_node("button", "Submit", Some(5)),
    ];
    let cursor_elements = HashMap::from([
        (
            1,
            hidden_input_cursor(Some(HiddenInputKind::Radio), Some("false"), "Option A"),
        ),
        (
            2,
            hidden_input_cursor(Some(HiddenInputKind::Radio), Some("true"), "Option B"),
        ),
        (
            3,
            hidden_input_cursor(Some(HiddenInputKind::Radio), Some("false"), "Text Content"),
        ),
        (4, hidden_input_cursor(None, None, "Click me")),
    ]);

    promote_hidden_inputs(&mut nodes, &cursor_elements);

    assert_eq!(nodes[0].role, "radio");
    assert_eq!(nodes[0].name, "Option A");
    assert_eq!(nodes[0].checked.as_deref(), Some("false"));

    assert_eq!(nodes[1].role, "radio");
    assert_eq!(nodes[1].name, "Option B");
    assert_eq!(nodes[1].checked.as_deref(), Some("true"));

    // Existing AX name is preserved rather than overwritten with textContent.
    assert_eq!(nodes[2].role, "radio");
    assert_eq!(nodes[2].name, "AX Name");

    // Cursor-interactive label without a hidden input stays untouched.
    assert_eq!(nodes[3].role, "LabelText");
    assert_eq!(nodes[4].role, "button");
}

#[test]
fn dom_attribute_reads_name_and_title_ignoring_blank_and_src() {
    let node = serde_json::json!({
        "attributes": ["NAME", " results ", "title", "   ", "src", "https://example.com/?token=abc"]
    });

    assert_eq!(dom_attribute(&node, "name"), Some("results"));
    assert_eq!(dom_attribute(&node, "title"), None);
    assert_eq!(dom_attribute(&node, "id"), None);
}

#[test]
fn iframe_display_name_is_presentation_only() {
    let mut fallback = make_node("Iframe", "", Some(1));
    fallback.display_name = Some("results".to_string());
    fallback.has_ref = true;
    fallback.ref_id = Some("e1".to_string());

    let mut accessible = make_node("Iframe", "Accessible frame", Some(2));
    accessible.display_name = Some("dom-name".to_string());
    accessible.has_ref = true;
    accessible.ref_id = Some("e2".to_string());

    let mut unnamed = make_node("Iframe", "", Some(3));
    unnamed.has_ref = true;
    unnamed.ref_id = Some("e3".to_string());

    let nodes = vec![fallback, accessible, unnamed];
    for interactive in [false, true] {
        let options = SnapshotOptions {
            interactive,
            ..SnapshotOptions::default()
        };
        let mut lines = Vec::new();
        let mut visited = vec![false; nodes.len()];
        for idx in 0..nodes.len() {
            render_tree(&nodes, idx, 0, &mut visited, &mut lines, &options);
        }
        let output = lines_to_text(&lines);

        assert!(output.contains("- Iframe \"results\" [ref=e1]"), "{output}");
        assert!(
            output.contains("- Iframe \"Accessible frame\" [ref=e2]"),
            "{output}"
        );
        assert!(output.contains("- Iframe [ref=e3]"), "{output}");
        assert!(!output.contains("dom-name"), "{output}");
    }
}

#[test]
fn build_and_render_deep_or_cyclic_ax_tree_is_bounded() {
    let depth = MAX_SNAPSHOT_TREE_DEPTH;
    let mut nodes = Vec::with_capacity(depth + 1);
    for i in 0..=depth {
        let next = (i + 1).to_string();
        let children: Vec<&str> = if i < depth { vec![&next] } else { Vec::new() };
        nodes.push(make_ax_node(
            &i.to_string(),
            if i == 0 { "RootWebArea" } else { "group" },
            "",
            &children,
            None,
        ));
    }
    let (tree, roots) = build_tree(&nodes);
    assert_eq!(tree[depth].depth, depth);
    let mut lines = Vec::new();
    render_roots(&tree, &roots, &mut lines, &SnapshotOptions::default());
    assert!(!lines.is_empty());

    nodes[depth].child_ids = Some(vec!["0".to_string()]);
    let (cyclic_tree, cyclic_roots) = build_tree(&nodes);
    let mut cyclic_lines = Vec::new();
    render_roots(
        &cyclic_tree,
        &cyclic_roots,
        &mut cyclic_lines,
        &SnapshotOptions::default(),
    );
}
