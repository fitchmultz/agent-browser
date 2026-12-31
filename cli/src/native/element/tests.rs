use super::*;
use crate::native::actions::tests::mock_cdp;

fn ax(role: &str, name: &str, id: Option<i64>, ignored: bool) -> AXNode {
    let val = |t: &str, v: &str| AXValue {
        value_type: t.into(),
        value: Some(serde_json::json!(v)),
    };
    AXNode {
        node_id: "1".into(),
        role: Some(val("role", role)),
        name: Some(val("computedString", name)),
        value: None,
        description: None,
        properties: None,
        child_ids: None,
        backend_d_o_m_node_id: id,
        ignored: Some(ignored),
    }
}

#[test]
fn test_select_unique_node_id_returns_the_only_match() {
    let nodes = vec![
        ax("button", "Approve", Some(1), true),
        ax("button", "Approve", Some(7), false),
        ax("button", "Reject", Some(8), false),
    ];
    assert_eq!(select_unique_node_id(&nodes, "button", "Approve"), Ok(7));
}

#[test]
fn test_select_unique_node_id_normalizes_presentational_iframes() {
    let mut nodes = vec![
        ax("IframePresentational", "", Some(1), true),
        ax("IframePresentational", "", Some(7), false),
        ax("Iframe", "Other", Some(8), false),
    ];
    assert_eq!(select_unique_node_id(&nodes, "Iframe", ""), Ok(7));

    nodes.push(ax("Iframe", "", Some(9), false));
    assert!(select_unique_node_id(&nodes, "Iframe", "")
        .unwrap_err()
        .contains("several elements now match"));
}

#[test]
fn test_select_unique_node_id_rejects_multiple_matches() {
    let ambiguous = "Stale ref for role=button name=Approve cannot be recovered: several elements now match. Run snapshot again and use a fresh ref.";
    for first_id in [Some(1), None] {
        let nodes = [
            ax("button", "Approve", first_id, false),
            ax("button", "Approve", Some(2), false),
        ];
        assert_eq!(
            select_unique_node_id(&nodes, "button", "Approve").unwrap_err(),
            ambiguous
        );
    }
}

#[test]
fn test_select_unique_node_id_keeps_not_found_and_missing_id_errors() {
    let nodes = vec![ax("button", "Reject", Some(1), false)];
    assert_eq!(
        select_unique_node_id(&nodes, "button", "Approve"),
        Err("Could not locate element with role=button name=Approve".to_string())
    );
    let nodes = vec![ax("button", "Approve", None, false)];
    assert_eq!(
        select_unique_node_id(&nodes, "button", "Approve"),
        Err("AX node has no backendDOMNodeId for role=button name=Approve".to_string())
    );
}

#[test]
fn parses_supported_ref_forms_without_consuming_css_selectors() {
    for input in ["e42", "@e42", "ref=e42"] {
        assert_eq!(parse_ref(input).as_deref(), Some("e42"), "{input}");
    }
    for input in ["button", "e", "e1:hover", "1", ""] {
        assert_eq!(parse_ref(input), None, "{input:?}");
    }
}

#[test]
fn test_ref_map_clear_preserves_monotonic_numbering() {
    let mut map = RefMap::new();
    map.add("e1".to_string(), Some(42), "button", "Submit", None);
    assert_eq!(map.get("e1").unwrap().role, "button");
    assert!(map.get("e2").is_none());
    map.set_next_ref_num(2);

    map.begin_snapshot();

    assert!(map.get("e1").is_none());
    assert_eq!(map.next_ref_num(), 2);
}

#[test]
fn refs_carry_the_document_they_were_issued_in() {
    let mut map = RefMap::new();
    assert!(map.observe_document("page-a", None, Some("loader-1")));
    map.add("e1".to_string(), Some(1), "button", "Go", None);
    map.bind_recorded_document("e1", "page-a", None);
    // A later temp ref for another document does not rebind the first.
    map.add("e2".to_string(), Some(2), "button", "Go", None);
    map.bind_document("e2", "loader-2");
    assert_eq!(
        map.get("e1").unwrap().loader_id,
        Some("loader-1".to_string())
    );
    assert_eq!(
        map.get("e2").unwrap().loader_id,
        Some("loader-2".to_string())
    );
    // Without a recorded document a ref carries none.
    map.add("e3".to_string(), Some(3), "button", "Go", None);
    map.bind_recorded_document("e3", "page-b", None);
    assert_eq!(map.get("e3").unwrap().loader_id, None);
}

#[test]
fn document_identity_is_per_page_and_frame() {
    let mut map = RefMap::new();
    assert_eq!(map.recorded_loader("page-a", None), None);
    assert!(map.observe_document("page-a", None, Some("main-1")));
    assert!(map.observe_document("page-a", Some("f"), Some("frame-1")));
    assert_eq!(map.recorded_loader("page-a", None), Some("main-1"));
    assert_eq!(map.recorded_loader("page-a", Some("f")), Some("frame-1"));
    // A frame-only snapshot after a navigation records the frame alone.
    map.invalidate_page("page-a");
    assert!(map.observe_document("page-a", Some("f"), Some("frame-2")));
    assert_eq!(map.recorded_loader("page-a", None), None);
    assert_eq!(map.recorded_loader("page-a", Some("f")), Some("frame-2"));
}

#[test]
fn test_durable_refs_are_scoped_by_document_and_frame() {
    let mut map = RefMap::new();
    assert!(map.observe_document("page-a", None, Some("loader-a")));
    assert!(map.observe_document("page-a", Some("frame-a"), Some("frame-loader")));
    map.remember_durable_ref("page-a", None, 42, "e1");
    map.remember_durable_ref("page-a", Some("frame-a"), 42, "e2");
    assert_eq!(map.durable_ref("page-a", None, 42), Some("e1"));
    assert_eq!(map.durable_ref("page-a", Some("frame-a"), 42), Some("e2"));
    assert_eq!(map.durable_ref("page-b", None, 42), None);

    map.invalidate_page("page-a");
    assert_eq!(map.durable_ref("page-a", None, 42), None);
    assert_eq!(map.next_ref_num(), 1);
}

#[test]
fn invalidating_one_page_preserves_other_page_documents() {
    let mut map = RefMap::new();
    assert!(map.observe_document("page-a", None, Some("loader-a")));
    map.remember_durable_ref("page-a", None, 42, "e1");
    assert!(map.observe_document("page-b", None, Some("loader-b")));
    map.remember_durable_ref("page-b", None, 42, "e2");

    map.invalidate_page("page-b");

    assert_eq!(map.durable_ref("page-a", None, 42), Some("e1"));
    assert_eq!(map.durable_ref("page-b", None, 42), None);
}

fn add_document(map: &mut RefMap, page: &str, loader: &str, ref_id: &str) {
    map.set_main_frame(page, "main");
    assert!(map.observe_document(page, None, Some(loader)));
    map.add(ref_id.to_string(), Some(42), "button", "Go", None);
    map.bind_recorded_document(ref_id, page, None);
    map.remember_durable_ref(page, None, 42, ref_id);
}

#[test]
fn bfcache_restores_documents_archived_on_navigation_and_leave() {
    let mut map = RefMap::new();
    add_document(&mut map, "page", "loader-1", "e1");
    assert!(map.observe_document("page", Some("child"), Some("child-loader")));
    map.remember_durable_ref("page", Some("child"), 43, "e2");
    assert!(!map.on_frame_navigated("page", "main", "loader-2", false));
    assert!(map
        .resolve_entry("page", "e1")
        .unwrap_err()
        .contains(STALE_DOCUMENT_MARKER));
    assert_eq!(
        map.resolve_entry("page", "missing").unwrap_err(),
        "Unknown ref: missing"
    );
    add_document(&mut map, "page", "loader-2", "e3");
    map.on_page_leave("page");
    assert!(map.on_frame_navigated("page", "main", "loader-1", true));
    assert!(!map.get("e1").unwrap().allow_role_fallback);
    assert_eq!(map.durable_ref("page", None, 42), Some("e1"));
    assert_eq!(map.durable_ref("page", Some("child"), 43), Some("e2"));
    assert!(map.is_active_document("page", "loader-1"));
    assert!(map.on_frame_navigated("page", "main", "loader-1", true));
    assert!(map.on_frame_navigated("page", "main", "loader-2", true));
    assert!(!map.get("e3").unwrap().allow_role_fallback);
    assert!(map.get("e1").is_none());
}

#[test]
fn bfcache_is_a_per_page_lru() {
    let mut map = RefMap::new();
    for i in 1..=7 {
        add_document(&mut map, "page", &format!("loader-{i}"), &format!("e{i}"));
        map.on_page_leave("page");
    }
    assert_eq!(map.history.bfcache["page"].len(), BFCACHE_LRU_CAPACITY);
    assert_eq!(
        map.resolve_entry("page", "e1").unwrap_err(),
        "Unknown ref: e1"
    );
    assert!(map
        .resolve_entry("page", "e2")
        .unwrap_err()
        .contains(STALE_DOCUMENT_MARKER));

    let mut refreshed = RefMap::new();
    for i in 1..=6 {
        add_document(
            &mut refreshed,
            "page",
            &format!("loader-{i}"),
            &format!("e{i}"),
        );
        refreshed.on_page_leave("page");
    }
    assert!(refreshed.on_frame_navigated("page", "main", "loader-1", true));
    refreshed.on_page_leave("page");
    add_document(&mut refreshed, "page", "loader-7", "e7");
    refreshed.on_page_leave("page");
    assert_eq!(
        refreshed.resolve_entry("page", "e2").unwrap_err(),
        "Unknown ref: e2"
    );
    assert!(refreshed.on_frame_navigated("page", "main", "loader-1", true));
    assert!(refreshed.get("e1").is_some());
}

#[test]
fn non_restore_navigation_does_not_reactivate_cached_refs() {
    let mut map = RefMap::new();
    add_document(&mut map, "page", "loader", "e1");
    map.on_page_leave("page");
    assert!(!map.on_frame_navigated("page", "main", "loader", false));
    assert!(map.get("e1").is_none());
    assert!(map
        .resolve_entry("page", "e1")
        .unwrap_err()
        .contains(STALE_DOCUMENT_MARKER));
}

#[test]
fn closing_one_page_keeps_other_pages_cache_and_active_refs() {
    let mut map = RefMap::new();
    add_document(&mut map, "page-a", "loader-a", "e1");
    map.on_page_leave("page-a");
    add_document(&mut map, "page-b", "loader-b", "e2");
    map.on_page_leave("page-b");
    assert!(map.on_frame_navigated("page-b", "main", "loader-b", true));
    map.on_page_closed("page-a");
    assert_eq!(
        map.resolve_entry("page-a", "e1").unwrap_err(),
        "Unknown ref: e1"
    );
    assert!(map.has_active_refs("page-b"));
    map.on_page_leave("page-b");
    assert!(map.on_frame_navigated("page-b", "main", "loader-b", true));
}

#[test]
fn background_restore_does_not_replace_active_page() {
    let mut map = RefMap::new();
    add_document(&mut map, "page-a", "loader-a", "e1");
    map.on_page_leave("page-a");
    add_document(&mut map, "page-b", "loader-b", "e2");
    assert!(!map.on_frame_navigated("page-a", "main", "loader-a", true));
    assert!(map.has_active_refs("page-b"));
    assert!(map.get("e2").is_some());
    assert!(map
        .resolve_entry("page-a", "e1")
        .unwrap_err()
        .contains(STALE_DOCUMENT_MARKER));
    map.on_page_leave("page-b");
    assert!(map.on_frame_navigated("page-a", "main", "loader-a", true));
    assert!(map.has_active_refs("page-a"));
    map.on_page_leave("page-a");
    assert!(map.on_frame_navigated("page-b", "main", "loader-b", true));
    assert!(map.has_active_refs("page-b"));
}

#[test]
fn closing_page_clears_refs_without_active_page() {
    let mut map = RefMap::new();
    map.add("e1".to_string(), Some(42), "button", "Go", None);
    map.on_page_closed("page");
    assert!(map.get("e1").is_none());
}

#[test]
fn committing_changed_snapshot_archives_prior_document() {
    let mut map = RefMap::new();
    assert!(map.observe_document("other-page", None, Some("other-loader")));
    map.remember_durable_ref("other-page", None, 43, "e3");
    add_document(&mut map, "page", "loader-1", "e1");
    let mut staged = map.for_snapshot();
    add_document(&mut staged, "page", "loader-2", "e2");
    map.commit_snapshot(staged, "page");
    assert!(map.has_active_refs("page"));
    assert_eq!(map.durable_ref("other-page", None, 43), Some("e3"));
    assert!(map.on_frame_navigated("page", "main", "loader-1", true));
    assert!(map.get("e1").is_some());
    assert!(!map.get("e1").unwrap().allow_role_fallback);
}

#[tokio::test]
async fn document_guard_survives_oopif_session_rebinding() {
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let navigated = Arc::new(AtomicBool::new(false));
    let server_navigated = navigated.clone();
    let (client, calls) = mock_cdp(move |request| {
        assert_eq!(request["method"], "Page.getFrameTree");
        let tree = match request["sessionId"].as_str().unwrap() {
            "page" => json!({"frame": {"id": "main"}, "childFrames": [
                {"frame": {"id": "child", "parentId": "main"}}
            ]}),
            session @ ("old-session" | "new-session") => {
                let loader = if session == "new-session" && server_navigated.load(Ordering::Relaxed)
                {
                    "loader-2"
                } else {
                    "loader-1"
                };
                json!({"frame": {"id": "child", "parentId": "main", "loaderId": loader}})
            }
            session => panic!("unexpected session {session}"),
        };
        Ok(json!({"frameTree": tree}))
    })
    .await;
    let mut map = RefMap::new();
    map.add_with_frame(
        "e1".to_string(),
        Some(42),
        "button",
        "Go",
        None,
        Some("child"),
    );
    map.bind_document("e1", "loader-1");
    let entry = map.get("e1").unwrap();
    for session in ["old-session", "new-session"] {
        calls.lock().unwrap().clear();
        let sessions = HashMap::from([("child".to_string(), session.to_string())]);
        ensure_ref_document_current(&client, "page", "e1", entry, &sessions)
            .await
            .unwrap();
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call["sessionId"] == session));
    }
    navigated.store(true, Ordering::Relaxed);
    let sessions = HashMap::from([("child".to_string(), "new-session".to_string())]);
    let error = ensure_ref_document_current(&client, "page", "e1", entry, &sessions)
        .await
        .unwrap_err();
    assert!(error.contains(STALE_DOCUMENT_MARKER));
    client.close().await;
}

#[test]
fn xpath_count_uses_the_snapshot_length() {
    let count = build_count_elements_js("xpath=//li");
    assert!(count.contains("call(document, 'evaluate', \"//li\""));
    assert!(count.contains("XPathResult.ORDERED_NODE_SNAPSHOT_TYPE"));
    assert!(count.contains(".snapshotLength"));
}

#[test]
fn xpath_lookup_requires_the_equals_prefix_and_passes_through_empty_xpath() {
    assert!(build_find_element_js("xpath=").contains("call(document, 'evaluate', \"\""));
    assert!(build_find_element_js("xpath").contains("call(document, 'querySelector', \"xpath\")"));
}

#[test]
fn resolves_element_session_by_frame_attachment() {
    let iframe_sessions = HashMap::from([("oopif".to_string(), "iframe-session".to_string())]);
    for (frame, expected) in [
        (Some("oopif"), "iframe-session"),
        (Some("in-process"), "parent-session"),
        (None, "parent-session"),
    ] {
        assert_eq!(
            resolve_frame_session(frame, "parent-session", &iframe_sessions),
            expected
        );
    }
}

#[test]
fn text_selector_preserves_literal_spaces_but_blank_needles_count_zero() {
    assert_eq!(text_selector_needle("text= Save "), Some(" Save "));
    for selector in ["text=", "text=  \t\n"] {
        assert_eq!(text_selector_needle(selector), None);
        assert_eq!(text_selector_count_js(selector).as_deref(), Some("0"));
    }
    assert_eq!(text_selector_needle("#save"), None);
}

#[test]
fn text_selector_escapes_the_literal_substring() {
    let js = build_find_element_js("text=a\"b\\c</script>");
    assert!(
        js.contains(r#""a\"b\\c</script>""#),
        "the needle must be JSON encoded: {js}"
    );
    assert!(js.contains(".includes(needle)"));
    assert!(js.contains("noscript: true"));
}

#[test]
fn hidden_label_fallback_handles_radios_clipping_and_ancestor_frames() {
    assert!(HIDDEN_CONTROL_LABEL_JS.contains("type !== 'checkbox' && type !== 'radio'"));
    assert!(HIDDEN_CONTROL_LABEL_JS
        .contains("if (el.disabled || (el.matches && el.matches(':disabled'))) return null"));
    assert!(HIDDEN_CONTROL_LABEL_JS.contains("boxStyle.clipPath && boxStyle.clipPath !== 'none'"));
    assert!(HIDDEN_CONTROL_LABEL_JS.contains("label.control !== el"));
    assert!(HIDDEN_CONTROL_LABEL_JS.contains("win.frameElement"));
}

#[test]
fn campaign_exact_temp_ref_keeps_frame_and_has_no_fallback() {
    let mut map = RefMap::new();
    map.add_exact_backend_node_in_frame("e9".to_string(), 42, Some("frame-1"));
    let entry = map.get("e9").unwrap();
    assert_eq!(entry.backend_node_id, Some(42));
    assert_eq!(entry.frame_id.as_deref(), Some("frame-1"));
    assert!(!entry.allow_role_fallback);
    assert!(entry.loader_id.is_none());

    map.bind_document("e9", "loader-1");
    assert_eq!(
        map.get("e9").unwrap().loader_id.as_deref(),
        Some("loader-1")
    );
}

#[test]
fn click_actionability_does_not_apply_the_aria_disabled_query_rule() {
    assert!(ELEMENT_ENABLED_JS.contains("this.matches(':disabled')"));
    assert!(
        !actionability_js().contains("aria-disabled"),
        "click actionability must not change"
    );
}
