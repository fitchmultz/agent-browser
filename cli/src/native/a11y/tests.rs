use super::*;
use crate::native::actions::tests::mock_cdp;

#[test]
fn audit_tags_ignore_blank_entries_and_surrounding_whitespace() {
    assert!(tag_values(None).is_empty());
    assert_eq!(
        tag_values(Some(" wcag2a, , wcag2aa,")),
        ["wcag2a", "wcag2aa"]
    );
}

#[test]
fn audit_expressions_pass_tags_and_report_selector_errors() {
    let tags = Some("wcag2a, wcag2aa");
    let selector = Some(r#"a[data-name="quoted"]"#);
    for expr in [
        run_expression(tags, selector),
        partial_expression(tags, selector, None, true),
    ] {
        assert!(expr.contains(r#"["wcag2a","wcag2aa"]"#));
        assert!(expr.contains(r#"const selector = "a[data-name=\"quoted\"]""#));
        assert!(expr.contains("catch (error)"));
        assert!(expr.contains("'Invalid selector: ' + selector"));
        assert!(expr.contains("'No element matches selector: ' + selector"));
    }
}

#[test]
fn test_finish_expression_uses_false_for_skipped_frames() {
    let finish = finish_expression(&[skipped_frame_partial()], None, None);
    assert!(finish.contains("agentAxe.finishRun([false], options)"));
}

#[test]
fn test_collect_frame_ids_recurses() {
    let tree = json!({
        "frame": { "id": "top" },
        "childFrames": [{
            "frame": { "id": "child" },
            "childFrames": [{ "frame": { "id": "grandchild" } }]
        }]
    });
    let mut frame_ids = Vec::new();

    collect_frame_ids(&tree, &mut frame_ids);

    assert_eq!(frame_ids, vec!["top", "child", "grandchild"]);
}

#[test]
fn test_frame_reaches_top_filters_background_frames() {
    let targets = HashMap::from([
        ("top".to_string(), frame_target("top", "top-session", None)),
        (
            "active-child".to_string(),
            frame_target("active-child", "active-session", Some("top")),
        ),
        (
            "background".to_string(),
            frame_target("background", "background-session", None),
        ),
        (
            "background-child".to_string(),
            frame_target("background-child", "background-session", Some("background")),
        ),
    ]);

    assert!(frame_reaches_top("active-child", "top", &targets));
    assert!(!frame_reaches_top("background-child", "top", &targets));
}

#[test]
fn test_frame_owner_expression_preserves_axe_selector_paths() {
    let expression = frame_owner_expression(&json!({
        "selector": ["#ancestor", ["#shadow-host", "iframe[data-name=\"quoted\"]"]]
    }))
    .unwrap();

    assert!(expression.contains(
        r##"const selectorPath = ["#ancestor",["#shadow-host","iframe[data-name=\"quoted\"]"]]"##
    ));
    assert!(expression.contains("root = element.shadowRoot"));
}

#[test]
fn test_collect_frame_targets_keeps_nested_oopif_live_url_regardless_of_session_order() {
    let iframe_sessions = HashMap::from([
        ("parent-oopif".to_string(), "S-z".to_string()),
        ("nested-oopif".to_string(), "S-a".to_string()),
    ]);
    let top_tree = json!({
        "frame": { "id": "top", "url": "https://top.example/" },
        "childFrames": [{
            "frame": { "id": "parent-oopif", "parentId": "top", "url": "https://parent.example/" }
        }]
    });
    let nested_tree = json!({
        "frame": { "id": "nested-oopif", "url": "https://nested.example/live-navigated" },
        "childFrames": [{
            "frame": { "id": "child", "parentId": "nested-oopif", "url": "https://nested.example/child" }
        }]
    });
    let parent_tree = json!({
        "frame": { "id": "parent-oopif", "url": "https://parent.example/live" },
        "childFrames": [{
            "frame": { "id": "nested-oopif", "parentId": "parent-oopif", "url": "https://nested.example/stale-initial" }
        }]
    });
    let nested = (&nested_tree, "S-a");
    let parent = (&parent_tree, "S-z");
    for trees in [[nested, parent], [parent, nested]] {
        let mut targets = HashMap::new();
        collect_frame_targets(&top_tree, "top-session", &iframe_sessions, &mut targets);
        for (tree, session) in trees {
            collect_frame_targets(tree, session, &iframe_sessions, &mut targets);
        }

        for (id, session, parent, url) in [
            ("top", "top-session", None, "https://top.example/"),
            (
                "parent-oopif",
                "S-z",
                Some("top"),
                "https://parent.example/live",
            ),
            (
                "nested-oopif",
                "S-a",
                Some("parent-oopif"),
                "https://nested.example/live-navigated",
            ),
            (
                "child",
                "S-a",
                Some("nested-oopif"),
                "https://nested.example/child",
            ),
        ] {
            let target = &targets[id];
            assert_eq!(target.session_id, session, "{id}");
            assert_eq!(target.parent_id.as_deref(), parent, "{id}");
            assert_eq!(target.url, url, "{id}");
        }
    }
}

#[tokio::test]
async fn frame_host_lookup_avoids_unrelated_sessions_and_propagates_cdp_errors() {
    let (client, calls) = mock_cdp(|request| {
        assert_eq!(request["method"], "Page.getFrameTree");
        match request["sessionId"].as_str().unwrap() {
            "top-ok" => Ok(json!({
                "frameTree": {
                    "frame": { "id": "top" },
                    "childFrames": [
                        { "frame": { "id": "same", "parentId": "top", "url": "https://top.example/same" } },
                        { "frame": { "id": "oopif", "parentId": "top", "url": "https://oopif.example/initial" } }
                    ]
                }
            })),
            "oopif-sid" => Ok(json!({
                "frameTree": {
                    "frame": { "id": "oopif", "url": "https://oopif.example/live" }
                }
            })),
            "top-err" => Err("Target closed".to_string()),
            _ => Ok(json!({})),
        }
    })
    .await;
    let iframe_sessions = HashMap::from([
        ("oopif".to_string(), "oopif-sid".to_string()),
        ("background".to_string(), "background-sid".to_string()),
    ]);

    for (frame, session, url, dedicated, expected_calls) in [
        (
            "same",
            "top-ok",
            "https://top.example/same",
            false,
            &["top-ok"][..],
        ),
        (
            "oopif",
            "oopif-sid",
            "https://oopif.example/live",
            true,
            &["top-ok", "oopif-sid"][..],
        ),
    ] {
        calls.lock().unwrap().clear();
        let host = frame_host_info(&client, "top-ok", &iframe_sessions, frame)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(host.session_id, session);
        assert_eq!(host.url, url);
        assert_eq!(host.is_dedicated_session, dedicated);
        let calls = calls.lock().unwrap();
        let sessions: Vec<_> = calls
            .iter()
            .map(|call| call["sessionId"].as_str().unwrap())
            .collect();
        assert_eq!(sessions.as_slice(), expected_calls);
    }

    let err = frame_host_info(&client, "top-err", &iframe_sessions, "same")
        .await
        .unwrap_err();
    assert!(err.contains("Target closed"), "{err}");
    client.close().await;
}
