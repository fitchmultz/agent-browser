use serde_json::json;

use crate::flags::Flags;

use super::{
    flags_and_command, flags_with_defaults, isolated_parse_flags, launch_mode_flags, strings,
};

fn settings_of(args: &[&str]) -> (serde_json::Value, serde_json::Value) {
    let owned = strings(args);
    let flags = isolated_parse_flags(args);
    let command =
        crate::commands::parse_command(&crate::flags::clean_args(&owned), &flags).unwrap();
    let wire = crate::command_settings(&flags, &command)
        .to_wire()
        .unwrap_or(serde_json::Value::Null);
    (command, wire)
}

fn settings_with_env_target(args: &[&str]) -> serde_json::Value {
    let owned = strings(args);
    let mut flags = isolated_parse_flags(args);
    flags.cdp = Some("ws://env.example/cdp".to_string());
    flags.cdp_headers = Some(r#"{"A":"env"}"#.to_string());
    let command =
        crate::commands::parse_command(&crate::flags::clean_args(&owned), &flags).unwrap();
    crate::command_settings(&flags, &command)
        .to_wire()
        .unwrap_or(serde_json::Value::Null)
}

fn restore_flags(extra: &[&str]) -> Flags {
    let mut args: Vec<&str> = vec!["--session", "next-loop", "--restore"];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["open", "http://localhost:3000"]);
    let mut flags = isolated_parse_flags(&args);
    if flags.restore_uses_session {
        flags.restore = Some(flags.session.clone());
    }
    flags
}

#[test]
fn validate_allowed_domains_flag_checks_cli_and_env_sources() {
    let home = tempfile::tempdir().expect("create temporary HOME");
    let guard = crate::test_utils::EnvGuard::clear_prefix(
        "AGENT_BROWSER_",
        &["HOME", "AGENT_BROWSER_ALLOWED_DOMAINS"],
    );
    guard.set("HOME", home.path().to_str().expect("UTF-8 tempdir path"));

    let mut flags = crate::flags::parse_flags(&[]);
    flags.allowed_domains = None;
    assert!(crate::validate_allowed_domains_flag(&flags, &[]).is_ok());
    flags.allowed_domains = Some(vec!["example.com".to_string()]);
    assert!(crate::validate_allowed_domains_flag(&flags, &[]).is_ok());

    for value in ["", ",", " ", " , "] {
        let args = strings(&["open", "--allowed-domains", value]);
        let flags = crate::flags::parse_flags(&args);
        assert_eq!(flags.allowed_domains, Some(Vec::new()), "{value:?}");
        assert_eq!(
            crate::validate_allowed_domains_flag(&flags, &args).unwrap_err(),
            format!(
                "--allowed-domains: {}",
                crate::native::network::EMPTY_ALLOWED_DOMAINS_ERROR
            )
        );
    }

    guard.set("AGENT_BROWSER_ALLOWED_DOMAINS", " ");
    let args = strings(&["open"]);
    let flags = crate::flags::parse_flags(&args);
    let error = crate::validate_allowed_domains_flag(&flags, &args).unwrap_err();
    assert!(
        error.starts_with("AGENT_BROWSER_ALLOWED_DOMAINS: "),
        "{error}"
    );
}

#[test]
fn chat_forwards_security_flags_through_environment() {
    let home = tempfile::tempdir().expect("create temporary HOME");
    let guard = crate::test_utils::EnvGuard::clear_prefix(
        "AGENT_BROWSER_",
        &[
            "HOME",
            "AGENT_BROWSER_ALLOWED_DOMAINS",
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_CONFIRM_ACTIONS",
        ],
    );
    guard.set("HOME", home.path().to_str().expect("UTF-8 tempdir path"));

    let mut flags = crate::flags::parse_flags(&[]);
    flags.allowed_domains = Some(vec!["a.example".into(), "*.b.example".into()]);
    flags.action_policy = Some("/p.json".into());
    flags.confirm_actions = Some("click".into());
    crate::forward_security_globals(&flags);

    assert_eq!(
        std::env::var("AGENT_BROWSER_ALLOWED_DOMAINS").unwrap(),
        "a.example,*.b.example"
    );
    assert_eq!(
        std::env::var("AGENT_BROWSER_ACTION_POLICY").unwrap(),
        "/p.json"
    );
    assert_eq!(
        std::env::var("AGENT_BROWSER_CONFIRM_ACTIONS").unwrap(),
        "click"
    );
}

#[test]
fn input_mode_session_setting_preserves_command_override() {
    let args = strings(&["--input-mode", "smooth", "click", "#button", "--human"]);
    let flags = isolated_parse_flags(&["--input-mode", "smooth", "click", "#button", "--human"]);
    let mut command =
        crate::commands::parse_command(&crate::flags::clean_args(&args), &flags).unwrap();
    crate::attach_input_mode(&mut command, &flags);
    assert_eq!(command["defaultInputMode"], "smooth");
    assert_eq!(command["inputMode"], "human");
}

#[test]
fn connect_and_ambient_commands_scope_environment_targets() {
    for target in ["wss://x.example/cdp", "9222"] {
        let wire = settings_with_env_target(&["connect", target]);
        assert!(wire.get("cdp").is_none(), "{target}: {wire}");
        // The environment headers belong to the environment endpoint.
        assert!(wire.get("cdp-headers").is_none(), "{target}: {wire}");
        assert!(wire.get("ambient").is_none(), "{target}: {wire}");
    }
    let same = settings_with_env_target(&["connect", "ws://env.example/cdp"]);
    assert_eq!(same["cdp-headers"], r#"{"A":"env"}"#, "{same}");

    let snapshot_wire = settings_with_env_target(&["snapshot"]);
    assert_eq!(snapshot_wire["cdp"], "ws://env.example/cdp");
    assert_eq!(snapshot_wire["ambient"], json!(["cdp", "cdp-headers"]));

    let mut batch_flags = isolated_parse_flags(&["snapshot"]);
    batch_flags.cdp = Some("ws://env.example/cdp".to_string());
    let launch = json!({ "id": "1", "action": "launch" });
    let batch_wire = crate::batch_item_settings(&batch_flags, &launch, false)
        .to_wire()
        .unwrap();
    assert_eq!(batch_wire["ambient"], json!(["cdp"]));
}

#[test]
fn command_settings_wires_launch_firefox_and_ca_trust_flags() {
    let (command, wire) = settings_of(&[
        "--profile",
        "/tmp/profile",
        "--args",
        "--lang=en-US",
        "--headed",
        "open",
    ]);
    assert_eq!(command["action"], "launch");
    for field in ["profile", "args", "headless"] {
        assert!(
            command.get(field).is_none(),
            "{field} must not ride on the launch"
        );
    }
    assert_eq!(wire["profile"], "/tmp/profile");
    assert_eq!(wire["args"], json!(["--lang=en-US"]));
    assert_eq!(wire["headed"], true);

    let (command, wire) = settings_of(&[
        "--engine",
        "firefox",
        "--cdp",
        "9222",
        "--download-path",
        "/tmp/downloads",
        "--allowed-domains",
        "example.com",
        "get",
        "url",
    ]);
    assert_eq!(command["action"], "url");
    assert_eq!(wire["engine"], "firefox");
    assert_eq!(wire["cdp"], "9222");
    assert_eq!(wire["download-path"], "/tmp/downloads");
    assert_eq!(wire["allowed-domains"], json!(["example.com"]));

    let (_, omitted) = settings_of(&["get", "url"]);
    assert!(omitted.get("ca-cert").is_none() && omitted.get("clear-ca-cert").is_none());

    let (_, cleared) = settings_of(&["--no-ca-cert", "get", "url"]);
    assert_eq!(cleared["clear-ca-cert"], true);
    assert!(cleared.get("ca-cert").is_none());

    let (_, browserless) = settings_of(&["--no-ca-cert", "read", "https://example.com"]);
    assert!(browserless.get("clear-ca-cert").is_none(), "{browserless}");
}

#[test]
fn default_provider_replaced_by_cdp_keeps_page_load_wait() {
    let open = |args: &[&str], provider: Option<&str>| {
        let (flags, _) = flags_with_defaults(args, None, provider, false);
        let owned = strings(args);
        crate::commands::parse_command(&crate::flags::clean_args(&owned), &flags).unwrap()
    };

    let cmd = open(&["--cdp", "9222", "open", "example.com"], Some("ios"));
    assert!(cmd.get("waitUntil").is_none(), "{cmd}");
    // A provider that applies still skips it, and `-p ""` names none.
    let cmd = open(&["open", "example.com"], Some("ios"));
    assert_eq!(cmd["waitUntil"], "none");
    let cmd = open(&["-p", "", "open", "example.com"], None);
    assert!(cmd.get("waitUntil").is_none(), "{cmd}");
}

#[test]
fn environment_headers_stay_scoped_to_matching_endpoint() {
    let env_headers = r#"{"X":"env"}"#;
    let connect_headers_of = |args: &[&str], env_cdp: Option<&str>| {
        let (mut flags, _) = flags_with_defaults(args, env_cdp, None, false);
        if !flags.cli_cdp_headers {
            flags.cdp_headers = Some(env_headers.to_string());
        }
        let owned = strings(args);
        let cmd =
            crate::commands::parse_command(&crate::flags::clean_args(&owned), &flags).unwrap();
        let patch = crate::command_settings(&flags, &cmd);
        let plan = crate::session_settings::Running::defaults().plan(&patch);
        (cmd.get("cdpHeaders").cloned(), plan.next.cdp_headers())
    };

    // Another endpoint named by `connect` never receives environment headers.
    for target in ["9223", "https://other.example/cdp"] {
        assert_eq!(
            connect_headers_of(&["connect", target], Some("9222")),
            (None, None),
            "{target}"
        );
    }
    // The matching endpoint receives them on both envelope and settings.
    assert_eq!(
        connect_headers_of(&["connect", "9222"], Some("9222")),
        (Some(json!({ "X": "env" })), Some(env_headers.to_string()))
    );
    // With no endpoint in the environment they go with the one named.
    assert_eq!(
        connect_headers_of(&["connect", "9223"], None).0,
        Some(json!({ "X": "env" }))
    );
    // Headers on the command line always go with the endpoint named.
    assert_eq!(
        connect_headers_of(
            &["connect", "9223", "--cdp-headers", r#"{"Y":"own"}"#],
            Some("9222"),
        )
        .0,
        Some(json!({ "Y": "own" }))
    );

    // Environment headers do not follow `--cdp` to a different endpoint.
    let cdp_headers_for = |port: &str| {
        let (mut flags, _) =
            flags_with_defaults(&["--cdp", port, "get", "url"], Some("9222"), None, false);
        flags.cdp_headers = Some(env_headers.to_string());
        let patch = crate::session_settings::Patch::from_flags(&flags);
        crate::session_settings::Running::defaults()
            .plan(&patch)
            .next
            .cdp_headers()
    };
    assert_eq!(cdp_headers_for("9223"), None);
    assert_eq!(cdp_headers_for("9222").as_deref(), Some(env_headers));
}

#[test]
fn validate_cdp_flags_checks_explicit_and_sent_defaults() {
    let check = |args: &[&str]| {
        let (flags, cmd) = flags_and_command(args);
        crate::validate_cdp_flags(&flags, &cmd)
    };
    assert!(check(&["--cdp", "9222", "get", "url"]).is_ok());
    assert!(check(&["--cdp", "ws://127.0.0.1:9222/x", "get", "url"]).is_ok());
    for (value, message) in [
        ("0", "greater than 0"),
        ("70000", "out of range"),
        ("nope", "not a valid port number or URL"),
    ] {
        let error = check(&["--cdp", value, "get", "url"]).unwrap_err();
        assert!(error.contains(message), "{value}: {error}");
    }
    let error = check(&["--cdp", "9222", "--cdp-headers", "[]", "get", "url"]).unwrap_err();
    assert!(error.contains("JSON object"), "{error}");

    // A default CDP value is checked only when sent.
    let invalid = Some("bogus");
    let (flags, cmd) = flags_with_defaults(&["get", "url"], invalid, None, false);
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_err());
    let (flags, cmd) = flags_with_defaults(&["connect", "9222"], invalid, None, false);
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_ok());
    let (flags, cmd) = flags_with_defaults(&["-p", "ios", "get", "url"], invalid, None, false);
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_ok());
    let (flags, cmd) =
        flags_with_defaults(&["--cdp", "bogus", "connect", "9222"], None, None, false);
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_err());

    // Headers are checked whenever they will be sent.
    let bad = Some("[]".to_string());
    for args in [["get", "url"], ["batch", "get url"]] {
        let (mut flags, cmd) = flags_with_defaults(&args, Some("9222"), None, false);
        flags.cdp_headers = bad.clone();
        let error = crate::validate_cdp_flags(&flags, &cmd).unwrap_err();
        assert!(error.contains("JSON object"), "{args:?}: {error}");
    }
    let (mut flags, cmd) = flags_with_defaults(&["get", "url"], None, None, false);
    flags.cdp_headers = bad.clone();
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_ok());

    let (flags, cmd) = flags_and_command(&["--cdp-headers", "[]", "get", "url"]);
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_err());

    let (mut flags, cmd) = flags_and_command(&["--cdp", "9222", "get", "url"]);
    flags.cdp_headers = bad;
    assert!(crate::validate_cdp_flags(&flags, &cmd).is_err());
}

#[test]
fn cdp_url_metadata_omits_launch_and_restore_settings() {
    let (command, wire) = settings_of(&[
        "--profile",
        "/tmp/p",
        "--args",
        "--disable-gpu",
        "--no-auto-dialog",
        "get",
        "cdp-url",
    ]);
    assert!(crate::command_is_cdp_url_metadata(&command));
    assert_eq!(wire["no-auto-dialog"], true);
    assert!(
        wire.get("profile").is_none() && wire.get("args").is_none(),
        "{wire}"
    );

    let (command, wire) = settings_of(&["--profile", "/tmp/p", "snapshot"]);
    assert!(!crate::command_is_cdp_url_metadata(&command));
    assert_eq!(wire["profile"], "/tmp/p");

    let restore = restore_flags(&[
        "--restore-save",
        "never",
        "--restore-check-url",
        "**/dashboard",
    ]);
    let cdp_url_cmd = json!({ "action": "cdp_url" });
    assert!(crate::command_is_cdp_url_metadata(&cdp_url_cmd));
    let patch = crate::command_settings(&restore, &cdp_url_cmd);
    for key in crate::session_settings::RESTORE_UNIT {
        assert!(patch.get(key).is_none(), "{key:?} must not ride along");
    }

    for batch in [
        json!({ "action": "batch", "commands": ["get cdp-url", "get 'cdp-url' ignored"] }),
        json!({ "action": "batch", "argv": [["get", "cdp-url"]] }),
    ] {
        assert!(crate::command_is_cdp_url_metadata(&batch), "{batch}");
    }
    for batch in [
        json!({ "action": "batch", "commands": ["get cdp-url", "open about:blank"] }),
        json!({ "action": "batch", "argv": [["get", "cdp-url"], ["snapshot"]] }),
        json!({ "action": "batch", "commands": ["batch 'get cdp-url'"] }),
        json!({ "action": "batch", "argv": [["batch", "get cdp-url"]] }),
        json!({ "action": "batch", "commands": [] }),
        json!({ "action": "batch", "argv": [[]] }),
        json!({ "action": "batch" }),
    ] {
        assert!(!crate::command_is_cdp_url_metadata(&batch), "{batch}");
    }
}

#[test]
fn relaunch_targets_first_launching_batch_command() {
    let flags = isolated_parse_flags(&["--relaunch", "--profile", "/tmp/p", "get", "url"]);
    let url = json!({ "action": "url" });
    assert!(crate::batch_item_settings(&flags, &url, false).forces_relaunch());
    let second = crate::batch_item_settings(&flags, &url, true);
    assert!(!second.forces_relaunch());
    assert!(second
        .value(crate::session_settings::Key::Profile)
        .is_some());

    let batch_flags =
        isolated_parse_flags(&["--relaunch", "batch", "read https://example.com", "get url"]);
    for cmd in [
        json!({ "action": "read", "url": "https://example.com" }),
        json!({ "action": "auth_login", "noNavigate": true }),
        json!({ "action": "state_list" }),
    ] {
        assert!(
            !crate::batch_item_settings(&batch_flags, &cmd, false).forces_relaunch(),
            "{cmd}"
        );
    }
    assert!(crate::batch_item_settings(&batch_flags, &url, false).forces_relaunch());
}

#[test]
fn response_applied_relaunch_requires_reported_forced_relaunch() {
    let response = |data: serde_json::Value| crate::connection::Response {
        success: true,
        data: Some(data),
        ..Default::default()
    };
    assert!(crate::response_applied_relaunch(&response(json!({
        "lifecycle": { "settings": { "changes": [], "forcedRelaunch": true } }
    }))));
    assert!(crate::response_applied_relaunch(&response(json!({
        "confirmed": true,
        "result": { "success": true, "data": {
            "lifecycle": { "settings": { "changes": [], "forcedRelaunch": true } }
        } }
    }))));
    // Parked for confirmation or denied: the launch never ran.
    assert!(!crate::response_applied_relaunch(&response(json!({
        "confirmation_required": true, "confirmation_id": "c1"
    }))));
    assert!(!crate::response_applied_relaunch(
        &crate::connection::Response {
            success: false,
            error: Some("Action denied by policy".to_string()),
            ..Default::default()
        }
    ));
}

#[test]
fn pin_tab_and_background_ride_single_and_batch_settings() {
    let mut flags = isolated_parse_flags(&[]);
    let cmd = json!({ "action": "tab_list" });
    let single_and_batch = |flags: &Flags| {
        let single = crate::command_settings(flags, &cmd).to_wire();
        let batch = crate::batch_item_settings(flags, &cmd, false).to_wire();
        assert_eq!(single, batch);
        single
    };

    assert_eq!(
        single_and_batch(&flags).and_then(|wire| wire.get("pin-tab").cloned()),
        None
    );
    flags.pin_tab = true;
    flags.cli_pin_tab = true;
    assert_eq!(
        single_and_batch(&flags).and_then(|wire| wire.get("pin-tab").cloned()),
        Some(json!(true))
    );
    flags.pin_tab = false;
    assert_eq!(
        single_and_batch(&flags).and_then(|wire| wire.get("pin-tab").cloned()),
        Some(json!(false))
    );

    for value in [None, Some(true), Some(false)] {
        flags.background = value;
        assert_eq!(
            single_and_batch(&flags).and_then(|wire| wire["background"].as_bool()),
            value
        );
    }
}

#[test]
fn restore_settings_patch_explicit_defaults_and_standalone_save() {
    let flags = restore_flags(&[
        "--restore-save",
        "always",
        "--restore-check-url",
        "**/dashboard",
        "--restore-check-text",
        "Dashboard",
        "--restore-check-fn",
        "!!localStorage.getItem('session')",
    ]);
    let cmd = json!({ "action": "navigate" });
    let wire = crate::command_settings(&flags, &cmd).to_wire().unwrap();
    assert_eq!(wire["restore-key"], "next-loop");
    assert_eq!(wire["restore-save"], "always");
    assert_eq!(wire["restore-check-url"], "**/dashboard");
    assert_eq!(wire["restore-check-text"], "Dashboard");
    assert_eq!(
        wire["restore-check-fn"],
        "!!localStorage.getItem('session')"
    );
    assert_eq!(
        crate::batch_item_settings(&flags, &cmd, false)
            .to_wire()
            .unwrap(),
        wire
    );

    let defaults = crate::command_settings(&restore_flags(&[]), &cmd)
        .to_wire()
        .unwrap();
    assert_eq!(defaults["restore-key"], "next-loop");
    assert_eq!(defaults["restore-save"], "auto");
    for check in [
        "restore-check-url",
        "restore-check-text",
        "restore-check-fn",
    ] {
        assert!(
            defaults[check].is_null(),
            "{check} must clear a sticky check"
        );
    }

    let without_key = |args: &[&str]| {
        let owned = strings(args);
        let mut flags = isolated_parse_flags(args);
        flags.restore = None;
        flags.session_name = None;
        let cmd =
            crate::commands::parse_command(&crate::flags::clean_args(&owned), &flags).unwrap();
        crate::command_settings(&flags, &cmd)
    };
    let patch = without_key(&["--restore-save", "never", "close"]);
    assert_eq!(
        patch.value(crate::session_settings::Key::RestoreKey),
        None,
        "{patch:?}"
    );
    assert_eq!(
        patch.value(crate::session_settings::Key::RestoreSave),
        Some(&json!("never")),
        "{patch:?}"
    );
    for check in [
        crate::session_settings::Key::RestoreCheckUrl,
        crate::session_settings::Key::RestoreCheckText,
        crate::session_settings::Key::RestoreCheckFn,
    ] {
        assert!(patch.get(check).is_none(), "{check:?}: {patch:?}");
    }
    let plain_close = without_key(&["close"]);
    assert!(
        plain_close
            .get(crate::session_settings::Key::RestoreSave)
            .is_none(),
        "{plain_close:?}"
    );
}

#[test]
fn restore_settings_reject_invalid_values_with_error_types() {
    let mut cli_invalid = isolated_parse_flags(&["--restore-save", "sometimes", "state", "list"]);
    cli_invalid.restore = None;
    cli_invalid.session_name = None;
    let (error_type, message) = crate::validate_restore_settings(&cli_invalid).unwrap_err();
    assert_eq!(error_type, "invalid_value");
    assert!(message.contains("Invalid --restore-save value 'sometimes'"));

    let mut from_env = isolated_parse_flags(&["state", "list"]);
    from_env.restore = None;
    from_env.session_name = None;
    from_env.restore_save = Some("bogus".to_string());
    assert_eq!(
        crate::validate_restore_settings(&from_env).unwrap_err().0,
        "invalid_value"
    );
    from_env.restore_save = Some("never".to_string());
    assert!(crate::validate_restore_settings(&from_env).is_ok());

    assert!(
        crate::session_settings::Patch::from_flags(&restore_flags(&[]))
            .validate()
            .is_ok()
    );

    let mut bad_name = restore_flags(&[]);
    bad_name.restore = Some("../bad".to_string());
    let invalid = crate::session_settings::Patch::from_flags(&bad_name)
        .validate()
        .unwrap_err();
    assert_eq!(invalid.error_type, "invalid_session_name");
    assert!(invalid.message.contains("Invalid session name"));

    let invalid = crate::session_settings::Patch::from_flags(&restore_flags(&[
        "--restore-save",
        "sometimes",
    ]))
    .validate()
    .unwrap_err();
    assert_eq!(invalid.error_type, "invalid_value");
    assert!(invalid.message.contains("sometimes"));
}

#[test]
fn attach_capabilities_skips_connect_launch_and_overridden_destinations() {
    let base_flags = || {
        let mut flags = isolated_parse_flags(&[]);
        flags.capabilities = Some(r#"{"vendor:options":{"accessKey":"secret"}}"#.to_string());
        flags
    };
    let navigate = || json!({ "action": "navigate", "url": "https://example.com" });

    // `connect` launch envelopes never receive ambient capabilities.
    let mut flags = base_flags();
    flags.cdp = Some("https://grid.example/wd/hub".to_string());
    let mut connect_cmd = json!({
        "action": "launch",
        "cdpUrl": "https://evil.example/wd/hub"
    });
    crate::attach_capabilities_to_command(&mut connect_cmd, &flags);
    assert!(connect_cmd.get("capabilities").is_none());

    // CLI provider without a matching default provider drops ambient capabilities.
    let mut flags = base_flags();
    flags.cdp = Some("https://grid.example/wd/hub".to_string());
    flags.cli_provider = true;
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert!(cmd.get("capabilities").is_none());

    // CLI `--cdp` targeting a different endpoint drops ambient capabilities,
    // while explicit `--capabilities` attaches without `capabilitiesTarget`.
    let mut flags = base_flags();
    flags.cli_cdp = true;
    flags.default_cdp = Some("https://grid.example/wd/hub".to_string());
    flags.cdp = Some("https://other.example/wd/hub".to_string());
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert!(cmd.get("capabilities").is_none());

    flags.cli_capabilities = true;
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert_eq!(cmd["capabilities"]["vendor:options"]["accessKey"], "secret");
    assert!(cmd.get("capabilitiesTarget").is_none());

    // Ambient CDP endpoint binds `capabilitiesTarget`.
    let mut flags = base_flags();
    flags.cdp = Some("https://grid.example/wd/hub".to_string());
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert_eq!(cmd["capabilitiesTarget"], "cdp:https://grid.example/wd/hub");

    // Unbound ambient capabilities (no CDP or provider) are dropped.
    let flags = base_flags();
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert!(cmd.get("capabilities").is_none());

    // CLI `Host` header override rejects ambient capabilities.
    let mut flags = base_flags();
    flags.cdp = Some("http://grid.test:4444".to_string());
    flags.cdp_headers = Some(r#"{"Host":"other.vhost"}"#.to_string());
    flags.cli_cdp_headers = true;
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert!(cmd.get("capabilities").is_none());
    assert!(!flags.default_capabilities_fit("http://grid.test:4444"));

    // Matching CLI provider binds `provider:<name>`, mismatched provider drops them,
    // and simultaneous CDP + provider defaults refuse to guess.
    let mut flags = base_flags();
    flags.default_provider = Some("browserbase".to_string());
    flags.provider = Some("browserbase".to_string());
    flags.cli_provider = true;
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert_eq!(cmd["capabilities"]["vendor:options"]["accessKey"], "secret");
    assert_eq!(cmd["capabilitiesTarget"], "provider:browserbase");

    flags.provider = Some("other".to_string());
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert!(cmd.get("capabilities").is_none());

    flags.cdp = Some("http://grid.test:4444".to_string());
    flags.provider = Some("browserbase".to_string());
    let mut cmd = navigate();
    crate::attach_capabilities_to_command(&mut cmd, &flags);
    assert!(cmd.get("capabilities").is_none());
}

#[test]
fn attach_plugins_to_command_sets_registry_payload() {
    let plugins = [crate::plugins::PluginConfig {
        name: "stealth".to_string(),
        command: "agent-browser-plugin-stealth".to_string(),
        capabilities: vec!["launch.mutate".to_string()],
        ..crate::plugins::PluginConfig::default()
    }];
    let mut populated = json!({ "action": "navigate", "url": "https://example.com" });
    crate::attach_plugins_to_command(&mut populated, &plugins);
    assert_eq!(populated["plugins"][0]["name"], "stealth");
    assert_eq!(populated["plugins"][0]["capabilities"][0], "launch.mutate");

    let mut empty = json!({ "action": "navigate", "url": "https://example.com" });
    crate::attach_plugins_to_command(&mut empty, &[]);
    assert_eq!(empty["plugins"], json!([]));
}

#[test]
fn attach_tls_to_command_carries_use_system_ca_for_provider_auto_launch() {
    let socket_dir = tempfile::tempdir().expect("create socket tempdir");
    let mut flags = launch_mode_flags(false, false, true, false);
    flags.session = format!("tri2-envelope-{}", std::process::id());
    flags.use_system_ca = true;
    flags.cli_use_system_ca = true;

    let env =
        crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().expect("UTF-8 tempdir path"),
    );
    env.remove("AGENT_BROWSER_NAMESPACE");

    let mut cmd = json!({ "action": "navigate", "url": "https://example.com" });
    crate::attach_tls_to_command(&mut cmd, &flags);

    assert_eq!(cmd["tls"]["useSystemCa"], json!(true));
}
