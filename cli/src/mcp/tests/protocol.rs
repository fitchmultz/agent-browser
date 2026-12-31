use super::*;

#[test]
fn tools_list_uses_unique_names() {
    let tools = tools();
    let mut names = std::collections::HashSet::new();
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        assert!(name.starts_with("agent_browser_"), "{name}");
        assert!(names.insert(name), "duplicate tool: {name}");
    }
}

#[test]
fn tools_list_is_paginated() {
    let config = McpConfig::all();
    let first_page = list_tools(None, &config).unwrap();
    let first_tools = first_page["tools"].as_array().unwrap();
    assert_eq!(first_tools.len(), TOOL_LIST_PAGE_SIZE);
    let next_cursor = first_page["nextCursor"].as_str().unwrap();

    let second_page = list_tools(Some(&json!({ "cursor": next_cursor })), &config).unwrap();
    let second_tools = second_page["tools"].as_array().unwrap();
    assert!(!second_tools.is_empty());
    assert_ne!(first_tools[0]["name"], second_tools[0]["name"]);
}

#[test]
fn tools_list_rejects_invalid_cursor() {
    let err = list_tools(
        Some(&json!({ "cursor": "not-a-cursor" })),
        &McpConfig::all(),
    )
    .unwrap_err();
    assert_eq!(err.code, -32602);
}

#[test]
fn tools_list_defaults_to_core_profile() {
    let config = McpConfig::default();
    let result = list_tools(None, &config).unwrap();
    let names: Vec<&str> = result["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();

    assert!(names.contains(&TOOL_TOOLS_PROFILES));
    assert!(names.contains(&TOOL_OPEN));
    assert!(names.contains(&TOOL_READ));
    assert!(names.contains(&TOOL_SNAPSHOT));
    assert!(names.contains(&TOOL_CLICK));
    assert!(names.contains(&TOOL_SCREENSHOT));
    assert!(!names.contains(&TOOL_NETWORK_HAR_START));
    assert!(!names.contains(&TOOL_PLUGIN_LIST));
    assert!(!names.contains(&TOOL_REACT_TREE));
    assert!(result.get("nextCursor").is_none());
}

/// A blocking JavaScript dialog fails every other tool, so the default
/// profile has to carry the three tools that recover the page.
#[test]
fn core_profile_includes_dialog_recovery_tools() {
    let config = McpConfig::default();
    for name in [TOOL_DIALOG_STATUS, TOOL_DIALOG_ACCEPT, TOOL_DIALOG_DISMISS] {
        assert!(config.allows(name), "{name} must be in the core profile");
    }
    let listed_result = list_tools(None, &config).unwrap();
    let listed: Vec<&str> = listed_result["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(listed.contains(&TOOL_DIALOG_STATUS), "{listed:?}");
    assert!(listed.contains(&TOOL_DIALOG_ACCEPT), "{listed:?}");
    assert!(listed.contains(&TOOL_DIALOG_DISMISS), "{listed:?}");
    assert!(!listed.contains(&TOOL_FRAME_SWITCH), "{listed:?}");
}

#[test]
fn tools_list_supports_composed_profiles() {
    let config = McpConfig::from_profiles(vec![ToolProfile::Core, ToolProfile::React]);
    let result = list_tools(None, &config).unwrap();
    let names: Vec<&str> = result["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();

    assert!(names.contains(&TOOL_OPEN));
    assert!(names.contains(&TOOL_REACT_TREE));
    assert!(names.contains(&TOOL_VITALS));
    assert!(!names.contains(&TOOL_NETWORK_HAR_START));
}

#[test]
fn parse_mcp_config_accepts_tools_profiles() {
    let config = parse_mcp_config(&["--tools".into(), "core,network".into()]).unwrap();
    assert!(config.allows(TOOL_OPEN));
    assert!(config.allows(TOOL_READ));
    assert!(config.allows(TOOL_NETWORK_REQUESTS));
    assert!(!config.allows(TOOL_REACT_TREE));
}

#[test]
fn parse_mcp_config_accepts_all_profile() {
    let config = parse_mcp_config(&["--tools=all".into()]).unwrap();
    assert!(config.allows(TOOL_OPEN));
    assert!(config.allows(TOOL_READ));
    assert!(config.allows(TOOL_NETWORK_HAR_START));
    assert!(config.allows(TOOL_REACT_TREE));
}

/// The open description names every engine and driver code the daemon can
/// return, so an agent reading the schema can branch on them.
#[test]
fn open_description_names_every_engine_error_code() {
    let description = tools()
        .into_iter()
        .find(|tool| tool["name"] == TOOL_OPEN)
        .and_then(|tool| tool["description"].as_str().map(str::to_string))
        .unwrap();

    for code in crate::native::error_code::ENGINE_CODES {
        assert!(
            description.contains(code),
            "the open description must document `{code}`: {description}"
        );
    }
}

/// The connect description and the CLI's `attach_required` error agree: a
/// targetless call after a daemon restart fails with the code the
/// description names, and the description names every flag the error
/// offers as the way back to the attached browser.
#[test]
fn connect_description_matches_the_attach_required_error() {
    use crate::native::attach_record::{attach_required_error, AttachVia, ATTACH_REQUIRED_PREFIX};
    let description = tools()
        .into_iter()
        .find(|tool| tool["name"] == TOOL_CONNECT)
        .and_then(|tool| tool["description"].as_str().map(str::to_string))
        .unwrap();
    let code = ATTACH_REQUIRED_PREFIX.trim_end_matches(':');
    assert!(
        description.contains(&format!("code={code}")),
        "the connect description must document `{code}`: {description}"
    );
    let cases = [
        (AttachVia::Cdp, "--cdp"),
        (AttachVia::AutoConnect, "--auto-connect"),
        (
            AttachVia::Provider {
                name: "kernel".to_string(),
            },
            "--provider",
        ),
    ];
    for (via, flag) in cases {
        let error = attach_required_error("s", &via);
        assert!(error.starts_with(ATTACH_REQUIRED_PREFIX), "{error}");
        assert!(error.contains(flag), "{error}");
        assert!(
            description.contains(flag),
            "the connect description must name `{flag}` too: {description}"
        );
    }
}

#[test]
fn parse_mcp_call_defaults_to_every_tool() {
    let (name, arguments, config) =
        parse_mcp_call(&[TOOL_OPEN.into(), r#"{"url":"https://example.com"}"#.into()]).unwrap();
    assert_eq!(name, TOOL_OPEN);
    assert_eq!(arguments["url"], "https://example.com");
    assert!(config.allows(TOOL_NETWORK_HAR_START));
    assert!(config.allows(TOOL_REACT_TREE));
}

#[test]
fn parse_mcp_call_limits_tools_to_requested_profiles() {
    let (_, arguments, config) =
        parse_mcp_call(&[TOOL_OPEN.into(), "--tools".into(), "core".into()]).unwrap();
    assert_eq!(arguments, json!({}));
    assert!(config.allows(TOOL_OPEN));
    assert!(!config.allows(TOOL_NETWORK_HAR_START));
}

#[test]
fn parse_mcp_call_rejects_missing_tool_and_bad_json() {
    assert!(parse_mcp_call(&[])
        .unwrap_err()
        .contains("Missing tool name"));
    assert!(parse_mcp_call(&["--tools".into()])
        .unwrap_err()
        .contains("Missing tool name"));
    assert!(parse_mcp_call(&[TOOL_OPEN.into(), "{".into()])
        .unwrap_err()
        .contains("JSON object"));
}

#[test]
fn parse_mcp_config_rejects_unknown_profile() {
    let err = parse_mcp_config(&["--tools".into(), "bogus".into()]).unwrap_err();
    assert!(err.contains("Unknown MCP tools profile"));
}

#[test]
fn call_tool_rejects_disabled_profile_tool() {
    let err = call_tool(
        Some(&json!({
            "name": TOOL_NETWORK_HAR_START,
            "arguments": {}
        })),
        &McpConfig::default(),
    )
    .unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("not enabled"));
}

#[test]
fn call_tool_rejects_unknown_argument() {
    let err = call_tool(
        Some(&json!({
            "name": TOOL_TAB_CLOSE,
            "arguments": {"tabId": "t13"}
        })),
        &McpConfig::default(),
    )
    .unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("tabId"));
    let listed = err.message.split("Tool arguments:").nth(1).unwrap();
    let listed = listed.split("Shared arguments").next().unwrap();
    assert!(listed.contains("tab"));
    assert!(err.message.contains("Did you mean tab for tabId?"));
    assert!(!listed.contains("session"));
}

#[test]
fn tools_profiles_tool_lists_startup_profiles() {
    let result = call_tool(
        Some(&json!({
            "name": TOOL_TOOLS_PROFILES,
            "arguments": {}
        })),
        &McpConfig::default(),
    )
    .unwrap();
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["activeProfiles"][0], "core");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("agent-browser mcp --tools all"));
    let debug_profile = result["structuredContent"]["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|profile| profile["name"] == "debug")
        .unwrap();
    assert!(debug_profile["description"]
        .as_str()
        .unwrap()
        .contains("accessibility audits"));
    assert!(McpConfig::from_profiles(vec![ToolProfile::Debug]).allows(TOOL_A11Y));
}

#[test]
fn tool_schema_includes_extra_args_for_cli_parity() {
    let tools = tools();
    let open = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_OPEN))
        .unwrap();
    assert_eq!(
        open["inputSchema"]["properties"]["extraArgs"]["type"],
        "array"
    );
    assert_eq!(
        open["inputSchema"]["properties"]["allowedDomains"]["type"],
        "array"
    );
    let click = find_tool(TOOL_CLICK).unwrap();
    let click_props = click["inputSchema"]["properties"].as_object().unwrap();
    assert!(click_props.contains_key("session"));
    for key in [
        "restore",
        "allowedDomains",
        "extraArgs",
        "timeoutMs",
        "namespace",
    ] {
        assert!(!click_props.contains_key(key), "{key}");
    }
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        for key in SHARED_ARGUMENTS {
            assert_eq!(
                props.contains_key(*key),
                advertised_shared_arguments(name).contains(key),
                "{name} {key}"
            );
        }
    }
}

#[test]
fn tool_schemas_allow_unlisted_shared_arguments() {
    for tool in tools() {
        let name = tool["name"].as_str().unwrap();
        assert!(
            tool["inputSchema"].get("additionalProperties").is_none(),
            "{name}"
        );
    }
    for name in [
        TOOL_WAIT_FOR_URL,
        TOOL_WAIT_FOR_FUNCTION,
        TOOL_WAIT_FOR_DOWNLOAD,
        TOOL_TAB_NEW,
    ] {
        assert!(
            advertised_shared_arguments(name).contains(&"timeoutMs"),
            "{name}"
        );
    }
}

#[test]
fn every_tool_accepts_every_shared_argument_and_instructions_name_them() {
    let all: serde_json::Map<String, Value> = SHARED_ARGUMENTS
        .iter()
        .map(|key| (key.to_string(), json!(null)))
        .collect();
    for tool in tools() {
        let name = tool["name"].as_str().unwrap();
        reject_unknown_arguments(name, &tool, &Value::Object(all.clone())).unwrap();
    }
    for key in SHARED_ARGUMENTS {
        assert!(SHARED_ARGUMENTS_INSTRUCTIONS.contains(key), "{key}");
    }
}

#[test]
fn unknown_argument_error_suggests_hidden_shared_names() {
    let click = find_tool(TOOL_CLICK).unwrap();
    let err =
        reject_unknown_arguments(TOOL_CLICK, &click, &json!({ "namespaec": "ns" })).unwrap_err();
    assert!(
        err.message
            .contains("Did you mean namespace for namespaec?"),
        "{}",
        err.message
    );
    assert!(err.message.contains("Shared arguments every tool accepts:"));
    assert!(err.message.contains("idleTimeout"));
    let err = reject_unknown_arguments(TOOL_CLICK, &click, &json!({ "zzzzzzzz": 1 })).unwrap_err();
    assert!(!err.message.contains("Did you mean"), "{}", err.message);
}

#[test]
fn observable_tools_advertise_observe_and_reads_do_not() {
    for name in [
        TOOL_OPEN,
        TOOL_CLICK,
        TOOL_FILL,
        TOOL_FIND,
        TOOL_MOUSE_WHEEL,
        TOOL_WAIT_FOR_TEXT,
        TOOL_BATCH,
    ] {
        let tool = find_tool(name).unwrap();
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(props["observe"]["type"], "boolean", "{name}");
        assert!(props["observe"]["description"]
            .as_str()
            .unwrap()
            .contains("--observe"));
    }
    for name in [
        TOOL_SNAPSHOT,
        TOOL_GET_TEXT,
        TOOL_WAIT_FOR_DOWNLOAD,
        TOOL_CLOSE,
    ] {
        let tool = find_tool(name).unwrap();
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        assert!(!props.contains_key("observe"), "{name}");
    }
    let catalog = tools();
    let names: Vec<&str> = catalog.iter().filter_map(|t| t["name"].as_str()).collect();
    for name in OBSERVABLE_TOOLS {
        assert!(names.contains(name), "{name} is not an MCP tool");
    }
    for tool in &catalog {
        let name = tool["name"].as_str().unwrap();
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(
            props.contains_key("observe"),
            OBSERVABLE_TOOLS.contains(&name),
            "{name}"
        );
    }
}

#[test]
fn tool_schema_includes_context_management_annotations() {
    let tools = tools();
    let open = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_OPEN))
        .unwrap();
    let get_url = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_GET_URL))
        .unwrap();
    let read = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_READ))
        .unwrap();
    let a11y = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_A11Y))
        .unwrap();
    let skills_get = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_SKILLS_GET))
        .unwrap();
    let webmcp_list = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_WEBMCP_LIST))
        .unwrap();
    let webmcp_invoke = tools
        .iter()
        .find(|t| t["name"].as_str() == Some(TOOL_WEBMCP_INVOKE))
        .unwrap();

    assert_eq!(open["annotations"]["readOnlyHint"], false);
    assert_eq!(open["annotations"]["openWorldHint"], true);
    assert_eq!(read["annotations"]["readOnlyHint"], true);
    assert_eq!(a11y["annotations"]["readOnlyHint"], false);
    assert_eq!(read["annotations"]["openWorldHint"], true);
    assert_eq!(get_url["annotations"]["readOnlyHint"], true);
    assert_eq!(get_url["annotations"]["openWorldHint"], true);
    assert_eq!(skills_get["annotations"]["openWorldHint"], false);
    assert_eq!(webmcp_list["annotations"]["readOnlyHint"], true);
    assert_eq!(webmcp_invoke["annotations"]["readOnlyHint"], false);
}

#[test]
fn call_tool_rejects_invalid_session_name() {
    let err = call_tool(
        Some(&json!({
            "name": TOOL_GET_URL,
            "arguments": { "session": "has space" }
        })),
        &McpConfig::default(),
    )
    .unwrap_err();

    assert_eq!(err.code, -32602);
    assert_eq!(
        err.message,
        crate::validation::session_name_error("has space")
    );
}

#[test]
fn initialize_echoes_supported_protocol_version() {
    let result = initialize_result(
        Some(&json!({
            "protocolVersion": "2024-11-05"
        })),
        &McpConfig::default(),
    );
    assert_eq!(result["protocolVersion"], "2024-11-05");
}

#[test]
fn initialize_defaults_to_latest_protocol_version() {
    let result = initialize_result(None, &McpConfig::default());
    assert_eq!(result["protocolVersion"], PROTOCOL_VERSION);
}

#[test]
fn delta_schema_explains_lossless_tree_patch() {
    let snapshot = tools()
        .into_iter()
        .find(|tool| tool["name"] == TOOL_SNAPSHOT)
        .unwrap();
    assert!(
        snapshot["inputSchema"]["properties"]["delta"]["description"]
            .as_str()
            .unwrap()
            .contains("treeChange")
    );
    let args = vec!["snapshot".to_string(), "--delta".to_string()];
    let flags = crate::flags::parse_flags(&args);
    assert_eq!(
        crate::commands::parse_command(&args, &flags).unwrap()["delta"],
        true
    );
}
