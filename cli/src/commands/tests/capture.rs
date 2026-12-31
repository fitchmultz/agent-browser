use super::{args, argv, cwd_path, default_flags};
use crate::commands::{absolute_path_arg, parse_batch_command, parse_command, ParseError};
use crate::flags::Flags;

#[test]
fn test_screenshot() {
    let cmd = parse_command(&args("screenshot"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "screenshot");
    assert_eq!(cmd["path"], serde_json::Value::Null);
    assert_eq!(cmd["selector"], serde_json::Value::Null);
}

#[test]
fn screenshot_distinguishes_paths_and_selectors() {
    for (value, format) in [
        ("out.png", "png"),
        ("./shot", "png"),
        ("../shot", "png"),
        ("shots/capture", "png"),
        ("shot.JPG", "jpeg"),
        ("shot.JPEG", "jpeg"),
        ("shot.PNG", "png"),
    ] {
        let cmd = parse_command(&argv(&["screenshot", value]), &default_flags()).unwrap();
        assert_eq!(cmd["path"], value);
        assert!(cmd["selector"].is_null(), "{value}");
        assert_eq!(cmd["format"], format, "{value}");
    }
    for value in ["@e1", ".my-button", "#header", "a:hover", r".foo\:bar"] {
        let cmd = parse_command(&argv(&["screenshot", value]), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], value);
        assert!(cmd["path"].is_null(), "{value}");
    }
    let err = parse_command(&args("screenshot shot.WebP"), &default_flags())
        .unwrap_err()
        .format();
    assert!(err.contains("WebP"), "{err}");
}

#[test]
fn screenshot_full_page_flags_preserve_selector_and_path() {
    for flag in ["--full", "-f"] {
        let cmd = parse_command(
            &argv(&["screenshot", ".btn", "./button.png", flag]),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "screenshot");
        assert_eq!(cmd["selector"], ".btn");
        assert_eq!(cmd["path"], "./button.png");
        assert_eq!(cmd["fullPage"], true, "{flag}");
    }
}

#[test]
fn screenshot_format_conflict_is_forwarded_for_the_daemon_to_warn() {
    let flags = Flags {
        screenshot_format: Some("jpeg".to_string()),
        ..default_flags()
    };
    let cmd = parse_command(&args("screenshot out.png"), &flags).unwrap();
    assert_eq!(cmd["path"], "out.png");
    assert_eq!(cmd["format"], "jpeg");

    let options = crate::native::screenshot::screenshot_options(&cmd).unwrap();
    assert_eq!(options.format, "png");
    let warning = options.format_warning.unwrap();
    assert!(warning.contains("conflicts"), "{warning}");

    let flags = Flags {
        screenshot_format: Some("jpeg".to_string()),
        ..default_flags()
    };
    let cmd = parse_command(&args("screenshot out.jpeg"), &flags).unwrap();
    assert_eq!(cmd["format"], "jpeg");
    assert!(crate::native::screenshot::screenshot_options(&cmd)
        .unwrap()
        .format_warning
        .is_none());
}

#[test]
fn test_screenshot_if_changed() {
    let cmd = parse_command(&args("screenshot --if-changed"), &default_flags()).unwrap();
    assert_eq!(cmd["ifChanged"], true);
    assert!(cmd.get("threshold").is_none());
}

#[test]
fn test_screenshot_threshold_implies_if_changed() {
    let cmd = parse_command(
        &args("screenshot .btn ./button.png --threshold 0.025"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["selector"], ".btn");
    assert_eq!(cmd["path"], "./button.png");
    assert_eq!(cmd["ifChanged"], true);
    assert_eq!(cmd["threshold"], 0.025);
}

#[test]
fn test_screenshot_threshold_rejects_out_of_range_value() {
    let result = parse_command(&args("screenshot --threshold 1.1"), &default_flags());
    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn test_screenshot_threshold_requires_value() {
    let result = parse_command(&args("screenshot --threshold"), &default_flags());
    assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
}

#[test]
fn test_screenshot_double_dash_treats_following_tokens_as_data() {
    let cmd = parse_command(&args("screenshot -- --full-page.png"), &default_flags()).unwrap();
    assert_eq!(cmd["selector"], serde_json::Value::Null);
    assert_eq!(cmd["path"], "--full-page.png");

    let cmd = parse_command(
        &args("screenshot body -- --full-page.png"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["selector"], "body");
    assert_eq!(cmd["path"], "--full-page.png");
}

#[test]
fn test_screenshot_rejects_unknown_flag_instead_of_using_it_as_data() {
    for command in ["screenshot body --full-page", "screenshot --full-page"] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            err.contains("unknown flag '--full-page' for screenshot"),
            "{command}: {err}"
        );
        assert!(
            err.contains("Usage: agent-browser screenshot"),
            "{command}: {err}"
        );
    }
}

#[test]
fn test_screenshot_batch_keeps_global_error_and_rejects_unknown_flag() {
    let err = parse_batch_command(&args("screenshot --init-script probe.js"), &default_flags())
        .unwrap_err()
        .format();
    assert!(err.contains("outer batch invocation"), "{err}");

    let err = parse_batch_command(&args("screenshot body --full-page"), &default_flags())
        .unwrap_err()
        .format();
    assert!(
        err.contains("unknown flag '--full-page' for screenshot"),
        "{err}"
    );

    let cmd = parse_batch_command(&args("screenshot -- --init-script"), &default_flags()).unwrap();
    assert_eq!(cmd["selector"], "--init-script");
}

#[test]
fn test_record_start() {
    let cmd = parse_command(&args("record start output.webm"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "recording_start");
    assert_eq!(cmd["path"], "output.webm");
    assert!(cmd.get("url").is_none());
    // Omitting --fps lets the daemon apply its 30 fps default.
    assert!(cmd.get("fps").is_none());
}

#[test]
fn record_takes_a_url_and_options_in_either_order() {
    for (command, action, url) in [
        (
            "record start demo.webm example.com --fps 24 --cursor",
            "recording_start",
            "https://example.com",
        ),
        (
            "record start demo.webm --fps 24 chrome-extension://abcdef/popup.html --cursor",
            "recording_start",
            "chrome-extension://abcdef/popup.html",
        ),
        (
            "record restart demo.webm --cursor https://example.com --fps 24",
            "recording_restart",
            "https://example.com",
        ),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], action);
        assert_eq!(cmd["path"], "demo.webm");
        assert_eq!(cmd["url"], url);
        assert_eq!(cmd["fps"], 24);
        assert_eq!(cmd["cursor"], true);
    }
}

#[test]
fn record_contact_sheet_can_be_enabled_with_or_without_a_threshold() {
    let explicit = parse_command(
        &args("record start demo.webm --contact-sheet"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(explicit["contactSheet"], true);
    assert!(explicit.get("contactSheetThreshold").is_none());

    let inferred = parse_command(
        &args("record start demo.webm --contact-sheet-threshold 0.01"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(inferred["contactSheet"], true);
    assert_eq!(inferred["contactSheetThreshold"], 0.01);
}

#[test]
fn test_record_start_rejects_invalid_contact_sheet_threshold() {
    for value in ["-0.1", "1.1", "many"] {
        let result = parse_command(
            &args(&format!(
                "record start output.webm --contact-sheet-threshold {}",
                value
            )),
            &default_flags(),
        );
        assert!(result.is_err(), "threshold {value} should fail");
    }
}

#[test]
fn record_fps_must_be_an_integer_in_range() {
    for (value, expected) in [
        ("0", "out of range"),
        ("61", "out of range"),
        ("fast", "not a valid integer"),
    ] {
        let err = parse_command(
            &argv(&["record", "start", "demo.webm", "--fps", value]),
            &default_flags(),
        )
        .unwrap_err();
        assert!(
            matches!(err, ParseError::InvalidValue { ref message, .. } if message.contains(expected)),
            "{value}: {err:?}"
        );
    }
}

#[test]
fn test_record_start_accepts_any_extension() {
    // .webm and .mp4 are the documented formats; other containers
    // worked before validation existed and are still passed through.
    for path in ["demo.mp4", "dir.v2/take.WEBM", "take.mkv"] {
        let cmd = parse_command(&args(&format!("record start {}", path)), &default_flags())
            .unwrap_or_else(|e| panic!("{} should parse: {:?}", path, e));
        assert_eq!(cmd["action"], "recording_start");
        assert_eq!(cmd["path"], path);
    }
}

#[test]
fn record_requires_an_extension_even_for_dotfiles_and_dotted_directories() {
    for (command, path, context) in [
        ("record start take --fps 60", "take", "record start"),
        ("record start dir.v2/take", "dir.v2/take", "record start"),
        ("record restart .hidden", ".hidden", "record restart"),
    ] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        let ParseError::InvalidValue { message, usage } = err else {
            panic!("{command}: {err:?}");
        };
        for part in [path, "no extension", ".webm", ".mp4"] {
            assert!(message.contains(part), "{command}: {message}");
        }
        assert!(usage.starts_with(context), "{command}: {usage}");
    }
}

#[test]
fn record_reports_the_missing_operand() {
    for (command, context) in [
        ("record", "record"),
        ("record start", "record start"),
        ("record restart", "record restart"),
        ("record start demo.webm --fps", "record start --fps"),
    ] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        assert!(
            matches!(err, ParseError::MissingArguments { context: ref actual, .. } if actual == context),
            "{command}: {err:?}"
        );
    }
}

#[test]
fn test_record_start_rejects_unknown_flag() {
    let result = parse_command(&args("record start demo.webm --smooth"), &default_flags());
    match result.unwrap_err() {
        ParseError::InvalidValue { message, .. } => {
            assert!(message.contains("--smooth"), "got: {message}");
        }
        other => panic!("expected InvalidValue, got {other:?}"),
    }
}

#[test]
fn test_record_start_rejects_extra_positional() {
    let result = parse_command(
        &args("record start demo.webm example.com extra"),
        &default_flags(),
    );
    assert!(matches!(
        result.unwrap_err(),
        ParseError::InvalidValue { .. }
    ));
}

#[test]
fn test_record_stop() {
    let cmd = parse_command(&args("record stop"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "recording_stop");
}

#[test]
fn test_record_restart() {
    let cmd = parse_command(&args("record restart output.webm"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "recording_restart");
    assert_eq!(cmd["path"], "output.webm");
    assert!(cmd.get("url").is_none());
}

#[test]
fn test_record_invalid_subcommand() {
    let result = parse_command(&args("record foo"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::UnknownSubcommand { .. }
    ));
}

#[test]
fn diff_snapshot_accepts_long_and_short_flags_and_resolves_the_baseline() {
    for command in [
        "diff snapshot --baseline before.txt --selector #main --compact --depth 3 --interactive --urls",
        "diff snapshot -b before.txt -s #main -c -d 3 -i -u",
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "diff_snapshot");
        assert_eq!(cmd["baseline"], cwd_path("before.txt"));
        assert_eq!(cmd["selector"], "#main");
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["maxDepth"], 3);
        assert_eq!(cmd["interactive"], true);
        assert_eq!(cmd["urls"], true);
    }
    let cmd = parse_command(&args("diff snapshot"), &default_flags()).unwrap();
    assert!(cmd.get("baseline").is_none());
}

#[test]
fn diff_screenshot_keeps_daemon_paths_and_accepts_both_full_page_flags() {
    for flag in ["--full", "-f"] {
        let cmd = parse_command(
            &argv(&[
                "diff",
                "screenshot",
                "--baseline",
                "b.png",
                "--output",
                "d.png",
                "--threshold",
                "0.2",
                "--selector",
                "#hero",
                flag,
            ]),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "diff_screenshot");
        assert_eq!(cmd["baseline"], "b.png");
        assert_eq!(cmd["output"], "d.png");
        assert_eq!(cmd["threshold"], 0.2);
        assert_eq!(cmd["selector"], "#hero");
        assert_eq!(cmd["fullPage"], true, "{flag}");
    }
}

#[test]
fn diff_reports_the_missing_operand() {
    for (command, context) in [
        ("diff", "diff"),
        ("diff snapshot --baseline", "diff snapshot --baseline"),
        ("diff snapshot --selector", "diff snapshot --selector"),
        ("diff snapshot --depth", "diff snapshot --depth"),
        ("diff screenshot", "diff screenshot"),
        (
            "diff screenshot --baseline b.png --threshold",
            "diff screenshot --threshold",
        ),
        (
            "diff screenshot --baseline b.png --output",
            "diff screenshot --output",
        ),
        ("diff url", "diff url"),
        ("diff url https://a.com", "diff url"),
        (
            "diff url https://a.com https://b.com --wait-until",
            "diff url --wait-until",
        ),
        (
            "diff url https://a.com https://b.com --selector",
            "diff url --selector",
        ),
    ] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        assert!(
            matches!(err, ParseError::MissingArguments { context: ref actual, .. } if actual == context),
            "{command}: {err:?}"
        );
    }
}

#[test]
fn diff_url_keeps_both_urls_and_accepts_long_and_short_snapshot_options() {
    for command in [
        "diff url https://a.com https://b.com --screenshot --full --wait-until networkidle --selector #main --compact --depth 3",
        "diff url https://a.com https://b.com --screenshot -f --wait-until networkidle -s #main -c -d 3",
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "diff_url");
        assert_eq!(cmd["url1"], "https://a.com");
        assert_eq!(cmd["url2"], "https://b.com");
        assert_eq!(cmd["screenshot"], true);
        assert_eq!(cmd["fullPage"], true);
        assert_eq!(cmd["waitUntil"], "networkidle");
        assert_eq!(cmd["selector"], "#main");
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["maxDepth"], 3);
    }
}

#[test]
fn test_diff_url_full_requires_screenshot() {
    let err = parse_command(
        &args("diff url https://a.com https://b.com --full"),
        &default_flags(),
    )
    .unwrap_err();
    assert!(matches!(err, ParseError::InvalidValue { .. }));
}

#[test]
fn test_local_path_arguments_are_resolved_in_the_cli() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        absolute_path_arg("a/b.txt"),
        cwd.join("a").join("b.txt").to_string_lossy()
    );
    assert_eq!(
        absolute_path_arg("./a.txt"),
        cwd.join("a.txt").to_string_lossy()
    );
    let abs = std::env::temp_dir().join("x.txt");
    let abs = abs.to_string_lossy();
    assert_eq!(absolute_path_arg(&abs), abs);
    let home = std::env::home_dir().unwrap();
    assert_eq!(
        absolute_path_arg("~/x.txt"),
        home.join("x.txt").to_string_lossy()
    );
    assert_eq!(absolute_path_arg("~"), home.to_string_lossy());
    // `~user` is not expanded.
    assert_eq!(
        absolute_path_arg("~user/x"),
        cwd.join("~user").join("x").to_string_lossy()
    );
}

#[test]
fn test_diff_unknown_subcommand() {
    let result = parse_command(&args("diff invalid"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::UnknownSubcommand { .. }
    ));
}

#[test]
fn diff_rejects_bad_options_and_extra_operands() {
    for (command, expected) in [
        ("diff snapshot extra", "Unexpected argument: extra"),
        (
            "diff screenshot --baseline b.png extra",
            "Unexpected argument: extra",
        ),
        (
            "diff url https://a.com https://b.com extra",
            "Unexpected argument: extra",
        ),
        ("diff snapshot --invalid", "Unknown flag: --invalid"),
        (
            "diff snapshot --depth abc",
            "Depth must be a non-negative integer",
        ),
        (
            "diff snapshot --depth -1",
            "Depth must be a non-negative integer",
        ),
        (
            "diff url https://a.com https://b.com --depth abc",
            "Depth must be a non-negative integer",
        ),
        (
            "diff url https://a.com https://b.com --depth -1",
            "Depth must be a non-negative integer",
        ),
        (
            "diff screenshot --baseline b.png --threshold abc",
            "Invalid threshold value",
        ),
        (
            "diff screenshot --baseline b.png --threshold 1.5",
            "Threshold must be between 0 and 1",
        ),
        (
            "diff screenshot --baseline b.png --threshold -0.5",
            "Threshold must be between 0 and 1",
        ),
    ] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        assert!(
            matches!(err, ParseError::InvalidValue { ref message, .. } if message.contains(expected)),
            "{command}: {err:?}"
        );
    }
}
