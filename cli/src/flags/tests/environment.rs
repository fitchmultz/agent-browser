use super::args;
use crate::flags::{clean_args, try_parse_flags};
use std::{env, fs, process::Command};

const CHILD_CASE: &str = "AGENT_BROWSER_TEST_FLAGS_CHILD_CASE";

// Change only the child's environment and directory so other tests can parse
// flags concurrently without seeing these fixtures.
fn isolated_cases(test: &str, config: &str, cases: &[&[(&str, &str)]]) -> Option<usize> {
    if let Ok(index) = env::var(CHILD_CASE) {
        return Some(index.parse().unwrap());
    }

    let module = module_path!().split_once("::").unwrap().1;
    let name = format!("{module}::{test}");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::write(&path, config).unwrap();
    for (index, variables) in cases.iter().enumerate() {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", name.as_str(), "--nocapture"])
            .env_clear()
            .env("HOME", dir.path())
            .env("AGENT_BROWSER_CONFIG", &path)
            .env(CHILD_CASE, index.to_string())
            .envs(variables.iter().copied())
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name} case {index}:\n{stdout}\n{stderr}"
        );
    }
    None
}

#[test]
fn max_sessions_precedence_keeps_explicit_unlimited() {
    let cases: &[&[(&str, &str)]] = &[
        &[],
        &[("AGENT_BROWSER_MAX_SESSIONS", "2")],
        &[("AGENT_BROWSER_MAX_SESSIONS", "0")],
    ];
    let Some(index) = isolated_cases(
        "max_sessions_precedence_keeps_explicit_unlimited",
        r#"{"maxSessions":1}"#,
        cases,
    ) else {
        return;
    };
    let flags = try_parse_flags(&args("open example.com")).unwrap();
    assert_eq!(flags.max_sessions, Some([1, 2, 0][index]));
    if index == 1 {
        for (raw, expected) in [("3", 3), ("0", 0), ("-1", 2), ("9999999999999999999999", 2)] {
            let argv = args(&format!("--max-sessions {raw} open example.com"));
            assert_eq!(
                try_parse_flags(&argv).unwrap().max_sessions,
                Some(expected),
                "{raw}"
            );
            assert_eq!(clean_args(&argv), args("open example.com"));
        }
    }
}

#[test]
fn browser_flag_defaults_and_environment_precedence() {
    let cases: &[&[(&str, &str)]] = &[
        &[],
        &[
            ("AGENT_BROWSER_BACKGROUND", "false"),
            ("AGENT_BROWSER_CDP", "9222"),
            ("AGENT_BROWSER_OBSERVE", "1"),
            ("AGENT_BROWSER_SMOOTH_SCROLLING", "0"),
            ("AGENT_BROWSER_WEBGPU", "1"),
        ],
        &[
            ("AGENT_BROWSER_BACKGROUND", "0"),
            ("AGENT_BROWSER_OBSERVE", "false"),
            ("AGENT_BROWSER_SMOOTH_SCROLLING", "true"),
        ],
    ];
    let Some(index) = isolated_cases(
        "browser_flag_defaults_and_environment_precedence",
        r#"{"background":true,"smoothScrolling":true}"#,
        cases,
    ) else {
        return;
    };
    let flags = try_parse_flags(&args("open example.com")).unwrap();
    assert_eq!(flags.background, Some(index == 0));
    assert_eq!(flags.cdp.as_deref(), (index == 1).then_some("9222"));
    assert_eq!(flags.observe, index == 1);
    assert_eq!(flags.smooth_scrolling, index != 1);
    assert_eq!(flags.webgpu, index == 1);
    assert!(flags.hide_scrollbars && !flags.no_auto_dialog);
    assert!(!flags.cli_smooth_scrolling && !flags.cli_webgpu && !flags.cli_hide_scrollbars);
    if index == 1 {
        let flags =
            try_parse_flags(&args("--observe=false --background open example.com")).unwrap();
        assert!(!flags.observe);
        assert_eq!(flags.background, Some(true));
    }
}

#[test]
fn auto_connect_resets_and_truthy_environment_reach_session_settings() {
    let cases: &[&[(&str, &str)]] = &[
        &[],
        &[("AGENT_BROWSER_AUTO_CONNECT", "1")],
        &[("AGENT_BROWSER_AUTO_CONNECT", "true")],
        &[("AGENT_BROWSER_AUTO_CONNECT", "0")],
        &[("AGENT_BROWSER_AUTO_CONNECT", "false")],
        &[("AGENT_BROWSER_AUTO_CONNECT", "no")],
        &[("AGENT_BROWSER_AUTO_CONNECT", "")],
    ];
    let Some(index) = isolated_cases(
        "auto_connect_resets_and_truthy_environment_reach_session_settings",
        "{}",
        cases,
    ) else {
        return;
    };
    let flags = try_parse_flags(&args("open")).unwrap();
    let patch = crate::session_settings::Patch::from_flags(&flags);
    let expected = matches!(index, 1 | 2).then_some(serde_json::Value::Bool(true));
    assert_eq!(
        patch.value(crate::session_settings::Key::AutoConnect),
        expected.as_ref()
    );
    assert_eq!(flags.background, None);
    if index == 1 {
        for reset in [
            "--no-auto-connect",
            "--no-auto-connect true",
            "--auto-connect false",
        ] {
            let argv = args(&format!("{reset} open"));
            let flags = try_parse_flags(&argv).unwrap();
            assert!(
                !flags.auto_connect && !flags.cli_auto_connect && flags.no_auto_connect,
                "{reset}"
            );
            assert_eq!(clean_args(&argv), args("open"));
        }
        let flags = try_parse_flags(&args("--no-auto-connect false open")).unwrap();
        assert!(flags.auto_connect && !flags.no_auto_connect);
    }
    if index == 0 {
        let flags = try_parse_flags(&args("--auto-connect open")).unwrap();
        assert!(flags.auto_connect && flags.cli_auto_connect && !flags.no_auto_connect);

        let config = tempfile::NamedTempFile::new().unwrap();
        fs::write(config.path(), r#"{"autoConnect":true}"#).unwrap();
        let mut argv = vec![
            "--config".to_string(),
            config.path().to_str().unwrap().to_string(),
        ];
        argv.extend(args("open"));
        assert!(try_parse_flags(&argv).unwrap().auto_connect);
        argv.extend(args("--no-auto-connect"));
        let flags = try_parse_flags(&argv).unwrap();
        assert!(!flags.auto_connect && flags.no_auto_connect);
    }
}
