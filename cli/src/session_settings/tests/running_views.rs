use serde_json::{json, Value};

use super::super::{
    parse_proxy, Connection, IdleTimeout, Key, Patch, Running, SecurityView,
    DEFAULT_IDLE_TIMEOUT_MS,
};
use super::{blank_flags, full_flags, running_with, seeded};
use crate::test_utils::EnvGuard;

/// A path that is absolute on every platform; a bare `/x` is not on Windows.
fn absolute_path(name: &str) -> String {
    std::env::temp_dir()
        .join(name)
        .to_str()
        .expect("temp dir is valid UTF-8")
        .to_string()
}

#[test]
fn defaults_view() {
    let r = seeded(&[]);
    let o = r.launch_options();
    assert!(o.headless);
    assert!(o.args.is_empty());
    assert!(o.extensions.is_none());
    assert!(!o.allow_file_access);
    assert!(!o.ignore_https_errors);
    assert!(o.hide_scrollbars);
    assert!(!o.webgpu);
    assert!(!o.smooth_scrolling);
    assert!(o.webmcp);
    assert!(!o.no_xvfb);
    assert!(!o.restrict_webrtc);
    assert_eq!(r.connection(), Connection::Local);
    assert_eq!(r.default_timeout_ms(), 25_000);
    assert_eq!(r.engine(), None);
    assert!(!r.pin_tab());
    assert!(!r.background());
    assert!(!r.no_auto_dialog());
    assert_eq!(r.security(), SecurityView::default());
    assert_eq!(r.restore().save, "auto");
    assert_eq!(r.restore().key, None);
    assert!(r.enable_features().is_empty());
    assert!(r.init_scripts().is_empty());
    assert_eq!(r.extensions_file_contents(), None);
}

#[test]
fn launch_options_view_reads_every_launch_variable() {
    let r = seeded(&[
        ("AGENT_BROWSER_HEADED", "true"),
        ("AGENT_BROWSER_EXECUTABLE_PATH", "/bin/chrome"),
        ("AGENT_BROWSER_PROXY", "http://proxy:1"),
        ("AGENT_BROWSER_PROXY_BYPASS", "localhost"),
        ("AGENT_BROWSER_PROXY_USERNAME", "u"),
        ("AGENT_BROWSER_PROXY_PASSWORD", "p"),
        ("AGENT_BROWSER_PROFILE", "/profile"),
        ("AGENT_BROWSER_ALLOW_FILE_ACCESS", "1"),
        (
            "AGENT_BROWSER_ARGS",
            "--disable-features=A,B,--no-first-run\n--window-size=1280,720",
        ),
        ("AGENT_BROWSER_EXTENSIONS", " /e/a, /e/b\n/e/c "),
        ("AGENT_BROWSER_STATE", "/state.json"),
        ("AGENT_BROWSER_USER_AGENT", "ua"),
        ("AGENT_BROWSER_IGNORE_HTTPS_ERRORS", "true"),
        ("AGENT_BROWSER_COLOR_SCHEME", "dark"),
        ("AGENT_BROWSER_DOWNLOAD_PATH", "/dl"),
        ("AGENT_BROWSER_HIDE_SCROLLBARS", "no"),
        ("AGENT_BROWSER_WEBGPU", "1"),
        ("AGENT_BROWSER_SMOOTH_SCROLLING", "1"),
        ("AGENT_BROWSER_NO_WEBMCP", "yes"),
        ("AGENT_BROWSER_NO_XVFB", "true"),
        ("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com"),
    ]);
    let o = r.launch_options();
    assert!(!o.headless);
    assert_eq!(o.executable_path.as_deref(), Some("/bin/chrome"));
    assert_eq!(o.proxy.as_deref(), Some("http://proxy:1"));
    assert_eq!(o.proxy_bypass.as_deref(), Some("localhost"));
    assert_eq!(o.proxy_username.as_deref(), Some("u"));
    assert_eq!(o.proxy_password.as_deref(), Some("p"));
    assert_eq!(o.profile.as_deref(), Some("/profile"));
    assert!(o.allow_file_access);
    assert_eq!(
        o.args,
        vec![
            "--disable-features=A,B",
            "--no-first-run",
            "--window-size=1280,720"
        ]
    );
    assert_eq!(
        o.extensions,
        Some(vec!["/e/a".into(), "/e/b".into(), "/e/c".into()])
    );
    assert_eq!(o.storage_state.as_deref(), Some("/state.json"));
    assert_eq!(o.user_agent.as_deref(), Some("ua"));
    assert!(o.ignore_https_errors);
    assert_eq!(o.color_scheme.as_deref(), Some("dark"));
    assert_eq!(o.download_path.as_deref(), Some("/dl"));
    assert!(!o.hide_scrollbars);
    assert!(o.webgpu);
    assert!(o.smooth_scrolling);
    assert!(!o.webmcp);
    assert!(o.no_xvfb);
    assert!(o.restrict_webrtc);
    assert_eq!(o.ca_cert, None);
    assert_eq!(o.viewport_size, None);
    assert!(!o.use_real_keychain);
}

#[test]
fn env_boolean_spellings() {
    // `1` or `true` only.
    assert!(!seeded(&[("AGENT_BROWSER_HEADED", "yes")]).headed());
    assert!(
        !seeded(&[("AGENT_BROWSER_WEBGPU", "yes")])
            .launch_options()
            .webgpu
    );
    assert!(
        seeded(&[("AGENT_BROWSER_WEBGPU", "true")])
            .launch_options()
            .webgpu
    );
    assert!(
        !seeded(&[("AGENT_BROWSER_SMOOTH_SCROLLING", "yes")])
            .launch_options()
            .smooth_scrolling
    );
    assert!(
        seeded(&[("AGENT_BROWSER_SMOOTH_SCROLLING", "true")])
            .launch_options()
            .smooth_scrolling
    );

    // `1`, `true`, or `yes`.
    assert!(seeded(&[("AGENT_BROWSER_PIN_TAB", "yes")]).pin_tab());
    assert!(!seeded(&[("AGENT_BROWSER_PIN_TAB", "on")]).pin_tab());
    assert!(seeded(&[("AGENT_BROWSER_NO_AUTO_DIALOG", "true")]).no_auto_dialog());
    assert!(seeded(&[("AGENT_BROWSER_NO_WEBMCP", "0")]).webmcp());

    // Default-true `HIDE_SCROLLBARS` turns off for `0`, `false`, `no`, and empty (any case).
    for off in ["0", "false", "No", "FALSE", ""] {
        assert!(!seeded(&[("AGENT_BROWSER_HIDE_SCROLLBARS", off)]).hide_scrollbars());
    }
    for on in ["1", "anything"] {
        assert!(seeded(&[("AGENT_BROWSER_HIDE_SCROLLBARS", on)]).hide_scrollbars());
    }

    // Plugin providers accept any non-off spelling for headed, while launch stays strict.
    assert!(!seeded(&[]).plugin_provider_headed());
    for on in ["1", "true", "yes", "on", "anything"] {
        assert!(
            seeded(&[("AGENT_BROWSER_HEADED", on)]).plugin_provider_headed(),
            "{on}"
        );
    }
    for off in ["0", "false", "No", ""] {
        assert!(
            !seeded(&[("AGENT_BROWSER_HEADED", off)]).plugin_provider_headed(),
            "{off}"
        );
    }
}

#[test]
fn connection_seeding_and_precedence() {
    // Connection keys are never seeded from the environment so a failed attach rolls back cleanly.
    let from_env = seeded(&[
        ("AGENT_BROWSER_CDP", "9222"),
        ("AGENT_BROWSER_CDP_HEADERS", r#"{"A":"b"}"#),
        ("AGENT_BROWSER_AUTO_CONNECT", "1"),
        ("AGENT_BROWSER_PROVIDER", "kernel"),
    ]);
    assert_eq!(from_env.connection(), Connection::Local);
    assert_eq!(from_env.cdp_headers(), None);
    assert_eq!(from_env.provider(), None);

    let cases: &[(&[(Key, Value)], Connection)] = &[
        (&[(Key::Cdp, json!("9222"))], Connection::Cdp("9222".into())),
        (
            &[(Key::Provider, json!("kernel"))],
            Connection::Provider("kernel".into()),
        ),
        (
            &[
                (Key::Provider, json!("kernel")),
                (Key::AutoConnect, json!(true)),
                (Key::Cdp, json!("9222")),
            ],
            Connection::Cdp("9222".into()),
        ),
        (
            &[
                (Key::Provider, json!("kernel")),
                (Key::AutoConnect, json!(true)),
            ],
            Connection::AutoConnect,
        ),
    ];
    for (entries, expected) in cases {
        assert_eq!(running_with(entries).connection(), *expected);
    }

    // Raw provider view ignores connection precedence.
    let both = running_with(&[(Key::Provider, json!("kernel")), (Key::Cdp, json!("9222"))]);
    assert_eq!(both.provider().as_deref(), Some("kernel"));
    assert_eq!(both.connection(), Connection::Cdp("9222".into()));
}

#[test]
fn timeout_views() {
    assert_eq!(
        seeded(&[("AGENT_BROWSER_DEFAULT_TIMEOUT", "7000")]).default_timeout_ms(),
        7000
    );
    assert_eq!(
        seeded(&[("AGENT_BROWSER_DEFAULT_TIMEOUT", "soon")]).default_timeout_ms(),
        25_000
    );

    let idle_cases = [
        (
            None,
            Some(IdleTimeout {
                ms: DEFAULT_IDLE_TIMEOUT_MS,
                is_default: true,
            }),
        ),
        (
            Some(" 5000 "),
            Some(IdleTimeout {
                ms: 5000,
                is_default: false,
            }),
        ),
        (Some("0"), None),
        (
            Some("x"),
            Some(IdleTimeout {
                ms: DEFAULT_IDLE_TIMEOUT_MS,
                is_default: true,
            }),
        ),
    ];
    for (raw, expected) in idle_cases {
        let r = match raw {
            Some(v) => seeded(&[("AGENT_BROWSER_IDLE_TIMEOUT_MS", v)]),
            None => seeded(&[]),
        };
        assert_eq!(r.idle_timeout(), expected, "{raw:?}");
    }
}

#[test]
fn security_view_seeding() {
    let policy = absolute_path("policy.json");
    let r = seeded(&[
        ("AGENT_BROWSER_ALLOWED_DOMAINS", " a.test , ,*.b.test "),
        ("AGENT_BROWSER_CONFIRM_ACTIONS", "click,fill"),
        ("AGENT_BROWSER_ACTION_POLICY", policy.as_str()),
    ]);
    assert_eq!(
        r.security(),
        SecurityView {
            allowed_domains: Some(vec!["a.test".into(), "*.b.test".into()]),
            action_policy_path: Some(policy),
            confirm_actions: Some("click,fill".into()),
        }
    );

    // Blank or separator-only domain lists seed nothing and leave WebRTC unrestricted.
    for raw in ["", "  ", " , "] {
        let r = seeded(&[("AGENT_BROWSER_ALLOWED_DOMAINS", raw)]);
        assert_eq!(r.security().allowed_domains, None, "{raw:?}");
        assert!(!r.launch_options().restrict_webrtc);
    }

    // Legacy AGENT_BROWSER_POLICY applies only when AGENT_BROWSER_ACTION_POLICY is unset.
    let old = absolute_path("old.json");
    let new = absolute_path("new.json");
    assert_eq!(
        seeded(&[("AGENT_BROWSER_POLICY", old.as_str())])
            .security()
            .action_policy_path
            .as_deref(),
        Some(old.as_str())
    );
    assert_eq!(
        seeded(&[
            ("AGENT_BROWSER_POLICY", old.as_str()),
            ("AGENT_BROWSER_ACTION_POLICY", new.as_str()),
        ])
        .security()
        .action_policy_path
        .as_deref(),
        Some(new.as_str())
    );
}

#[test]
fn non_launch_views_and_list_seeding() {
    let r = seeded(&[
        ("AGENT_BROWSER_IOS_DEVICE", "iPhone 15"),
        ("AGENT_BROWSER_ENGINE", "lightpanda"),
        ("AGENT_BROWSER_SESSION_NAME", "work"),
        ("AGENT_BROWSER_RESTORE_SAVE", "never"),
        ("AGENT_BROWSER_RESTORE_CHECK_URL", "https://x.test/"),
        ("AGENT_BROWSER_RESTORE_CHECK_TEXT", "Hi"),
        ("AGENT_BROWSER_RESTORE_CHECK_FN", "() => 1"),
        ("AGENT_BROWSER_ENABLE", "react-devtools, other\n,"),
        ("AGENT_BROWSER_INIT_SCRIPTS", " /a.js,/b.js "),
        ("AGENT_BROWSER_EXTENSIONS", " /e/a, /e/b "),
    ]);
    assert_eq!(
        r.get(Key::Device).and_then(Value::as_str),
        Some("iPhone 15")
    );
    assert_eq!(r.engine().as_deref(), Some("lightpanda"));

    let restore = r.restore();
    assert_eq!(restore.key.as_deref(), Some("work"));
    assert_eq!(restore.save, "never");
    assert_eq!(restore.check_url.as_deref(), Some("https://x.test/"));
    assert_eq!(restore.check_text.as_deref(), Some("Hi"));
    assert_eq!(restore.check_fn.as_deref(), Some("() => 1"));

    assert_eq!(r.enable_features(), vec!["react-devtools", "other"]);
    assert_eq!(r.init_scripts(), vec!["/a.js", "/b.js"]);
    assert_eq!(r.extensions_file_contents(), Some("/e/a, /e/b"));
    assert_eq!(
        seeded(&[("AGENT_BROWSER_EXTENSIONS", "  ")]).extensions_file_contents(),
        None
    );
}

#[test]
fn from_env_reads_process_environment() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROFILE"]);
    guard.set("AGENT_BROWSER_PROFILE", "/from-env");
    assert_eq!(
        Running::from_env().launch_options().profile.as_deref(),
        Some("/from-env")
    );
}

#[test]
fn background_changes_live_and_omission_keeps_running_value() {
    let mut running = seeded(&[("AGENT_BROWSER_BACKGROUND", "yes")]);
    assert!(running.background());
    assert!(!seeded(&[("AGENT_BROWSER_BACKGROUND", "0")]).background());

    let mut flags = blank_flags();
    for (request, expected) in [(None, true), (Some(false), false), (Some(true), true)] {
        flags.background = request;
        let patch = Patch::from_flags(&flags);
        assert_eq!(patch.to_wire(), request.map(|v| json!({"background": v})));
        let plan = running.plan(&patch);
        assert!(!plan.relaunch);
        assert_eq!(plan.next.background(), expected);
        running = plan.next;
    }
}

#[test]
fn debug_output_never_contains_secrets() {
    let r = seeded(&[
        (
            "AGENT_BROWSER_PROXY",
            "http://user:hunter2@proxy.example:8080",
        ),
        ("AGENT_BROWSER_PROXY_PASSWORD", "hunter2"),
        ("AGENT_BROWSER_PROXY_USERNAME", "user"),
        (
            "AGENT_BROWSER_CDP_HEADERS",
            r#"{"Authorization":"Bearer s3cret"}"#,
        ),
    ]);
    let out = format!("{r:?} {r:#?}");
    for secret in ["hunter2", "s3cret"] {
        assert!(!out.contains(secret), "{secret} leaked: {out}");
    }
    assert!(out.contains("proxy.example"));
    assert_eq!(
        r.launch_options().proxy_password.as_deref(),
        Some("hunter2")
    );

    let mut f = full_flags();
    f.proxy = Some(parse_proxy("http://user:hunter2@proxy.example:8080"));
    f.cdp_headers = Some(r#"{"Authorization":"Bearer s3cret"}"#.to_string());
    let patch = format!("{:?}", Patch::from_flags(&f));
    for secret in ["hunter2", "s3cret"] {
        assert!(!patch.contains(secret), "{secret} leaked: {patch}");
    }
}
