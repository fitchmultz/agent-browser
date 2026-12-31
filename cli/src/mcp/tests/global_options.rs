use super::*;

#[test]
fn tool_arguments_cannot_carry_global_flags() {
    for flag in crate::flags::GLOBAL_BOOL_FLAGS
        .iter()
        .chain(crate::flags::GLOBAL_FLAGS_WITH_VALUE)
        .chain(MCP_EXTRA_ARGS_GLOBALS)
    {
        for selector in [flag.to_string(), format!("{flag}=other")] {
            let command = vec!["click".into(), selector.clone()];
            let error =
                cli_tool_args(&json!({"selector": selector}), command, Some("app")).unwrap_err();
            assert!(
                error.message.contains(&format!("may not set {flag}")),
                "{selector}: {}",
                error.message
            );
        }
    }
}

#[test]
fn selector_wait_state_passes_cli_tool_args_without_opening_global_state() {
    for state in ["visible", "hidden", "attached", "detached"] {
        let arguments = json!({"selector": "#spinner", "state": state, "waitTimeoutMs": 100});
        let command_args = wait_selector_command_args(&arguments).unwrap();
        let args = cli_tool_args(&arguments, command_args, None).unwrap();
        let flags = crate::flags::parse_flags(&args);
        assert!(!flags.cli_state);
        assert_eq!(parse_cli(&args)["state"], state);
    }

    for extra_args in [
        json!({"extraArgs": ["--state", "/tmp/auth.json"]}),
        json!({"extraArgs": ["--state=/tmp/auth.json"]}),
    ] {
        let error =
            cli_tool_args(&extra_args, vec!["wait".into(), "#spinner".into()], None).unwrap_err();
        assert!(error.message.contains("may not set --state"));
    }

    let operator_cli = ["--state", "/tmp/auth.json", "wait", "#spinner"].map(str::to_string);
    let flags = crate::flags::parse_flags(&operator_cli);
    assert_eq!(flags.state.as_deref(), Some("/tmp/auth.json"));
    assert!(flags.cli_state);
}

#[test]
fn extra_args_reject_operator_owned_globals() {
    for (flag, value) in [
        ("--allowed-domains", "example.com"),
        ("--action-policy", "/tmp/policy"),
        ("--confirm-actions", "none"),
        ("--executable-path", "/bin/sh"),
        ("--args", "--foo"),
        ("--config", "/tmp/config.json"),
        ("--max-sessions", "9"),
        ("--screenshot-dir", "/tmp"),
    ] {
        for extra_args in [
            vec![flag.to_string(), value.to_string()],
            vec![format!("{flag}={value}")],
        ] {
            let arguments = json!({"extraArgs": extra_args});
            let error = cli_tool_args(&arguments, vec!["open".to_string()], None).unwrap_err();
            assert!(
                error.message.contains(&format!("may not set {flag}")),
                "{extra_args:?}: {}",
                error.message
            );
        }
    }
}

#[test]
fn common_global_args_include_allowed_domains() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&[
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_CONFIG",
        "HOME",
    ]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    guard.remove("AGENT_BROWSER_CONFIG");
    guard.set("HOME", dir.path().to_str().unwrap());
    let mut args = Vec::new();

    append_common_global_args(
        &mut args,
        &json!({
            "allowedDomains": ["example.com", "*.example.org"]
        }),
        None,
    )
    .unwrap();

    let flags = crate::flags::parse_flags(&args);
    assert_eq!(
        flags.allowed_domains,
        Some(vec!["example.com".into(), "*.example.org".into()])
    );

    guard.set("AGENT_BROWSER_ALLOWED_DOMAINS", "localhost");
    let error = append_common_global_args(
        &mut Vec::new(),
        &json!({ "allowedDomains": ["127.0.0.1"] }),
        None,
    )
    .unwrap_err();
    assert!(error.message.contains("already set"));
}

#[test]
fn common_global_args_reject_blank_allowed_domains() {
    let mut args = Vec::new();
    let err = append_common_global_args(&mut args, &json!({ "allowedDomains": ["", "  "] }), None)
        .expect_err("blank allowlist must be rejected");
    assert_eq!(
        err.message,
        crate::native::network::EMPTY_ALLOWED_DOMAINS_ERROR
    );
}

#[test]
fn common_global_args_include_capture() {
    let mut args = Vec::new();
    append_common_global_args(&mut args, &json!({ "capture": ["flow"] }), None).unwrap();
    assert_eq!(args, vec!["--capture", "flow"]);
    let mut args = Vec::new();
    assert!(append_common_global_args(&mut args, &json!({ "capture": [] }), None).is_err());
}

#[test]
fn common_global_args_include_idle_timeout() {
    for (idle_timeout, normalized) in [
        ("0", Some("0")),
        ("30s", Some("30000")),
        ("2305843009213693957s", None),
    ] {
        let mut args = Vec::new();
        append_common_global_args(&mut args, &json!({ "idleTimeout": idle_timeout }), None)
            .unwrap();

        assert_eq!(args, vec!["--idle-timeout", idle_timeout]);
        assert_eq!(
            crate::flags::parse_flags(&args).idle_timeout.as_deref(),
            normalized
        );
    }
}

#[test]
fn tls_options_round_trip_through_cli_flags() {
    let mut args = Vec::new();
    append_common_global_args(
        &mut args,
        &json!({"caCert": "/tmp/proxy-ca.pem", "useSystemCa": true}),
        None,
    )
    .unwrap();
    let flags = crate::flags::parse_flags(&args);
    assert!(flags.cli_ca_cert);
    assert_eq!(flags.ca_cert.as_deref(), Some("/tmp/proxy-ca.pem"));
    assert!(flags.cli_use_system_ca && flags.use_system_ca);

    let mut args = Vec::new();
    append_common_global_args(
        &mut args,
        &json!({"clearCaCert": true, "useSystemCa": false}),
        None,
    )
    .unwrap();
    let flags = crate::flags::parse_flags(&args);
    assert!(flags.clear_ca_cert);
    assert!(flags.cli_use_system_ca && !flags.use_system_ca);
}

#[test]
fn common_global_args_reject_ca_cert_with_clear() {
    let mut args = Vec::new();
    let error = append_common_global_args(
        &mut args,
        &json!({
            "caCert": "/tmp/proxy-ca.pem",
            "clearCaCert": true
        }),
        None,
    )
    .unwrap_err();

    assert!(error.message.contains("Cannot use caCert with clearCaCert"));
    assert!(args.is_empty());
}

#[test]
fn common_global_args_include_relaunch() {
    let mut args = Vec::new();
    append_common_global_args(&mut args, &json!({ "relaunch": true }), None).unwrap();
    assert_eq!(args, vec!["--relaunch"]);
    assert!(crate::flags::parse_flags(&args).relaunch);

    let mut none = Vec::new();
    append_common_global_args(&mut none, &json!({ "relaunch": false }), None).unwrap();
    assert!(none.is_empty());
}

#[test]
fn typed_and_extra_observe_options_reach_the_cli() {
    for (tool, arguments, expected) in [
        (
            TOOL_BATCH,
            json!({"commands": [["click", "@e1"]], "observe": true}),
            true,
        ),
        (
            TOOL_BATCH,
            json!({"commands": [["click", "@e1"]], "observe": false}),
            false,
        ),
        (
            TOOL_CLICK,
            json!({"selector": "#q", "extraArgs": ["--observe"]}),
            true,
        ),
        (
            TOOL_CLICK,
            json!({"selector": "#q", "extraArgs": ["--observe=false"]}),
            false,
        ),
    ] {
        let (result, runs) = record_call(tool, arguments);
        result.unwrap();
        assert_eq!(
            crate::flags::parse_flags(&runs[0]).observe,
            expected,
            "{tool}: {:?}",
            runs[0]
        );
    }

    let (result, runs) = record_call(TOOL_CLICK, json!({"selector": "#q", "observe": "yes"}));
    let error = result.unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(
        error.message.contains("observe must be a boolean"),
        "{}",
        error.message
    );
    assert!(runs.is_empty(), "{runs:?}");
}

#[test]
fn extra_args_observe_cannot_repeat_the_typed_argument() {
    let err = cli_tool_args(
        &json!({ "selector": "#q", "observe": false, "extraArgs": ["--observe"] }),
        vec!["click".to_string(), "#q".to_string()],
        None,
    )
    .unwrap_err();
    assert!(
        err.message.contains("already set for this call"),
        "{}",
        err.message
    );
}

#[test]
fn observe_operands_stay_literal_or_are_rejected() {
    let arguments = json!({ "selector": "--observe=true", "observe": true });
    let (command_args, literal_start) = click_command_args(&arguments, "click").unwrap();
    assert_eq!(literal_start, Some(1));
    assert_eq!(command_args, vec!["click", "--", "--observe=true"]);
    let args = cli_tool_args_at(&arguments, command_args, literal_start, None).unwrap();
    assert_eq!(
        args,
        vec!["--json", "--observe=true", "click", "--", "--observe=true"]
    );
    let flags = crate::flags::parse_flags(&args);
    assert!(flags.observe);
    let parsed = crate::commands::parse_command(&crate::flags::clean_args(&args), &flags).unwrap();
    assert_eq!(parsed["selector"], "--observe=true");

    let err = cli_tool_args(
        &json!({ "url": "--observe=true", "observe": true }),
        vec![
            "wait".to_string(),
            "--url".to_string(),
            "--observe=true".to_string(),
        ],
        None,
    )
    .unwrap_err();
    assert!(
        err.message.contains("may not set --observe"),
        "{}",
        err.message
    );
}

#[test]
fn tool_schema_har_start_content_matches_cli_modes() {
    let tool = find_tool(TOOL_NETWORK_HAR_START).unwrap();
    let modes = &tool["inputSchema"]["properties"]["content"]["enum"];
    assert_eq!(modes, &json!(["all", "text", "none"]));
    for mode in modes.as_array().unwrap() {
        let (result, runs) = record_call(TOOL_NETWORK_HAR_START, json!({"content": mode}));
        result.unwrap();
        let parsed = parse_cli(&runs[0]);
        assert_eq!(parsed["action"], "har_start");
        assert_eq!(&parsed["content"], mode);
    }
}
