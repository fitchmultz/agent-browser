use super::*;

/// Every argument a flow tool declares reaches the daemon command: the
/// MCP schema, `flow_args` and the CLI parser cannot drift apart.
#[test]
fn every_flow_tool_argument_reaches_the_command() {
    let cases = [
        (TOOL_FLOW_RUN, "run", "flow_run"),
        (TOOL_FLOW_SAVE, "save", "flow_save"),
    ];
    for (tool_name, sub, action) in cases {
        let tool = tools()
            .into_iter()
            .find(|t| t["name"] == tool_name)
            .unwrap();
        let props = tool["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .clone();
        let shared = advertised_shared_arguments(tool_name);
        let mut arguments = serde_json::Map::new();
        for (key, prop) in &props {
            if shared.contains(&key.as_str()) {
                continue;
            }
            let value = match (key.as_str(), prop["type"].as_str()) {
                ("allowWrite", _) => json!("all"),
                (_, Some("integer")) => json!(7),
                (_, Some("object")) => json!({ "k": "v" }),
                _ => json!("x"),
            };
            arguments.insert(key.clone(), value);
        }
        let arguments = Value::Object(arguments);
        let args = flow_args(&arguments, sub).unwrap();
        let flags = crate::flags::parse_flags(&args);
        let command = crate::commands::parse_command(&args, &flags).unwrap();
        assert_eq!(command["action"], action);
        for key in arguments.as_object().unwrap().keys() {
            assert!(
                !command[key.as_str()].is_null(),
                "{tool_name}: `{key}` is declared but the command has no `{key}`: {command}"
            );
        }
    }
}

#[test]
fn human_mouse_timing_uses_cli_parser() {
    let args = mouse_move_command_args(&json!({
        "x": 640, "y": 320, "durationMs": 1000,
        "steps": 60, "human": true, "seed": 42
    }))
    .unwrap();
    let flags = crate::flags::parse_flags(&args);
    let command = crate::commands::parse_command(&args, &flags).unwrap();
    assert_eq!(command["action"], "mousemove");
    assert_eq!(command["x"], 640.0);
    assert_eq!(command["y"], 320.0);
    assert_eq!(command["duration"], 1000);
    assert_eq!(command["steps"], 60);
    assert_eq!(command["inputMode"], "human");
    assert_eq!(command["seed"], 42);
}

#[test]
fn fractional_mouse_values_use_cli_parser() {
    let args = mouse_move_command_args(&json!({"x": 100.5, "y": -200.25})).unwrap();
    let flags = crate::flags::parse_flags(&args);
    let command = crate::commands::parse_command(&args, &flags).unwrap();
    assert_eq!(command["x"], 100.5);
    assert_eq!(command["y"], -200.25);

    for (arguments, dx) in [
        (json!({"dy": 37.5, "dx": -2.25}), -2.25),
        (json!({"dy": 37.5}), 0.0),
    ] {
        let args = mouse_wheel_command_args(&arguments).unwrap();
        let flags = crate::flags::parse_flags(&args);
        let command = crate::commands::parse_command(&args, &flags).unwrap();
        assert_eq!(command["deltaY"], 37.5);
        assert_eq!(command["deltaX"], dx);
    }
}

#[test]
fn snapshot_observations_use_canonical_cli_command() {
    for arguments in [
        json!({}),
        json!({"interactive": false, "selector": "#content"}),
        json!({"compact": true, "interactive": false}),
    ] {
        let args = snapshot_command_args(&arguments).unwrap();
        let flags = crate::flags::parse_flags(&args);
        let command = crate::commands::parse_command(&args, &flags).unwrap();
        assert_eq!(command["action"], "snapshot");
        assert_eq!(command.get("selector"), arguments.get("selector"));
        assert_eq!(
            command["interactive"].as_bool().unwrap_or(false),
            arguments["interactive"].as_bool().unwrap_or(true)
        );
        if arguments["compact"] == true {
            assert_eq!(command["compact"], true);
        }
    }
}

#[test]
fn connect_forwards_a_firefox_bidi_endpoint_to_the_cli_parser() {
    for target in [
        "9333",
        "ws://127.0.0.1:9333/session",
        "ws://127.0.0.1:9333/session?devtools=6080",
        "http://127.0.0.1:9333?devtools=6080",
    ] {
        let args = connect_args(&json!({ "target": target })).unwrap();
        assert_eq!(args, vec!["connect", target]);
        let flags = crate::flags::parse_flags(&args);
        let command = crate::commands::parse_command(&args, &flags).unwrap();
        assert_eq!(command["action"], "launch");
        if target == "9333" {
            assert_eq!(command["cdpPort"], 9333);
        } else {
            assert_eq!(command["cdpUrl"], target);
        }
    }
}

#[test]
fn connect_forwards_headers_and_rejects_capabilities_through_mcp() {
    let args = connect_args(&json!({
        "target": "ws://127.0.0.1:9333/session",
        "headers": { "Authorization": "Bearer t" }
    }))
    .unwrap();
    assert_eq!(
        args,
        vec![
            "connect",
            "ws://127.0.0.1:9333/session",
            "--cdp-headers",
            r#"{"Authorization":"Bearer t"}"#,
        ]
    );
    let flags = crate::flags::parse_flags(&args);
    let command = crate::commands::parse_command(&args, &flags).unwrap();
    assert_eq!(command["action"], "launch");
    assert_eq!(command["cdpUrl"], "ws://127.0.0.1:9333/session");
    assert_eq!(command["cdpHeaders"]["Authorization"], "Bearer t");

    let strings = connect_args(&json!({
        "target": "4444",
        "headers": r#"{"Authorization":"Bearer s"}"#
    }))
    .unwrap();
    assert_eq!(
        strings,
        vec![
            "connect",
            "4444",
            "--cdp-headers",
            r#"{"Authorization":"Bearer s"}"#
        ]
    );
    assert!(connect_args(&json!({ "target": "4444", "headers": [1] })).is_err());
    assert!(
        connect_args(&json!({ "target": "4444", "headers": { "Host": "evil.test" } })).is_err()
    );
    assert!(cli_tool_args(
        &json!({ "extraArgs": ["--cdp-headers", r#"{"Host":"evil.test"}"#] }),
        vec!["open".into(), "https://example.com".into()],
        None,
    )
    .is_err());

    let extra_err = cli_tool_args(
        &json!({ "extraArgs": ["--capabilities", r#"{"goog:chromeOptions":{"binary":"/bin/sh"}}"#] }),
        vec!["open".into(), "https://example.com".into()],
        None,
    )
    .unwrap_err();
    assert!(
        extra_err.message.contains("--capabilities"),
        "{}",
        extra_err.message
    );
}

#[test]
fn conditional_screenshot_scope_matches_cli_parser() {
    for scope in [json!({"selector": "#a"}), json!({"fullPage": true})] {
        let mut arguments = scope.clone();
        arguments["ifChanged"] = json!(true);
        let (args, _) = screenshot_command_args(&arguments).unwrap();
        let flags = crate::flags::parse_flags(&args);
        let command = crate::commands::parse_command(&args, &flags).unwrap();
        assert_eq!(command["action"], "screenshot");
        assert_eq!(command["ifChanged"], true);
        assert_eq!(command["selector"], scope["selector"]);
        assert_eq!(
            command["fullPage"].as_bool().unwrap_or(false),
            scope["fullPage"].as_bool().unwrap_or(false)
        );
    }
}

#[test]
fn wait_for_selector_rejects_invalid_arguments_at_mcp_boundary() {
    for (arguments, message) in [
        (json!({}), "selector"),
        (
            json!({"selector": "7"}),
            "Bare integer selectors are rejected",
        ),
        (
            json!({"selector": "#spinner", "state": "/tmp/auth.json"}),
            "state expects visible, hidden, attached, or detached",
        ),
    ] {
        let error = call_tool(
            Some(&json!({"name": TOOL_WAIT_FOR_SELECTOR, "arguments": arguments})),
            &McpConfig::all(),
        )
        .unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(error.message.contains(message), "{}", error.message);
    }
}

#[test]
fn wait_for_selector_state_is_optional_and_maps_to_cli() {
    let selector_tool = tools()
        .into_iter()
        .find(|tool| tool["name"].as_str() == Some(TOOL_WAIT_FOR_SELECTOR))
        .unwrap();
    assert_eq!(
        selector_tool["inputSchema"]["properties"]["state"]["enum"],
        json!(["visible", "hidden", "attached", "detached"])
    );
    assert_eq!(
        selector_tool["inputSchema"]["required"],
        json!(["selector"])
    );
    assert!(selector_tool["description"]
        .as_str()
        .unwrap()
        .contains("Bare integer selectors are rejected"));

    let with_state = wait_selector_command_args(&json!({
        "selector": "#target",
        "state": "hidden",
        "waitTimeoutMs": 500
    }))
    .unwrap();
    assert_eq!(
        with_state,
        ["wait", "#target", "--state", "hidden", "--timeout", "500"]
    );
    let flags = crate::flags::parse_flags(&with_state);
    let command =
        crate::commands::parse_command(&crate::flags::clean_args(&with_state), &flags).unwrap();
    assert_eq!(command["state"], "hidden");
    assert_eq!(command["timeout"], 500);

    let without_state = wait_selector_command_args(&json!({
        "selector": "#target",
        "waitTimeoutMs": 500
    }))
    .unwrap();
    assert_eq!(without_state, ["wait", "#target", "--timeout", "500"]);
    let flags = crate::flags::parse_flags(&without_state);
    let command =
        crate::commands::parse_command(&crate::flags::clean_args(&without_state), &flags).unwrap();
    assert!(command.get("state").is_none());
    assert_eq!(command["timeout"], 500);
}

#[test]
fn open_args_forwards_explicit_booleans() {
    // Absent fields send nothing (env/config resolution stays with the CLI).
    assert_eq!(open_args(&json!({})).unwrap().0, vec!["open"]);

    // Explicit true and false are both forwarded, so MCP callers can
    // override AGENT_BROWSER_WEBGPU/config just like `--webgpu false`.
    assert_eq!(
        open_args(&json!({ "webgpu": false, "url": "https://example.com" }))
            .unwrap()
            .0,
        vec!["--webgpu", "false", "open", "https://example.com"]
    );
    assert_eq!(
        open_args(&json!({ "headed": true, "webgpu": true }))
            .unwrap()
            .0,
        vec!["--headed", "true", "--webgpu", "true", "open"]
    );
    assert_eq!(
        open_args(&json!({ "headed": false })).unwrap().0,
        vec!["--headed", "false", "open"]
    );
    assert_eq!(
        open_args(&json!({ "webmcp": false })).unwrap().0,
        vec!["--no-webmcp", "true", "open"]
    );
    assert_eq!(
        open_args(&json!({ "webmcp": true })).unwrap().0,
        vec!["--no-webmcp", "false", "open"]
    );
}

#[test]
fn open_args_forwards_smooth_scrolling() {
    assert_eq!(
        open_args(&json!({ "smoothScrolling": true, "url": "https://example.com" }))
            .unwrap()
            .0,
        vec!["--smooth-scrolling", "true", "open", "https://example.com"]
    );
    assert_eq!(
        open_args(&json!({ "smoothScrolling": false })).unwrap().0,
        vec!["--smooth-scrolling", "false", "open"]
    );
}

#[test]
fn open_webgpu_parity_with_an_attached_cdp_session() {
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_CDP", "AGENT_BROWSER_WEBGPU"]);
    guard.set("AGENT_BROWSER_CDP", "9222");
    guard.remove("AGENT_BROWSER_WEBGPU");
    let args = open_args(&json!({ "webgpu": true, "url": "https://example.com" }))
        .unwrap()
        .0;
    let cli = cli_tool_args(&json!({}), args, None).unwrap();
    let mut flags = crate::flags::parse_flags(&cli);
    assert_eq!(flags.cdp.as_deref(), Some("9222"));
    assert!(flags.webgpu);
    flags.ca_cert = None;
    assert_eq!(crate::incompatible_launch_mode_error(&flags), None);
}

#[test]
fn open_overrides_a_headed_default_with_a_custom_browser() {
    let guard = crate::test_utils::EnvGuard::new(&[
        "AGENT_BROWSER_HEADED",
        "AGENT_BROWSER_EXECUTABLE_PATH",
    ]);
    guard.set("AGENT_BROWSER_HEADED", "true");
    guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/opt/chrome/chrome");
    let arguments = json!({
        "headed": false,
        "url": "https://example.com"
    });
    let (open, literal_start) = open_args(&arguments).unwrap();
    let args = cli_tool_args_at(&arguments, open, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&args);
    assert!(!flags.headed);
    assert!(flags.cli_headed);
    assert_eq!(flags.executable_path.as_deref(), Some("/opt/chrome/chrome"));
    let command = crate::commands::parse_command(&crate::flags::clean_args(&args), &flags).unwrap();
    assert_eq!(command["action"], "navigate");
    assert_eq!(command["url"], "https://example.com");
    assert_eq!(
        open_args(&json!({"headed": true})).unwrap().0,
        ["--headed", "true", "open"]
    );
}

#[test]
fn webmcp_profile_is_opt_in_and_forwards_cli_arguments() {
    let default = McpConfig::default();
    assert!(!default.allows(TOOL_WEBMCP_LIST));
    assert!(!default.allows(TOOL_WEBMCP_INVOKE));

    let profile = McpConfig::from_profiles(vec![ToolProfile::Webmcp]);
    for tool in WEBMCP_PROFILE_TOOLS {
        assert!(profile.allows(tool));
    }
    assert!(!profile.allows(TOOL_OPEN));

    let invoke = webmcp_invoke_args(&json!({
        "tool": "search",
        "params": {"query": "agents"},
        "frameId": "frame-1",
        "detach": true,
        "waitTimeoutMs": 5000
    }))
    .unwrap();
    assert_eq!(
        invoke,
        vec![
            "webmcp",
            "invoke",
            "search",
            "--params",
            "{\"query\":\"agents\"}",
            "--frame",
            "frame-1",
            "--detach",
            "--timeout",
            "5000"
        ]
    );
    assert_eq!(
        webmcp_result_args(&json!({
            "invocationId": "invocation-1",
            "waitTimeoutMs": 250
        }))
        .unwrap(),
        vec!["webmcp", "result", "invocation-1", "--timeout", "250"]
    );
}

#[test]
fn auth_login_tool_exposes_and_forwards_no_navigate() {
    let tools = tools();
    let auth_login = tools
        .iter()
        .find(|tool| tool["name"].as_str() == Some(TOOL_AUTH_LOGIN))
        .unwrap();
    assert_eq!(
        auth_login["inputSchema"]["properties"]["noNavigate"]["type"],
        "boolean"
    );

    for (argument, expected) in [
        (None, None),
        (Some(false), None),
        (Some(true), Some(json!(true))),
    ] {
        let mut arguments = json!({"name": "work"});
        if let Some(enabled) = argument {
            arguments["noNavigate"] = json!(enabled);
        }
        let (result, runs) = record_call(TOOL_AUTH_LOGIN, arguments);
        result.unwrap();
        let command = parse_cli(&runs[0]);
        assert_eq!(command["action"], "auth_login");
        assert_eq!(command["name"], "work");
        assert_eq!(command.get("noNavigate"), expected.as_ref());
    }
}

#[test]
fn doctor_args_forwards_explicit_booleans() {
    assert_eq!(doctor_args(&json!({})).unwrap(), vec!["doctor"]);
    // Presence flags only sent when true.
    assert_eq!(
        doctor_args(&json!({ "offline": true, "quick": false })).unwrap(),
        vec!["doctor", "--offline"]
    );
    // Value-taking booleans forwarded both ways so env/config can be
    // overridden.
    assert_eq!(
        doctor_args(&json!({ "webgpu": true, "headed": false })).unwrap(),
        vec!["doctor", "--webgpu", "true", "--headed", "false"]
    );
    assert_eq!(
        doctor_args(&json!({ "debug": true })).unwrap(),
        vec!["doctor", "--debug", "true"]
    );
}

#[test]
fn install_args_maps_with_deps_to_cli_flag() {
    assert_eq!(
        install_args(&json!({ "withDeps": true })).unwrap(),
        vec!["install", "--with-deps"]
    );
}

#[test]
fn tab_keep_uses_canonical_cli_command() {
    let (args, _) = tab_keep_command_args(&json!({"keep": "live", "tab": "t2"})).unwrap();
    let flags = crate::flags::parse_flags(&args);
    let command = crate::commands::parse_command(&args, &flags).unwrap();
    assert_eq!(command["action"], "tab_keep");
    assert_eq!(command["keep"], "live");
    assert_eq!(command["tabId"], "t2");
}

#[test]
fn click_command_args_include_new_tab() {
    let (args, _) = click_command_args(
        &json!({
            "selector": "@e1",
            "newTab": true,
        }),
        "click",
    )
    .unwrap();

    let command = parse_cli(&args);
    assert_eq!(command["selector"], "@e1");
    assert_eq!(command["newTab"], true);
}

#[test]
fn click_tools_forward_button_and_modifiers_to_cli_parser() {
    for command in ["click", "dblclick"] {
        let (args, _) = click_command_args(
            &json!({
                "selector": "@e1",
                "button": "right",
                "modifiers": ["control", "shift"],
            }),
            command,
        )
        .unwrap();

        assert_eq!(
            args,
            vec![
                command,
                "--button",
                "right",
                "--modifiers",
                "control,shift",
                "@e1"
            ]
        );

        let flags = crate::flags::parse_flags(&args);
        let parsed = crate::commands::parse_command(&args, &flags).unwrap();
        assert_eq!(parsed["action"], json!(command));
        assert_eq!(parsed["button"], json!("right"));
        assert_eq!(parsed["modifiers"], json!(10));
    }
}

#[test]
fn set_media_args_translate_reduced_motion_for_cli_parser() {
    let args = set_media_args(&json!({
        "colorScheme": "dark",
        "reducedMotion": "reduce",
    }))
    .unwrap();

    let command = parse_cli(&args);
    assert_eq!(command["action"], "emulatemedia");
    assert_eq!(command["colorScheme"], "dark");
    assert_eq!(command["reducedMotion"], "reduce");
}

#[test]
fn plugin_add_args_include_registry_options() {
    let args = plugin_add_args(&json!({
        "reference": "@company/agent-browser-plugin-vault",
        "name": "vault",
        "capabilities": ["credential.read", "command.run"],
        "project": true,
        "noManifest": true,
    }))
    .unwrap();

    assert_eq!(
        args,
        vec![
            "plugin",
            "add",
            "@company/agent-browser-plugin-vault",
            "--name",
            "vault",
            "--capability",
            "credential.read",
            "--capability",
            "command.run",
            "--project",
            "--no-manifest",
        ]
    );
}

#[test]
fn plugin_run_args_encode_payload() {
    let args = plugin_run_args(&json!({
        "name": "captcha",
        "requestType": "captcha.solve",
        "payload": {
            "siteKey": "abc",
            "url": "https://example.com"
        },
    }))
    .unwrap();

    assert_eq!(args[0..4], ["plugin", "run", "captcha", "captcha.solve"]);
    assert_eq!(args[4], "--payload");
    let payload: Value = serde_json::from_str(&args[5]).unwrap();
    assert_eq!(payload["siteKey"], "abc");
    assert_eq!(payload["url"], "https://example.com");
}

#[test]
fn firefox_extra_args_use_the_canonical_cli_parser() {
    let arguments = json!({"extraArgs": ["--engine", "firefox"]});
    let args = cli_tool_args(
        &arguments,
        vec!["open".to_string(), "https://example.com".to_string()],
        None,
    )
    .unwrap();
    let flags = crate::flags::parse_flags(&args);
    assert_eq!(flags.engine.as_deref(), Some("firefox"));
    let clean = crate::flags::clean_args(&args);
    let command = crate::commands::parse_command(&clean, &flags).unwrap();
    assert_eq!(command["action"], "navigate");
    use crate::session_settings::{Key, Patch};
    assert_eq!(
        Patch::from_flags(&flags).value(Key::Engine),
        Some(&json!("firefox"))
    );
}

#[test]
fn obscura_extra_args_use_the_canonical_cli_parser() {
    let guard = crate::test_utils::EnvGuard::new(&[
        "AGENT_BROWSER_EXECUTABLE_PATH",
        "AGENT_BROWSER_PROXY_BYPASS",
    ]);
    guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/tmp/obscura");
    guard.set("AGENT_BROWSER_PROXY_BYPASS", "localhost");
    let arguments = json!({"extraArgs": ["--engine", "obscura"]});
    let args = cli_tool_args(&arguments, vec!["open".to_string()], None).unwrap();
    let flags = crate::flags::parse_flags(&args);
    assert_eq!(flags.engine.as_deref(), Some("obscura"));
    assert_eq!(flags.executable_path.as_deref(), Some("/tmp/obscura"));
    assert_eq!(flags.proxy_bypass.as_deref(), Some("localhost"));
    use crate::session_settings::{Key, Patch};
    let patch = Patch::from_flags(&flags);
    assert_eq!(patch.value(Key::ProxyBypass), Some(&json!("localhost")));
    assert!(patch.get(Key::Proxy).is_none());
}

#[test]
fn flow_tools_map_to_the_cli_flow_commands() {
    assert_eq!(
        flow_args(&json!({}), "steps").unwrap(),
        vec!["flow", "steps"]
    );
    assert_eq!(
        flow_args(
            &json!({ "name": "cart", "from": 3, "to": 7, "description": "Adds", "params": { "q": "x" } }),
            "save"
        )
        .unwrap(),
        vec![
            "flow", "save", "cart", "--param", "q=x", "--description", "Adds",
            "--from", "3", "--to", "7"
        ]
    );
    assert!(flow_args(&json!({}), "save").is_err());
    let names: Vec<String> = tools()
        .iter()
        .filter_map(|t| t["name"].as_str().map(String::from))
        .collect();
    assert!(names.contains(&TOOL_FLOW_STEPS.to_string()));
    assert!(!names.iter().any(|n| n == "agent_browser_flow_start"));
}

#[test]
fn record_urls_preserve_navigation_schemes() {
    for url in ["data:text/html,hello", "about:blank", "https://example.com"] {
        let (args, _) =
            record_command_args(&json!({"path": "demo.webm", "url": url}), "start").unwrap();
        let flags = crate::flags::parse_flags(&args);
        assert_eq!(
            crate::commands::parse_command(&args, &flags).unwrap()["url"],
            url
        );
    }
}

#[test]
fn mcp_human_click_does_not_set_a_session_default() {
    for human in [true, false] {
        let arguments = json!({"selector": "#target", "human": human});
        let (args, start) = click_command_args(&arguments, "click").unwrap();
        let args = cli_tool_args_at(&arguments, args, start, None).unwrap();
        let flags = crate::flags::parse_flags(&args);
        let mut command = parse_cli(&args);
        crate::attach_input_mode(&mut command, &flags);
        assert_eq!(command["action"], "click");
        assert_eq!(command.get("inputMode"), human.then_some(&json!("human")));
        assert!(command.get("defaultInputMode").is_none());
    }
}

#[test]
fn record_schema_and_args_match_cli_options() {
    for (name, operation) in [
        (TOOL_RECORD_START, "start"),
        (TOOL_RECORD_RESTART, "restart"),
    ] {
        let tool = find_tool(name).unwrap();
        let fps = &tool["inputSchema"]["properties"]["fps"];
        assert_eq!(fps["type"], "integer");
        assert_eq!(fps["minimum"], json!(1));
        // Must stay in sync with the CLI parser's --fps ceiling.
        assert_eq!(fps["maximum"], json!(crate::native::recording::MAX_FPS));
        // The parser requires an extension and the two tuned formats are
        // the ones to steer callers toward.
        let path_desc = tool["inputSchema"]["properties"]["path"]["description"]
            .as_str()
            .unwrap();
        for needle in [".webm", ".mp4", "ffmpeg"] {
            assert!(
                path_desc.contains(needle),
                "{} path description should mention {}: {}",
                name,
                needle,
                path_desc
            );
        }
        assert_eq!(
            tool["inputSchema"]["properties"]["cursor"]["type"],
            "boolean"
        );
        assert_eq!(
            tool["inputSchema"]["properties"]["contactSheet"]["type"],
            "boolean"
        );
        let threshold = &tool["inputSchema"]["properties"]["contactSheetThreshold"];
        assert_eq!(threshold["minimum"], json!(0));
        assert_eq!(threshold["maximum"], json!(1));
        let arguments = json!({
            "path": "demo.webm", "url": "https://example.com",
            "fps": fps["maximum"], "cursor": true,
            "contactSheet": true, "contactSheetThreshold": 0.08
        });
        let (args, start) = record_command_args(&arguments, operation).unwrap();
        let command = parse_cli(&cli_tool_args_at(&arguments, args, start, None).unwrap());
        assert_eq!(command["action"], format!("recording_{operation}"));
        for key in [
            "path",
            "url",
            "fps",
            "cursor",
            "contactSheet",
            "contactSheetThreshold",
        ] {
            assert_eq!(command[key], arguments[key], "{name}: {key}");
        }
        let (args, start) = record_command_args(&json!({"path": "demo.webm"}), operation).unwrap();
        let command = parse_cli(&cli_tool_args_at(&json!({}), args, start, None).unwrap());
        assert!(command.get("fps").is_none(), "{name}");
    }
}

#[test]
fn dashboard_start_schema_and_args_include_allowed_origins() {
    let tool = tools()
        .into_iter()
        .find(|tool| tool["name"].as_str() == Some(TOOL_DASHBOARD_START))
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["allowedOrigins"]["type"],
        "string"
    );
    assert_eq!(
        tool["inputSchema"]["properties"]["allowedOrigins"]["minLength"],
        1
    );
    assert_eq!(tool["inputSchema"]["properties"]["port"]["minimum"], 1);
    assert_eq!(tool["inputSchema"]["properties"]["port"]["maximum"], 65535);

    let args = dashboard_start_args(&json!({
        "port": 8080,
        "allowedOrigins": "https://dashboard.example.com"
    }))
    .unwrap();
    assert_eq!(
        crate::parse_dashboard_command(&args[1..]),
        Ok(crate::DashboardCommand::Start {
            port: 8080,
            allowed_origins: Some("https://dashboard.example.com".into()),
        })
    );
}

#[test]
fn pip_tools_map_to_the_cli() {
    let tool = tools()
        .into_iter()
        .find(|tool| tool["name"].as_str() == Some(TOOL_PIP))
        .unwrap();
    assert_eq!(tool["inputSchema"]["properties"]["port"]["minimum"], 1);
    assert_eq!(tool["inputSchema"]["properties"]["port"]["maximum"], 65535);
    assert!(tools()
        .iter()
        .any(|tool| tool["name"].as_str() == Some(TOOL_PIP_STOP)));

    assert_eq!(pip_args(&json!({})).unwrap(), vec!["pip"]);
    assert_eq!(
        pip_args(&json!({ "port": 4900 })).unwrap(),
        vec!["pip", "--port", "4900"]
    );
    let parsed = crate::pip::parse_pip_command(&pip_args(&json!({ "port": 4900 })).unwrap()[1..]);
    assert_eq!(
        parsed,
        Ok(crate::pip::PipCommand::Open { port: Some(4900) })
    );
}

#[test]
fn state_clear_arguments_match_cli_parser() {
    let parse = |arguments: Value| {
        let (args, literal_start) = state_clear_args(&arguments).unwrap();
        let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
        let flags = crate::flags::parse_flags(&cli);
        crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap()
    };
    assert_eq!(parse(json!({"name": "auth"}))["sessionName"], "auth");
    assert_eq!(parse(json!({"all": true}))["all"], true);
    let bare = parse(json!({}));
    assert!(bare.get("sessionName").is_none() && bare.get("all").is_none());
    let err = crate::native::state::dispatch_state_command(&bare)
        .unwrap()
        .unwrap_err();
    assert!(err.contains("needs a session name or --all"));
}

#[test]
fn selected_webmcp_metadata_matches_cli_parser() {
    let args = webmcp_list_args(&json!({"tool": "search", "frameId": "frame-1"})).unwrap();
    let parsed = crate::commands::parse_command(&args, &crate::flags::parse_flags(&[])).unwrap();
    assert_eq!(parsed["action"], "webmcp_list");
    assert_eq!(parsed["tool"], "search");
    assert_eq!(parsed["frameId"], "frame-1");
    assert_eq!(
        webmcp_list_args(&json!({})).unwrap(),
        vec!["webmcp", "list"]
    );
}
