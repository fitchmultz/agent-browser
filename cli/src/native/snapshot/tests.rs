use super::*;

mod cdp_scope;
mod document_identity;
mod hints;
mod modal_dialog;
mod scoping;
mod tree_and_roles;

fn make_node(role: &str, name: &str, backend_node_id: Option<i64>) -> TreeNode {
    let mut node = TreeNode::empty();
    node.role = role.to_string();
    node.name = name.to_string();
    node.backend_node_id = backend_node_id;
    node
}

fn make_ref_node(role: &str, name: &str, ref_id: &str) -> TreeNode {
    let mut node = make_node(role, name, None);
    node.has_ref = true;
    node.ref_id = Some(ref_id.to_string());
    node
}

fn make_ax_node(
    id: &str,
    role: &str,
    name: &str,
    children: &[&str],
    backend: Option<i64>,
) -> AXNode {
    AXNode {
        node_id: id.to_string(),
        role: Some(AXValue {
            value_type: "role".to_string(),
            value: Some(Value::String(role.to_string())),
        }),
        name: Some(AXValue {
            value_type: "computedString".to_string(),
            value: Some(Value::String(name.to_string())),
        }),
        value: None,
        description: None,
        properties: None,
        child_ids: Some(children.iter().map(|child| (*child).to_string()).collect()),
        backend_d_o_m_node_id: backend,
        ignored: None,
    }
}
