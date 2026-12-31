use super::*;

#[test]
fn summaries_only_emit_changes_and_clear_stale_context_once() {
    let mut state = RuntimeState::default();
    assert!(state.context_update("tab-a", &[]).is_none());
    assert!(state.context_unavailable().is_none());
    let mut tools = vec![normalize_tool(
        &json!({"name": "search", "frameId": "main", "inputSchema": {"type": "object"}}),
        "https://a.test",
    )
    .unwrap()];
    assert!(state.context_update("tab-a", &tools).is_some());
    assert!(state.context_update("tab-a", &tools).is_none());
    tools[0].input_schema = json!({"required": ["query"]});
    assert!(
        state.context_update("tab-a", &tools).is_some(),
        "schema-only changes must invalidate fetched metadata"
    );
    assert!(state.context_update("tab-b", &tools).is_some());
    state.observations.insert("tab-b".into(), Ok(()));
    state.clear_page_tools("tab-b");
    assert!(
        state.observations.contains_key("tab-b"),
        "navigation retains its subscription"
    );
    assert!(
        state.context_update("tab-b", &tools).is_some(),
        "new documents reannounce identical tools"
    );
    assert_eq!(state.context_update("tab-c", &[]).unwrap()["toolCount"], 0);
    assert!(state.context_update("tab-c", &[]).is_none());
    state.context_update("tab-b", &tools);
    assert_eq!(
        state.context_unavailable().unwrap()["status"],
        "unavailable"
    );
    assert!(state.context_unavailable().is_none());
    state.clear_all();
    assert!(state.observations.is_empty());
}

#[test]
fn proactive_catalog_count_limit_keeps_sorted_entries_and_total_count() {
    let tools: Vec<_> = (0..=MAX_CONTEXT_TOOLS)
        .rev()
        .map(|i| sample_tool(&format!("tool-{i:02}"), "Find a product", "f"))
        .collect();
    let context = context_from_tools(&tools);
    let listed = context["tools"].as_array().unwrap();
    assert_eq!(listed.len(), MAX_CONTEXT_TOOLS);
    for (i, tool) in listed.iter().enumerate() {
        assert_eq!(tool["name"], format!("tool-{i:02}"));
    }
    assert_eq!(context["toolCount"], tools.len());
    assert_eq!(context["truncated"], true);
    assert_eq!(context["untrusted"], true);
}

fn sample_tool(name: &str, description: &str, frame: &str) -> ToolRecord {
    super::ToolRecord {
        name: name.to_string(),
        description: description.to_string(),
        input_schema: serde_json::json!({}),
        annotations: serde_json::json!({}),
        origin: "https://example.com".to_string(),
        frame_id: frame.to_string(),
        backend_node_id: None,
    }
}

#[test]
fn context_update_reports_the_top_level_page_origin() {
    let mut state = super::RuntimeState::default();
    let tools = vec![sample_tool("a", "d", "f")];
    assert!(state
        .context_update("s", &tools)
        .unwrap()
        .get("pageOrigin")
        .is_none());
    state.update_main_frame("s", "f", "https://shop.example");
    let context = state.context_update("s", &tools).unwrap();
    assert_eq!(context["pageOrigin"], "https://shop.example");
    assert!(state.context_update("s", &tools).is_none());
    state.clear_page_tools("s");
    assert!(state
        .context_update("s", &tools)
        .unwrap()
        .get("pageOrigin")
        .is_none());
}

#[test]
fn small_catalog_preserves_descriptions_but_omits_schemas_and_annotations() {
    let long = "x".repeat(MAX_CONTEXT_DESCRIPTION_BYTES + 1);
    let mut tool = sample_tool("search", &long, "f");
    tool.input_schema = json!({"type": "object"});
    tool.annotations = json!({"readOnly": true});

    let context = context_from_tools(&[tool]);
    assert_eq!(
        context["tools"],
        json!([{
            "name": "search", "description": long, "origin": "https://example.com", "frameId": "f"
        }])
    );
    assert_eq!(context["truncated"], false);
    assert_eq!(context["toolCount"], 1);
}

#[test]
fn oversized_description_falls_back_to_a_bounded_summary() {
    // Whitespace expands JSON, but is collapsed in the announcement. Control
    // characters do the reverse, exercising the rendered budget separately.
    for desc in [
        format!("find{}items", " ".repeat(MAX_CONTEXT_BYTES)),
        "\u{80}".repeat(MAX_CONTEXT_BYTES / 8),
    ] {
        let context = context_from_tools(&[sample_tool("a", &desc, "f")]);
        assert_eq!(context["truncated"], true);
        assert!(context.to_string().len() <= MAX_CONTEXT_BYTES);
        assert!(context["tools"][0]["description"].as_str().unwrap().len() < desc.len());
    }
}

#[test]
fn large_catalog_rendered_size_fits_the_context_budget() {
    // Each soft hyphen renders as eight characters, so JSON bytes alone
    // understate the announcement size.
    let desc = "\u{00AD}".repeat(MAX_CONTEXT_DESCRIPTION_BYTES / 2);
    let tools: Vec<_> = (0..MAX_CONTEXT_TOOLS)
        .map(|i| sample_tool(&format!("tool-{i:02}"), &desc, "f"))
        .collect();
    let context = context_from_tools(&tools);
    assert_eq!(context["truncated"], true);
    let listed = context["tools"].as_array().unwrap().len();
    assert!((1..MAX_CONTEXT_TOOLS).contains(&listed));
    let announcement = crate::output::format_webmcp_context(
        &json!({ "webmcp": context }),
        &crate::output::OutputOptions::default(),
    )
    .unwrap();
    let records: Vec<_> = announcement
        .lines()
        .filter(|line| line.starts_with("[cross-origin "))
        .collect();
    assert_eq!(records.len(), listed);
    assert!(records.join("\n").len() <= MAX_CONTEXT_BYTES);
}

#[test]
fn catalog_above_full_description_limit_is_shortened() {
    let long = "x".repeat(super::MAX_CONTEXT_DESCRIPTION_BYTES * 2);
    let tools: Vec<_> = (0..super::MAX_FULL_DESCRIPTION_TOOLS + 1)
        .map(|i| sample_tool(&format!("t{i}"), &long, "f"))
        .collect();
    let context = super::context_from_tools(&tools);
    assert_eq!(context["truncated"], true);
    assert!(context["tools"][0]["description"].as_str().unwrap().len() < long.len());
}

#[test]
fn tool_name_that_cannot_fit_the_summary_is_omitted() {
    let name = "\0".repeat(MAX_CONTEXT_BYTES / 6);
    let context = context_from_tools(&[sample_tool(&name, "Find a product", "f")]);
    assert!(context.to_string().len() <= MAX_CONTEXT_BYTES);
    assert_eq!(context["available"], true);
    assert_eq!(context["truncated"], true);
    assert_eq!(context["tools"], json!([]));
}

#[tokio::test]
async fn webmcp_probe_accepts_either_response_while_the_other_command_stalls() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let window = Duration::from_millis(500);
    let tree = json!({"frameTree": {"frame": {"id": "root"}}});
    for (respond_to, response) in [
        ("Page.getFrameTree", tree.clone()),
        ("WebMCP.enable", json!({})),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (client, mut ws) = tokio::join!(
            crate::native::cdp::client::CdpClient::connect(&url),
            async {
                let (stream, _) = listener.accept().await.unwrap();
                tokio_tungstenite::accept_async(stream).await.unwrap()
            },
        );
        let client = client.unwrap();
        let serve = async {
            // Neither command can receive a response before both have arrived.
            let mut ids = HashMap::new();
            for _ in 0..2 {
                let message = ws.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(command["sessionId"], "session-1");
                ids.insert(
                    command["method"].as_str().unwrap().to_string(),
                    command["id"].clone(),
                );
            }
            assert!(ids.contains_key("Page.getFrameTree") && ids.contains_key("WebMCP.enable"));
            ws.send(Message::Text(
                json!({"id": ids[respond_to], "result": response}).to_string(),
            ))
            .await
            .unwrap();
        };
        let (report, ()) = tokio::time::timeout(window * 2, async {
            tokio::join!(probe_page(&client, Some("session-1"), true, window), serve)
        })
        .await
        .expect("both commands must share the caller's short probe window");
        client.close().await;

        if respond_to == "Page.getFrameTree" {
            assert_eq!(report.frame_tree, Some(tree.clone()));
            assert!(report.enabled.unwrap_err().contains("did not answer"));
        } else {
            assert!(report.frame_tree.is_none());
            report.enabled.unwrap();
        }
    }
}

#[test]
fn resolves_duplicate_names_with_frame() {
    let tools = vec![
        normalize_tool(&json!({"name":"search","frameId":"a"}), "https://a.test").unwrap(),
        normalize_tool(&json!({"name":"search","frameId":"b"}), "https://a.test").unwrap(),
    ];
    assert!(resolve_tool(&tools, "search", None)
        .unwrap_err()
        .starts_with(ERR_AMBIGUOUS_TOOL));
    assert_eq!(
        resolve_tool(&tools, "search", Some("b")).unwrap().frame_id,
        "b"
    );
}

#[test]
fn buffers_early_response() {
    let mut state = RuntimeState::default();
    state.apply_response(json!({
        "invocationId": "i1",
        "status": "Completed",
        "output": {"ok": true}
    }));
    state
        .insert(InvocationRecord::pending(
            "i1".to_string(),
            "search".to_string(),
            "f1".to_string(),
            "https://example.test".to_string(),
        ))
        .unwrap();
    assert_eq!(state.invocations["i1"].status, "completed");
    assert_eq!(state.invocations["i1"].result, Some(json!({"ok": true})));
}

#[test]
fn invocation_history_refuses_to_evict_pending_calls_and_evicts_oldest_completed() {
    let mut state = RuntimeState::default();
    let pending = |id: String| {
        InvocationRecord::pending(
            id,
            "tool".to_string(),
            "frame".to_string(),
            "https://example.test".to_string(),
        )
    };
    for i in 0..MAX_INVOCATION_HISTORY {
        state.insert(pending(format!("i{i}"))).unwrap();
    }
    assert!(state
        .insert(pending("latest".to_string()))
        .unwrap_err()
        .starts_with(ERR_TOO_MANY_INVOCATIONS));
    assert_eq!(state.invocations.len(), MAX_INVOCATION_HISTORY);
    assert!(!state.invocations.contains_key("latest"));

    for id in ["i2", "i1"] {
        state.apply_response(json!({"invocationId": id, "status": "Completed"}));
    }
    state.insert(pending("latest".to_string())).unwrap();
    assert_eq!(state.invocations.len(), MAX_INVOCATION_HISTORY);
    assert!(!state.invocations.contains_key("i1"));
    assert_eq!(state.invocations["i0"].status, "pending");
    assert_eq!(state.invocations["i2"].status, "completed");

    state.clear_invocations();
    assert!(state.invocations["latest"]
        .error
        .as_deref()
        .unwrap()
        .starts_with(ERR_CONTEXT_CHANGED));
    assert!(state
        .invocations
        .values()
        .all(InvocationRecord::is_terminal));
    assert_eq!(state.invocations["i2"].status, "completed");
}

#[test]
fn bounds_early_responses_and_output_storage() {
    let mut state = RuntimeState::default();
    for index in 0..MAX_EARLY_RESPONSES {
        state.apply_response(json!({
            "invocationId": format!("i{index}"),
            "status": "Completed",
        }));
    }
    state.apply_response(json!({
        "invocationId": "oversized",
        "status": "Completed",
        "output": {"value": "x".repeat(MAX_OUTPUT_BYTES)}
    }));
    assert_eq!(state.early_responses.len(), MAX_EARLY_RESPONSES);
    assert!(!state.early_responses.contains_key("i0"));

    state
        .insert(InvocationRecord::pending(
            "oversized".to_string(),
            "tool".to_string(),
            "frame".to_string(),
            "https://example.test".to_string(),
        ))
        .unwrap();
    let record = state.invocations["oversized"].to_json();
    assert_eq!(record["status"], "completed");
    assert_eq!(record["outputTruncated"], true);
    assert_eq!(record["output"]["truncated"], true);
    assert!(record["output"].to_string().len() < MAX_OUTPUT_BYTES);
}

#[test]
fn validates_input_shape_and_size() {
    assert!(validate_input(&json!([]))
        .unwrap_err()
        .starts_with(ERR_INVALID_INPUT));
    assert!(validate_input(&json!({"value": "x"})).is_ok());
    assert!(
        validate_input(&json!({"value": "x".repeat(MAX_INPUT_BYTES)}))
            .unwrap_err()
            .starts_with(ERR_INVALID_INPUT)
    );
}

#[test]
fn maps_protocol_errors_by_operation() {
    let unsupported = "CDP error (WebMCP.invokeTool): 'WebMCP.invokeTool' wasn't found";
    assert!(invoke_error(unsupported).starts_with(ERR_UNSUPPORTED));
    assert!(
        cancel_error("CDP error (WebMCP.cancelInvocation): No pending execution")
            .starts_with(ERR_INVOCATION_NOT_ACTIVE)
    );
    assert!(
        cancel_error("CDP error (WebMCP.cancelInvocation): internal failure")
            .starts_with(ERR_CANCEL_FAILED)
    );
}

#[test]
fn clears_only_pending_invocations_for_a_detached_frame() {
    let mut state = RuntimeState::default();
    for frame in ["a", "b"] {
        state
            .insert(InvocationRecord::pending(
                frame.to_string(),
                "tool".to_string(),
                frame.to_string(),
                "https://example.test".to_string(),
            ))
            .unwrap();
    }
    state.clear_frame_scope("session", "a");
    assert_eq!(state.invocations["a"].status, "failed");
    assert_eq!(state.invocations["b"].status, "pending");
}

#[test]
fn tracks_tools_by_frame_and_clears_their_scope() {
    let mut state = RuntimeState::default();
    state.update_frame_origin("session", "main", "https://example.test");
    state.update_frame_origin("session", "child", "https://frame.test");
    state.apply_tools_added(
        "session",
        &json!({
            "tools": [
                {"name": "search", "frameId": "main"},
                {"name": "search", "frameId": "child"}
            ]
        }),
        "null",
    );

    let tools = state.tools("session").unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(
        tools
            .iter()
            .find(|tool| tool.frame_id == "child")
            .unwrap()
            .origin,
        "https://frame.test"
    );

    state.apply_tools_removed(
        "session",
        &json!({
            "tools": [{"name": "search", "frameId": "main"}]
        }),
    );
    assert_eq!(state.tools("session").unwrap().len(), 1);

    state.clear_frame_scope("session", "child");
    assert!(state.tools("session").unwrap().is_empty());
}

#[test]
fn frame_origin_prefers_cdp_security_origin() {
    assert_eq!(
        frame_origin(&json!({
            "url": "about:blank",
            "securityOrigin": "https://parent.example"
        })),
        Some("https://parent.example".to_string())
    );
    assert_eq!(
        frame_origin(&json!({ "url": "https://example.test/path" })),
        Some("https://example.test".to_string())
    );
}

#[test]
fn child_frame_tool_without_a_frame_tree_entry_is_unverified() {
    let mut state = RuntimeState::default();
    state.update_main_frame("session", "root", "https://a.test");
    state.apply_tools_added(
        "session",
        &json!({"tools": [
            {"name": "top", "frameId": "root"},
            {"name": "child", "frameId": "child"},
        ]}),
        "https://a.test",
    );

    assert!(
        state.has_verified_origin("session", "root", "top"),
        "the page's own frame is verified by the page origin"
    );
    assert!(
        !state.has_verified_origin("session", "child", "child"),
        "a child frame must not inherit the page origin"
    );
    assert_eq!(
        state
            .tools("session")
            .unwrap()
            .iter()
            .find(|tool| tool.name == "child")
            .unwrap()
            .origin,
        "https://a.test",
        "the page origin stays as display text only"
    );

    // A frame tree that confirms the frame makes it trustworthy.
    state.update_frame_origin("session", "child", "https://b.test");
    assert!(state.has_verified_origin("session", "child", "child"));
}

#[test]
fn fresh_frame_tree_drops_verified_frames_it_no_longer_lists() {
    let mut state = RuntimeState::default();
    state.update_main_frame("session", "root", "https://a.test");
    state.update_frame_origin("session", "child", "https://b.test");
    state.apply_tools_added(
        "session",
        &json!({"tools": [
            {"name": "top", "frameId": "root"},
            {"name": "child", "frameId": "child"},
        ]}),
        "https://a.test",
    );
    assert!(state.has_verified_origin("session", "child", "child"));

    // The next frame tree no longer lists the child frame.
    let mut fresh = HashMap::new();
    fresh.insert("root".to_string(), "https://a.test".to_string());
    state.replace_frame_origins("session", fresh);

    assert!(
        state.has_verified_origin("session", "root", "top"),
        "a frame still in the tree stays verified"
    );
    assert!(
        !state.has_verified_origin("session", "child", "child"),
        "a frame the fresh tree dropped must not keep a stale origin"
    );
}

#[test]
fn bounds_the_page_tool_registry() {
    let mut state = RuntimeState::default();
    let tools = (0..=MAX_TOOL_COUNT)
        .map(|index| json!({"name": format!("tool_{index}"), "frameId": "main"}))
        .collect::<Vec<_>>();
    state.apply_tools_added(
        "session",
        &json!({ "tools": tools }),
        "https://example.test",
    );
    assert!(state
        .tools("session")
        .unwrap_err()
        .starts_with(ERR_OUTPUT_TOO_LARGE));

    state.apply_tools_removed(
        "session",
        &json!({
            "tools": [{"name": format!("tool_{}", MAX_TOOL_COUNT), "frameId": "main"}]
        }),
    );
    assert_eq!(state.tools("session").unwrap().len(), MAX_TOOL_COUNT);

    state.apply_tools_added(
        "session",
        &json!({
            "tools": [{
                "name": "oversized",
                "description": "x".repeat(MAX_TOOL_RECORD_BYTES),
                "frameId": "main"
            }]
        }),
        "https://example.test",
    );
    state.apply_tools_removed(
        "session",
        &json!({
            "tools": [{"name": "tool_0", "frameId": "main"}]
        }),
    );
    assert!(state
        .tools("session")
        .unwrap_err()
        .starts_with(ERR_OUTPUT_TOO_LARGE));
}

#[test]
fn isolates_tools_by_page_session() {
    let mut state = RuntimeState::default();
    state.apply_tools_added(
        "page-a",
        &json!({"tools": [{"name": "alpha", "frameId": "a"}]}),
        "https://a.test",
    );
    state.apply_tools_added(
        "page-b",
        &json!({"tools": [{"name": "beta", "frameId": "b"}]}),
        "https://b.test",
    );

    assert_eq!(state.tools("page-a").unwrap()[0].name, "alpha");
    assert_eq!(state.tools("page-b").unwrap()[0].name, "beta");

    state.clear_page_tools("page-a");
    assert!(state.tools("page-a").unwrap().is_empty());
    assert_eq!(state.tools("page-b").unwrap()[0].name, "beta");
}
