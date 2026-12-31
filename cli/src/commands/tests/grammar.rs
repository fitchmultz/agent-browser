use super::{args, cwd_path, default_flags};
use crate::commands::{parse_batch_command, parse_command, strip_operand_marker, ParseError};
use serde_json::json;

#[test]
fn commands_accept_an_end_of_options_marker_before_operands() {
    // (command without the marker, index to insert it at)
    let cases: &[(&[&str], usize)] = &[
        (&["select", "#a", "v"], 1),
        (&["upload", "#f", "/tmp/a"], 1),
        (&["press", "Enter"], 1),
        (&["keydown", "Shift"], 1),
        (&["keyup", "Shift"], 1),
        (&["keyboard", "type", "hi"], 2),
        (&["keyboard", "inserttext", "hi"], 2),
        (&["set", "device", "iPhone 15"], 2),
        (&["clipboard", "write", "hi"], 2),
        (&["auth", "show", "name"], 2),
        (&["auth", "delete", "name"], 2),
        (&["webmcp", "cancel", "id"], 2),
        (&["dialog", "accept", "text"], 2),
        (&["tab", "t1"], 1),
        (&["tab", "close", "t1"], 2),
        (&["tab", "keep", "live", "t1"], 2),
        (&["tab", "new", "https://example.com"], 2),
    ];
    let flags = default_flags();
    for (words, at) in cases {
        let plain: Vec<String> = words.iter().map(|s| s.to_string()).collect();
        let mut marked = plain.clone();
        marked.insert(*at, "--".to_string());
        let mut a = parse_command(&plain, &flags).unwrap();
        let mut b = parse_command(&marked, &flags)
            .unwrap_or_else(|e| panic!("{words:?} with marker: {e:?}"));
        a["id"] = json!(null);
        b["id"] = json!(null);
        assert_eq!(a, b, "{words:?}");
    }
    let mut plugin: Vec<String> = ["plugin", "show", "--", "x"].map(String::from).to_vec();
    strip_operand_marker(&mut plugin);
    assert_eq!(plugin, ["plugin", "show", "x"]);
    let mut add: Vec<String> = ["plugin", "add", "--", "ref"].map(String::from).to_vec();
    strip_operand_marker(&mut add);
    assert_eq!(add, ["plugin", "add", "ref"]);
}

#[test]
fn test_unknown_flags_are_rejected_across_scanner_commands() {
    for command in [
        "open --full-page https://example.com",
        "goto https://example.com --full-page",
        "navigate --full-page https://example.com",
        "pdf --full-page out.pdf",
        "download #btn ./file.pdf --full-page",
        "state save --full-page",
        "state load --full-page",
        "state show --full-page",
        "trace start --full-page",
        "trace stop --full-page",
        "profiler start --full-page",
        "profiler stop --full-page",
        "snapshot --full-page",
        "scroll --full-page",
    ] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            err.contains("unknown flag '--full-page'"),
            "{command}: {err}"
        );
    }

    let err = parse_batch_command(&args("open --init-script probe.js"), &default_flags())
        .unwrap_err()
        .format();
    assert!(err.contains("outer batch invocation"), "{err}");

    let cmd = parse_command(&args("state save ./state.json"), &default_flags()).unwrap();
    assert_eq!(cmd["path"], "./state.json");
}

#[test]
fn test_scanner_preserves_double_dash_paths_and_negative_values() {
    let cmd = parse_command(&args("pdf -- --full-page.pdf"), &default_flags()).unwrap();
    assert_eq!(cmd["path"], "--full-page.pdf");

    let cmd = parse_command(&args("state save -- --full-page.json"), &default_flags()).unwrap();
    assert_eq!(cmd["path"], "--full-page.json");

    let cmd = parse_command(&args("trace stop -- --full-page.zip"), &default_flags()).unwrap();
    assert_eq!(cmd["path"], "--full-page.zip");

    let cmd = parse_command(&args("download -- #btn --full-page.pdf"), &default_flags()).unwrap();
    assert_eq!(cmd["selector"], "#btn");
    assert_eq!(cmd["path"], "--full-page.pdf");

    let cmd = parse_command(&args("open -- --full-page"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "navigate");
    assert_eq!(cmd["url"], "https://--full-page");

    let cmd = parse_command(&args("scroll down -100"), &default_flags()).unwrap();
    assert_eq!(cmd["direction"], "down");
    assert_eq!(cmd["amount"], -100);

    let cmd = parse_command(&args("scroll down -- -100"), &default_flags()).unwrap();
    assert_eq!(cmd["amount"], -100);

    let cmd = parse_command(&args("snapshot -d -1"), &default_flags()).unwrap();
    assert_eq!(cmd["maxDepth"], -1);
}

#[test]
fn test_remaining_scanner_commands_reject_unknown_flags_and_keep_payloads() {
    for command in [
        "network har stop --full-page",
        "vitals --full-page",
        "state clear --full-page",
        "state list --full-page",
        "state clean --full-page",
        "record start demo.webm --full-page",
        "hover --full-page",
        "check --full-page",
        "frame --full-page",
        "tap --full-page",
        "drag --human #a #b --full-page",
    ] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            err.contains("unknown flag '--full-page'"),
            "{command}: {err}"
        );
    }

    let err = parse_command(&args("record start -demo.webm"), &default_flags())
        .unwrap_err()
        .format();
    assert!(
        err.contains("unknown flag '-demo.webm' for record start"),
        "{err}"
    );

    let cmd = parse_command(&args("network har stop -- --capture.har"), &default_flags()).unwrap();
    assert_eq!(cmd["path"], cwd_path("--capture.har"));

    let cmd = parse_command(
        &args("vitals http://localhost:3000/dashboard --json"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["url"], "http://localhost:3000/dashboard");
    assert_eq!(cmd["json"], true);

    let cmd = parse_command(&args("state clear --all work"), &default_flags()).unwrap();
    assert_eq!(cmd["all"], true);
    assert_eq!(cmd["sessionName"], "work");

    let cmd = parse_command(&args("state clean --older-than -1"), &default_flags()).unwrap();
    assert_eq!(cmd["days"], -1);

    let cmd = parse_command(
        &args("record start demo.webm --fps 60 --cursor"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["path"], "demo.webm");
    assert_eq!(cmd["fps"], 60);
    assert_eq!(cmd["cursor"], true);
    let cmd = parse_command(&args("record start -- -demo.webm"), &default_flags()).unwrap();
    assert_eq!(cmd["path"], "-demo.webm");

    let cmd = parse_command(&args("drag --human #a #b"), &default_flags()).unwrap();
    assert_eq!(cmd["source"], "#a");
    assert_eq!(cmd["target"], "#b");
    assert_eq!(cmd["inputMode"], "human");

    let cmd = parse_command(&args("hover -- --weird"), &default_flags()).unwrap();
    assert_eq!(cmd["selector"], "--weird");

    let cmd = parse_command(&args("frame -- #frame"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "frame");
    assert_eq!(cmd["selector"], "#frame");

    let err = parse_batch_command(
        &args("record start demo.webm --init-script probe.js"),
        &default_flags(),
    )
    .unwrap_err()
    .format();
    assert!(err.contains("outer batch invocation"), "{err}");
}

#[test]
fn test_batch_rejects_close_all_but_honors_literal_marker() {
    for command in [
        "close --all",
        "quit --all",
        "exit --all",
        "close --all -- --all",
    ] {
        let err = parse_batch_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        let action = command.split_whitespace().next().unwrap();
        let expected = format!("{action} --all is only supported outside a batch");
        assert!(err.contains(expected.as_str()), "{command}: {err}");
    }

    for command in [
        "close -- --all",
        "close -- --all --all",
        "quit -- --all",
        "exit -- --all",
    ] {
        let cmd = parse_batch_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "close", "{command}");
    }

    for command in ["close --all", "quit --all", "exit --all"] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "close", "{command}");
    }
}

#[test]
fn test_silent_ignore_commands_reject_unknown_flags_and_keep_payloads() {
    for command in [
        "back --full-page",
        "forward --full-page",
        "reload --full-page",
        "close --full-page",
        "inspect --full-page",
        "console --full-page",
        "errors --full-page",
        "network route * --full-page",
        "network unroute --full-page",
        "network requests --full-page",
        "network request --full-page",
        "react tree --full-page",
        "react inspect 1 --full-page",
        "react renders --full-page",
        "react suspense --full-page",
        "flow steps --full-page",
        "flow list --full-page",
    ] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            err.contains("unknown flag '--full-page'"),
            "{command}: {err}"
        );
    }

    let cmd = parse_command(&args("close --all"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "close");

    let cmd = parse_command(&args("console --clear"), &default_flags()).unwrap();
    assert_eq!(cmd["clear"], true);
    let cmd = parse_command(&args("errors --clear"), &default_flags()).unwrap();
    assert_eq!(cmd["clear"], true);

    let cmd = parse_command(
        &args("network route **/api/* --abort --body {\"ok\":true} --allow-origin https://example.com --resource-type script"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["url"], "**/api/*");
    assert_eq!(cmd["abort"], true);
    assert_eq!(cmd["response"]["body"], "{\"ok\":true}");
    assert_eq!(cmd["response"]["allowOrigin"], "https://example.com");
    assert_eq!(cmd["resourceType"], "script");

    let cmd = parse_command(&args("network unroute **/api/*"), &default_flags()).unwrap();
    assert_eq!(cmd["url"], "**/api/*");
    let cmd = parse_command(&args("network unroute -- --weird"), &default_flags()).unwrap();
    assert_eq!(cmd["url"], "--weird");

    let cmd = parse_command(
        &args("network requests --clear --filter api --type xhr,fetch --method POST --status 2xx"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["clear"], true);
    assert_eq!(cmd["filter"], "api");
    assert_eq!(cmd["type"], "xhr,fetch");
    assert_eq!(cmd["method"], "POST");
    assert_eq!(cmd["status"], "2xx");

    let cmd = parse_command(&args("network request 1234.5"), &default_flags()).unwrap();
    assert_eq!(cmd["requestId"], "1234.5");
    let cmd = parse_command(&args("network request -- -1"), &default_flags()).unwrap();
    assert_eq!(cmd["requestId"], "-1");

    let cmd = parse_command(&args("react tree --raw-json"), &default_flags()).unwrap();
    assert_eq!(cmd["json"], true);
    let cmd = parse_command(&args("react inspect 123 --raw-json"), &default_flags()).unwrap();
    assert_eq!(cmd["fiberId"], 123);
    assert_eq!(cmd["json"], true);
    let cmd = parse_command(&args("react renders --raw-json stop"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "react_renders_stop");
    assert_eq!(cmd["json"], true);
    let cmd = parse_command(&args("react inspect -- -1"), &default_flags()).unwrap();
    assert_eq!(cmd["fiberId"], -1);
    let cmd = parse_command(
        &args("react suspense --only-dynamic --raw-json"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["onlyDynamic"], true);
    assert_eq!(cmd["json"], true);

    let cmd = parse_command(
        &args("flow list --origin https://example.com"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["origin"], "https://example.com");
    let cmd = parse_command(&args("flow steps"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "flow_steps");

    let err = parse_batch_command(
        &args("network requests --init-script probe.js"),
        &default_flags(),
    )
    .unwrap_err()
    .format();
    assert!(err.contains("outer batch invocation"), "{err}");
}

#[test]
fn test_unknown_command() {
    let result = parse_command(&args("unknowncommand"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::UnknownCommand { .. }
    ));
}

#[test]
fn test_empty_args() {
    let result = parse_command(&[], &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::MissingArguments { .. }
    ));
}

#[test]
fn test_get_missing_subcommand() {
    let result = parse_command(&args("get"), &default_flags());
    let err = result.unwrap_err();
    assert!(matches!(err, ParseError::MissingArguments { .. }));
    assert!(err.format().contains("get"));
}

#[test]
fn test_get_unknown_subcommand() {
    let result = parse_command(&args("get foo"), &default_flags());
    let err = result.unwrap_err();
    assert!(matches!(err, ParseError::UnknownSubcommand { .. }));
    assert!(err.format().contains("foo"));
    assert!(err.format().contains("text"));
}

#[test]
fn test_get_text_missing_selector() {
    let result = parse_command(&args("get text"), &default_flags());
    let err = result.unwrap_err();
    assert!(matches!(err, ParseError::MissingArguments { .. }));
    assert!(err.format().contains("get text"));
}

#[test]
fn test_usage_errors_name_the_binary_once() {
    for command in [
        "auth save",
        "auth save github --url",
        "auth login",
        "auth login github --no-navigate true",
        "auth show",
        "auth delete",
        "confirm",
        "deny",
        "poppy join",
    ] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert_eq!(err.matches("agent-browser").count(), 1, "{command}: {err}");
    }

    let err = parse_command(&args("auth save"), &default_flags())
        .unwrap_err()
        .format();
    assert!(
        err.contains("\nUsage: agent-browser auth save <name> --url <url>"),
        "{err}"
    );
}

#[test]
fn test_batch_items_reject_global_flags_and_keep_literal_text() {
    for item in [
        "--session other open https://example.com",
        "goto --init-script probe.js",
        "screenshot --init-script probe.js",
        "snapshot --init-script probe.js",
        "vitals --init-script probe.js",
    ] {
        let err = parse_batch_command(&args(item), &default_flags()).unwrap_err();
        assert!(
            matches!(&err, ParseError::InvalidValue { message, .. } if message.contains("outer batch invocation")),
            "{item}: {err:?}"
        );
    }
    for item in [
        "fill #field --json",
        "type #field --clear",
        "vitals https://example.com",
    ] {
        assert!(
            parse_batch_command(&args(item), &default_flags()).is_ok(),
            "{item}"
        );
    }
}

#[test]
fn test_batch_fill_rejects_the_observe_flag_before_the_separator() {
    for item in [
        "fill #field --observe",
        "fill #field hello --observe",
        "fill #field hello --observe=true",
    ] {
        let err = parse_batch_command(&args(item), &default_flags())
            .unwrap_err()
            .format();
        assert!(err.contains("outer batch invocation"), "{item}: {err}");
    }
    // Text after `--` is literal, so a field can still receive the word.
    let cmd = parse_batch_command(&args("fill #field -- --observe"), &default_flags()).unwrap();
    assert_eq!(cmd["value"], "--observe");
    let cmd = parse_batch_command(&args("fill #field hello"), &default_flags()).unwrap();
    assert_eq!(cmd["value"], "hello");
}

#[test]
fn test_batch_local_flags_resolve_before_global_rejection() {
    let cmd = parse_batch_command(&args("react tree --json"), &default_flags()).unwrap();
    assert_eq!(cmd["json"], true);

    let cmd = parse_batch_command(&args("flow steps --json"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "flow_steps");

    for item in ["screenshot --json", "vitals --json"] {
        let err = parse_batch_command(&args(item), &default_flags())
            .unwrap_err()
            .format();
        assert!(err.contains("outer batch invocation"), "{item}: {err}");
    }
}

#[test]
fn test_value_flags_do_not_swallow_recognized_options() {
    for (command, expected_context) in [
        ("screenshot --threshold --full", "screenshot --threshold"),
        ("snapshot --selector --full", "snapshot --selector"),
        ("network route * --body --abort", "network route --body"),
        (
            "record start demo.webm --fps --cursor",
            "record start --fps",
        ),
        ("network route * --body --", "network route --body"),
    ] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        assert!(
            matches!(
                &err,
                ParseError::MissingArguments { context, .. }
                    if context.as_str() == expected_context
            ),
            "{command}: {err:?}"
        );
    }

    let cmd = parse_command(&args("network route * --body -x"), &default_flags()).unwrap();
    assert_eq!(cmd["response"]["body"], "-x");

    let err = parse_command(&args("screenshot --threshold -0.5"), &default_flags()).unwrap_err();
    assert!(matches!(err, ParseError::InvalidValue { .. }), "{err:?}");

    let err =
        parse_command(&args("record start demo.webm --fps -1"), &default_flags()).unwrap_err();
    assert!(matches!(err, ParseError::InvalidValue { .. }), "{err:?}");
}

#[test]
fn test_parse_errors_escape_control_characters_consistently() {
    let err = parse_command(&args("screenshot --\u{1b}[2J"), &default_flags())
        .unwrap_err()
        .format();
    assert!(
        err.contains(r"unknown flag '--\u{1b}[2J' for screenshot"),
        "{err}"
    );
    assert!(!err.contains('\u{1b}'), "{err}");
    assert!(!err.contains(r"\\u{1b}"), "{err}");
    assert!(err.contains("\nUsage: agent-browser screenshot"), "{err}");

    for (command, expected) in [
        ("\u{1b}[2J", r"Unknown command: \u{1b}[2J"),
        ("get \u{1b}[2J", r"Unknown subcommand: \u{1b}[2J"),
        ("swipe \u{1b}[2J", r"Invalid swipe direction: \u{1b}[2J"),
        ("state clear \u{1b}[2J", r"Invalid session name '\u{1b}[2J'"),
    ] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(err.contains(expected), "{command}: {err}");
        assert!(!err.contains('\u{1b}'), "{command}: {err}");
        assert!(!err.contains(r"\\u{1b}"), "{command}: {err}");
    }
}
