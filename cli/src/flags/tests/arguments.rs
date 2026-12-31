use super::args;
use crate::flags::{
    absolute_policy_path, before_end_of_options, clean_args, extract_config_path, is_global_flag,
    parse_idle_timeout, split_launch_args, try_parse_flags,
};
use std::path::Path;

#[test]
fn action_policy_paths_are_absolute_or_blank_resets() {
    let cwd = Path::new("/workspace");
    for (input, expected) in [
        ("policy.json", "/workspace/policy.json"),
        ("/other/policy.json", "/other/policy.json"),
        ("", ""),
        ("  ", "  "),
    ] {
        assert_eq!(absolute_policy_path(input, cwd).unwrap(), expected);
    }
    let flags = try_parse_flags(&args("--action-policy rel/policy.json open")).unwrap();
    let path = flags.action_policy.unwrap();
    assert_eq!(
        Path::new(&path),
        std::env::current_dir().unwrap().join("rel/policy.json")
    );
}

#[cfg(unix)]
#[test]
fn relative_action_policy_fails_in_a_non_utf8_directory() {
    use std::os::unix::ffi::OsStrExt;

    let cwd = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff\xfe"));
    let error = absolute_policy_path("policy.json", cwd).unwrap_err();
    assert!(error.contains("valid UTF-8"), "{error}");
    assert!(error.contains("absolute path"), "{error}");
    assert_eq!(
        absolute_policy_path("/other/policy.json", cwd).unwrap(),
        "/other/policy.json"
    );
}

#[test]
fn launch_arguments_preserve_values_and_split_at_argument_boundaries() {
    let cases: [(&str, &[&str]); 4] = [
        (
            "  --disable-features=A,B,C, --no-sandbox,--disable-gpu,  ",
            &["--disable-features=A,B,C", "--no-sandbox", "--disable-gpu"],
        ),
        (
            "--window-position=-30, -40,--window-size=1280,720",
            &["--window-position=-30, -40", "--window-size=1280,720"],
        ),
        (
            "--disable-features=A,B\r\nplain\n--enable-features=C,D",
            &["--disable-features=A,B", "plain", "--enable-features=C,D"],
        ),
        (" , \n", &[]),
    ];
    for (input, expected) in cases {
        assert_eq!(split_launch_args(input), expected, "{input:?}");
    }
}

#[test]
fn state_belongs_to_wait_only_after_the_command() {
    let baseline = try_parse_flags(&args("wait #spinner")).unwrap();
    for (input, state, command) in [
        (
            "wait #spinner --state hidden",
            None,
            "wait #spinner --state hidden",
        ),
        (
            "wait --state hidden #spinner",
            None,
            "wait --state hidden #spinner",
        ),
        (
            "--state /tmp/auth.json wait #spinner --state hidden",
            Some("/tmp/auth.json"),
            "wait #spinner --state hidden",
        ),
        (
            "open example.com --state /tmp/auth.json",
            Some("/tmp/auth.json"),
            "open example.com",
        ),
    ] {
        let argv = args(input);
        let flags = try_parse_flags(&argv).unwrap();
        assert_eq!(flags.cli_state, state.is_some(), "{input}");
        assert_eq!(
            flags.state.as_deref(),
            state.or(baseline.state.as_deref()),
            "{input}"
        );
        assert_eq!(clean_args(&argv), args(command), "{input}");
    }
}

#[test]
fn plugin_add_and_install_keep_their_own_capabilities() {
    let baseline = try_parse_flags(&args("plugin list")).unwrap();
    for (input, global, command) in [
        (
            "plugin add pkg --session demo --capabilities credential.read",
            None,
            "plugin add pkg --capabilities credential.read",
        ),
        (
            "plugins --session demo install pkg --capabilities=credential.read",
            None,
            "plugins install pkg --capabilities=credential.read",
        ),
        (
            "plugins add pkg --capabilities=credential.read",
            None,
            "plugins add pkg --capabilities=credential.read",
        ),
        (
            r#"--capabilities {"browserName":"firefox"} plugin install pkg --capabilities credential.read"#,
            Some(r#"{"browserName":"firefox"}"#),
            "plugin install pkg --capabilities credential.read",
        ),
        (
            r#"plugin run demo demo.request --capabilities={"browserName":"firefox"}"#,
            Some(r#"{"browserName":"firefox"}"#),
            "plugin run demo demo.request",
        ),
        (
            "plugin show add pkg --capabilities credential.read",
            Some("credential.read"),
            "plugin show add pkg",
        ),
    ] {
        let argv = args(input);
        let flags = try_parse_flags(&argv).unwrap();
        assert_eq!(flags.cli_capabilities, global.is_some(), "{input}");
        assert_eq!(
            flags.capabilities.as_deref(),
            global.or(baseline.capabilities.as_deref()),
            "{input}"
        );
        assert_eq!(clean_args(&argv), args(command), "{input}");
    }
}

#[test]
fn page_and_cdp_headers_remain_distinct() {
    let page = r#"{"Authorization": "Bearer page-token"}"#;
    let cdp = r#"{"Authorization":"Bearer cdp-token"}"#;
    let caps = r#"{"vendor:options":{"accessKey":"secret-token"}}"#;
    for extras in [
        vec![
            "--cdp-headers".into(),
            cdp.into(),
            "--capabilities".into(),
            caps.into(),
        ],
        vec![
            format!("--cdp-headers={cdp}"),
            format!("--capabilities={caps}"),
        ],
    ] {
        let mut argv = args("--cdp wss://example.com/cdp open example.com --headers");
        argv.push(page.to_string());
        argv.extend(extras);
        let flags = try_parse_flags(&argv).unwrap();
        assert_eq!(flags.cdp.as_deref(), Some("wss://example.com/cdp"));
        assert_eq!(flags.headers.as_deref(), Some(page));
        assert_eq!(flags.cdp_headers.as_deref(), Some(cdp));
        assert_eq!(flags.capabilities.as_deref(), Some(caps));
        assert!(flags.cli_cdp_headers && flags.cli_capabilities);
        assert_eq!(clean_args(&argv), args("open example.com"));
    }
}

#[test]
fn restore_distinguishes_snapshot_keys_from_commands_and_operands() {
    for (input, key, command) in [
        (
            "--restore open http://localhost:3000",
            None,
            "open http://localhost:3000",
        ),
        (
            "--restore login-state open http://localhost:3000",
            Some("login-state"),
            "open http://localhost:3000",
        ),
        (
            "open --restore http://localhost:3000",
            None,
            "open http://localhost:3000",
        ),
        (
            "open --restore=login-state http://localhost:3000",
            Some("login-state"),
            "open http://localhost:3000",
        ),
        ("--restore auth list", None, "auth list"),
        ("--restore hover button", None, "hover button"),
    ] {
        let argv = args(&format!("--session next-loop {input}"));
        let flags = try_parse_flags(&argv).unwrap();
        assert_eq!(flags.session, "next-loop", "{input}");
        assert_eq!(flags.restore_uses_session, key.is_none(), "{input}");
        if let Some(key) = key {
            assert_eq!(flags.restore.as_deref(), Some(key), "{input}");
        }
        assert_eq!(clean_args(&argv), args(command), "{input}");
    }
}

#[test]
fn restore_forwards_policy_checks_and_namespace() {
    let argv = args(
        "--namespace work-a --restore-save never --restore-check-url **/dashboard \
         --restore-check-text Dashboard --restore-check-fn window.ok open",
    );
    let flags = try_parse_flags(&argv).unwrap();
    assert_eq!(flags.namespace.as_deref(), Some("work-a"));
    assert_eq!(flags.restore_save.as_deref(), Some("never"));
    assert_eq!(flags.restore_check_url.as_deref(), Some("**/dashboard"));
    assert_eq!(flags.restore_check_text.as_deref(), Some("Dashboard"));
    assert_eq!(flags.restore_check_fn.as_deref(), Some("window.ok"));
    assert_eq!(clean_args(&argv), args("open"));
}

#[test]
fn idle_timeout_units_and_overflow_boundary() {
    for (input, expected) in [
        ("10", "10"),
        ("10s", "10000"),
        ("3m", "180000"),
        ("1h", "3600000"),
    ] {
        assert_eq!(parse_idle_timeout(input).unwrap(), expected, "{input}");
    }
    let max_seconds = u64::MAX / 1000;
    assert_eq!(
        parse_idle_timeout(&format!("{max_seconds}s")).unwrap(),
        (max_seconds * 1000).to_string()
    );
    assert!(parse_idle_timeout(&format!("{}s", max_seconds + 1)).is_err());
    assert!(parse_idle_timeout("10M").is_err());

    let argv = args("--idle-timeout 10s open example.com");
    assert_eq!(
        try_parse_flags(&argv).unwrap().idle_timeout.as_deref(),
        Some("10000")
    );
    assert_eq!(clean_args(&argv), args("open example.com"));
}

#[test]
fn launch_options_retain_explicit_cli_values() {
    let argv = args(
        "--executable-path /chrome --extension /ext --profile /profile --proxy http://proxy \
         --download-path /tmp/dl --no-webmcp --input-mode human screenshot --annotate",
    );
    let flags = try_parse_flags(&argv).unwrap();
    assert_eq!(flags.executable_path.as_deref(), Some("/chrome"));
    assert!(flags.cli_executable_path);
    assert_eq!(flags.extensions.last().map(String::as_str), Some("/ext"));
    assert!(flags.cli_extensions);
    assert_eq!(flags.profile.as_deref(), Some("/profile"));
    assert!(flags.cli_profile && flags.cli_proxy);
    assert_eq!(flags.download_path.as_deref(), Some("/tmp/dl"));
    assert!(flags.cli_download_path);
    assert!(flags.no_webmcp && flags.cli_no_webmcp);
    assert_eq!(flags.input_mode, "human");
    assert!(flags.cli_input_mode);
    assert!(flags.annotate && flags.cli_annotate);
    assert_eq!(clean_args(&argv), args("screenshot"));

    let flags = try_parse_flags(&args("snapshot --executable-path")).unwrap();
    assert!(!flags.cli_executable_path);
    assert_eq!(flags.input_mode, "instant");
    assert!(!flags.cli_input_mode);
}

#[test]
fn cleaning_leaves_record_fps_with_the_command() {
    let argv = args("--json record start demo.webm --fps 60");
    assert_eq!(clean_args(&argv), args("record start demo.webm --fps 60"));
}

#[test]
fn boolean_flags_consume_only_boolean_operands() {
    let argv = args(
        "--headed false --debug true --json true --json false --ignore-https-errors false \
         --allow-file-access false --hide-scrollbars false --smooth-scrolling true open example.com",
    );
    let flags = try_parse_flags(&argv).unwrap();
    assert!(!flags.headed && flags.debug && !flags.json && !flags.ignore_https_errors);
    assert!(!flags.allow_file_access && flags.cli_allow_file_access);
    assert!(!flags.hide_scrollbars && flags.cli_hide_scrollbars);
    assert!(flags.smooth_scrolling && flags.cli_smooth_scrolling);
    assert_eq!(clean_args(&argv), args("open example.com"));

    let argv = args("--headed --hide-scrollbars --no-auto-dialog --webgpu open example.com");
    let flags = try_parse_flags(&argv).unwrap();
    assert!(flags.headed && flags.hide_scrollbars && flags.no_auto_dialog && flags.webgpu);
    assert!(flags.cli_hide_scrollbars && flags.cli_webgpu);
    assert_eq!(clean_args(&argv), args("open example.com"));

    let flags = try_parse_flags(&args("--webgpu false open example.com")).unwrap();
    assert!(!flags.webgpu && flags.cli_webgpu);
}

#[test]
fn ca_flags_set_and_clear_browser_trust() {
    for (options, cert, clear, system) in [
        (
            "--ca-cert /path/to/ca.crt --use-system-ca",
            Some("/path/to/ca.crt"),
            false,
            true,
        ),
        (
            "--ca-cert /path/to/ca.crt --no-ca-cert --use-system-ca false",
            None,
            true,
            false,
        ),
    ] {
        let argv = args(&format!("{options} read https://example.com"));
        let flags = try_parse_flags(&argv).unwrap();
        assert_eq!(flags.ca_cert.as_deref(), cert, "{options}");
        assert_eq!(flags.clear_ca_cert, clear, "{options}");
        assert_eq!(flags.use_system_ca, system, "{options}");
        assert!(flags.cli_ca_cert && flags.cli_use_system_ca, "{options}");
        assert_eq!(clean_args(&argv), args("read https://example.com"));
    }
    let flags = try_parse_flags(&args("read https://example.com --ca-cert")).unwrap();
    assert!(!flags.cli_ca_cert);
}

#[test]
fn observe_and_background_are_global_boolean_options() {
    for (flag, value) in [
        ("--observe", true),
        ("--observe false", false),
        ("--observe=true", true),
        ("--observe=false", false),
        ("--background", true),
        ("--background true", true),
        ("--background false", false),
        ("--background=false", false),
    ] {
        let argv = args(&format!("click @e1 {flag}"));
        let flags = try_parse_flags(&argv).unwrap();
        if flag.starts_with("--observe") {
            assert_eq!(flags.observe, value, "{flag}");
        } else {
            assert_eq!(flags.background, Some(value), "{flag}");
        }
        assert!(is_global_flag(&argv[2]), "{flag}");
        assert_eq!(clean_args(&argv), args("click @e1"), "{flag}");
    }
    for flag in ["--observe", "--background"] {
        let argv = args(&format!("click @e1 {flag}=maybe"));
        let error = try_parse_flags(&argv).unwrap_err();
        assert!(error.contains(flag), "{error}");
        assert_eq!(clean_args(&argv), args("click @e1"));
    }
}

#[test]
fn the_end_of_options_preserves_literal_operands() {
    let command = "fill #field -- --config /missing --json --session literal";
    let argv = args(command);
    let baseline = try_parse_flags(&args("fill #field")).unwrap();
    let flags = try_parse_flags(&argv).unwrap();
    assert_eq!(flags.json, baseline.json);
    assert_eq!(flags.session, baseline.session);
    assert_eq!(extract_config_path(&argv), None);
    assert_eq!(clean_args(&argv), args(command));
    assert_eq!(
        before_end_of_options(&args("fill #field --help -- --version")),
        args("fill #field --help")
    );
}
