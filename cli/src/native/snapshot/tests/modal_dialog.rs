use super::*;
use serde_json::json;

fn dialog_node(id: &str, role: &str, modal: Option<bool>, children: &[&str]) -> AXNode {
    AXNode {
        node_id: id.to_string(),
        role: Some(AXValue {
            value_type: "role".to_string(),
            value: Some(json!(role)),
        }),
        name: None,
        value: None,
        description: None,
        properties: modal.map(|modal| {
            vec![AXProperty {
                name: "modal".to_string(),
                value: AXValue {
                    value_type: "boolean".to_string(),
                    value: Some(json!(modal)),
                },
            }]
        }),
        child_ids: Some(children.iter().map(|child| (*child).to_string()).collect()),
        backend_d_o_m_node_id: None,
        ignored: None,
    }
}

fn painted(mut node: AXNode, backend_node_id: i64) -> AXNode {
    node.backend_d_o_m_node_id = Some(backend_node_id);
    node
}

fn ignored(mut node: AXNode) -> AXNode {
    node.ignored = Some(true);
    node
}

#[test]
fn modal_dialog_candidates_filters_to_unignored_modal_dialogs() {
    let cases = [
        (
            "non-modal dialogs excluded",
            vec![
                dialog_node("1", "RootWebArea", None, &["2"]),
                dialog_node("2", "dialog", None, &[]),
                dialog_node("3", "dialog", Some(false), &[]),
            ],
            vec![],
        ),
        (
            "ignored modal dialog excluded",
            vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                dialog_node("2", "button", None, &[]),
                ignored(dialog_node("3", "dialog", Some(true), &[])),
            ],
            vec![],
        ),
        (
            "unverified modal dialog stays a candidate until DOM check",
            vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                dialog_node("2", "button", None, &[]),
                dialog_node("3", "dialog", Some(true), &[]),
            ],
            vec![2],
        ),
    ];

    for (label, nodes, expected) in cases {
        assert_eq!(modal_dialog_candidates(&nodes), expected, "{label}");
    }
}

#[test]
fn topmost_modal_dialog_precedence() {
    struct Case {
        label: &'static str,
        nodes: Vec<AXNode>,
        visible_override: Option<Vec<usize>>,
        orders: Vec<(i64, i64)>,
        expected: Option<usize>,
    }

    let cases = [
        Case {
            label: "single modal dialog",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2"]),
                dialog_node("2", "main", None, &["3", "4"]),
                dialog_node("3", "button", None, &[]),
                dialog_node("4", "dialog", Some(true), &["5"]),
                dialog_node("5", "slider", None, &[]),
            ],
            visible_override: None,
            orders: vec![],
            expected: Some(3),
        },
        Case {
            label: "modal alertdialog",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2"]),
                dialog_node("2", "alertdialog", Some(true), &[]),
            ],
            visible_override: None,
            orders: vec![],
            expected: Some(1),
        },
        Case {
            label: "dialog without verified box does not scope",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                dialog_node("2", "button", None, &[]),
                dialog_node("3", "dialog", Some(true), &[]),
            ],
            visible_override: Some(vec![]),
            orders: vec![],
            expected: None,
        },
        Case {
            label: "hidden sibling leaves visible dialog in scope",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                dialog_node("2", "dialog", Some(true), &[]),
                dialog_node("3", "dialog", Some(true), &[]),
            ],
            visible_override: Some(vec![1]),
            orders: vec![],
            expected: Some(1),
        },
        Case {
            label: "nested inner dialog beats outer container",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2"]),
                dialog_node("2", "dialog", Some(true), &["4", "3"]),
                dialog_node("3", "dialog", Some(true), &[]),
                dialog_node("4", "button", None, &[]),
            ],
            visible_override: None,
            orders: vec![],
            expected: Some(2),
        },
        Case {
            label: "later sibling wins when unpainted",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                dialog_node("2", "dialog", Some(true), &[]),
                dialog_node("3", "dialog", Some(true), &[]),
            ],
            visible_override: None,
            orders: vec![],
            expected: Some(2),
        },
        Case {
            label: "higher paint order beats deeper nesting",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2", "6"]),
                dialog_node("2", "main", None, &["3"]),
                dialog_node("3", "div", None, &["4"]),
                dialog_node("4", "div", None, &["5"]),
                painted(dialog_node("5", "dialog", Some(true), &[]), 105),
                painted(dialog_node("6", "dialog", Some(true), &[]), 106),
            ],
            visible_override: None,
            orders: vec![(105, 7), (106, 9)],
            expected: Some(5),
        },
        Case {
            label: "higher paint order beats later sibling",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                painted(dialog_node("2", "dialog", Some(true), &[]), 20),
                painted(dialog_node("3", "dialog", Some(true), &[]), 21),
            ],
            visible_override: None,
            orders: vec![(20, 9), (21, 4)],
            expected: Some(1),
        },
        Case {
            label: "painted candidate beats unpainted candidate",
            nodes: vec![
                dialog_node("1", "RootWebArea", None, &["2", "3"]),
                painted(dialog_node("2", "dialog", Some(true), &[]), 30),
                dialog_node("3", "dialog", Some(true), &[]),
            ],
            visible_override: None,
            orders: vec![(30, 4)],
            expected: Some(1),
        },
    ];

    for case in cases {
        let visible: HashSet<usize> = match case.visible_override {
            Some(indices) => indices.into_iter().collect(),
            None => modal_dialog_candidates(&case.nodes).into_iter().collect(),
        };
        let paint_orders: HashMap<i64, i64> = case.orders.into_iter().collect();
        assert_eq!(
            topmost_modal_dialog(&case.nodes, &visible, &paint_orders),
            case.expected,
            "{}",
            case.label
        );
    }
}
