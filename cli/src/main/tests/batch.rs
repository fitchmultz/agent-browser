use serde_json::json;

use super::{isolated_parse_flags, strings};

fn batch_argv(items: &[&str]) -> Vec<Vec<String>> {
    items
        .iter()
        .map(|item| {
            if item.is_empty() {
                Vec::new()
            } else {
                crate::commands::shell_words_split(item)
            }
        })
        .collect()
}

#[test]
fn batch_result_identity_and_redaction_hide_secret_payloads() {
    let cases: &[(&[&str], usize, &str, Option<(usize, &str)>, Option<&str>)] = &[
        (
            &[
                "set",
                "headers",
                r#"{"Authorization":"Bearer sk-live-secret"}"#,
            ],
            2,
            "sk-live-secret",
            None,
            Some("[redacted]"),
        ),
        (
            &["set", "headers", "--", r#"["dummy-secret"]"#],
            3,
            "dummy-secret",
            Some((2, "--")),
            Some("[redacted]"),
        ),
        (
            &[
                "open",
                "example.com",
                "--headers",
                r#"{"Authorization":"Bearer sk-live-secret"}"#,
            ],
            3,
            "sk-live-secret",
            None,
            Some("[redacted]"),
        ),
        (
            &["open", "example.com", "--headers", "--", "dummy-secret"],
            4,
            "dummy-secret",
            Some((3, "--")),
            Some("[redacted]"),
        ),
        (
            &[r#"--headers={"Authorization":"Bearer sk-live-secret"}"#],
            0,
            "sk-live-secret",
            None,
            Some("--headers=[redacted]"),
        ),
        (
            &["open", "example.com", "--cdp-headers", "cdp-secret-token"],
            3,
            "cdp-secret-token",
            None,
            Some("[redacted]"),
        ),
        (
            &["open", "--cdp-headers=cdp-secret-token", "example.com"],
            1,
            "cdp-secret-token",
            None,
            Some("--cdp-headers=[redacted]"),
        ),
        (
            &[
                "connect",
                "4444",
                "--capabilities",
                r#"{"vendor:options":{"accessKey":"cap-secret-token"}}"#,
            ],
            3,
            "cap-secret-token",
            None,
            Some("[redacted]"),
        ),
        (
            &[
                "connect",
                "4444",
                r#"--capabilities={"vendor:options":{"accessKey":"cap-secret-token"}}"#,
            ],
            2,
            "cap-secret-token",
            None,
            Some("--capabilities=[redacted]"),
        ),
    ];

    for &(raw, redacted_index, secret, preserved_slot, exact_value) in cases {
        let command = strings(raw);
        let result = crate::batch_result_identity(0, &command, false);
        let serialized = result.to_string();
        assert!(!serialized.contains(secret), "{result}");
        if let Some((index, expected)) = preserved_slot {
            assert_eq!(result["command"][index], expected, "{result}");
        }
        let echoed = result["command"][redacted_index].as_str().unwrap();
        assert!(echoed.contains("[redacted]"), "{result}");
        if let Some(expected) = exact_value {
            assert_eq!(echoed, expected, "{result}");
        }
    }

    let plain = strings(&["open", "example.com"]);
    assert_eq!(
        crate::batch_result_identity(0, &plain, false),
        json!({ "command": plain })
    );
}

#[test]
fn batch_parse_error_result_never_echoes_header_payloads() {
    let flags = isolated_parse_flags(&[]);
    let cases: &[(&[&str], usize, &str)] = &[
        (
            &[
                "open",
                r#"--headers={"Authorization":"Bearer super-secret-sentinel"}"#,
                "https://example.com",
            ],
            1,
            "super-secret-sentinel",
        ),
        (
            &["open", "--headers=secret-sentinel", "https://example.com"],
            1,
            "secret-sentinel",
        ),
        (
            &["open", "example.com", "--cdp-headers", "cdp-secret-token"],
            3,
            "cdp-secret-token",
        ),
        (
            &["open", "--cdp-headers=cdp-secret-token", "example.com"],
            1,
            "cdp-secret-token",
        ),
    ];

    for &(raw, redacted_index, sentinel) in cases {
        let command = strings(raw);
        let error = crate::commands::parse_batch_command(&command, &flags)
            .expect_err("a batch item may not carry a global header flag");
        let result = crate::batch_parse_error_result(0, &command, &error, false);
        let output = result.to_string();

        assert!(!output.contains(sentinel), "{output}");
        assert!(!error.format().contains(sentinel), "{output}");
        assert!(output.contains("[redacted]"), "{output}");
        assert!(
            result["command"][redacted_index]
                .as_str()
                .unwrap()
                .contains("[redacted]"),
            "{output}"
        );
    }
}

#[test]
fn batch_error_text_redacts_header_payloads() {
    for (message, sentinel) in [
        (
            r#"unknown flag '--headers={"Authorization":"Bearer super-secret-sentinel"}' for open"#,
            "super-secret-sentinel",
        ),
        (
            "unknown flag '--headers=secret-sentinel' for open",
            "secret-sentinel",
        ),
        (
            "unknown flag '--cdp-headers=cdp-sentinel' for connect",
            "cdp-sentinel",
        ),
    ] {
        let redacted = crate::redact_header_payloads(message);
        assert!(!redacted.contains(sentinel), "{redacted}");
        assert!(redacted.contains("[redacted]"), "{redacted}");
        assert!(redacted.contains("unknown flag"), "{redacted}");
    }
}

#[test]
fn batch_response_preserves_code_and_error() {
    let resp = crate::connection::Response {
        success: false,
        error: Some("unknown_engine: nope".to_string()),
        code: Some("unknown_engine".to_string()),
        ..Default::default()
    };
    let mut result = json!({});

    crate::attach_batch_response(&mut result, &resp);

    assert_eq!(result["code"], "unknown_engine");
    assert_eq!(result["error"], "unknown_engine: nope");
}

#[test]
fn batch_items_reject_global_observe_flag() {
    let flags = isolated_parse_flags(&["click", "@e1"]);
    for item in [
        ["click", "@e1", "--observe"],
        ["click", "@e1", "--observe=false"],
    ] {
        let command = strings(&item);
        let error = crate::commands::parse_batch_command(&command, &flags)
            .unwrap_err()
            .format();
        assert!(
            error.contains("outer batch invocation"),
            "{item:?}: {error}"
        );
    }
}

#[test]
fn observe_index_selects_expected_slot() {
    let flags = isolated_parse_flags(&[]);
    let cases: &[(&[&str], Option<usize>)] = &[
        (&["open about:blank", "click @e1", "get text @e2"], Some(1)),
        (&["click @e1", "snapshot"], None),
        (&["click @e1", "hover @e1", "snapshot -i"], None),
        (&["snapshot", "click @e1"], Some(1)),
        (&["click @e1", "snapshot", "click @e1"], Some(2)),
        (&["", "snapshot", "get text @e1"], None),
        (&[], None),
        (&["click @e1", "wait --text Ready"], Some(1)),
        (&["wait --text Ready", "snapshot"], None),
        (&["click @e1", "wait --download"], Some(0)),
    ];

    for &(items, expected) in cases {
        assert_eq!(
            crate::observe_index(&batch_argv(items), &flags),
            expected,
            "{items:?}"
        );
    }
}

#[test]
fn observe_index_follows_parsed_command_classification() {
    let flags = isolated_parse_flags(&[]);
    for item in [
        "open about:blank",
        "goto about:blank",
        "navigate about:blank",
        "back",
        "forward",
        "reload",
        "click @e1",
        "dblclick @e1",
        "fill #a hello",
        "type #a hello",
        "hover #a",
        "check #a",
        "uncheck #a",
        "select #a value",
        "drag #a #b",
        "upload #a /tmp/probe.txt",
        "press Enter",
        "key Enter",
        "keyboard type hello",
        "scroll down 100",
        "scrollintoview #a",
        "scrollinto #a",
        "tap @e1",
        "swipe down 200",
        "find role button",
        "find role button click",
        "find text \"Save changes\" click",
        "find nth 0 #a fill",
        "mouse wheel 0 100",
    ] {
        assert_eq!(
            crate::observe_index(&batch_argv(&["click @e1", item]), &flags),
            Some(1),
            "{item}"
        );
    }

    for item in [
        // Bare `open` launches the browser, so it changes no page.
        "open",
        "get text @e1",
        "eval 1+1",
        "keydown Shift",
        "mouse move 10 10",
        "find role button text",
        "find nth 0 #a count",
        "close",
    ] {
        assert_eq!(
            crate::observe_index(&batch_argv(&["click @e1", item]), &flags),
            Some(0),
            "{item}"
        );
    }
}

#[test]
fn observe_index_ignores_invalid_and_input_reading_items() {
    let flags = isolated_parse_flags(&[]);
    for item in ["click", "snapshot --depth nope"] {
        let argv = batch_argv(&["click @e1", item]);
        assert!(
            crate::commands::parse_batch_command(&argv[1], &flags).is_err(),
            "{item}"
        );
        // A bare `click` reports its own error instead of claiming the slot,
        // and an invalid `snapshot` does not suppress the observation.
        assert_eq!(crate::observe_index(&argv, &flags), Some(0), "{item}");
    }

    let cookie_argv = batch_argv(&["click @e1", "cookies set --curl /nonexistent/cookies.txt"]);
    assert_eq!(crate::observe_index(&cookie_argv, &flags), Some(0));
    assert!(crate::commands::parse_batch_command(&cookie_argv[1], &flags).is_err());

    let stdin_argv = batch_argv(&["click @e1", "eval --stdin"]);
    assert_eq!(crate::observe_index(&stdin_argv, &flags), Some(0));
}

#[test]
fn dry_parse_skips_input_but_still_validates_arguments() {
    let flags = isolated_parse_flags(&[]);
    for item in [
        "cookies set --curl /nonexistent/cookies.txt",
        "webmcp invoke search --params @/nonexistent/params.json",
    ] {
        let argv = batch_argv(&[item]);
        assert!(
            crate::commands::dry_parse(|| crate::commands::parse_batch_command(&argv[0], &flags))
                .is_ok(),
            "{item}"
        );
        assert!(
            crate::commands::parse_batch_command(&argv[0], &flags).is_err(),
            "{item}"
        );
    }
    for item in ["click", "snapshot --depth nope"] {
        let argv = batch_argv(&[item]);
        assert!(
            crate::commands::dry_parse(|| crate::commands::parse_batch_command(&argv[0], &flags))
                .is_err(),
            "{item}"
        );
    }
}
