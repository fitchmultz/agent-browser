use super::{args, argv, default_flags};
use crate::commands::{is_top_level_command, parse_command, ParseError};
use crate::flags::Flags;
use serde_json::{json, Value};

#[test]
fn test_pushstate_command() {
    let cmd = parse_command(&args("pushstate /foo"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "pushstate");
    assert_eq!(cmd["url"], "/foo");
}

#[test]
fn test_removeinitscript_command() {
    let cmd = parse_command(&args("removeinitscript abc123"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "removeinitscript");
    assert_eq!(cmd["identifier"], "abc123");
}

#[test]
fn test_open_without_url_launches() {
    let cmd = parse_command(&args("open"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "launch");
    assert!(cmd.get("headless").is_none());

    let headed = Flags {
        headed: true,
        cli_headed: true,
        ..default_flags()
    };
    let cmd = parse_command(&args("open"), &headed).unwrap();
    assert_eq!(cmd["action"], "launch");
    assert!(cmd.get("headless").is_none());
    let settings = crate::command_settings(&headed, &cmd).to_wire().unwrap();
    assert_eq!(settings["headed"], true);
}

#[test]
fn test_navigation_aliases_share_single_positional_validation() {
    for command in ["open", "goto", "navigate"] {
        let err = parse_command(&args(&format!("{command} --bogus")), &default_flags())
            .unwrap_err()
            .format();
        let expected = format!("unknown flag '--bogus' for {command}");
        assert!(err.contains(expected.as_str()), "{command}: {err}");

        let cmd = parse_command(&args(&format!("{command} -- --bogus")), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate", "{command}");
        assert!(
            cmd["url"].as_str().unwrap().ends_with("--bogus"),
            "{command}: {}",
            cmd["url"]
        );
    }
}

#[test]
fn test_goto_still_requires_url() {
    assert!(parse_command(&args("goto"), &default_flags()).is_err());
    assert!(parse_command(&args("navigate"), &default_flags()).is_err());
}

#[test]
fn open_normalizes_bare_hosts_without_rewriting_explicit_urls() {
    for (input, expected) in [
        ("open example.com", "https://example.com"),
        ("open localhost:3000", "https://localhost:3000"),
        ("open https://example.com", "https://example.com"),
        ("open chrome://extensions", "chrome://extensions"),
        (
            "open chrome-extension://abcdefghijklmnop/popup.html",
            "chrome-extension://abcdefghijklmnop/popup.html",
        ),
        ("open edge://settings", "edge://settings"),
        ("open EDGE://Settings/privacy", "EDGE://Settings/privacy"),
        ("goto edge://flags", "edge://flags"),
    ] {
        let cmd = parse_command(&args(input), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "navigate", "{input}");
        assert_eq!(cmd["url"], expected, "{input}");
    }
}

#[test]
fn test_read_command() {
    let cmd = parse_command(&args("read example.com/docs"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["url"], "example.com/docs");
    assert_eq!(cmd["timeout"], crate::read::default_timeout_ms());
}

#[test]
fn test_read_without_url_uses_active_tab() {
    let cmd = parse_command(&args("read"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "read");
    assert!(cmd.get("url").is_none());
}

#[test]
fn test_read_flags() {
    let cmd = parse_command(
        &args("read https://example.com --raw --require-md --timeout 2500"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["url"], "https://example.com");
    assert_eq!(cmd["raw"], true);
    assert_eq!(cmd["requireMd"], true);
    assert_eq!(cmd["timeout"], 2500);
}

#[test]
fn test_read_includes_global_headers_and_allowed_domains() {
    let mut flags = default_flags();
    flags.headers = Some(r#"{"Authorization":"Bearer token","X-Trace":"abc"}"#.to_string());
    flags.allowed_domains = Some(vec!["example.com".to_string(), "*.example.org".to_string()]);

    let cmd = parse_command(&args("read https://example.com/docs"), &flags).unwrap();

    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["headers"]["Authorization"], "Bearer token");
    assert_eq!(cmd["headers"]["X-Trace"], "abc");
    assert_eq!(
        cmd["allowedDomains"],
        json!(["example.com", "*.example.org"])
    );
}

#[test]
fn test_read_rejects_invalid_headers_json() {
    let mut flags = default_flags();
    flags.headers = Some("not json".to_string());

    let result = parse_command(&args("read https://example.com/docs"), &flags);

    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn test_read_llms_index_filter_flags() {
    let cmd = parse_command(
        &args("read https://example.com/docs --llms index --filter auth"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["url"], "https://example.com/docs");
    assert_eq!(cmd["llms"], "index");
    assert_eq!(cmd["filter"], "auth");
}

#[test]
fn test_read_llms_full_filter_flags() {
    let cmd = parse_command(
        &args("read https://example.com/docs --llms full --filter auth"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["url"], "https://example.com/docs");
    assert_eq!(cmd["llms"], "full");
    assert_eq!(cmd["filter"], "auth");
}

#[test]
fn test_read_outline_filter_flags() {
    let cmd = parse_command(
        &args("read https://example.com/docs --outline --filter auth"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["url"], "https://example.com/docs");
    assert_eq!(cmd["outline"], true);
    assert_eq!(cmd["filter"], "auth");
}

#[test]
fn test_read_rejects_llms_with_outline() {
    let result = parse_command(
        &args("read https://example.com --llms index --outline"),
        &default_flags(),
    );
    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn test_read_rejects_invalid_llms_mode() {
    let result = parse_command(
        &args("read https://example.com --llms toc"),
        &default_flags(),
    );
    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn test_read_filter_without_llms_or_outline_filters_page_sections() {
    let cmd = parse_command(
        &args("read https://example.com --filter auth"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "read");
    assert_eq!(cmd["url"], "https://example.com");
    assert_eq!(cmd["filter"], "auth");
}

#[test]
fn test_read_rejects_invalid_timeout() {
    let result = parse_command(&args("read example.com --timeout nope"), &default_flags());
    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn navigation_carries_structured_headers_only_when_configured() {
    let words = args("open api.example.com");
    let flags = Flags {
        headers: Some(r#"{"Authorization":"Bearer token","X-Custom":"value"}"#.to_string()),
        ..default_flags()
    };
    let with_headers = parse_command(&words, &flags).unwrap();
    assert_eq!(with_headers["action"], "navigate");
    assert_eq!(with_headers["url"], "https://api.example.com");
    assert_eq!(
        with_headers["headers"],
        json!({"Authorization": "Bearer token", "X-Custom": "value"})
    );
    assert!(parse_command(&words, &default_flags())
        .unwrap()
        .get("headers")
        .is_none());
}

#[test]
fn test_navigate_with_invalid_headers_json() {
    let mut flags = default_flags();
    flags.headers = Some("not valid json".to_string());
    let result = parse_command(&args("open api.example.com"), &flags);
    // Invalid JSON should return a ParseError, not silently drop headers
    let err = result.unwrap_err();
    let msg = err.format();
    assert!(msg.contains("Invalid --headers value"));
    assert!(msg.contains("JSON object"));
    assert!(!msg.contains("not valid json"));
}

#[test]
fn url_less_open_rejects_invalid_headers_before_launch() {
    let mut flags = default_flags();
    flags.headers = Some(r#"{"Authorization": 1}"#.to_string());
    let err = parse_command(&args("open"), &flags).unwrap_err();
    let msg = err.format();
    assert!(msg.contains("Invalid --headers value"), "{msg}");
    assert!(!msg.contains("Authorization"), "{msg}");

    let mut flags = default_flags();
    flags.headers = Some(r#"{"Authorization": "Bearer token"}"#.to_string());
    let cmd = parse_command(&args("open"), &flags).unwrap();
    assert_eq!(cmd["action"], "launch");
    assert!(cmd.get("headers").is_none());
}

#[test]
fn set_headers_sends_an_object() {
    let cmd = parse_command(
        &argv(&[
            "set",
            "headers",
            r#"{"Authorization": "Bearer token", "X-Custom": "value"}"#,
        ]),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "headers");
    assert_eq!(
        cmd["headers"],
        json!({"Authorization": "Bearer token", "X-Custom": "value"})
    );
}

#[test]
fn test_set_headers_invalid_json_error() {
    let input: Vec<String> = vec![
        "set".to_string(),
        "headers".to_string(),
        "not-valid-json".to_string(),
    ];
    let result = parse_command(&input, &default_flags());
    assert!(result.is_err());
}

#[test]
fn test_back() {
    let cmd = parse_command(&args("back"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "back");
}

#[test]
fn test_forward() {
    let cmd = parse_command(&args("forward"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "forward");
}

#[test]
fn test_bringtofront() {
    assert!(is_top_level_command("bringtofront"));
    let cmd = parse_command(&args("bringtofront"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "bringtofront");
}

#[test]
fn test_reload() {
    let cmd = parse_command(&args("reload"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "reload");
}

#[test]
fn test_frame_main() {
    let cmd = parse_command(&args("frame main"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "mainframe");
}

#[test]
fn tab_new_keeps_an_optional_label_and_literal_url() {
    for (command, label, url) in [
        ("tab new", None, None),
        (
            "tab new https://example.com",
            None,
            Some("https://example.com"),
        ),
        ("tab new --label docs", Some("docs"), None),
        (
            "tab new --label docs https://example.com",
            Some("docs"),
            Some("https://example.com"),
        ),
        (
            "tab new https://example.com --label docs",
            Some("docs"),
            Some("https://example.com"),
        ),
        ("tab new --label docs -- --x", Some("docs"), Some("--x")),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "tab_new");
        assert_eq!(
            cmd.get("label"),
            label.map(Value::from).as_ref(),
            "{command}"
        );
        assert_eq!(cmd.get("url"), url.map(Value::from).as_ref(), "{command}");
    }
}

#[test]
fn tab_commands_route_string_references_and_default_to_listing() {
    for (command, action, reference) in [
        ("tab", "tab_list", None),
        ("tab list", "tab_list", None),
        ("tab t2", "tab_switch", Some("t2")),
        ("tab select", "tab_switch", Some("select")),
        ("tab close", "tab_close", None),
        ("tab close t2", "tab_close", Some("t2")),
        ("tab close docs", "tab_close", Some("docs")),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], action, "{command}");
        assert_eq!(
            cmd.get("tabId"),
            reference.map(Value::from).as_ref(),
            "{command}"
        );
        assert!(cmd.get("index").is_none(), "{command}");
    }
}

#[test]
fn test_tab_unknown_flag_errors() {
    // Unknown flags on `tab new` must error instead of being silently
    // dropped. This protects against typos like `--labl` or `--new-tab`.
    let result = parse_command(
        &args("tab new --unknown-flag https://example.com"),
        &default_flags(),
    );
    assert!(
        result.is_err(),
        "tab new with an unknown flag must error, got: {:?}",
        result
    );
}

#[test]
fn test_tab_keep_modes() {
    let cmd = parse_command(&args("tab keep live"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "tab_keep");
    assert_eq!(cmd["keep"], "live");
    assert!(cmd.get("tabId").is_none());

    let cmd = parse_command(&args("tab keep frozen t2"), &default_flags()).unwrap();
    assert_eq!(cmd["keep"], "frozen");
    assert_eq!(cmd["tabId"], "t2");

    assert!(matches!(
        parse_command(&args("tab keep"), &default_flags()),
        Err(ParseError::MissingArguments { .. })
    ));
    assert!(matches!(
        parse_command(&args("tab keep warm"), &default_flags()),
        Err(ParseError::UnknownSubcommand { .. })
    ));
}
