use super::*;

fn render_root_refs(nodes: &[TreeNode], roots: &[usize], options: &SnapshotOptions) -> Vec<String> {
    let mut lines = Vec::new();
    render_roots(nodes, roots, &mut lines, options);
    finish_snapshot(lines, options).refs
}

fn child_line(ref_id: &str) -> RenderedLine {
    RenderedLine {
        indent: 0,
        text: format!("- button \"Inner\" [ref={ref_id}]"),
        ref_id: Some(ref_id.to_string()),
        iframe_ref: None,
        iframe_parent: None,
    }
}

/// 0 RootWebArea > 1 generic > [2 heading "Section [ref=e3]", 3 Iframe, 4 button "Save"].
fn impostor_iframe_tree() -> Vec<TreeNode> {
    let mut root = TreeNode::empty();
    root.role = "RootWebArea".to_string();
    root.children = vec![1];
    let mut generic = make_node("generic", "", None);
    generic.children = vec![2, 3, 4];
    let mut heading = make_ref_node("heading", "Section [ref=e3]", "e1");
    heading.level = Some(1);
    let mut iframe = make_ref_node("Iframe", "Child frame", "e3");
    iframe.display_name = Some("child.html".to_string());
    let button = make_ref_node("button", "Save", "e2");
    vec![root, generic, heading, iframe, button]
}

/// Overlapping roots share one visited buffer, so a node reachable from an earlier root is
/// neither rendered nor ref'd twice.
#[test]
fn overlapping_roots_render_once() {
    let mut root = TreeNode::empty();
    root.role = "RootWebArea".to_string();
    root.children = vec![1];
    let mut generic = make_node("generic", "", None);
    generic.children = vec![2, 3];
    let nodes = vec![
        root,
        generic,
        make_ref_node("button", "Child", "e1"),
        make_ref_node("button", "Sibling", "e2"),
    ];

    let refs = render_root_refs(&nodes, &[0, 1, 2], &SnapshotOptions::default());
    assert_eq!(refs, ["e1", "e2"], "a nested root must not render again");
}

#[test]
fn scoped_render_ref_visibility_across_depth_compact_and_selector() {
    let nodes = impostor_iframe_tree();
    let full = vec!["e1", "e3", "e2"];

    let cases: [(&str, &[usize], SnapshotOptions, Vec<&str>); 5] = [
        ("full", &[0], SnapshotOptions::default(), full.clone()),
        (
            "depth 0 drops ref children",
            &[0],
            SnapshotOptions {
                depth: Some(0),
                ..SnapshotOptions::default()
            },
            Vec::new(),
        ),
        (
            "depth 1 keeps children",
            &[0],
            SnapshotOptions {
                depth: Some(1),
                ..SnapshotOptions::default()
            },
            full.clone(),
        ),
        (
            "compact keeps ref lines",
            &[0],
            SnapshotOptions {
                compact: true,
                ..SnapshotOptions::default()
            },
            full,
        ),
        (
            "selector narrows to subtree",
            &[4],
            SnapshotOptions::default(),
            vec!["e2"],
        ),
    ];

    for (label, roots, options, expected) in cases {
        assert_eq!(
            render_root_refs(&nodes, roots, &options),
            expected,
            "{label}"
        );
    }
}

#[test]
fn inline_iframe_lines_uses_iframe_metadata_and_enforces_depth_budget() {
    let nodes = impostor_iframe_tree();
    let depth_zero = SnapshotOptions {
        depth: Some(0),
        ..SnapshotOptions::default()
    };

    // The heading name quotes the actual Iframe ref, so text-based insertion would
    // place the child block before the real Iframe line.
    let mut lines = Vec::new();
    render_roots(&nodes, &[0], &mut lines, &SnapshotOptions::default());
    let lines = inline_iframe_lines(
        lines,
        vec![("e3".to_string(), vec![child_line("e4")])],
        None,
    );
    let inlined = finish_snapshot(lines, &SnapshotOptions::default());
    assert_eq!(inlined.refs, ["e1", "e3", "e4", "e2"]);
    let text: Vec<&str> = inlined.tree.lines().collect();
    let heading_line = text
        .iter()
        .position(|line| line.contains("Section [ref=e3]"))
        .expect("quoted impostor line");
    let iframe_line = text
        .iter()
        .position(|line| line.trim_start().starts_with("- Iframe"))
        .expect("iframe line");
    assert!(heading_line < iframe_line, "{}", inlined.tree);
    assert!(text[iframe_line + 1].contains("ref=e4"), "{}", inlined.tree);
    assert!(
        !text[heading_line + 1].contains("ref=e4"),
        "{}",
        inlined.tree
    );

    // When the Iframe line is filtered out, its child tree and refs stay out too.
    let mut hidden_lines = Vec::new();
    render_roots(&nodes, &[0], &mut hidden_lines, &depth_zero);
    let hidden_lines = inline_iframe_lines(
        hidden_lines,
        vec![("e3".to_string(), vec![child_line("e4")])],
        depth_zero.depth,
    );
    let hidden = finish_snapshot(hidden_lines, &depth_zero);
    assert!(hidden.refs.is_empty());
    assert!(!hidden.tree.contains("e4"));

    // A visible Iframe line sitting on the depth limit never pulls child lines in at depth 1.
    let mut budget_root = TreeNode::empty();
    budget_root.role = "RootWebArea".to_string();
    budget_root.children = vec![1];
    let budget_nodes = vec![budget_root, make_ref_node("Iframe", "Budget frame", "e7")];

    let mut clipped_lines = Vec::new();
    render_roots(&budget_nodes, &[0], &mut clipped_lines, &depth_zero);
    assert_eq!(clipped_lines.len(), 1);
    let clipped = finish_snapshot(
        inline_iframe_lines(
            clipped_lines,
            vec![("e7".to_string(), vec![child_line("e8")])],
            depth_zero.depth,
        ),
        &depth_zero,
    );
    assert_eq!(clipped.refs, ["e7"]);
    assert!(!clipped.tree.contains("e8"), "{}", clipped.tree);

    let mut unclipped_lines = Vec::new();
    render_roots(
        &budget_nodes,
        &[0],
        &mut unclipped_lines,
        &SnapshotOptions::default(),
    );
    let unclipped = finish_snapshot(
        inline_iframe_lines(
            unclipped_lines,
            vec![("e7".to_string(), vec![child_line("e8")])],
            None,
        ),
        &SnapshotOptions::default(),
    );
    assert_eq!(unclipped.refs, ["e7", "e8"]);
}

#[tokio::test]
async fn backend_selector_scope_keeps_outside_refs() {
    // BiDi and WebDriver both render through this pipeline: the ref table stays
    // page-wide while rendering narrows to the selected subtree.
    let nodes = vec![
        make_ax_node("0", "RootWebArea", "", &["1"], Some(0)),
        make_ax_node("1", "generic", "", &["2", "3"], Some(10)),
        make_ax_node("2", "button", "Keep", &[], Some(20)),
        make_ax_node("3", "button", "Other", &[], Some(30)),
    ];
    let urls = HashMap::new();
    let cursors = HashMap::new();
    let node_contexts: HashMap<i64, String> = HashMap::new();
    let context = || SnapshotRefContext {
        node_contexts: &node_contexts,
        session_id: "s",
        frame_id: None,
        document_is_known: true,
    };
    let options = SnapshotOptions::default();
    let mut ref_map = RefMap::new();
    ref_map.observe_document("s", None, Some("loader-1"));

    let full = snapshot_from_ax_nodes(
        &nodes,
        &urls,
        &cursors,
        &options,
        &mut ref_map,
        context(),
        |_| async { Vec::new() },
    )
    .await;
    assert_eq!(full.refs.len(), 2, "{}", full.tree);
    let kept = full.refs[0].clone();
    let outside = full.refs[1].clone();

    let scope = vec!["2".to_string()];
    let mut staged = ref_map.for_snapshot();
    let scoped = snapshot_from_ax_nodes_scoped(
        &nodes,
        &urls,
        &cursors,
        &options,
        &mut staged,
        context(),
        Some(&scope),
        |_| async { Vec::new() },
    )
    .await;
    assert_eq!(scoped.refs, vec![kept], "{}", scoped.tree);
    assert!(
        scoped.tree.contains("Keep") && !scoped.tree.contains("Other"),
        "{}",
        scoped.tree
    );
    assert!(
        staged.resolve_entry("s", &outside).is_ok(),
        "a scoped backend snapshot must keep refs it does not render"
    );
    ref_map.commit_snapshot(staged, "s");

    let again = snapshot_from_ax_nodes(
        &nodes,
        &urls,
        &cursors,
        &options,
        &mut ref_map,
        context(),
        |_| async { Vec::new() },
    )
    .await;
    assert_eq!(again.refs, full.refs, "ref ids stay stable across scopes");
}

#[tokio::test]
async fn scoped_inline_text_does_not_merge_across_scope_boundary() {
    // <div><span>Hello </span><span id="target">World</span></div>
    let nodes = vec![
        make_ax_node("0", "RootWebArea", "", &["1"], Some(0)),
        make_ax_node("1", "generic", "", &["2", "3"], Some(10)),
        make_ax_node("2", "StaticText", "Hello ", &[], Some(20)),
        make_ax_node("3", "StaticText", "World", &[], Some(30)),
    ];
    let urls = HashMap::new();
    let cursors = HashMap::new();
    let node_contexts: HashMap<i64, String> = HashMap::new();
    let context = || SnapshotRefContext {
        node_contexts: &node_contexts,
        session_id: "s",
        frame_id: None,
        document_is_known: true,
    };
    let options = SnapshotOptions::default();
    let mut ref_map = RefMap::new();

    for (target, expected, forbidden) in [("3", "World", "Hello"), ("2", "Hello", "World")] {
        let scoped = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursors,
            &options,
            &mut ref_map,
            context(),
            Some(&[target.to_string()]),
            |_| async { Vec::new() },
        )
        .await;
        assert!(
            scoped.tree.contains(expected) && !scoped.tree.contains(forbidden),
            "selecting span {target} must keep only its text: {:?}",
            scoped.tree
        );
    }
}
