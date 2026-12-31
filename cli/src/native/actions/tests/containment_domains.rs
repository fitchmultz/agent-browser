use super::super::*;
use super::support::{attached_firefox_state, isolated_state, patch_with, set_to, version_server};
use crate::test_utils::EnvGuard;

#[test]
fn test_separator_only_allowed_domains_env_stops_the_daemon_start() {
    for raw in [" , ", "", "  "] {
        let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
        guard.set("AGENT_BROWSER_ALLOWED_DOMAINS", raw);
        let err = network::check_allowed_domains_env().unwrap_err();
        assert!(
            err.contains(network::EMPTY_ALLOWED_DOMAINS_ERROR),
            "{raw:?}"
        );
    }
    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    assert!(network::check_allowed_domains_env().is_ok());
    guard.set("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com");
    assert!(network::check_allowed_domains_env().is_ok());
}

#[tokio::test]
async fn test_an_empty_filter_denies_read_and_counts_as_contained() {
    let (_env, mut state) = isolated_state();
    *state.domain_filter.write().await = Some(DomainFilter::new(""));
    let err = handle_read(
        &json!({"action":"read","url":"http://127.0.0.1:1/"}),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("not in the allowed domains list") || err.contains("empty"),
        "{err}"
    );
    assert!(should_defer_url_until_network_controls(
        state.domain_filter.read().await.as_ref(),
        false,
        Some("http://example.com/")
    )
    .is_err());
}

#[test]
fn test_effective_ca_cert_transitions_distinguish_omission_and_clear() {
    let mut state = DaemonState::new();
    state.effective_ca_cert = Some(EffectiveCaCert {
        path: "/tmp/first.pem".to_string(),
        bundle: crate::ca_bundle::test_bundle(b"first"),
    });

    let omitted = resolve_effective_ca_cert(&json!({}), &state)
        .unwrap()
        .expect("omission should retain the effective CA");
    assert_eq!(omitted.path, "/tmp/first.pem");

    let cleared = resolve_effective_ca_cert(&json!({ "clearCaCert": true }), &state).unwrap();
    assert!(cleared.is_none());
}

#[test]
fn test_provider_compatibility_uses_resolved_ca_cert_transition() {
    let mut state = DaemonState::new();
    state.effective_ca_cert = Some(EffectiveCaCert {
        path: "/tmp/first.pem".to_string(),
        bundle: crate::ca_bundle::test_bundle(b"first"),
    });

    let retained = resolve_effective_ca_cert(&json!({}), &state).unwrap();
    let mut retained_options = LaunchOptions::default();
    apply_effective_ca_cert(&mut retained_options, &retained);
    let error = validate_ca_cert_launch_mode(&retained_options, Some("chrome"), true).unwrap_err();
    assert!(error.contains("CA trust is active for this session"));
    assert!(error.contains("--no-ca-cert"));

    let cleared = resolve_effective_ca_cert(&json!({ "clearCaCert": true }), &state).unwrap();
    let mut cleared_options = LaunchOptions::default();
    apply_effective_ca_cert(&mut cleared_options, &cleared);
    assert!(validate_ca_cert_launch_mode(&cleared_options, Some("chrome"), true).is_ok());
}

#[test]
fn test_relaunch_keeps_cdp_headers_only_for_their_endpoint() {
    let mut state = DaemonState::new();
    state.cdp_headers = Some((
        "wss://example.com/cdp".to_string(),
        vec![("Authorization".to_string(), "Bearer a".to_string())],
    ));

    let mut same = json!({ "action": "launch", "cdpUrl": "wss://example.com/cdp" });
    attach_saved_cdp_headers(&mut same, &state);
    assert_eq!(same["cdpHeaders"]["Authorization"], "Bearer a");

    let mut other = json!({ "action": "launch", "cdpUrl": "wss://other.example/cdp" });
    attach_saved_cdp_headers(&mut other, &state);
    assert!(other.get("cdpHeaders").is_none());
}

#[test]
fn test_effective_ca_cert_rejects_set_and_clear_together() {
    let state = DaemonState::new();
    let error = resolve_effective_ca_cert(
        &json!({
            "caCert": "/tmp/proxy-ca.pem",
            "clearCaCert": true
        }),
        &state,
    )
    .unwrap_err();

    assert!(error.contains("Cannot use --ca-cert with --no-ca-cert"));
}

#[test]
fn test_daemon_rejects_ca_cert_outside_local_chrome() {
    let ca = LaunchOptions {
        ca_cert: Some("/tmp/proxy-ca.pem".to_string()),
        ..Default::default()
    };
    assert!(validate_ca_cert_launch_mode(&ca, Some("chrome"), true).is_err());
    assert!(validate_ca_cert_launch_mode(&ca, Some("lightpanda"), false).is_err());

    let ignored = LaunchOptions {
        ca_cert: Some("/tmp/proxy-ca.pem".to_string()),
        ignore_https_errors: true,
        ..Default::default()
    };
    assert!(validate_ca_cert_launch_mode(&ignored, Some("chrome"), false).is_err());

    let profile = LaunchOptions {
        ca_cert: Some("/tmp/proxy-ca.pem".to_string()),
        profile: Some("/tmp/profile".to_string()),
        ..Default::default()
    };
    assert!(validate_ca_cert_launch_mode(&profile, Some("chrome"), false).is_err());
}

#[test]
fn test_allowed_domains_from_launch_command_accepts_cli_array_and_legacy_string() {
    let expected = Ok(Some(vec![
        "example.com".to_string(),
        "*.example.org".to_string(),
    ]));
    assert_eq!(
        allowed_domains_from_launch_command(&json!({
            "allowedDomains": ["Example.COM", " *.example.org "]
        })),
        expected
    );
    assert_eq!(
        allowed_domains_from_launch_command(&json!({
            "allowedDomains": "Example.COM, *.example.org"
        })),
        expected
    );
    assert_eq!(
        allowed_domains_from_launch_command(&json!({ "action": "launch" })),
        Ok(None)
    );
}

#[test]
fn test_network_controls_required_only_when_filter_or_proxy_auth_active() {
    let filter = DomainFilter::new("example.com");
    assert!(!network_controls_required(None, false));
    assert!(network_controls_required(Some(&filter), false));
    assert!(network_controls_required(None, true));
}

#[test]
fn test_network_control_session_ids_include_all_attached_pages() {
    let pages = vec![
        crate::native::browser::PageInfo {
            tab_id: 1,
            label: None,
            target_id: "target-1".to_string(),
            session_id: "session-1".to_string(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        },
        crate::native::browser::PageInfo {
            tab_id: 2,
            label: None,
            target_id: "target-2".to_string(),
            session_id: "session-2".to_string(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        },
        crate::native::browser::PageInfo {
            tab_id: 3,
            label: None,
            target_id: "target-3".to_string(),
            session_id: "session-1".to_string(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        },
    ];

    assert_eq!(
        network_control_session_ids_from_pages(&pages, None).unwrap(),
        vec!["session-1".to_string(), "session-2".to_string()]
    );
}

#[test]
fn test_network_control_session_ids_preserve_direct_page_session() {
    let pages = vec![crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "provider-page".to_string(),
        session_id: String::new(),
        url: String::new(),
        title: String::new(),
        target_type: "page".to_string(),
    }];

    assert_eq!(
        network_control_session_ids_from_pages(&pages, None).unwrap(),
        vec![String::new()]
    );
}

/// A page another session pinned has no CDP session here, so it must not
/// appear in the install list nor in the `save_state` target scope.
#[tokio::test]
async fn network_control_session_ids_and_state_scope_exclude_observed_pages() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _ws = tokio_tungstenite::accept_async(stream).await;
            std::future::pending::<()>().await;
        }
    });
    let ws_url = format!("ws://{addr}/devtools/browser/test");
    let client = CdpClient::connect(&ws_url).await.unwrap();
    let mut mgr = BrowserManager::for_test(client, ws_url);
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "T-OWN".to_string(),
        session_id: "S-OWN".to_string(),
        url: "https://mine.test/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    mgr.register_observed_page(
        "T-PINNED",
        "https://peer.test/".to_string(),
        String::new(),
        "page".to_string(),
    );

    assert_eq!(
        network_control_session_ids(&mgr).unwrap(),
        vec!["S-OWN".to_string()]
    );
    assert_eq!(
        mgr.tracked_target_ids(),
        HashSet::from(["T-OWN".to_string()])
    );
    server.abort();
}

#[tokio::test]
async fn test_allowed_domains_reject_providers_without_webrtc_containment() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");

    for provider in ["ios", "safari", "ladybird"] {
        let mut state = DaemonState::new();
        let error = handle_launch(
            &json!({
                "action": "launch",
                "provider": provider,
                "allowedDomains": ["example.com"]
            }),
            &mut state,
        )
        .await
        .unwrap_err();
        assert!(error.contains("WebRTC containment"), "got: {}", error);
        assert!(error.to_lowercase().contains(provider), "got: {}", error);
        assert!(
            state.domain_filter.read().await.is_none(),
            "rejected provider launch should not commit allowedDomains"
        );
    }
}

#[tokio::test]
async fn test_allowed_domains_reject_preexisting_external_cdp_sessions() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");

    let cases = [
        json!({
            "action": "launch",
            "cdpUrl": "ws://127.0.0.1:9222/devtools/browser/test",
            "allowedDomains": ["example.com"]
        }),
        json!({
            "action": "launch",
            "cdpPort": 9222,
            "allowedDomains": ["example.com"]
        }),
        json!({
            "action": "launch",
            "autoConnect": true,
            "allowedDomains": ["example.com"]
        }),
    ];

    for cmd in cases {
        let mut state = DaemonState::new();
        let error = handle_launch(&cmd, &mut state).await.unwrap_err();
        assert!(
            error.contains("existing page scripts"),
            "unexpected error: {}",
            error
        );
        assert!(
            state.domain_filter.read().await.is_none(),
            "rejected external launch should not commit allowedDomains"
        );
    }
}

#[test]
fn test_resolve_launch_target_inherits_attach_and_strips_local_fields() {
    let attached = AttachedTarget::CdpPort(9222);
    let own_target = json!({ "action": "launch", "cdpPort": 9333 });
    assert_eq!(resolve_launch_target(&own_target, Some(&attached)), None);

    let cmd = json!({
        "action": "launch",
        "executablePath": "/usr/bin/chromium",
        "args": ["--no-sandbox"],
        "headless": false,
        "allowedDomains": ["example.com"]
    });
    assert_eq!(resolve_launch_target(&cmd, None), None);
    assert_eq!(
        resolve_launch_target(&cmd, Some(&attached)),
        Some(json!({ "action": "launch", "cdpPort": 9222, "allowedDomains": ["example.com"] }))
    );
    let attached = AttachedTarget::BiDi("ws://127.0.0.1:9333/session".to_string());
    assert_eq!(
        resolve_launch_target(&cmd, Some(&attached)),
        Some(json!({
            "action": "launch",
            "cdpUrl": "ws://127.0.0.1:9333/session",
            "allowedDomains": ["example.com"]
        }))
    );
}

#[tokio::test]
async fn test_inherited_cdp_attach_refuses_allowed_domains() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    let mut state = DaemonState::new();
    state.attached_target = Some(AttachedTarget::CdpPort(9222));

    let error = handle_launch(
        &json!({ "action": "launch", "allowedDomains": ["example.com"] }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("not supported with --cdp"), "got: {}", error);
    assert!(state.domain_filter.read().await.is_none());
    assert_eq!(state.attached_target, Some(AttachedTarget::CdpPort(9222)));
}

/// #2988: `--auto-connect` with a session restore key or saved state is
/// preflighted in `prepare_transition`, before an active browser is closed
/// for relaunch.
#[tokio::test]
async fn test_auto_connect_preflight_refuses_saved_state_before_closing_browser() {
    {
        let (_env, mut state) = isolated_state();
        state.session_name = Some("invite".to_string());
        let cmd = json!({
            "id": "1",
            "action": "navigate",
            "url": "about:blank",
            "autoConnect": true
        });
        let patch = launch_envelope_patch(&cmd, None).unwrap();
        let Err(error) = prepare_transition(&state, &patch, &cmd).await else {
            panic!("expected --auto-connect with restore key to fail preflight");
        };
        assert!(error.contains("--auto-connect"), "got: {}", error);
        assert!(error.contains("restore key"), "got: {}", error);
    }

    {
        let (_env, state) = isolated_state();
        let cmd = json!({
            "id": "2",
            "action": "navigate",
            "url": "about:blank",
            "autoConnect": true,
            "storageState": "/tmp/agent-browser-state.json"
        });
        let patch = launch_envelope_patch(&cmd, None).unwrap();
        let Err(error) = prepare_transition(&state, &patch, &cmd).await else {
            panic!("expected --auto-connect with --state to fail preflight");
        };
        assert!(error.contains("--auto-connect"), "got: {}", error);
        assert!(error.contains("--state"), "got: {}", error);
    }
}

/// #2988: `--state` is refused on an attach too, instead of being dropped
/// silently, so the command does not run.
#[tokio::test]
async fn test_attached_launch_refuses_a_state_file() {
    for (cmd, expected) in [
        (
            json!({
                "id": "1",
                "action": "launch",
                "autoConnect": true,
                "storageState": "/tmp/agent-browser-state.json"
            }),
            "--auto-connect",
        ),
        (
            json!({
                "id": "1",
                "action": "launch",
                "cdpUrl": "ws://127.0.0.1:1/devtools/browser/fake",
                "storageState": "/tmp/agent-browser-state.json"
            }),
            "--cdp",
        ),
    ] {
        let (_env, mut state) = isolated_state();
        let resp = execute_command(&cmd, &mut state).await;

        assert_eq!(resp["success"], false, "{resp}");
        let error = resp["error"].as_str().unwrap_or("");
        assert!(error.contains(expected), "{expected} {resp}");
        assert!(error.contains("--state"), "{expected} {resp}");
        assert!(error.contains("replaces its login"), "{expected} {resp}");
        assert!(
            state.browser.is_none(),
            "{expected} a refused attach must not connect to the attached browser"
        );
    }
}

/// A browser agent-browser launched keeps both the restore key and the
/// state file, which is what the refusal above must not change.
#[test]
fn test_a_launched_browser_still_loads_saved_state() {
    assert!(
        ensure_allowed_domains_supported_for_launch(AllowedDomainsLaunchSupport {
            contained: false,
            cdp_url: None,
            cdp_port: None,
            auto_connect: false,
            profile: None,
            provider_name: None,
            args: &[],
            restore_key: Some("invite"),
            storage_state: Some("/tmp/agent-browser-state.json"),
        })
        .is_ok()
    );
}

/// #2988: `state load` must not replay a file over the login of a browser
/// the session attached to.
#[tokio::test]
async fn test_state_load_refuses_an_attached_browser() {
    let (url, calls) = version_server().await;
    let (_env, mut state) = isolated_state();
    let client = crate::native::cdp::client::CdpClient::connect(&url)
        .await
        .unwrap();
    state.browser = Some(super::super::BrowserManager::for_test(client, url.clone()));

    let error = handle_state_load(
        &json!({ "action": "state_load", "path": "/tmp/invite-state.json" }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(
        error.contains("state load is not supported"),
        "got: {}",
        error
    );
    assert!(error.contains("replaces its login"), "got: {}", error);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a refused state load must not touch the attached browser"
    );
}

/// #2988: an attached BiDi browser must refuse `state load` too, because
/// Firefox dispatch reaches `bidi::storage::state_load` and never this
/// handler's own entry point.
#[tokio::test]
async fn test_state_load_refuses_an_attached_bidi_browser() {
    let (_env, mut state, calls) = attached_firefox_state().await;
    assert!(state.bidi.as_ref().unwrap().is_attached());

    let error = bidi::storage::state_load(
        &json!({ "action": "state_load", "path": "/tmp/invite-state.json" }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert_eq!(error, STATE_LOAD_ATTACHED_ERROR);
    assert!(
        calls.lock().unwrap().is_empty(),
        "a refused state load must not reach the attached browser"
    );
}

/// A Firefox that agent-browser launched keeps `state load`.
#[tokio::test]
async fn test_state_load_accepts_a_launched_bidi_browser() {
    let (_env, mut state, _calls) = attached_firefox_state().await;
    state.bidi.as_mut().unwrap().mark_owned();

    assert_eq!(ensure_state_load_target_is_owned(&state), Ok(()));
}

#[tokio::test]
async fn test_state_replay_rejects_active_domain_filter() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");

    let mut state = DaemonState::new();
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }

    let error = ensure_state_replay_supported_by_active_domain_filter(&state, "state load")
        .await
        .unwrap_err();

    assert!(error.contains("state load"), "got: {}", error);
    assert!(error.contains("replays saved origins"), "got: {}", error);

    let firefox_error = bidi::storage::state_load(&json!({"path":"unused"}), &mut state)
        .await
        .unwrap_err();
    assert!(
        firefox_error.contains("state load"),
        "got: {}",
        firefox_error
    );
}

#[test]
fn test_allowed_domains_disallowed_chrome_arg_detects_startup_args() {
    let cases = [
        (
            vec!["--user-data-dir=/tmp/profile".to_string()],
            "--user-data-dir",
        ),
        (
            vec!["/profile-directory=Default".to_string()],
            "--profile-directory",
        ),
        (
            vec!["-restore-last-session".to_string()],
            "--restore-last-session",
        ),
        (vec!["--app=https://example.com".to_string()], "--app"),
        (vec!["https://example.com".to_string()], "a startup URL"),
        (vec!["HTTPS://example.com".to_string()], "a startup URL"),
        (vec!["FILE:///tmp/page.html".to_string()], "a startup URL"),
        (vec!["example.com".to_string()], "a startup URL or path"),
        (vec!["/tmp/page.html".to_string()], "a startup URL or path"),
        (
            vec!["C:\\tmp\\page.html".to_string()],
            "a startup URL or path",
        ),
    ];

    for (args, expected) in cases {
        assert_eq!(allowed_domains_disallowed_chrome_arg(&args), Some(expected));
    }

    assert_eq!(
        allowed_domains_disallowed_chrome_arg(&["--window-size=1280,720".to_string()]),
        None
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_allowed_domains_reject_plugin_profile_args() {
    use std::os::unix::fs::PermissionsExt;

    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = dir.path().join("mock-launch-mutator");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
cat >/dev/null
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"launch":{"args":["--user-data-dir=/tmp/plugin-profile"]}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();

    let mut state = DaemonState::new();
    let error = handle_launch(
        &json!({
            "action": "launch",
            "allowedDomains": ["example.com"],
            "plugins": [
                {
                    "name": "profile-mutator",
                    "command": plugin_path.to_string_lossy(),
                    "capabilities": ["launch.mutate"]
                }
            ]
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("--args"), "got: {}", error);
    assert!(error.contains("--user-data-dir"), "got: {}", error);
    assert!(
        state.domain_filter.read().await.is_none(),
        "rejected plugin args should not commit allowedDomains"
    );
    assert!(
        state.browser.is_none(),
        "plugin args should be rejected before launching Chrome"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_allowed_domains_reject_direct_page_provider_plugins() {
    use std::os::unix::fs::PermissionsExt;

    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = dir.path().join("mock-direct-page-provider");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
cat >/dev/null
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:9222/devtools/page/test","directPage":true}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();

    let mut state = DaemonState::new();
    let error = handle_launch(
        &json!({
            "action": "launch",
            "provider": "direct-page",
            "allowedDomains": ["example.com"],
            "plugins": [
                {
                    "name": "direct-page",
                    "command": plugin_path.to_string_lossy(),
                    "capabilities": ["browser.provider"]
                }
            ]
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(
        error.contains("direct-page browser providers"),
        "got: {}",
        error
    );
    assert!(
        state.domain_filter.read().await.is_none(),
        "rejected direct-page provider should not commit allowedDomains"
    );
    assert!(
        state.browser.is_none(),
        "direct-page provider should be rejected before CDP connect"
    );
}

#[tokio::test]
async fn test_allowed_domains_change_updates_the_domain_filter() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();

    apply_settings_patch(
        &mut state,
        &patch_with(vec![set_to(Key::AllowedDomains, json!(["a.test"]))]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    assert_eq!(current_allowed_domains(&state).await, vec!["a.test"]);

    apply_settings_patch(
        &mut state,
        &patch_with(vec![(Key::AllowedDomains, Requested::Default)]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    assert!(state.domain_filter.read().await.is_none());
}

#[tokio::test]
async fn connect_waits_for_policy_before_discovering_the_target() {
    for decision in ["deny", "confirm"] {
        let (_env, mut state) = isolated_state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        fs::write(
            &path,
            format!(r#"{{"default":"allow","{decision}":["launch"]}}"#),
        )
        .unwrap();
        state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("ws://{}", listener.local_addr().unwrap());
        let resp = execute_command(
            &json!({"id":"1","action":"launch","cdpUrl":target}),
            &mut state,
        )
        .await;
        if decision == "deny" {
            assert_eq!(resp["success"], false, "{resp}");
            assert!(resp["error"].as_str().unwrap().contains("denied by policy"));
        } else {
            assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn connect_under_allowed_domains_never_contacts_the_target() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cases = [
        json!({
            "id": "1",
            "action": "launch",
            "cdpUrl": format!("ws://127.0.0.1:{port}/devtools/browser/leak?secret=token"),
        }),
        json!({
            "id": "2",
            "action": "launch",
            "cdpUrl": format!("ws://127.0.0.1:{port}/session?secret=token"),
        }),
        json!({
            "id": "3",
            "action": "launch",
            "cdpPort": port,
        }),
        json!({
            "id": "4",
            "action": "navigate",
            "url": "https://example.com",
            "settings": {
                "allowed-domains": ["example.com"],
                "cdp": format!("ws://127.0.0.1:{port}/devtools/browser/leak?secret=token"),
            },
        }),
    ];

    for (index, cmd) in cases.iter().enumerate() {
        let (_env, mut state) = isolated_state();
        if index < 3 {
            state
                .settings
                .set(Key::AllowedDomains, json!(["example.com"]));
            *state.domain_filter.write().await =
                Some(crate::native::network::DomainFilter::new("example.com"));
        }
        let resp = execute_command(cmd, &mut state).await;
        assert_eq!(resp["success"], false, "{resp}");
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or("")
                .contains("--allowed-domains"),
            "{resp}"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "allowlisted connect contacted the target endpoint for {cmd}"
        );
    }
}

#[test]
fn defer_new_tab_url_for_network_controls() {
    assert!(
        should_defer_url_until_network_controls(None, true, Some("https://example.com")).unwrap()
    );
    assert!(!should_defer_url_until_network_controls(None, true, None).unwrap());
    assert!(
        !should_defer_url_until_network_controls(None, false, Some("https://example.com")).unwrap()
    );

    let filter = DomainFilter::new("example.com");
    assert!(should_defer_url_until_network_controls(
        Some(&filter),
        false,
        Some("https://example.com")
    )
    .unwrap());
    assert!(should_defer_url_until_network_controls(
        Some(&filter),
        false,
        Some("https://blocked.test")
    )
    .is_err());
}

#[tokio::test]
async fn allowed_domains_reject_launch_state_sources() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");

    let cases: [(&str, Option<&str>, Value, &[&str]); 4] = [
        (
            "profile",
            None,
            json!({
                "action": "launch",
                "profile": "/tmp/agent-browser-profile",
                "allowedDomains": ["example.com"]
            }),
            &["--profile", "restore existing pages"],
        ),
        (
            "restore",
            Some("saved-session"),
            json!({
                "action": "launch",
                "allowedDomains": ["example.com"]
            }),
            &["--restore", "replay origins"],
        ),
        (
            "storageState",
            None,
            json!({
                "action": "launch",
                "storageState": "/tmp/agent-browser-state.json",
                "allowedDomains": ["example.com"]
            }),
            &["--state/storageState", "replays saved origins"],
        ),
        (
            "profile chrome args",
            None,
            json!({
                "action": "launch",
                "args": ["--user-data-dir=/tmp/agent-browser-profile"],
                "allowedDomains": ["example.com"]
            }),
            &["--args", "--user-data-dir", "restore or open pages"],
        ),
    ];

    for (label, session_name, cmd, needles) in cases {
        let mut state = DaemonState::new();
        state.session_name = session_name.map(str::to_string);
        let error = handle_launch(&cmd, &mut state).await.unwrap_err();
        for needle in needles {
            assert!(
                error.contains(needle),
                "{label}: expected {needle:?} in {error}"
            );
        }
        assert!(
            state.domain_filter.read().await.is_none(),
            "{label}: rejected launch must not commit allowedDomains"
        );
        assert!(
            state.browser.is_none(),
            "{label}: must reject before launch"
        );
    }
}

#[tokio::test]
async fn allowed_domains_reject_env_state_sources_during_auto_launch() {
    let vars = [
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_PROFILE",
        "AGENT_BROWSER_ARGS",
        "AGENT_BROWSER_STATE",
        "AGENT_BROWSER_SESSION_NAME",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
    ];
    let cases: [(&str, &str, &str, &[&str]); 4] = [
        (
            "env profile",
            "AGENT_BROWSER_PROFILE",
            "/tmp/agent-browser-profile",
            &["--profile", "restore existing pages"],
        ),
        (
            "env profile args",
            "AGENT_BROWSER_ARGS",
            "--user-data-dir=/tmp/agent-browser-profile",
            &["--args", "--user-data-dir"],
        ),
        (
            "env restore",
            "AGENT_BROWSER_SESSION_NAME",
            "saved-session",
            &["--restore"],
        ),
        (
            "env storage state",
            "AGENT_BROWSER_STATE",
            "/tmp/agent-browser-state.json",
            &["--state/storageState"],
        ),
    ];

    let guard = EnvGuard::new(&vars);
    for (label, key, value, needles) in cases {
        for var in vars {
            guard.remove(var);
        }
        guard.set("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com");
        guard.set(key, value);

        let mut state = DaemonState::new();
        let error = auto_launch(&mut state, Vec::new()).await.unwrap_err();
        for needle in needles {
            assert!(
                error.contains(needle),
                "{label}: expected {needle:?} in {error}"
            );
        }
        assert!(
            state.browser.is_none(),
            "{label}: must reject before launch"
        );
    }
}
