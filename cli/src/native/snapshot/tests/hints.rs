use super::*;

fn hint_node(role: &str, name: &str, row: &str) -> TreeNode {
    let mut node = make_node(role, name, None);
    node.has_ref = true;
    node.hint_parts = Some(HintParts {
        row: row.to_string(),
        ..HintParts::default()
    });
    node
}

#[test]
fn hint_collision_windows_disambiguate_and_stay_idempotent() {
    let shared = "price column heading appears on every row of the table";
    assert!(shared.chars().count() > HINT_COMPONENT_MAX - "in:".len());
    let first = format!("{shared} alpha");
    let second = format!("{shared} beta");
    // A long unbroken word leaves no word boundary to back up to.
    let word = "x".repeat(180);
    let word_alpha = format!("{word}alpha");
    let word_beta = format!("{word}beta");
    // Multibyte scalars before the differing one must never split.
    let emoji_alpha = format!("{} alpha", "\u{1F600}".repeat(60));
    let emoji_beta = format!("{} beta", "\u{1F600}".repeat(60));
    // The literal separator shows up inside the row text itself.
    let literal_alpha = format!("{shared} ; in: alpha");
    let literal_beta = format!("{shared} ; in: beta");
    // One row is a prefix of the other.
    let prefix = "prefix row text that is shared between both controls";
    let prefix_long = format!("{prefix} and then some");
    // Three rows of one long word where the differing scalars sit 60 apart.
    let spans: Vec<String> = [None, Some(60), Some(120)]
        .into_iter()
        .map(|position| {
            let mut row = vec!['x'; 200];
            if let Some(position) = position {
                row[position] = 'b';
            }
            row.into_iter().collect()
        })
        .collect();
    // The third sample already prints a hint the first two collide on, so their rewritten
    // windows must steer clear of it.
    let guard: Vec<String> = [
        vec!['x'; 200],
        {
            let mut row = vec!['x'; 200];
            row[60] = 'b';
            row
        },
        {
            let mut row = vec!['x'; 45];
            row[22] = 'b';
            row
        },
    ]
    .into_iter()
    .map(|row| row.into_iter().collect())
    .collect();

    let mut nodes = vec![
        hint_node("button", "Delete", &first),
        hint_node("button", "Delete", &second),
        hint_node("button", "Move", &word_alpha),
        hint_node("button", "Move", &word_beta),
        hint_node("button", "Emoji", &emoji_alpha),
        hint_node("button", "Emoji", &emoji_beta),
        hint_node("button", "Literal", &literal_alpha),
        hint_node("button", "Literal", &literal_beta),
        hint_node("button", "Prefix", prefix),
        hint_node("button", "Prefix", &prefix_long),
        hint_node("button", "Same", &first),
        hint_node("button", "Same", &first),
        hint_node("button", "Span", &spans[0]),
        hint_node("button", "Span", &spans[1]),
        hint_node("button", "Span", &spans[2]),
        hint_node("button", "Guard", &guard[0]),
        hint_node("button", "Guard", &guard[1]),
        hint_node("button", "Guard", &guard[2]),
    ];
    let unique = hint_node("button", "Unique", &format!("{shared} unique"));
    let unique_expected = unique.hint_parts.as_ref().unwrap().display().unwrap();
    nodes.push(unique);

    apply_hint_displays(&mut nodes);

    let hint = |idx: usize| nodes[idx].hint.clone().expect("hint");
    for (left, right) in [(0, 1), (2, 3), (4, 5), (6, 7)] {
        assert_ne!(hint(left), hint(right), "rows must stay distinguishable");
        assert!(hint(left).contains("alpha"), "{}", hint(left));
        assert!(hint(right).contains("beta"), "{}", hint(right));
    }
    assert_ne!(
        hint(8),
        hint(9),
        "a prefix row still differs from its longer row"
    );
    assert_eq!(hint(10), hint(11), "identical rows keep one hint");
    assert!(hint(13).contains('b'), "{}", hint(13));
    assert!(hint(14).contains('b'), "{}", hint(14));
    let span_hints = [hint(12), hint(13), hint(14)];
    assert_eq!(
        span_hints.iter().collect::<HashSet<_>>().len(),
        3,
        "three rows differing 60 scalars apart stay distinct: {span_hints:?}"
    );
    let guard_hints = [hint(15), hint(16), hint(17)];
    assert_eq!(
        guard_hints.iter().collect::<HashSet<_>>().len(),
        3,
        "a rewritten window must not land on an existing hint: {guard_hints:?}"
    );
    assert_eq!(hint(18), unique_expected, "a unique hint stays untouched");
    for (idx, node) in nodes.iter().enumerate() {
        let value = node.hint.as_deref().expect("hint");
        assert!(
            value.chars().count() <= HINT_COMPONENT_MAX,
            "hint {idx} exceeds the component cap: {value}"
        );
    }

    // Resolving again must be a no-op; windows never feed back into another pass.
    let first_pass: Vec<String> = nodes
        .iter()
        .map(|node| node.hint.clone().expect("hint"))
        .collect();
    apply_hint_displays(&mut nodes);
    let second_pass: Vec<String> = nodes
        .iter()
        .map(|node| node.hint.clone().expect("hint"))
        .collect();
    assert_eq!(
        first_pass, second_pass,
        "resolving twice must not change hints"
    );
}

/// A scoped view only asks for hints on the controls it renders, while label counts stay
/// page-wide.
#[test]
fn scoped_snapshot_hints_cover_only_rendered_roots() {
    let mut inside = make_node("button", "", Some(1));
    inside.has_ref = true;
    let mut outside = make_node("button", "", Some(2));
    outside.has_ref = true;
    let nodes = vec![inside, outside];

    assert_eq!(hint_targets(&nodes, None), vec![(0, 1), (1, 2)]);
    let rendered = reachable_indices(&nodes, &[0]);
    assert_eq!(
        hint_targets(&nodes, Some(&rendered)),
        vec![(0, 1)],
        "an unrendered control must not cost a hint lookup"
    );
}

#[test]
fn many_same_label_hint_collision_groups_stay_linear_and_distinct() {
    let mut nodes: Vec<TreeNode> = Vec::with_capacity(400 * 4);
    for group in 0..400usize {
        let shared_prefix = format!("group-{group:04}-{}", "a".repeat(52));
        for variant in ["alpha", "beta"] {
            nodes.push(hint_node(
                "button",
                "Edit",
                &format!("{shared_prefix} {variant}"),
            ));
        }
        // Identical-row colliding pair should be skipped without extra work.
        let identical = format!("ident-{group:04}-{}", "b".repeat(52));
        for _ in 0..2 {
            nodes.push(hint_node("button", "Edit", &identical));
        }
    }
    apply_hint_displays(&mut nodes);
    let mut distinct_hints: HashSet<String> = HashSet::new();
    for chunk in nodes.chunks(4) {
        let a = chunk[0].hint.clone().expect("alpha hint");
        let b = chunk[1].hint.clone().expect("beta hint");
        assert_ne!(a, b);
        assert!(distinct_hints.insert(a));
        assert!(distinct_hints.insert(b));
        assert_eq!(chunk[2].hint, chunk[3].hint);
    }
}

/// Every neighbour window is already taken, so the hint must fall back to the salted hash
/// while keeping the whole `in:` component inside the hint cap. The fixture also carries the
/// icon, image and stable-key pieces, so the printed hint keeps all of them.
#[test]
fn snapshot_hint_hashed_fallback_salts_until_unique() {
    let parts = HintParts {
        icon: "lucide-trash-2".to_string(),
        img: "delete-row".to_string(),
        key: "data-testid:row-delete".to_string(),
        row: String::new(),
    };
    assert!(parts.has_any());
    let text = format!(
        "{} row variant {}",
        "cell text ".repeat(20),
        "x".repeat(200)
    );
    let row: Vec<char> = text.chars().collect();
    let differing = row.len() / 2;
    let preferred = differing_window_start(&row, differing);
    let last_start = row.len() - HINT_ROW_WINDOW_MAX;
    assert!(
        preferred >= MAX_NEIGHBOR_STEPS && preferred + MAX_NEIGHBOR_STEPS <= last_start,
        "the fixture needs a full neighbourhood on both sides of {preferred}"
    );

    let mut used: HashSet<String> = (0..=last_start)
        .map(|start| hint_display(&parts, &row_window(&row, start)))
        .collect();

    for salt in 0..3 {
        let window = unique_window(&parts, &row, differing, &used);
        let hint = hint_display(&parts, &window);
        assert!(
            window.contains('#'),
            "an exhausted neighbourhood has to hash the window: {window:?}"
        );
        assert!(
            window.ends_with(&format!("{salt:02x}")),
            "the salt must step after each pick: {window:?}"
        );
        assert!(
            hint.starts_with("icon:lucide-trash-2; img:delete-row; data-testid:row-delete; in:"),
            "{hint}"
        );
        assert!(
            window.chars().count() + "in:".len() <= HINT_COMPONENT_MAX,
            "the hashed window must stay inside the component cap: {window:?}"
        );
        assert!(used.insert(hint), "each salt must print a new hint");
    }
}
