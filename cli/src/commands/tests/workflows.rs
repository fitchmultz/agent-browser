use super::{args, argv, default_flags, flags_with_default_timeout};
use crate::commands::{parse_batch_command, parse_command, parse_flow, ParseError};
use serde_json::json;

#[test]
fn flow_save_takes_a_name_and_a_range() {
    let cmd = parse_flow(
        &[
            "save",
            "cart",
            "--from",
            "3",
            "--to",
            "7",
            "--param",
            "q=x",
            "--description",
            "Adds",
        ],
        "1",
        false,
    )
    .unwrap();
    assert_eq!(cmd["action"], "flow_save");
    assert_eq!(cmd["name"], "cart");
    assert_eq!(cmd["from"], 3);
    assert_eq!(cmd["to"], 7);
    assert_eq!(cmd["params"]["q"], "x");
    assert_eq!(cmd["description"], "Adds");
    assert!(parse_flow(&["save"], "1", false).is_err());
    assert!(parse_flow(&["save", "--from", "1"], "1", false).is_err());
    assert!(parse_flow(&["save", "a", "--from", "open"], "1", false).is_err());
    assert!(parse_flow(&["save", "a", "--to", "x"], "1", false).is_err());
    let cmd = parse_flow(&["save", "a", "--timeout", "1500"], "1", false).unwrap();
    assert_eq!(cmd["timeout"], 1500);
    assert!(parse_flow(&["save", "a", "--timeout", "soon"], "1", false).is_err());
    assert!(parse_flow(&["save", "a", "--timeout"], "1", false).is_err());
}

#[test]
fn flow_run_allow_write_takes_all_or_ids() {
    let cmd = parse_flow(&["run", "cart", "--allow-write", "all"], "1", false).unwrap();
    assert_eq!(cmd["allowWrite"], "all");
    let cmd = parse_flow(
        &["run", "cart", "--allow-write", "s1r1,s2w1", "--limit", "2"],
        "1",
        false,
    )
    .unwrap();
    assert_eq!(cmd["allowWrite"], "s1r1,s2w1");
    assert!(parse_flow(&["run", "cart"], "1", false)
        .unwrap()
        .get("allowWrite")
        .is_none());
    assert!(parse_flow(&["run", "cart", "--allow-write"], "1", false).is_err());
    assert!(parse_flow(
        &["run", "cart", "--allow-write", "--limit", "2"],
        "1",
        false
    )
    .is_err());
}

#[test]
fn flow_steps_selects_the_steps_action() {
    assert_eq!(
        parse_flow(&["steps"], "1", false).unwrap()["action"],
        "flow_steps"
    );
}

#[test]
fn flow_save_and_run_inherit_only_configured_timeouts() {
    let flags = flags_with_default_timeout(40000);
    for (command, action) in [
        ("flow save cart", "flow_save"),
        ("flow run cart", "flow_run"),
    ] {
        let words = args(command);
        let cmd = parse_command(&words, &flags).unwrap();
        assert_eq!(cmd["action"], action);
        assert_eq!(cmd["timeout"], 40000, "{command}");
        let unset = parse_command(&words, &default_flags()).unwrap();
        assert!(unset.get("timeout").is_none(), "{command}");
    }
}

#[test]
fn test_poppy_join_inherits_default_timeout() {
    let flags = flags_with_default_timeout(40000);
    let mut cmd = parse_command(
        &args("poppy join https://example.com --authorizer ./auth.sh"),
        &flags,
    )
    .unwrap();
    assert_eq!(cmd["timeout"], 40000);
    cmd["settings"] = crate::command_settings(&flags, &cmd).to_wire().unwrap();
    assert_eq!(cmd["settings"]["default-timeout"], 40000);
    let deadline = crate::connection::read_timeout_for(&cmd, &flags.session);
    let join_budget =
        crate::native::cdp::chrome::CHROME_STARTUP_BUDGET + std::time::Duration::from_secs(40);
    assert!(deadline >= join_budget, "{deadline:?} < {join_budget:?}");
}

#[test]
fn test_webmcp_commands() {
    let list = parse_command(&args("webmcp list"), &default_flags()).unwrap();
    assert_eq!(list["action"], "webmcp_list");

    let invoke = parse_command(
        &args(r#"webmcp invoke search --params {"query":"agents"} --frame frame-1 --detach --timeout 5000"#),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(invoke["action"], "webmcp_invoke");
    assert_eq!(invoke["tool"], "search");
    assert_eq!(invoke["params"]["query"], "agents");
    assert_eq!(invoke["frameId"], "frame-1");
    assert_eq!(invoke["detach"], true);
    assert_eq!(invoke["timeout"], 5000);

    let result = parse_command(
        &args("webmcp result invocation-1 --timeout 200"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(result["action"], "webmcp_result");
    assert_eq!(result["timeout"], 200);

    let cancel = parse_command(&args("webmcp cancel invocation-1"), &default_flags()).unwrap();
    assert_eq!(cancel["action"], "webmcp_cancel");
}

#[test]
fn test_webmcp_invoke_takes_params_after_tool_name() {
    let positional = parse_command(
        &args(r#"webmcp invoke search {"query":"agents"} --frame frame-1"#),
        &default_flags(),
    )
    .unwrap();
    let flagged = parse_command(
        &args(r#"webmcp invoke search --params {"query":"agents"} --frame frame-1"#),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(positional["params"]["query"], "agents");
    assert_eq!(positional["frameId"], "frame-1");
    assert_eq!(positional["params"], flagged["params"]);
    assert_eq!(positional["frameId"], flagged["frameId"]);
}

#[test]
fn test_webmcp_invoke_rejects_params_given_twice() {
    for input in [
        r#"webmcp invoke search {"a":1} --params {"b":2}"#,
        r#"webmcp invoke search --params {"a":1} {"b":2}"#,
        r#"webmcp invoke search {"a":1} {"b":2}"#,
        r#"webmcp invoke search --params {"a":1} --params {"b":2}"#,
    ] {
        let err = parse_command(&args(input), &default_flags()).unwrap_err();
        let message = err.format();
        assert!(message.contains("given twice"), "{input} gave: {message}");
    }
}

#[test]
fn webmcp_rejects_malformed_json_in_either_params_form() {
    for command in [
        "webmcp invoke search not-json",
        "webmcp invoke search --params not-json",
    ] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            err.contains("Invalid JSON for WebMCP params"),
            "{command}: {err}"
        );
    }
}

#[test]
fn test_webmcp_invoke_reports_single_dash_arguments_as_unknown_options() {
    for input in [
        "webmcp invoke search -frame f1",
        r#"webmcp invoke search {"a":1} -d"#,
    ] {
        let err = parse_command(&args(input), &default_flags()).unwrap_err();
        let message = err.format();
        assert!(
            message.contains("Unknown webmcp invoke option"),
            "{input} gave: {message}"
        );
    }
}

#[test]
fn test_webmcp_invoke_does_not_read_a_flag_as_a_value() {
    for input in [
        r#"webmcp invoke search --params --frame frame-1"#,
        "webmcp invoke search --frame --detach",
        "webmcp invoke search --timeout --detach",
    ] {
        let err = parse_command(&args(input), &default_flags()).unwrap_err();
        let message = err.format();
        assert!(
            message.contains("Missing arguments for: webmcp invoke --"),
            "{input} gave: {message}"
        );
    }
}

#[test]
fn test_poppy_join_parses_url_and_authorizer() {
    let cmd = parse_command(
        &args("poppy join https://example.com --authorizer ./auth.sh"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "poppy_join");
    assert_eq!(cmd["url"], "https://example.com");
    assert_eq!(cmd["authorizer"], "./auth.sh");
    for bad in [
        "poppy join https://example.com",
        "poppy join --authorizer x",
        "poppy join https://example.com --authorizer",
        "poppy join https://example.com --nope x",
        "poppy leave",
    ] {
        assert!(
            parse_command(&args(bad), &default_flags()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn test_webmcp_reads_params_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.json");
    std::fs::write(&path, r#"{"from":"EZE","to":"LIM"}"#).unwrap();
    let command = parse_command(
        &[
            "webmcp".to_string(),
            "invoke".to_string(),
            "search_flights".to_string(),
            "--params".to_string(),
            format!("@{}", path.display()),
        ],
        &default_flags(),
    )
    .unwrap();
    assert_eq!(command["params"]["from"], "EZE");
    assert_eq!(command["params"]["to"], "LIM");
}

#[test]
fn test_webmcp_rejects_non_object_params() {
    let err = parse_command(
        &args(r#"webmcp invoke search --params ["agents"]"#),
        &default_flags(),
    )
    .unwrap_err();
    let message = err.format();
    assert!(
        message.contains("WebMCP params must be a JSON object"),
        "gave: {message}"
    );
}

#[test]
fn test_webmcp_rejects_unexpected_arguments() {
    for (command, expected) in [
        (
            "webmcp list search extra",
            "Unexpected argument for webmcp list",
        ),
        ("webmcp list --frame", "Unexpected argument for webmcp list"),
        (
            "webmcp result invocation-1 extra",
            "Unknown webmcp result option",
        ),
        (
            "webmcp cancel invocation-1 extra",
            "Unexpected argument for webmcp cancel",
        ),
    ] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        let message = err.format();
        assert!(message.contains(expected), "{command} gave: {message}");
    }
}

#[test]
fn batch_preserves_command_boundaries_and_optional_bail() {
    for (tokens, bail, commands) in [
        (&["batch"][..], false, None),
        (&["batch", "--bail"][..], true, None),
        (
            &["batch", "open https://example.com", "screenshot"][..],
            false,
            Some(json!(["open https://example.com", "screenshot"])),
        ),
        (
            &["batch", "--bail", "open https://example.com", "screenshot"][..],
            true,
            Some(json!(["open https://example.com", "screenshot"])),
        ),
    ] {
        let cmd = parse_command(&argv(tokens), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "batch");
        assert_eq!(cmd["bail"], bail);
        assert_eq!(cmd.get("commands"), commands.as_ref(), "{tokens:?}");
    }
}

#[test]
fn test_batch_rejects_poppy_join() {
    let err = parse_batch_command(
        &args("poppy join https://example.com --authorizer auth"),
        &default_flags(),
    )
    .unwrap_err();
    assert!(matches!(err, ParseError::InvalidValue { .. }));
    assert_eq!(
        err.format(),
        "poppy join cannot run inside batch\nUsage: agent-browser poppy join <url> --authorizer <command>"
    );
}

#[test]
fn test_auth_login_credential_provider_flags() {
    let cmd = parse_command(
        &args(
            "auth login github --credential-provider onepassword --item GitHub --url https://github.com/login --username-selector #login_field --password-selector #password --submit-selector input[type=submit]",
        ),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "auth_login");
    assert_eq!(cmd["name"], "github");
    assert_eq!(cmd["credentialProvider"], "onepassword");
    assert_eq!(cmd["credentialItem"], "GitHub");
    assert_eq!(cmd["url"], "https://github.com/login");
    assert_eq!(cmd["usernameSelector"], "#login_field");
    assert_eq!(cmd["passwordSelector"], "#password");
    assert_eq!(cmd["submitSelector"], "input[type=submit]");
    assert!(cmd.get("noNavigate").is_none());
}

#[test]
fn test_auth_login_no_navigate() {
    let cmd = parse_command(&args("auth login github --no-navigate"), &default_flags()).unwrap();

    assert_eq!(cmd["action"], "auth_login");
    assert_eq!(cmd["name"], "github");
    assert_eq!(cmd["noNavigate"], true);
    assert!(cmd.get("url").is_none());
}

#[test]
fn test_auth_login_no_navigate_with_url() {
    let cmd = parse_command(
        &args("auth login github --no-navigate --url https://github.com/login"),
        &default_flags(),
    )
    .unwrap();

    assert_eq!(cmd["action"], "auth_login");
    assert_eq!(cmd["name"], "github");
    assert_eq!(cmd["noNavigate"], true);
    assert_eq!(cmd["url"], "https://github.com/login");
}

#[test]
fn test_auth_login_no_navigate_combines_with_provider_and_selectors() {
    let cmd = parse_command(
        &args(
            "auth login work --credential-provider vault --item Work --no-navigate --username-selector #email --password-selector #pass --submit-selector #submit",
        ),
        &default_flags(),
    )
    .unwrap();

    assert_eq!(cmd["credentialProvider"], "vault");
    assert_eq!(cmd["credentialItem"], "Work");
    assert_eq!(cmd["noNavigate"], true);
    assert_eq!(cmd["usernameSelector"], "#email");
    assert_eq!(cmd["passwordSelector"], "#pass");
    assert_eq!(cmd["submitSelector"], "#submit");
}

#[test]
fn test_auth_login_no_navigate_rejects_value() {
    let err = parse_command(
        &args("auth login github --no-navigate true"),
        &default_flags(),
    )
    .unwrap_err();

    assert!(matches!(err, ParseError::InvalidValue { .. }));
}

#[test]
fn test_auth_login_credential_provider_requires_value() {
    let err = parse_command(
        &args("auth login github --credential-provider"),
        &default_flags(),
    )
    .unwrap_err();

    assert!(matches!(err, ParseError::MissingArguments { .. }));
}

#[test]
fn test_auth_login_item_does_not_consume_next_flag_as_value() {
    let err = parse_command(
        &args(
            "auth login github --credential-provider vault --item --url https://github.com/login",
        ),
        &default_flags(),
    )
    .unwrap_err();

    assert!(matches!(err, ParseError::MissingArguments { .. }));
}
