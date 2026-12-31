use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::super::{
    parse_proxy, spec, spec_by_name, Key, Patch, Persist, Requested, Running, SettingsError,
    RESTORE_UNIT, SPECS,
};
use super::{blank_flags, full_flags, is, patch_of, PROXY_ENV_VARS};
use crate::flags::{split_launch_args, try_parse_flags, Flags};
use crate::test_utils::EnvGuard;

type FlagCase<T> = (&'static str, fn(&mut Flags), T);

fn set(patch: &Patch, key: Key) -> Value {
    match patch.get(key) {
        Some(Requested::Set(v)) => v.clone(),
        other => panic!("{key:?} not set: {other:?}"),
    }
}

#[test]
fn spec_table_invariants() {
    assert_eq!(SPECS.len(), Key::ALL.len());
    let mut seen = BTreeSet::new();
    for (row, key) in SPECS.iter().zip(Key::ALL) {
        assert_eq!(row.key, *key);
        assert_eq!(spec(*key).key, *key);
        assert!(seen.insert(row.name), "duplicate name {}", row.name);
        assert!(
            row.name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{} is not kebab-case",
            row.name
        );
        assert!(row.flag.is_empty() || row.flag.starts_with("--"));
        assert_eq!(spec_by_name(row.name).map(|s| s.key), Some(row.key));
    }

    let secured: Vec<Key> = SPECS
        .iter()
        .filter(|s| s.persist == Persist::Secured)
        .map(|s| s.key)
        .collect();
    assert_eq!(
        secured,
        vec![Key::AllowedDomains, Key::ActionPolicy, Key::ConfirmActions]
    );

    let secret: Vec<Key> = SPECS.iter().filter(|s| s.secret).map(|s| s.key).collect();
    assert_eq!(secret, vec![Key::CdpHeaders, Key::ProxyPassword]);
}

#[test]
fn full_flags_maps_every_key_with_valid_shape() {
    let f = full_flags();
    let p = Patch::from_flags(&f);

    let present: BTreeSet<Key> = p.iter().map(|(k, _)| k).collect();
    let all: BTreeSet<Key> = Key::ALL.iter().copied().collect();
    assert_eq!(
        present,
        all,
        "mismatch with Key::ALL; missing: {:?}",
        all.difference(&present).collect::<Vec<_>>()
    );
    assert!(p.validate().is_ok());
    for (key, requested) in p.iter() {
        if let Requested::Set(v) = requested {
            assert!(spec(key).shape.accepts(v), "{key:?} = {v}");
        }
    }

    let expected = [
        (Key::Cdp, json!("ws://127.0.0.1:9333/devtools")),
        (Key::CdpHeaders, json!(r#"{"Authorization":"Bearer x"}"#)),
        (Key::AutoConnect, json!(true)),
        (Key::Provider, json!("browserless")),
        (Key::Device, json!("iPhone 15")),
        (Key::Engine, json!("chrome")),
        (Key::Headed, json!(true)),
        (Key::Profile, json!("/profile")),
        (
            Key::Args,
            json!(split_launch_args(f.args.as_deref().unwrap())),
        ),
        (Key::ExecutablePath, json!("/bin/chrome")),
        (Key::Extensions, json!(["/ext/a", "/ext/b"])),
        (Key::Proxy, json!("http://proxy.example:8080")),
        (Key::ProxyBypass, json!("localhost")),
        (Key::ProxyUsername, json!("user")),
        (Key::ProxyPassword, json!("pw")),
        (Key::UserAgent, json!("ua/1")),
        (Key::IgnoreHttpsErrors, json!(true)),
        (Key::AllowFileAccess, json!(true)),
        (Key::HideScrollbars, json!(false)),
        (Key::Webgpu, json!(true)),
        (Key::SmoothScrolling, json!(true)),
        (Key::Webmcp, json!(false)),
        (Key::NoXvfb, json!(true)),
        (Key::CaCert, json!("/ca.pem")),
        (Key::ClearCaCert, json!(true)),
        (Key::InitScripts, json!(["/init/a.js"])),
        (Key::Enable, json!(["react-devtools"])),
        (Key::Plugins, serde_json::to_value(&f.plugins).unwrap()),
        (Key::StorageState, json!("/state.json")),
        (Key::ColorScheme, json!("dark")),
        (Key::DownloadPath, json!("/downloads")),
        (Key::Capture, json!(["flow"])),
        (Key::AllowedDomains, json!(["a.test", "*.b.test"])),
        (Key::ActionPolicy, json!("/policy.json")),
        (Key::ConfirmActions, json!("click,fill")),
        (Key::IdleTimeout, json!("120000")),
        (Key::DefaultTimeout, json!(7000)),
        (Key::Background, json!(false)),
        (Key::NoAutoDialog, json!(true)),
        (Key::PinTab, json!(true)),
        (Key::Debug, json!(true)),
        (Key::FlowAuto, json!("read")),
        (Key::RestoreKey, json!("work")),
        (Key::RestoreSave, json!("always")),
        (Key::RestoreCheckUrl, json!("https://x.test/")),
        (Key::RestoreCheckText, json!("Welcome")),
        (Key::RestoreCheckFn, json!("() => true")),
    ];
    assert_eq!(expected.len(), Key::ALL.len());
    for (key, value) in expected {
        assert_eq!(set(&p, key), value, "{key:?}");
    }
}

#[test]
fn blank_and_explicit_boolean_flags() {
    let blank = Patch::from_flags(&blank_flags());
    assert!(blank.is_noop());
    assert_eq!(blank.to_wire(), None);

    let cases: [FlagCase<Option<(Key, Value)>>; 7] = [
        (
            "turning default-true hide_scrollbars off",
            |f| f.hide_scrollbars = false,
            Some((Key::HideScrollbars, json!(false))),
        ),
        (
            "explicitly requesting default-true hide_scrollbars",
            |f| {
                f.hide_scrollbars = true;
                f.cli_hide_scrollbars = true;
            },
            Some((Key::HideScrollbars, json!(true))),
        ),
        (
            "enabling smooth_scrolling",
            |f| f.smooth_scrolling = true,
            Some((Key::SmoothScrolling, json!(true))),
        ),
        (
            "explicitly disabling smooth_scrolling",
            |f| f.cli_smooth_scrolling = true,
            Some((Key::SmoothScrolling, json!(false))),
        ),
        (
            "explicitly disabling pin_tab",
            |f| f.cli_pin_tab = true,
            Some((Key::PinTab, json!(false))),
        ),
        (
            "explicitly turning off no_xvfb",
            |f| {
                f.no_xvfb_set = true;
                f.no_xvfb = false;
            },
            Some((Key::NoXvfb, json!(false))),
        ),
        (
            "bare false on-only flags stay noop",
            |f| {
                f.ignore_https_errors = false;
                f.allow_file_access = false;
            },
            None,
        ),
    ];

    for (name, configure, expected) in cases {
        let mut f = blank_flags();
        configure(&mut f);
        let patch = Patch::from_flags(&f);
        match expected {
            Some((key, value)) => assert_eq!(set(&patch, key), value, "{name}"),
            None => assert!(patch.is_noop(), "{name}"),
        }
    }
}

#[test]
fn flag_resets_and_derived_defaults() {
    // Obscura clears unset proxy-bypass; Chrome leaves it absent.
    let mut f = blank_flags();
    f.engine = Some("obscura".to_string());
    assert_eq!(
        Patch::from_flags(&f).get(Key::ProxyBypass),
        Some(&Requested::Default)
    );
    f.engine = Some("chrome".to_string());
    assert_eq!(Patch::from_flags(&f).get(Key::ProxyBypass), None);

    // `--no-auto-connect` emits Default; bare false emits nothing.
    let mut f = blank_flags();
    f.auto_connect = true;
    assert_eq!(set(&Patch::from_flags(&f), Key::AutoConnect), json!(true));
    f.no_auto_connect = true;
    f.auto_connect = false;
    assert_eq!(
        Patch::from_flags(&f).get(Key::AutoConnect),
        Some(&Requested::Default)
    );
    f.no_auto_connect = false;
    assert_eq!(Patch::from_flags(&f).get(Key::AutoConnect), None);

    // Restore key defaults save policy to "auto" and clears checks; legacy session_name aliases it.
    let mut f = blank_flags();
    f.restore = Some("work".to_string());
    let p = Patch::from_flags(&f);
    assert_eq!(set(&p, Key::RestoreSave), json!("auto"));
    for check in [
        Key::RestoreCheckUrl,
        Key::RestoreCheckText,
        Key::RestoreCheckFn,
    ] {
        assert_eq!(p.get(check), Some(&Requested::Default), "{check:?}");
    }
    f.restore = None;
    f.session_name = Some("legacy".to_string());
    assert_eq!(
        set(&Patch::from_flags(&f), Key::RestoreKey),
        json!("legacy")
    );

    // Distinguishing an explicit connection reset from a targetless command or named endpoint.
    let reset_cases: [FlagCase<bool>; 5] = [
        ("targetless command is not a reset", |_| {}, false),
        ("no-auto-connect resets", |f| f.no_auto_connect = true, true),
        (
            "empty --cdp resets",
            |f| {
                f.cdp = Some(String::new());
                f.cli_cdp = true;
            },
            true,
        ),
        (
            "empty --provider resets",
            |f| {
                f.provider = Some(String::new());
                f.cli_provider = true;
            },
            true,
        ),
        (
            "named --cdp is not a local switch",
            |f| {
                f.cdp = Some("ws://a.example/cdp".to_string());
                f.cli_cdp = true;
            },
            false,
        ),
    ];
    for (name, configure, expected) in reset_cases {
        let mut f = blank_flags();
        configure(&mut f);
        assert_eq!(
            Patch::from_flags(&f).clears_connection_targets(),
            expected,
            "{name}"
        );
    }
}

#[test]
fn proxy_credentials_follow_effective_source() {
    // A credential-less proxy explicitly clears inherited credentials.
    let mut f = blank_flags();
    f.proxy = Some(parse_proxy("socks5://proxy.example:1080"));
    let p = Patch::from_flags(&f);
    assert_eq!(set(&p, Key::Proxy), json!("socks5://proxy.example:1080"));
    assert_eq!(p.get(Key::ProxyUsername), Some(&Requested::Default));
    assert_eq!(p.get(Key::ProxyPassword), Some(&Requested::Default));

    let mut extra = vec![
        "AGENT_BROWSER_PROXY",
        "AGENT_BROWSER_PROXY_USERNAME",
        "AGENT_BROWSER_PROXY_PASSWORD",
    ];
    extra.extend_from_slice(PROXY_ENV_VARS);
    let env = EnvGuard::clear_prefix("AGENT_BROWSER_", &extra);
    env.set("AGENT_BROWSER_PROXY_USERNAME", "ambient-user");
    env.set("AGENT_BROWSER_PROXY_PASSWORD", "ambient-password");
    env.set("HTTP_PROXY", "http://standard:8080");

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("proxy.json");
    let launch_proxy = |args: &[&str]| {
        let mut argv = vec![
            "--config".to_string(),
            config.to_string_lossy().into_owned(),
        ];
        argv.extend(args.iter().copied().map(str::to_string));
        let flags = try_parse_flags(&argv).unwrap();
        let wire = Patch::from_flags(&flags).to_wire().unwrap();
        let patch = Patch::from_wire(Some(&wire)).unwrap();
        let opts = Running::defaults().plan(&patch).next.launch_options();
        (opts.proxy, opts.proxy_username, opts.proxy_password)
    };

    struct ProxyCase<'a> {
        name: &'a str,
        config_json: &'a str,
        env_proxy: Option<&'a str>,
        args: &'a [&'a str],
        server: &'a str,
        user: Option<&'a str>,
        pass: Option<&'a str>,
    }

    let cases = [
        ProxyCase {
            name: "standard HTTP_PROXY does not inherit ambient agent-browser creds",
            config_json: "{}",
            env_proxy: None,
            args: &[],
            server: "http://standard:8080",
            user: None,
            pass: None,
        },
        ProxyCase {
            name: "config proxy inherits ambient creds",
            config_json: r#"{"proxy":"http://configured:8080"}"#,
            env_proxy: None,
            args: &[],
            server: "http://configured:8080",
            user: Some("ambient-user"),
            pass: Some("ambient-password"),
        },
        ProxyCase {
            name: "AGENT_BROWSER_PROXY inherits ambient creds",
            config_json: r#"{"proxy":"http://configured:8080"}"#,
            env_proxy: Some("http://env:8080"),
            args: &[],
            server: "http://env:8080",
            user: Some("ambient-user"),
            pass: Some("ambient-password"),
        },
        ProxyCase {
            name: "CLI --proxy drops ambient creds",
            config_json: r#"{"proxy":"http://configured:8080"}"#,
            env_proxy: Some("http://env:8080"),
            args: &["--proxy", "http://different:8080"],
            server: "http://different:8080",
            user: None,
            pass: None,
        },
        ProxyCase {
            name: "inline credentials override ambient creds",
            config_json: r#"{"proxy":"http://configured:8080"}"#,
            env_proxy: Some("http://inline-user@env:8080"),
            args: &[],
            server: "http://env:8080",
            user: Some("inline-user"),
            pass: None,
        },
    ];

    for case in cases {
        std::fs::write(&config, case.config_json).unwrap();
        match case.env_proxy {
            Some(v) => env.set("AGENT_BROWSER_PROXY", v),
            None => env.remove("AGENT_BROWSER_PROXY"),
        }
        let (got_server, got_user, got_pass) = launch_proxy(case.args);
        assert_eq!(got_server.as_deref(), Some(case.server), "{}", case.name);
        assert_eq!(got_user.as_deref(), case.user, "{}", case.name);
        assert_eq!(got_pass.as_deref(), case.pass, "{}", case.name);
    }
}

#[test]
fn wire_round_trip_and_rejection() {
    let full = Patch::from_flags(&full_flags());
    let wire = full.to_wire().unwrap();
    assert_eq!(Patch::from_wire(Some(&wire)).unwrap(), full);

    assert!(Patch::from_wire(None).unwrap().is_noop());
    assert!(Patch::from_wire(Some(&json!({}))).unwrap().is_noop());

    // Wire uses kebab-case names and null for explicit resets; non-security null is accepted.
    let mut f = blank_flags();
    f.restore = Some("work".to_string());
    f.profile = Some("/p".to_string());
    let wire = Patch::from_flags(&f).to_wire().unwrap();
    assert_eq!(wire["profile"], json!("/p"));
    assert_eq!(wire["restore-key"], json!("work"));
    assert_eq!(wire["restore-check-url"], Value::Null);
    assert!(Patch::from_wire(Some(&json!({"proxy-bypass": null}))).is_ok());

    assert_eq!(
        Patch::from_wire(Some(&json!([1]))),
        Err(SettingsError::NotAnObject)
    );
    assert_eq!(
        Patch::from_wire(Some(&json!({"nope": 1}))),
        Err(SettingsError::UnknownKey("nope".to_string()))
    );

    let invalid_cases = [
        (json!({"headed": "yes"}), Key::Headed),
        (json!({"args": [1]}), Key::Args),
        (json!({"default-timeout": -1}), Key::DefaultTimeout),
        (json!({"allowed-domains": null}), Key::AllowedDomains),
        (json!({"action-policy": null}), Key::ActionPolicy),
        (json!({"confirm-actions": null}), Key::ConfirmActions),
    ];
    for (payload, expected_key) in invalid_cases {
        assert!(
            matches!(
                Patch::from_wire(Some(&payload)),
                Err(SettingsError::Invalid(k, _)) if k == expected_key
            ),
            "{payload}"
        );
    }
}

#[test]
fn without_launch_settings_filters_launch_and_restore_unit() {
    let patch = patch_of(&[
        is(Key::Profile, json!("/p")),
        is(Key::DefaultTimeout, json!(5000)),
    ]);
    let live = patch.without_launch_settings();
    assert!(live.get(Key::Profile).is_none());
    assert!(live.get(Key::DefaultTimeout).is_some());

    let unit = |key: Option<&str>| {
        let mut entries = vec![
            is(Key::RestoreSave, json!("never")),
            is(Key::RestoreCheckUrl, json!("**/x")),
        ];
        if let Some(k) = key {
            entries.push(is(Key::RestoreKey, json!(k)));
        }
        patch_of(&entries)
    };

    // Different restore key or unknown running key drops the restore unit.
    let mismatch = unit(Some("new")).without_launch_settings_for(Some("old"));
    for key in RESTORE_UNIT {
        assert!(mismatch.get(key).is_none(), "{key:?}");
    }
    assert!(unit(Some("new"))
        .without_launch_settings_for(None)
        .get(Key::RestoreSave)
        .is_none());
    assert!(unit(Some("old"))
        .without_launch_settings()
        .get(Key::RestoreSave)
        .is_none());

    // Matching key or omitted key keeps policy and checks but drops the launch-class key.
    for patch in [unit(Some("old")), unit(None)] {
        let live = patch.without_launch_settings_for(Some("old"));
        assert!(live.get(Key::RestoreSave).is_some());
        assert!(live.get(Key::RestoreCheckUrl).is_some());
        assert!(live.get(Key::RestoreKey).is_none());
    }
}
