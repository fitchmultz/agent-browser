use super::*;

#[test]
fn fill_and_type_text_remains_literal_through_cli_parser() {
    for (command, payload_key, arguments) in [
        (
            "fill",
            "value",
            json!({"selector": "#input", "text": "--session", "extraArgs": ["--session", "work", "--user-agent", "--"]}),
        ),
        (
            "type",
            "text",
            json!({"selector": "#input", "text": "--clear", "delayMs": 17, "extraArgs": ["--session", "work", "--user-agent", "--", "--clear"]}),
        ),
        (
            "type",
            "text",
            json!({"selector": "#input", "text": "--help", "clear": true, "delayMs": 17, "extraArgs": ["--session", "work", "--user-agent", "--"]}),
        ),
    ] {
        let args = cli_tool_args(
            &arguments,
            text_command_args(&arguments, command).unwrap(),
            None,
        )
        .unwrap();
        let flags = crate::flags::parse_flags(&args);
        let parsed = parse_cli(&args);
        assert_eq!(flags.session, "work");
        assert_eq!(flags.user_agent.as_deref(), Some("--"));
        assert_eq!(parsed["selector"], "#input");
        assert_eq!(parsed[payload_key], arguments["text"]);
        if command == "type" {
            assert_eq!(parsed["clear"], true);
            assert_eq!(parsed["delay"], 17);
        }
    }
}

#[test]
fn fill_rejects_args_that_bypass_the_literal_boundary() {
    for arguments in [
        json!({"selector": "#input", "text": "--json", "extraArgs": ["--config", "/tmp/config"]}),
        json!({"selector": "#input", "text": "--json", "extraArgs": ["--", "--state", "/tmp/state"]}),
        json!({"selector": "#input", "text": "--json", "extraArgs": ["--"]}),
        json!({"selector": "#input", "text": "--json", "extraArgs": ["--session"]}),
        json!({"selector": "#input", "text": "--json", "extraArgs": ["--engine"]}),
        json!({"selector": "--config", "text": "--help"}),
    ] {
        let args = text_command_args(&arguments, "fill").unwrap();
        assert!(
            cli_tool_args(&arguments, args, None).is_err(),
            "{arguments}"
        );
    }
}

#[test]
fn navigation_literal_dash_url_is_not_read_as_a_global_flag() {
    let arguments = json!({ "url": "--headed" });
    let (args, literal_start) = open_args(&arguments).unwrap();
    assert_eq!(args, vec!["open", "--", "--headed"]);

    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&cli);
    assert!(!flags.cli_headed);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["action"], "navigate");
    assert!(parsed["url"].as_str().unwrap().ends_with("--headed"));
}

fn parse_mcp_cli(
    arguments: &Value,
    args: Vec<String>,
    start: Option<usize>,
) -> (Vec<String>, Value) {
    let cli = cli_tool_args_at(arguments, args, start, None).unwrap();
    let parsed = parse_cli(&cli);
    (cli, parsed)
}

#[test]
fn select_by_applies_and_keeps_selector_and_values_literal() {
    for (selector, values) in [
        ("#s", json!(["Blue"])),
        (
            "-x",
            json!(["--by", "value", "--session", "other", "--namespace", "ns"]),
        ),
    ] {
        let arguments = json!({ "selector": selector, "values": values, "by": "label" });
        let (args, start) = select_args(&arguments).unwrap();
        let (cli, parsed) = parse_mcp_cli(&arguments, args, start);
        let flags = crate::flags::parse_flags(&cli);
        assert_ne!(flags.session, "other");
        assert_ne!(flags.namespace.as_deref(), Some("ns"));
        assert_eq!(parsed["action"], "select", "{cli:?}");
        assert_eq!(parsed["selector"], selector, "{cli:?}");
        assert_eq!(parsed["by"], "label", "{cli:?}");
        let got = if parsed["values"].is_array() {
            parsed["values"].clone()
        } else {
            json!([parsed["values"]])
        };
        assert_eq!(got, values, "{cli:?}");
    }
}

#[test]
fn single_typed_positionals_shaped_like_flags_reach_the_command() {
    let press = json!({"key": "--help"});
    let (args, start) = one_string_args(&press, "press", "key").unwrap();
    let (_, parsed) = parse_mcp_cli(&press, args, start);
    assert_eq!(parsed["action"], "press");
    assert_eq!(parsed["key"], "--help");

    let typed = json!({"text": "--help"});
    let (args, start) = one_string_args(&typed, "keyboard type", "text").unwrap();
    let (_, parsed) = parse_mcp_cli(&typed, args, start);
    assert_eq!(parsed["action"], "keyboard");
    assert_eq!(parsed["text"], "--help");
}

#[test]
fn screenshot_literal_positionals_round_trip_through_cli_parser() {
    let arguments = json!({ "path": "--full-page.png", "fullPage": true });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    assert_eq!(args, ["screenshot", "--full", "--", "--full-page.png"]);
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&cli);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["path"], "--full-page.png");
    assert_eq!(parsed["fullPage"], true);

    let arguments = json!({ "selector": "--json", "ifChanged": true });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    assert!(args.contains(&"--".to_string()), "{args:?}");
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&cli);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["action"], "screenshot");
    assert_eq!(parsed["selector"], "--json");

    let arguments = json!({
        "selector": "body",
        "path": "./shot.png",
        "fullPage": true,
        "ifChanged": true,
        "threshold": 0.1,
    });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    assert_eq!(
        args,
        [
            "screenshot",
            "--full",
            "--if-changed",
            "--threshold",
            "0.1",
            "body",
            "./shot.png",
        ]
    );
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&cli);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["selector"], "body");
    assert_eq!(parsed["path"], "./shot.png");
    assert_eq!(parsed["fullPage"], true);
    assert_eq!(parsed["threshold"], json!(0.1));
}

fn screenshot_path_round_trip(arguments: &Value) -> Value {
    let (args, literal_start) = screenshot_command_args(arguments).unwrap();
    let cli = cli_tool_args_at(arguments, args, literal_start, None).unwrap();
    parse_cli(&cli)
}

#[test]
fn screenshot_path_shapes_round_trip_as_paths() {
    for (path, expected) in [
        ("shot", "./shot"),
        ("--shot", "./--shot"),
        (".config/shot.png", "./.config/shot.png"),
        ("@2x/shot.png", "./@2x/shot.png"),
        ("#shots/shot.png", "./#shots/shot.png"),
        (".hidden.png", "./.hidden.png"),
        ("shot.png", "shot.png"),
        ("shots/take.png", "shots/take.png"),
        ("/abs/take", "/abs/take"),
        ("./rel/take", "./rel/take"),
        ("../up/take", "../up/take"),
    ] {
        let arguments = json!({ "path": path });
        let parsed = screenshot_path_round_trip(&arguments);
        assert_eq!(parsed["path"], expected, "{path}");
        assert!(parsed["selector"].is_null(), "{path}");
    }
}

#[test]
fn screenshot_selector_only_arguments_stay_selectors() {
    for selector in ["body", ".config/shot.png", "#shots/shot.png", "@e1"] {
        let arguments = json!({ "selector": selector });
        let parsed = screenshot_path_round_trip(&arguments);
        assert_eq!(parsed["selector"], selector);
        assert!(parsed["path"].is_null(), "{selector}");
    }

    let arguments = json!({ "selector": "@e1", "path": ".config/shot.png" });
    let parsed = screenshot_path_round_trip(&arguments);
    assert_eq!(parsed["selector"], "@e1");
    assert_eq!(parsed["path"], ".config/shot.png");
}

#[cfg(unix)]
#[test]
fn screenshot_posix_paths_round_trip_as_paths() {
    for (path, expected) in [
        ("C:\\temp\\shot", "./C:\\temp\\shot"),
        ("\\\\server\\share\\shot", "./\\\\server\\share\\shot"),
        ("shots\\take", "./shots\\take"),
        ("C:take", "./C:take"),
    ] {
        let arguments = json!({ "path": path });
        let parsed = screenshot_path_round_trip(&arguments);
        assert_eq!(parsed["path"], expected, "{path}");
        assert!(parsed["selector"].is_null(), "{path}");
    }
}

#[test]
fn extra_args_precede_the_literal_boundary() {
    let arguments = json!({ "path": "--full-page.png", "extraArgs": ["--engine", "chrome"] });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let boundary = cli.iter().position(|arg| arg == "--").unwrap();
    let extra = cli.iter().position(|arg| arg == "--engine").unwrap();
    assert!(extra < boundary, "{cli:?}");
    assert_eq!(cli.last().unwrap(), "--full-page.png");

    let arguments = json!({ "path": "--full-page.png", "extraArgs": ["--"] });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    assert!(cli_tool_args_at(&arguments, args, literal_start, None).is_err());
}

#[test]
fn screenshot_dir_value_equal_to_the_marker_stays_a_flag_value() {
    let arguments = json!({
        "screenshotDir": "--",
        "path": "--shot.png",
        "extraArgs": ["--engine", "chrome"],
    });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    assert_eq!(
        args,
        ["--screenshot-dir", "--", "screenshot", "--", "--shot.png"]
    );
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    assert_eq!(
        cli,
        [
            "--json",
            "--screenshot-dir",
            "--",
            "screenshot",
            "--engine",
            "chrome",
            "--",
            "--shot.png",
        ]
    );
    let flags = crate::flags::parse_flags(&cli);
    assert_eq!(flags.screenshot_dir.as_deref(), Some("--"));
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["action"], "screenshot");
    assert_eq!(parsed["path"], "--shot.png");

    let arguments = json!({ "screenshotDir": "--", "extraArgs": ["--engine", "chrome"] });
    let (args, literal_start) = screenshot_command_args(&arguments).unwrap();
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    assert_eq!(
        cli,
        [
            "--json",
            "--screenshot-dir",
            "--",
            "screenshot",
            "--engine",
            "chrome",
        ]
    );
    assert_eq!(
        crate::flags::parse_flags(&cli).screenshot_dir.as_deref(),
        Some("--")
    );
}

#[test]
fn command_local_flag_operand_equal_to_marker_is_not_a_boundary() {
    let arguments = json!({
        "tool": "search",
        "frameId": "--",
        "extraArgs": ["--engine", "chrome"],
    });
    let args = webmcp_invoke_args(&arguments).unwrap();
    assert_eq!(args, ["webmcp", "invoke", "search", "--frame", "--"]);
    let cli = cli_tool_args(&arguments, args, None).unwrap();
    assert_eq!(
        cli,
        ["--json", "webmcp", "invoke", "search", "--frame", "--", "--engine", "chrome",]
    );
}

#[test]
fn migrated_path_commands_pass_dash_prefixed_arguments_as_literal_data() {
    fn parse(arguments: &Value, argv: LiteralArgs) -> Value {
        let (args, literal_start) = argv;
        let cli = cli_tool_args_at(arguments, args, literal_start, None).unwrap();
        let flags = crate::flags::parse_flags(&cli);
        crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap()
    }

    let arguments = json!({ "path": "--out.pdf" });
    let parsed = parse(&arguments, pdf_args(&arguments).unwrap());
    assert_eq!(parsed["action"], "pdf");
    assert_eq!(parsed["path"], "--out.pdf");

    let arguments = json!({ "selector": "--dl", "path": "--dl.txt" });
    let parsed = parse(&arguments, download_args(&arguments).unwrap());
    assert_eq!(parsed["action"], "download");
    assert_eq!(parsed["selector"], "--dl");
    assert_eq!(parsed["path"], "--dl.txt");

    for (sub, action) in [
        ("save", "state_save"),
        ("load", "state_load"),
        ("show", "state_show"),
    ] {
        let arguments = json!({ "path": "--state.json" });
        let parsed = parse(&arguments, state_path_args(&arguments, sub).unwrap());
        assert_eq!(parsed["action"], action);
        assert_eq!(parsed["path"], "--state.json");
    }

    let arguments = json!({ "path": "--trace.json", "extraArgs": ["--engine", "chrome"] });
    let (args, literal_start) = stop_path_args(&arguments, "trace", "stop").unwrap();
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    assert_eq!(
        cli,
        [
            "--json",
            "trace",
            "stop",
            "--engine",
            "chrome",
            "--",
            "--trace.json",
        ]
    );
    let flags = crate::flags::parse_flags(&cli);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["action"], "trace_stop");
    assert_eq!(parsed["path"], "--trace.json");

    let arguments = json!({ "path": "--prof.json" });
    let parsed = parse(
        &arguments,
        stop_path_args(&arguments, "profiler", "stop").unwrap(),
    );
    assert_eq!(parsed["action"], "profiler_stop");
    assert_eq!(parsed["path"], "--prof.json");
}

#[test]
fn migrated_selector_drag_and_record_args_stay_literal() {
    fn parse(arguments: &Value, argv: LiteralArgs) -> Value {
        let (args, literal_start) = argv;
        let cli = cli_tool_args_at(arguments, args, literal_start, None).unwrap();
        let flags = crate::flags::parse_flags(&cli);
        crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap()
    }

    let arguments = json!({ "selector": "--headed" });
    for command in [
        "hover",
        "focus",
        "check",
        "uncheck",
        "scrollintoview",
        "highlight",
        "tap",
    ] {
        let parsed = parse(
            &arguments,
            selector_command_args(&arguments, command).unwrap(),
        );
        assert_eq!(parsed["action"], command);
        assert_eq!(parsed["selector"], "--headed");
    }
    let parsed = parse(&arguments, click_command_args(&arguments, "click").unwrap());
    assert_eq!(parsed["action"], "click");
    assert_eq!(parsed["selector"], "--headed");

    let arguments = json!({ "source": "--src", "target": "--dst", "human": true });
    let parsed = parse(&arguments, drag_args(&arguments).unwrap());
    assert_eq!(parsed["action"], "drag");
    assert_eq!(parsed["source"], "--src");
    assert_eq!(parsed["target"], "--dst");
    assert_eq!(parsed["inputMode"], "human");

    let arguments = json!({ "path": "--take.webm", "url": "--headed", "cursor": true });
    let parsed = parse(
        &arguments,
        record_command_args(&arguments, "start").unwrap(),
    );
    assert_eq!(parsed["action"], "recording_start");
    assert_eq!(parsed["path"], "--take.webm");
    assert!(parsed["url"].as_str().unwrap().ends_with("--headed"));
    assert_eq!(parsed["cursor"], true);

    let arguments = json!({ "path": "--capture.har" });
    let parsed = parse(&arguments, har_stop_args(&arguments).unwrap());
    assert_eq!(parsed["action"], "har_stop");
    assert_eq!(
        std::path::Path::new(parsed["path"].as_str().unwrap()).file_name(),
        Some(std::ffi::OsStr::new("--capture.har"))
    );

    let arguments = json!({ "url": "--history" });
    let parsed = parse(&arguments, pushstate_args(&arguments).unwrap());
    assert_eq!(parsed["action"], "pushstate");
    assert_eq!(parsed["url"], "--history");

    let arguments = json!({ "url": "--vitals.test" });
    let parsed = parse(&arguments, vitals_args(&arguments).unwrap());
    assert_eq!(parsed["action"], "vitals");
    assert_eq!(parsed["url"], "--vitals.test");
}

#[test]
fn network_route_unroute_and_request_values_stay_literal() {
    fn round_trip(arguments: &Value, argv: LiteralArgs) -> Value {
        let (args, literal_start) = argv;
        let cli = cli_tool_args_at(arguments, args, literal_start, None).unwrap();
        let flags = crate::flags::parse_flags(&cli);
        crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap()
    }

    let arguments = json!({ "url": "--api", "abort": true });
    let (args, literal_start) = network_route_args(&arguments).unwrap();
    assert_eq!(args, ["network", "route", "--abort", "--", "--api"]);
    let parsed = round_trip(&arguments, (args, literal_start));
    assert_eq!(parsed["action"], "route");
    assert_eq!(parsed["url"], "--api");
    assert_eq!(parsed["abort"], true);

    let arguments = json!({ "url": "--api" });
    let (args, literal_start) = network_unroute_args(&arguments).unwrap();
    assert_eq!(args, ["network", "unroute", "--", "--api"]);
    let parsed = round_trip(&arguments, (args, literal_start));
    assert_eq!(parsed["action"], "unroute");
    assert_eq!(parsed["url"], "--api");

    let arguments = json!({ "requestId": "--3" });
    let (args, literal_start) = network_request_args(&arguments).unwrap();
    assert_eq!(args, ["network", "request", "--", "--3"]);
    let parsed = round_trip(&arguments, (args, literal_start));
    assert_eq!(parsed["action"], "request_detail");
    assert_eq!(parsed["requestId"], "--3");
}

#[test]
fn frame_switch_marker_parity_with_cli_parser() {
    let arguments = json!({ "frame": "--frame-id" });
    let (args, literal_start) = frame_args(&arguments).unwrap();
    assert_eq!(args, ["frame", "--", "--frame-id"]);
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&cli);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["action"], "frame");
    assert_eq!(parsed["selector"], "--frame-id");

    let arguments = json!({ "frame": "main" });
    let (args, literal_start) = frame_args(&arguments).unwrap();
    assert_eq!(args, ["frame", "main"]);
    let cli = cli_tool_args_at(&arguments, args, literal_start, None).unwrap();
    let flags = crate::flags::parse_flags(&cli);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&cli), &flags).unwrap();
    assert_eq!(parsed["action"], "mainframe");
}

#[test]
fn react_json_uses_structured_cli_mode_and_command_local_raw_json_flag() {
    let mut args = vec!["react".to_string(), "tree".to_string()];
    append_react_raw_json_arg(&json!({ "json": true }), &mut args).unwrap();

    assert_eq!(args, vec!["react", "tree", RAW_JSON_ARG]);
    let cli_args = cli_tool_args(&json!({}), args, None).unwrap();

    assert_eq!(cli_args, vec!["--json", "react", "tree", RAW_JSON_ARG]);
}

fn benign(name: &str, schema: &Value) -> Value {
    if let Some(first) = schema.pointer("/enum/0") {
        return first.clone();
    }
    match schema
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("string")
    {
        "integer" | "number" => json!(schema
            .get("minimum")
            .and_then(|m| m.as_f64())
            .map_or(1, |m| m.max(1.0) as i64)),
        "boolean" => json!(false),
        "array" => {
            let item = schema
                .get("items")
                .cloned()
                .unwrap_or(json!({"type": "string"}));
            json!([benign(name, &item)])
        }
        "object" => {
            let mut map = serde_json::Map::new();
            if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
                let required = required_names(schema);
                for (key, value) in props.iter().filter(|(k, _)| required.contains(k)) {
                    map.insert(key.clone(), benign(key, value));
                }
            } else {
                map.insert("k".into(), json!("v"));
            }
            Value::Object(map)
        }
        _ => {
            let lower = name.to_lowercase();
            if lower.contains("url") || lower == "origin" {
                json!("https://example.com")
            } else if lower.contains("path")
                || lower.contains("file")
                || lower == "dir"
                || lower.contains("baseline")
            {
                json!("/tmp/a.png")
            } else if lower.contains("expression") || lower == "script" || lower == "fn" {
                json!("1")
            } else {
                json!("a")
            }
        }
    }
}

fn required_names(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| {
            r.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Copy)]
enum Slot {
    String,
    List,
    MapKey,
}

fn slots(prefix: &str, schema: &Value, out: &mut Vec<(String, Slot)>) {
    if schema.get("enum").is_some() {
        return;
    }
    match schema["type"].as_str().unwrap_or("string") {
        "string" => out.push((prefix.to_string(), Slot::String)),
        "array" => match schema["items"]["type"].as_str().unwrap_or("string") {
            "string" if schema["items"].get("enum").is_none() => {
                out.push((prefix.to_string(), Slot::List));
            }
            "object" => slots(&format!("{prefix}/0"), &schema["items"], out),
            _ => {}
        },
        "object" => match schema["properties"].as_object() {
            Some(props) => {
                for (key, value) in props {
                    slots(&format!("{prefix}/{key}"), value, out);
                }
            }
            None => {
                out.push((prefix.to_string(), Slot::MapKey));
                out.push((format!("{prefix}/k"), Slot::String));
            }
        },
        _ => {}
    }
}

fn set(root: &mut Value, pointer: &str, value: Value) {
    let mut current = root;
    let parts: Vec<&str> = pointer.trim_start_matches('/').split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if let Ok(index) = part.parse::<usize>() {
            if !current.is_array() {
                *current = json!([]);
            }
            let items = current.as_array_mut().unwrap();
            while items.len() <= index {
                items.push(json!({}));
            }
            current = &mut items[index];
            if last {
                *current = value;
                return;
            }
        } else {
            if !current.is_object() {
                *current = json!({});
            }
            let map = current.as_object_mut().unwrap();
            if last {
                map.insert(part.to_string(), value);
                return;
            }
            current = map.entry(part.to_string()).or_insert(json!({}));
        }
    }
}

fn record(name: &str, arguments: &Value) -> Result<Vec<Vec<String>>, String> {
    let (result, runs) = record_call(name, arguments.clone());
    result.map(|_| runs).map_err(|error| error.message)
}

#[test]
fn bringtofront_and_background_reach_the_cli() {
    assert!(CORE_PROFILE_TOOLS.contains(&TOOL_BRING_TO_FRONT));
    assert!(TABS_PROFILE_TOOLS.contains(&TOOL_BRING_TO_FRONT));
    let runs = record(TOOL_BRING_TO_FRONT, &json!({})).unwrap();
    assert_eq!(crate::flags::clean_args(&runs[0]), ["bringtofront"]);
    for (name, args) in [
        (TOOL_OPEN, json!({"background":false})),
        (TOOL_CONNECT, json!({"target":"9222", "background":false})),
        (TOOL_OPEN, json!({"extraArgs":["--background","false"]})),
    ] {
        let runs = record(name, &args).unwrap();
        assert_eq!(
            crate::flags::try_parse_flags(&runs[0]).unwrap().background,
            Some(false)
        );
    }
}

/// Splits a pretty-printed struct into one block per top-level field.
fn field_blocks(pretty: &str) -> Vec<String> {
    let mut blocks: Vec<String> = Vec::new();
    for line in pretty.lines().skip(1) {
        let top_level = line.starts_with("    ") && !line[4..].starts_with([' ', ')', ']', '}']);
        match blocks.last_mut() {
            Some(last) if !top_level => {
                last.push('\n');
                last.push_str(line.trim());
            }
            _ => blocks.push(line.trim().to_string()),
        }
    }
    blocks
}

/// The same edit with the injected text replaced by a plain value of the
/// same shape; flags the tool's own option sets from it are expected.
fn neutral(value: &Value) -> Value {
    match value {
        Value::Array(items) => json!(items.iter().map(|_| "x").collect::<Vec<_>>()),
        Value::Object(map) => json!({"k": map.values().next().cloned().unwrap_or(json!("v"))}),
        _ => json!("x"),
    }
}

/// Every parsed global flag must match the neutral reference call, except
/// fields whose value is the injected text itself (the tool's own option).
fn violations(
    argv: &[String],
    base_flags: &str,
    base_session: &str,
    payloads: &[&str],
) -> Vec<String> {
    let mut bad = Vec::new();
    let flags = crate::flags::parse_flags(argv);
    if flags.session != base_session {
        bad.push(format!("session={}", flags.session));
    }
    let mut remaining = field_blocks(base_flags);
    for block in field_blocks(&format!("{flags:#?}")) {
        if let Some(at) = remaining.iter().position(|b| *b == block) {
            remaining.swap_remove(at);
        } else if !payloads
            .iter()
            .any(|p| block.to_lowercase().contains(&p.to_lowercase()))
        {
            bad.push(format!("flag changed: {}", block.replace('\n', " ")));
        }
    }
    let cleaned = crate::flags::clean_args(argv);
    let options = crate::flags::before_end_of_options(&cleaned);
    if options
        .iter()
        .any(|o| matches!(o.as_str(), "--help" | "-h" | "--version" | "-V"))
    {
        bad.push("help".into());
    }
    bad
}

#[test]
fn caller_strings_never_become_global_flags() {
    let payloads = [
        "--help",
        "-h",
        "--version",
        "-V",
        "--",
        "--session",
        "--session=evil",
        "--webgpu",
        "--webgpu=true",
        "--proxy",
        "--proxy=evil",
        "--restore",
        "--restore=",
        "--restore=evil",
        "--state",
        "--state=evil",
        "--namespace",
        "--namespace=evil",
        "--allowed-domains",
        "--allowed-domains=evil",
    ];
    let mut failures = Vec::new();
    for tool in tools() {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        let props = schema["properties"].as_object().unwrap();
        let required = required_names(schema);
        let base = Value::Object(
            props
                .iter()
                .filter(|(key, _)| required.contains(key))
                .map(|(key, schema)| (key.clone(), benign(key, schema)))
                .collect(),
        );
        let runs = record(name, &base).unwrap_or_else(|error| panic!("{name}: {error}"));
        let flags = crate::flags::parse_flags(runs.first().map_or(&[], Vec::as_slice));
        let base_flags = format!("{flags:#?}");
        let mut pointers = Vec::new();
        for (key, schema) in props {
            if !matches!(key.as_str(), "session" | "extraArgs") {
                slots(&format!("/{key}"), schema, &mut pointers);
            }
        }
        if name == TOOL_CLICK {
            // Hidden shared options take the same path for every tool.
            for key in ["allowedDomains", "capture"] {
                pointers.push((format!("/{key}"), Slot::List));
            }
            for key in [
                "restore",
                "namespace",
                "idleTimeout",
                "restoreSave",
                "restoreCheckUrl",
                "restoreCheckText",
                "restoreCheckFn",
                "caCert",
            ] {
                pointers.push((format!("/{key}"), Slot::String));
            }
        }
        let mut check = |edits: &[(&str, Value)], payloads: &[&str]| {
            let mut arguments = base.clone();
            for (pointer, value) in edits {
                set(&mut arguments, pointer, value.clone());
            }
            let Ok(runs) = record(name, &arguments) else {
                return; // Rejecting the input also prevents flag injection.
            };
            if runs.is_empty() {
                return;
            }
            let mut reference = base.clone();
            for (pointer, value) in edits {
                set(&mut reference, pointer, neutral(value));
            }
            let expected = record(name, &reference).ok().and_then(|runs| {
                runs.first()
                    .map(|argv| format!("{:#?}", crate::flags::parse_flags(argv)))
            });
            for argv in runs {
                let bad = violations(
                    &argv,
                    expected.as_deref().unwrap_or(&base_flags),
                    &flags.session,
                    payloads,
                );
                if !bad.is_empty() {
                    failures.push(format!("{name} {arguments} -> {bad:?} argv={argv:?}"));
                }
            }
        };
        for (pointer, slot) in &pointers {
            for payload in payloads {
                match slot {
                    Slot::String => check(&[(pointer, json!(payload))], &[payload]),
                    Slot::List => check(&[(pointer, json!([payload, "x"]))], &[payload]),
                    Slot::MapKey => check(
                        &[(pointer, json!({ payload: "victim" }))],
                        &[payload, "victim"],
                    ),
                }
            }
            // A bare routing flag can also consume a separate caller operand.
            if matches!(slot, Slot::String) {
                for (other, _) in pointers
                    .iter()
                    .filter(|(other, kind)| other != pointer && matches!(kind, Slot::String))
                {
                    check(
                        &[(pointer, json!("--session")), (other, json!("evil"))],
                        &["--session", "evil"],
                    );
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures
            .iter()
            .take(20)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn schema_enums_are_enforced_before_building_argv() {
    for (tool, arguments, expected) in [
        (
            TOOL_CLICK,
            json!({"selector": "a", "button": "--session"}),
            "button expects",
        ),
        (
            TOOL_OPEN,
            json!({"capture": ["flow", "--session"]}),
            "capture expects flow, got '--session'",
        ),
        (
            TOOL_STORAGE_GET,
            json!({"storageType": "x"}),
            "storageType expects local or session, got 'x'",
        ),
    ] {
        let (result, runs) = record_call(tool, arguments);
        let error = result.unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(
            error.message.starts_with(expected),
            "{tool}: {}",
            error.message
        );
        assert!(runs.is_empty(), "{tool}: {runs:?}");
    }
}

#[test]
fn operand_marker_reaches_commands_dispatched_before_parsing() {
    let mut args: Vec<String> = ["plugin", "show", "--", "core"].map(String::from).to_vec();
    crate::commands::strip_operand_marker(&mut args);
    assert_eq!(args, ["plugin", "show", "core"]);

    let mut lone: Vec<String> = ["press", "--"].map(String::from).to_vec();
    crate::commands::strip_operand_marker(&mut lone);
    assert_eq!(lone, ["press", "--"]);
}

#[test]
fn derived_tokens_cannot_become_global_flags() {
    for tool in ["agent_browser_flow_run", "agent_browser_flow_save"] {
        let (result, runs) = record_call(
            tool,
            json!({"name": "a", "params": {"--restore": "victim"}, "extraArgs": ["q=1"]}),
        );
        assert!(result.is_err(), "{tool}");
        assert!(runs.is_empty(), "{tool}: {runs:?}");
    }
    let (result, runs) = record_call(
        TOOL_CLICK,
        json!({"selector": "a", "modifiers": ["--restore=evil", "shift"]}),
    );
    let error = result.unwrap_err();
    assert!(
        error.message.starts_with("Unknown modifier"),
        "{}",
        error.message
    );
    assert!(runs.is_empty(), "{runs:?}");
}

#[test]
fn skills_get_names_are_literal_operands() {
    let (result, runs) = record_call(
        TOOL_SKILLS_GET,
        json!({"names": ["--all", "--nope"], "full": true}),
    );
    result.unwrap();
    let argv = &runs[0];
    let marker = argv.iter().position(|token| token == "--").unwrap();
    assert_eq!(&argv[marker + 1..], ["--all", "--nope"]);
    assert!(argv[..marker].iter().any(|token| token == "--full"));
    assert!(!argv[..marker].iter().any(|token| token == "--all"));
}

#[test]
fn click_modifier_aliases_match_the_cli_parser() {
    for tool in [TOOL_CLICK, TOOL_DBLCLICK] {
        for modifiers in [
            json!(["ctrl"]),
            json!(["cmd"]),
            json!(["command"]),
            json!(["Shift"]),
            json!(["ctrl+shift"]),
            json!(["alt", "Meta"]),
        ] {
            let (result, runs) =
                record_call(tool, json!({"selector": "a", "modifiers": modifiers}));
            assert!(result.is_ok(), "{tool} {modifiers}");
            assert_eq!(runs.len(), 1);
            let cleaned = crate::flags::clean_args(&runs[0]);
            let flags = crate::flags::parse_flags(&runs[0]);
            let parsed = crate::commands::parse_command(&cleaned, &flags).unwrap();
            assert!(parsed["modifiers"].as_i64().unwrap() > 0, "{modifiers}");
        }
    }
}

/// Parses a recorded argv the way main() does.
fn parsed_run(argv: &[String]) -> (String, Value) {
    let flags = crate::flags::parse_flags(argv);
    let mut clean = crate::flags::clean_args(argv);
    // main() hands plugin commands to the registry before parse_command.
    if clean.first().map(String::as_str) == Some("plugin") {
        crate::commands::strip_operand_marker(&mut clean);
        return (format!("{flags:#?}"), json!(clean));
    }
    let command = crate::commands::parse_command(&clean, &flags)
        .unwrap_or_else(|e| panic!("{argv:?}: {}", e.format()));
    (format!("{flags:#?}"), command)
}

#[test]
fn flag_shaped_auth_webmcp_and_plugin_operands_are_data() {
    let save =
        json!({"name": "profile", "url": "https://example.com", "username": "u", "password": "p"});
    for (tool, mut arguments, key, payload) in [
        (TOOL_AUTH_SAVE, save.clone(), "name", "--session"),
        (TOOL_AUTH_SAVE, save.clone(), "username", "--json"),
        (TOOL_AUTH_SAVE, save, "usernameSelector", "-h"),
        (
            TOOL_AUTH_LOGIN,
            json!({"name": "profile"}),
            "name",
            "--help",
        ),
        (
            TOOL_WEBMCP_INVOKE,
            json!({"tool": "search"}),
            "tool",
            "--model",
        ),
        (
            TOOL_WEBMCP_RESULT,
            json!({"invocationId": "result"}),
            "invocationId",
            "--session",
        ),
        (
            TOOL_PLUGIN_RUN,
            json!({"name": "plugin", "requestType": "request"}),
            "name",
            "-v",
        ),
        (
            TOOL_PLUGIN_RUN,
            json!({"name": "plugin", "requestType": "request"}),
            "requestType",
            "--help",
        ),
    ] {
        let (_, benign_runs) = record_call(tool, arguments.clone());
        let (baseline_flags, _) = parsed_run(&benign_runs[0]);
        arguments[key] = json!(payload);
        let (result, runs) = record_call(tool, arguments);
        result.unwrap_or_else(|error| panic!("{tool} {key}={payload}: {}", error.message));
        let (flags, command) = parsed_run(&runs[0]);
        let value = if tool == TOOL_PLUGIN_RUN {
            &command[if key == "name" { 2 } else { 3 }]
        } else {
            &command[key]
        };
        assert_eq!(value, payload, "{tool} {key}: {command}");
        assert_eq!(
            flags, baseline_flags,
            "{tool} {key}={payload} changed CLI flags"
        );
    }
}

#[test]
fn per_command_extra_args_reach_auth_webmcp_and_plugin_parsers() {
    let (result, runs) = record_call(
        TOOL_AUTH_LOGIN,
        json!({"name": "gh", "extraArgs": ["--credential-provider", "op", "--item", "x"]}),
    );
    assert!(result.is_ok());
    let (_, command) = parsed_run(&runs[0]);
    assert_eq!(command["name"], "gh");
    assert_eq!(command["credentialProvider"], "op");
    assert_eq!(command["credentialItem"], "x");

    let (result, runs) = record_call(
        TOOL_WEBMCP_INVOKE,
        json!({"tool": "t", "extraArgs": ["--detach"]}),
    );
    assert!(result.is_ok());
    let (_, command) = parsed_run(&runs[0]);
    assert_eq!(command["tool"], "t");
    assert_eq!(command["detach"], true);

    let (result, runs) = record_call(
        TOOL_PLUGIN_RUN,
        json!({"name": "p", "requestType": "r", "extraArgs": ["--payload", "{\"a\":1}"]}),
    );
    assert!(result.is_ok());
    let (_, command) = parsed_run(&runs[0]);
    assert_eq!(command[2], "p");
    assert_eq!(command[3], "r");
    assert_eq!(command[4], "--payload");

    // Global flags stay global and still apply.
    let (result, runs) = record_call(
        TOOL_WEBMCP_RESULT,
        json!({"invocationId": "i", "extraArgs": ["--headed"]}),
    );
    assert!(result.is_ok());
    let (flags, command) = parsed_run(&runs[0]);
    assert!(flags.contains("headed: true"));
    assert_eq!(command["invocationId"], "i");
}

#[test]
fn help_and_version_in_extra_args_stay_before_the_operand_marker() {
    for tool in [
        json!({"name": "agent_browser_auth_login", "args": {"name": "gh"}}),
        json!({"name": "agent_browser_webmcp_invoke", "args": {"tool": "t"}}),
        json!({"name": "agent_browser_plugin_run", "args": {"name": "p", "requestType": "r"}}),
    ] {
        for control in ["-h", "--help", "--version", "-V"] {
            let mut arguments = tool["args"].clone();
            arguments["extraArgs"] = json!([control]);
            let (_, runs) = record_call(tool["name"].as_str().unwrap(), arguments);
            let clean = crate::flags::clean_args(&runs[0]);
            assert!(
                crate::flags::before_end_of_options(&clean).contains(&control.to_string()),
                "{tool}: {control} must precede `--`, got {:?}",
                runs[0]
            );
        }
    }
}
