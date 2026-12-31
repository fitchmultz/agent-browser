use super::super::*;
use super::support::{
    attached_firefox_state, isolated_state, patch_with, provider_plugins, set_to,
};
use crate::native::bidi::session::tests::fake_session;
use crate::test_utils::EnvGuard;
use tokio::net::TcpListener;

#[test]
fn test_launch_envelope_patch_names_what_the_command_sets() {
    let cmd = json!({
        "action": "launch",
        "headless": false,
        "profile": "/tmp/p",
        "args": ["--lang=en-US"],
        "cdpPort": 9222,
        "cdpHeaders": { "Authorization": "Bearer t" },
        "proxy": { "server": "http://proxy:8080", "username": "u", "password": "pw" },
        "ignoreHTTPSErrors": true,
        "allowedDomains": ["example.com"],
    });
    let patch = launch_envelope_patch(&cmd, None).unwrap();

    assert_eq!(patch.value(Key::Headed), Some(&json!(true)));
    assert_eq!(patch.value(Key::Profile), Some(&json!("/tmp/p")));
    assert_eq!(patch.value(Key::Args), Some(&json!(["--lang=en-US"])));
    assert_eq!(patch.value(Key::Cdp), Some(&json!("9222")));
    assert_eq!(
        patch.value(Key::CdpHeaders),
        Some(&json!(r#"{"Authorization":"Bearer t"}"#))
    );
    assert_eq!(patch.value(Key::Proxy), Some(&json!("http://proxy:8080")));
    assert_eq!(patch.value(Key::ProxyUsername), Some(&json!("u")));
    assert_eq!(patch.value(Key::ProxyPassword), Some(&json!("pw")));
    assert_eq!(patch.value(Key::IgnoreHttpsErrors), Some(&json!(true)));
    assert_eq!(
        patch.value(Key::AllowedDomains),
        Some(&json!(["example.com"]))
    );
    assert_eq!(patch.get(Key::Provider), None);
}

#[test]
fn test_a_plain_launch_names_no_settings() {
    // Bare `open` keeps the profile and args the session runs with (#2287).
    assert!(launch_envelope_patch(&json!({ "action": "launch" }), None)
        .unwrap()
        .is_noop());
    assert!(launch_envelope_patch(
        &json!({ "action": "launch", "plugins": [], "id": "1" }),
        Some("obscura")
    )
    .unwrap()
    .is_noop());
}

#[test]
fn test_launch_envelope_clears_the_obscura_bypass_only_for_obscura() {
    let cmd = json!({ "action": "launch", "proxyBypass": null });
    assert_eq!(
        launch_envelope_patch(&cmd, Some("obscura"))
            .unwrap()
            .get(Key::ProxyBypass),
        Some(&Requested::Default)
    );
    assert!(launch_envelope_patch(&cmd, Some("chrome"))
        .unwrap()
        .is_noop());
    assert_eq!(
        launch_envelope_patch(&json!({ "proxyBypass": "localhost" }), Some("obscura"))
            .unwrap()
            .value(Key::ProxyBypass),
        Some(&json!("localhost"))
    );
}

#[test]
fn test_empty_allowed_domains_in_a_launch_are_rejected() {
    for value in [json!([]), json!(["", "  "]), json!(""), json!(",")] {
        let err = launch_envelope_patch(&json!({ "allowedDomains": value }), None)
            .expect_err("degenerate allowlist must be rejected");
        assert_eq!(err, network::EMPTY_ALLOWED_DOMAINS_ERROR);
    }
}

#[tokio::test]
async fn test_live_settings_apply_in_place_without_touching_the_browser() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.default_timeout_ms = 25_000;
    state.auto_dialog = true;
    let patch = patch_with(vec![
        set_to(Key::DefaultTimeout, json!(9000)),
        set_to(Key::NoAutoDialog, json!(true)),
        set_to(Key::ConfirmActions, json!("click")),
        set_to(Key::IdleTimeout, json!("120000")),
    ]);

    let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    assert_eq!(state.default_timeout_ms, 9000);
    assert!(!state.auto_dialog);
    assert!(state.confirm_actions.is_some());
    assert_eq!(state.idle_activity.timeout().map(|t| t.ms), Some(120_000));
    assert_eq!(state.settings.default_timeout_ms(), 9000);
    assert!(!outcome.relaunched_browser);
    assert_eq!(outcome.changes.len(), 4);
    assert!(outcome
        .changes
        .iter()
        .all(|c| c["effect"] == "live" && c["applied"] == true));
}

#[tokio::test]
async fn test_action_policy_change_replaces_the_loaded_policy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    fs::write(&path, r#"{"default":"deny"}"#).unwrap();
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.policy = None;

    let patch = patch_with(vec![set_to(
        Key::ActionPolicy,
        json!(path.to_str().unwrap()),
    )]);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    assert!(state.policy.is_some());
}

#[tokio::test]
async fn test_equal_settings_are_free() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let patch = patch_with(vec![
        set_to(Key::Profile, json!("/tmp/p")),
        set_to(Key::DefaultTimeout, json!(9000)),
    ]);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    let again = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    assert!(again.changes.is_empty());
    assert!(!again.relaunched_browser && !again.forced);
}

#[tokio::test]
async fn test_a_launch_change_without_a_browser_is_recorded_not_relaunched() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let patch = patch_with(vec![set_to(Key::Profile, json!("/tmp/p"))]);

    let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    assert!(!outcome.relaunched_browser);
    assert_eq!(outcome.changes[0]["option"], "profile");
    assert_eq!(outcome.changes[0]["effect"], "relaunch");
    assert_eq!(outcome.changes[0]["applied"], false);
    assert_eq!(
        state.settings.launch_options().profile.as_deref(),
        Some("/tmp/p")
    );
}

#[tokio::test]
async fn test_a_user_agent_awaited_for_an_attach_is_ignored_for_anything_but_firefox() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let patch = patch_with(vec![
        set_to(Key::Cdp, json!("9553")),
        set_to(Key::UserAgent, json!("ProbeUA/5")),
    ]);

    let mut outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(outcome.awaiting_engine.len(), 1);
    assert_eq!(
        state.settings.user_agent().as_deref(),
        Some("ProbeUA/5"),
        "the attach carries it"
    );

    settle_awaited_settings(&mut state, &mut outcome);

    assert_eq!(state.settings.user_agent(), None);
    let reported: Vec<&Value> = outcome
        .changes
        .iter()
        .filter(|change| change["option"] == "user-agent")
        .collect();
    assert_eq!(reported.len(), 1, "{:?}", outcome.changes);
    assert_eq!(reported[0]["effect"], "ignored");
}

#[tokio::test]
async fn test_a_user_agent_awaited_for_an_attach_stays_when_the_attach_found_firefox() {
    use crate::native::bidi::session::tests::fake_session;

    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let patch = patch_with(vec![
        set_to(Key::Cdp, json!("9550")),
        set_to(Key::UserAgent, json!("ProbeUA/5")),
    ]);
    let mut outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    let (ff, _tx, _calls) = fake_session().await;
    state.bidi = Some(ff);
    settle_awaited_settings(&mut state, &mut outcome);

    assert_eq!(state.settings.user_agent().as_deref(), Some("ProbeUA/5"));
    assert!(outcome.awaiting_engine.is_empty());
    assert!(outcome
        .changes
        .iter()
        .all(|change| change["option"] != "user-agent" || change["effect"] != "ignored"));
}

#[tokio::test]
async fn test_pin_tab_is_refused_on_a_firefox_that_is_already_attached() {
    let (_env, mut state, calls) = attached_firefox_state().await;
    for _ in 0..2 {
        let resp = execute_command(
            &json!({ "id": "1", "action": "url", "settings": { "pin-tab": true } }),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], false, "{resp}");
        assert!(
            resp["error"]
                .as_str()
                .is_some_and(|error| error.contains("--pin-tab is not supported")),
            "{resp}"
        );
        assert!(!state.pin_tab, "a refused pin must not be recorded");
    }
    assert!(
        calls.lock().unwrap().is_empty(),
        "a refused command must not reach the browser"
    );
}

fn attached_firefox_settings_command() -> Value {
    json!({
        "id": "1",
        "action": "session_info",
        "settings": { "download-path": "/tmp/x", "user-agent": "X/1" },
    })
}

fn attached_browser_untouched(
    state: &DaemonState,
    calls: &crate::native::bidi::session::tests::Calls,
) {
    let sent = calls.lock().unwrap().clone();
    assert!(
        !sent
            .iter()
            .any(|method| method == "browser.setDownloadBehavior"),
        "{sent:?}"
    );
    assert!(
        !sent
            .iter()
            .any(|method| method == "emulation.setUserAgentOverride"),
        "{sent:?}"
    );
    assert_eq!(state.settings.user_agent(), None);
    assert_eq!(state.settings.launch_options().download_path, None);
}

fn reported_setting(resp: &Value, option: &str) -> Value {
    let changes = resp["data"]["lifecycle"]["settings"]["changes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let reported: Vec<&Value> = changes
        .iter()
        .filter(|change| change["option"] == option)
        .collect();
    assert_eq!(reported.len(), 1, "{changes:?}");
    reported[0].clone()
}

#[tokio::test]
async fn a_denied_command_does_not_change_the_attached_browser() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    fs::write(&path, r#"{"default":"allow","deny":["session_info"]}"#).unwrap();
    let (_env, mut state, calls) = attached_firefox_state().await;
    state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());

    let resp = execute_command(&attached_firefox_settings_command(), &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    attached_browser_untouched(&state, &calls);
    for option in ["user-agent", "download-path"] {
        assert_eq!(reported_setting(&resp, option)["applied"], false, "{resp}");
    }
}

#[tokio::test]
async fn a_command_parked_for_confirmation_does_not_change_the_attached_browser() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    fs::write(&path, r#"{"default":"allow","confirm":["session_info"]}"#).unwrap();
    let (_env, mut state, calls) = attached_firefox_state().await;
    state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());

    let resp = execute_command(&attached_firefox_settings_command(), &mut state).await;

    assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
    attached_browser_untouched(&state, &calls);
    for option in ["user-agent", "download-path"] {
        assert_eq!(reported_setting(&resp, option)["applied"], false, "{resp}");
    }

    state
        .confirmed_policy_actions
        .insert("session_info".to_string());
    let resp = execute_command(&attached_firefox_settings_command(), &mut state).await;

    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(state.settings.user_agent().as_deref(), Some("X/1"));
    assert_eq!(
        state.settings.launch_options().download_path.as_deref(),
        Some("/tmp/x")
    );
}

#[tokio::test]
async fn an_allowed_command_changes_the_attached_browser_once() {
    let (_env, mut state, calls) = attached_firefox_state().await;

    let resp = execute_command(&attached_firefox_settings_command(), &mut state).await;

    assert_eq!(resp["success"], true, "{resp}");
    let sent = calls.lock().unwrap().clone();
    let count = |method: &str| sent.iter().filter(|sent| *sent == method).count();
    assert_eq!(count("browser.setDownloadBehavior"), 1, "{sent:?}");
    assert_eq!(count("emulation.setUserAgentOverride"), 1, "{sent:?}");
    assert_eq!(state.settings.user_agent().as_deref(), Some("X/1"));
    assert_eq!(
        state.settings.launch_options().download_path.as_deref(),
        Some("/tmp/x")
    );
    for option in ["user-agent", "download-path"] {
        assert_eq!(reported_setting(&resp, option)["applied"], true, "{resp}");
    }
}

#[tokio::test]
async fn test_resetting_external_firefox_engine_keeps_a_generic_attach_target() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Cdp, json!("9333"));
    state.settings.set(Key::Engine, json!("firefox"));
    state.attached_target = Some(AttachedTarget::BiDi("9333".to_string()));
    apply_settings_patch(
        &mut state,
        &patch_with(vec![(Key::Engine, Requested::Default)]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    assert_eq!(state.settings.engine(), None);
    assert_eq!(
        state.attached_target,
        Some(AttachedTarget::CdpUrl("9333".to_string()))
    );
}

#[tokio::test]
async fn test_a_new_connection_target_drops_the_attached_target() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.attached_target = Some(AttachedTarget::CdpPort(9222));

    apply_settings_patch(
        &mut state,
        &patch_with(vec![set_to(Key::Provider, json!("browserless"))]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();

    assert_eq!(state.attached_target, None);
}

#[tokio::test]
async fn test_command_response_reports_the_settings_it_changed() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "id": "1",
        "action": "session_info",
        "settings": { "profile": "/tmp/p", "default-timeout": 9000, "proxy-password": "pw" }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], true, "{resp}");
    let changes = resp["data"]["lifecycle"]["settings"]["changes"]
        .as_array()
        .unwrap_or_else(|| panic!("no settings in {resp}"));
    let options: Vec<&str> = changes
        .iter()
        .filter_map(|c| c["option"].as_str())
        .collect();
    // Live settings first; launch settings wait for a command that launches.
    assert_eq!(options, ["default-timeout", "profile", "proxy-password"]);
    assert_eq!(changes[1]["applied"], false);
    assert!(!resp.to_string().contains("\"pw\""), "{resp}");
    assert_eq!(resp["data"]["lifecycle"]["relaunchedBrowser"], false);
}

#[tokio::test]
async fn test_a_command_with_no_settings_has_no_settings_report() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();

    let resp = execute_command(&json!({ "id": "1", "action": "session_info" }), &mut state).await;

    assert_eq!(resp["success"], true, "{resp}");
    assert!(
        resp["data"]["lifecycle"].get("settings").is_none(),
        "{resp}"
    );
}

#[tokio::test]
async fn test_bad_settings_fail_the_command() {
    let (_env, mut state) = isolated_state();
    let cmd = json!({ "id": "1", "action": "session_info", "settings": { "headed": "yes" } });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    assert!(resp["error"].as_str().unwrap().contains("headed"), "{resp}");
}

#[test]
fn test_ca_trust_is_compared_by_content() {
    let a = Some([1u8; 32]);
    let b = Some([2u8; 32]);
    // The same certificates from another path reuse the browser.
    assert_eq!(
        ca_trust_change(Some("/ca-1.pem"), a, "/ca-2.pem", a),
        CaTrustChange::Unchanged
    );
    assert_eq!(
        ca_trust_change(Some("/ca.pem"), a, "/ca.pem", a),
        CaTrustChange::Unchanged
    );
    // The same path with different content is a change.
    assert_eq!(
        ca_trust_change(Some("/ca.pem"), a, "/ca.pem", b),
        CaTrustChange::EditedInPlace
    );
    // A new path with different content, or no trust running, is a change.
    assert_eq!(
        ca_trust_change(Some("/ca-1.pem"), a, "/ca-2.pem", b),
        CaTrustChange::Replaced
    );
    assert_eq!(
        ca_trust_change(None, None, "/ca.pem", a),
        CaTrustChange::Replaced
    );
}

#[tokio::test]
async fn test_cdp_headers_are_not_sent_to_another_endpoint() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let first = patch_with(vec![
        set_to(Key::Cdp, json!("wss://a.example/cdp")),
        set_to(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer a"}"#)),
    ]);
    apply_settings_patch(&mut state, &first, SettingsPass::Launch)
        .await
        .unwrap();
    assert!(cdp_headers_from_settings(&state.settings).is_some());

    let second = patch_with(vec![set_to(Key::Cdp, json!("wss://b.example/cdp"))]);
    apply_settings_patch(&mut state, &second, SettingsPass::Launch)
        .await
        .unwrap();

    assert!(cdp_headers_from_settings(&state.settings).is_none());
}

#[tokio::test]
async fn test_a_command_that_never_launches_leaves_launch_settings_pending() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let patch = patch_with(vec![
        set_to(Key::Profile, json!("/tmp/p")),
        set_to(Key::DefaultTimeout, json!(9000)),
    ]);

    let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::BeforeGates)
        .await
        .unwrap();

    assert_eq!(state.default_timeout_ms, 9000, "live settings still apply");
    assert_eq!(
        state.settings.get(Key::Profile),
        None,
        "launch settings wait"
    );
    assert!(!outcome.relaunched_browser);
    let profile = outcome
        .changes
        .iter()
        .find(|c| c["option"] == "profile")
        .expect("the pending change is reported");
    assert_eq!(profile["applied"], false);
}

#[tokio::test]
async fn test_get_cdp_url_style_commands_do_not_relaunch() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "id": "1",
        "action": "cdp_url",
        "settings": { "profile": "/tmp/p", "relaunch": true }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(state.settings.get(Key::Profile), None);
    let lifecycle = &resp["data"]["lifecycle"];
    assert_ne!(lifecycle["relaunchedBrowser"], true, "{resp}");
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn test_storage_state_after_a_profile_does_not_wedge_the_session() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Profile, json!("/tmp/inherited"));
    let patch = patch_with(vec![set_to(Key::StorageState, json!("/tmp/s.json"))]);

    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    let options = state.settings.launch_options();
    assert_eq!(options.profile, None);
    assert_eq!(options.storage_state.as_deref(), Some("/tmp/s.json"));
}

#[tokio::test]
async fn test_a_plain_launch_keeps_the_running_profile() {
    // Bare `open` after `--profile` stays on that profile (#2287).
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Profile, json!("/tmp/p"));

    let outcome = apply_settings_patch(&mut state, &Patch::default(), SettingsPass::Launch)
        .await
        .unwrap();

    assert!(outcome.changes.is_empty());
    assert_eq!(
        state.settings.launch_options().profile.as_deref(),
        Some("/tmp/p")
    );
}

#[tokio::test]
async fn test_failed_launch_puts_launch_settings_back_but_keeps_containment() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "action": "launch",
        "executablePath": "/nonexistent/chrome",
        "allowedDomains": ["example.com"]
    });

    assert!(handle_launch(&cmd, &mut state).await.is_err());

    assert_eq!(
        state.settings.get(Key::ExecutablePath),
        None,
        "the launch setting is put back"
    );
    assert_eq!(
        current_allowed_domains(&state).await,
        vec!["example.com"],
        "a failed launch never widens containment"
    );
    assert_eq!(
        state.settings.security().allowed_domains,
        Some(vec!["example.com".to_string()])
    );
}

#[tokio::test]
async fn test_failed_relaunch_keeps_the_stricter_filter_and_reports_the_rest() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": {
            "allowed-domains": ["example.com"],
            "executable-path": "/nonexistent/chrome"
        }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.settings.get(Key::ExecutablePath), None);
    assert_eq!(current_allowed_domains(&state).await, vec!["example.com"]);
    let changes = resp["data"]["lifecycle"]["settings"]["changes"]
        .as_array()
        .expect("a failed response reports the changes");
    let applied = |option: &str| {
        changes
            .iter()
            .find(|c| c["option"] == option)
            .map(|c| c["applied"].clone())
    };
    assert_eq!(applied("executable-path"), Some(json!(false)), "{resp}");
    assert_eq!(applied("allowed-domains"), Some(json!(true)), "{resp}");
}

#[tokio::test]
async fn test_confirmation_gate_leaves_launch_settings_uncommitted() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": { "confirm-actions": "navigate", "profile": "/tmp/p3", "relaunch": true }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
    assert_eq!(state.settings.get(Key::Profile), None, "{resp}");
    assert!(state.confirm_actions.is_some(), "live settings still apply");
    let settings = &resp["data"]["lifecycle"]["settings"];
    let profile = settings["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["option"] == "profile")
        .expect("the pending change is reported");
    assert_eq!(profile["applied"], false);
    assert_ne!(resp["data"]["lifecycle"]["relaunchedBrowser"], true);
}

#[tokio::test]
async fn test_local_only_settings_do_not_touch_an_attached_session() {
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserless")),
        (Key::AutoConnect, json!(true)),
    ] {
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        state.settings.set(target.0, target.1);
        let patch = patch_with(vec![
            set_to(Key::Args, json!(["--disable-features=Translate"])),
            set_to(Key::Profile, json!("/tmp/p")),
            set_to(Key::UserAgent, json!("ua")),
        ]);

        let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
            .await
            .unwrap();

        assert!(!outcome.relaunched_browser);
        assert!(outcome.pending.is_none(), "{:?}", state.settings);
        assert_eq!(outcome.changes.len(), 3);
        assert!(outcome
            .changes
            .iter()
            .all(|c| c["effect"] == "ignored" && c["applied"] == false && c["reason"].is_string()));
        assert_eq!(state.settings.launch_options().profile, None);
    }
}

#[tokio::test]
async fn test_a_launch_rejected_for_containment_is_rejected_whole() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "action": "launch",
        "cdpUrl": "ws://127.0.0.1:9222/devtools/browser/test",
        "allowedDomains": ["example.com"]
    });

    assert!(handle_launch(&cmd, &mut state).await.is_err());

    assert_eq!(state.settings, Running::defaults());
    assert!(state.domain_filter.read().await.is_none());
}

#[test]
fn test_launch_policy_follows_the_provider_in_settings() {
    let (_env, _) = isolated_state();
    let mut settings = Running::defaults();
    settings.set(Key::Provider, json!("browserbox"));
    let launch = json!({ "action": "launch", "plugins": provider_plugins() });

    let actions = policy_actions_for_command(&launch, "launch", false, None, None, &settings, None);

    assert!(actions.contains(&"plugin:browserbox:browser.provider".to_string()));
    assert!(!actions.contains(&"plugin:stealth:launch.mutate".to_string()));

    // A local launch still gates the launch mutators.
    let local = policy_actions_for_command(
        &launch,
        "launch",
        false,
        None,
        None,
        &Running::defaults(),
        None,
    );
    assert!(local.contains(&"plugin:stealth:launch.mutate".to_string()));
    assert!(!local.contains(&"plugin:browserbox:browser.provider".to_string()));

    // A named target wins over the settings, and ios has no plugin provider.
    let named = json!({ "action": "launch", "cdpPort": 9222, "plugins": provider_plugins() });
    let actions = policy_actions_for_command(&named, "launch", false, None, None, &settings, None);
    assert!(!actions.contains(&"plugin:browserbox:browser.provider".to_string()));
    let mut ios = Running::defaults();
    ios.set(Key::Provider, json!("ios"));
    let actions = policy_actions_for_command(&launch, "launch", false, None, None, &ios, None);
    assert!(!actions.iter().any(|a| a.starts_with("plugin:browserbox")));
}

#[tokio::test]
async fn test_bare_open_with_a_settings_provider_is_gated_by_policy() {
    let dir = tempfile::tempdir().unwrap();
    for (rule, expect_confirmation) in [("deny", false), ("confirm", true)] {
        let policy = dir.path().join(format!("{rule}.json"));
        fs::write(
            &policy,
            format!(r#"{{"{rule}": ["plugin:browserbox:browser.provider"]}}"#),
        )
        .unwrap();
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        let cmd = json!({
            "id": "1",
            "action": "launch",
            "plugins": provider_plugins(),
            "settings": {
                "provider": "browserbox",
                "action-policy": policy.to_str().unwrap()
            }
        });

        let resp = execute_command(&cmd, &mut state).await;

        if expect_confirmation {
            assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
            assert_eq!(resp["data"]["action"], "plugin:browserbox:browser.provider");
        } else {
            assert_eq!(resp["success"], false, "{resp}");
            assert!(
                resp["error"].as_str().unwrap().contains("denied by policy"),
                "{resp}"
            );
        }
        assert!(state.browser.is_none(), "the plugin must not run: {resp}");
        assert_eq!(state.settings.get(Key::Provider), None, "{resp}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn conflicting_connect_and_settings_keep_the_positional_target() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let marker_path = dir.path().join("provider-plugin-invoked");
    let plugin_path = dir.path().join("mock-provider-plugin");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
printf invoked > "$1"
cat >/dev/null
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:1/devtools/browser/x"}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();
    let plugins = json!([
        {
            "name": "browserbox",
            "command": plugin_path.to_string_lossy(),
            "args": [marker_path.to_string_lossy()],
            "capabilities": ["browser.provider"]
        }
    ]);

    for rule in ["deny", "confirm"] {
        let policy = dir.path().join(format!("{rule}.json"));
        fs::write(
            &policy,
            format!(r#"{{"{rule}": ["plugin:browserbox:browser.provider"]}}"#),
        )
        .unwrap();
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        let cmd = json!({
            "id": "1",
            "action": "launch",
            "cdpUrl": "ws://127.0.0.1:1/devtools/browser/x",
            "plugins": plugins.clone(),
            "settings": {
                "provider": "browserbox",
                "action-policy": policy.to_str().unwrap()
            }
        });

        let resp = execute_command(&cmd, &mut state).await;

        assert_ne!(
            resp["data"]["confirmation_required"], true,
            "{rule}: {resp}"
        );
        assert!(
            !resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("denied by policy"),
            "{rule}: {resp}"
        );
        assert!(
            !marker_path.exists(),
            "{rule}: the plugin must not run: {resp}"
        );
        assert_ne!(
            state.settings.connection(),
            Connection::Provider("browserbox".to_string()),
            "{rule}: {resp}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn conflicting_connect_and_settings_gate_the_positional_provider() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let marker_path = dir.path().join("provider-plugin-invoked");
    let plugin_path = dir.path().join("mock-provider-plugin");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
printf invoked > "$1"
cat >/dev/null
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:1/devtools/browser/x"}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();
    let plugins = json!([
        {
            "name": "browserbox",
            "command": plugin_path.to_string_lossy(),
            "args": [marker_path.to_string_lossy()],
            "capabilities": ["browser.provider"]
        }
    ]);

    for rule in ["deny", "confirm"] {
        let policy = dir.path().join(format!("{rule}.json"));
        fs::write(
            &policy,
            format!(r#"{{"{rule}": ["plugin:browserbox:browser.provider"]}}"#),
        )
        .unwrap();
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        let cmd = json!({
            "id": "1",
            "action": "launch",
            "provider": "browserbox",
            "plugins": plugins.clone(),
            "settings": {
                "cdp": "9222",
                "action-policy": policy.to_str().unwrap()
            }
        });

        let resp = execute_command(&cmd, &mut state).await;

        if rule == "deny" {
            assert_eq!(resp["success"], false, "{resp}");
            assert!(
                resp["error"].as_str().unwrap().contains("denied by policy"),
                "{resp}"
            );
        } else {
            assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
            assert_eq!(resp["data"]["action"], "plugin:browserbox:browser.provider");
        }
        assert!(
            !marker_path.exists(),
            "{rule}: the plugin must not run: {resp}"
        );
        assert_eq!(state.settings.get(Key::Provider), None, "{resp}");
    }
}

#[tokio::test]
async fn page_command_on_connected_provider_does_not_reconfirm_provider_plugin() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let command: Value = serde_json::from_str(&text).unwrap();
                    let reply = json!({ "id": command["id"], "result": {} });
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    for rule in ["deny", "confirm"] {
        let policy = dir.path().join(format!("{rule}.json"));
        fs::write(
            &policy,
            format!(r#"{{"{rule}": ["plugin:browserbox:browser.provider"]}}"#),
        )
        .unwrap();
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        state.settings.set(Key::Provider, json!("browserbox"));
        let client = CdpClient::connect(&url).await.unwrap();
        state.browser = Some(BrowserManager::for_test(client, url.clone()));
        let cmd = json!({
            "id": "1",
            "action": "url",
            "plugins": provider_plugins(),
            "settings": {
                "action-policy": policy.to_str().unwrap()
            }
        });

        let resp = execute_command(&cmd, &mut state).await;

        assert_ne!(
            resp["data"]["confirmation_required"], true,
            "{rule}: {resp}"
        );
        assert!(
            !resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("denied by policy"),
            "{rule}: {resp}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn test_changed_cdp_headers_replace_the_cached_ones_for_the_endpoint() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let endpoint = "wss://a.example/cdp";
    let first = patch_with(vec![
        set_to(Key::Cdp, json!(endpoint)),
        set_to(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer one"}"#)),
    ]);
    apply_settings_patch(&mut state, &first, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(
        cdp_headers_for(&state, endpoint),
        Some(vec![(
            "Authorization".to_string(),
            "Bearer one".to_string()
        )])
    );

    let changed = patch_with(vec![set_to(
        Key::CdpHeaders,
        json!(r#"{"Authorization":"Bearer two"}"#),
    )]);
    apply_settings_patch(&mut state, &changed, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(
        cdp_headers_for(&state, endpoint),
        Some(vec![(
            "Authorization".to_string(),
            "Bearer two".to_string()
        )])
    );

    let cleared = patch_with(vec![(Key::CdpHeaders, Requested::Default)]);
    apply_settings_patch(&mut state, &cleared, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(cdp_headers_for(&state, endpoint), None);
    assert_eq!(state.cdp_headers, None);
}

#[tokio::test]
async fn test_an_unreadable_state_file_fails_the_command_and_keeps_the_settings() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Profile, json!("/tmp/previous"));
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": { "storage-state": "/nonexistent/state.json" }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.settings.get(Key::StorageState), None, "{resp}");
    assert_eq!(
        state.settings.get(Key::Profile),
        Some(&json!("/tmp/previous"))
    );
    assert!(state.browser.is_none(), "the failed launch is closed");
}

#[tokio::test]
async fn test_a_live_default_timeout_updates_the_stored_config() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.session_id = "timeout-sync".to_string();
    let config = SessionFile::Config.path("timeout-sync");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, r#"{"debug":false,"default_timeout":90000}"#).unwrap();

    let patch = patch_with(vec![set_to(Key::DefaultTimeout, json!(5000))]);
    apply_settings_patch(&mut state, &patch, SettingsPass::BeforeGates)
        .await
        .unwrap();

    assert_eq!(
        crate::connection::running_daemon_default_timeout("timeout-sync"),
        Some(5000)
    );
}

#[tokio::test]
async fn test_switching_an_attached_session_to_a_provider_is_gated_by_policy() {
    let dir = tempfile::tempdir().unwrap();
    for (rule, expect_confirmation) in [("deny", false), ("confirm", true)] {
        let policy = dir.path().join(format!("{rule}.json"));
        fs::write(
            &policy,
            format!(r#"{{"{rule}": ["plugin:browserbox:browser.provider"]}}"#),
        )
        .unwrap();
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        state.settings.set(Key::Cdp, json!("9222"));
        state.attached_target = Some(AttachedTarget::CdpPort(9222));
        let cmd = json!({
            "id": "1",
            "action": "navigate",
            "url": "about:blank",
            "plugins": provider_plugins(),
            "settings": {
                "provider": "browserbox",
                "action-policy": policy.to_str().unwrap()
            }
        });

        let resp = execute_command(&cmd, &mut state).await;

        if expect_confirmation {
            assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
            assert_eq!(resp["data"]["action"], "plugin:browserbox:browser.provider");
        } else {
            assert!(
                resp["error"].as_str().unwrap().contains("denied by policy"),
                "{resp}"
            );
        }
        assert!(state.browser.is_none(), "the provider must not run: {resp}");
        assert_eq!(state.settings.get(Key::Provider), None, "{resp}");
        assert_eq!(state.settings.get(Key::Cdp), Some(&json!("9222")));
        assert_eq!(state.attached_target, Some(AttachedTarget::CdpPort(9222)));
    }
}

#[tokio::test]
async fn test_bare_open_with_an_unreadable_state_file_fails() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Profile, json!("/tmp/previous"));
    let cmd = json!({
        "id": "1",
        "action": "launch",
        "settings": { "storage-state": "/nonexistent/state.json" }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.settings.get(Key::StorageState), None, "{resp}");
    assert_eq!(
        state.settings.get(Key::Profile),
        Some(&json!("/tmp/previous"))
    );
    assert!(state.browser.is_none(), "the failed launch is closed");
}

#[tokio::test]
async fn test_failed_attach_from_the_spawn_env_does_not_stick() {
    let cases = [
        ("AGENT_BROWSER_CDP", "invalid-cdp-target", "cdp"),
        (
            "AGENT_BROWSER_PROVIDER",
            "not-a-provider-for-test",
            "provider",
        ),
    ];
    for (var, value, key) in cases {
        let names = [
            "AGENT_BROWSER_CDP",
            "AGENT_BROWSER_CDP_HEADERS",
            "AGENT_BROWSER_AUTO_CONNECT",
            "AGENT_BROWSER_PROVIDER",
            "AGENT_BROWSER_EXECUTABLE_PATH",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_PROFILE",
            "AGENT_BROWSER_STATE",
            "AGENT_BROWSER_SESSION_NAME",
            "AGENT_BROWSER_SOCKET_DIR",
        ];
        let guard = EnvGuard::new(&names);
        for name in names {
            guard.remove(name);
        }
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.set(var, value);
        guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/nonexistent/chrome");
        let mut state = DaemonState::new();

        let first = json!({
            "id": "1",
            "action": "navigate",
            "url": "about:blank",
            "settings": { key: value }
        });
        let resp = execute_command(&first, &mut state).await;
        assert_eq!(resp["success"], false, "{resp}");
        assert_eq!(state.settings.connection(), Connection::Local, "{resp}");

        let plain = json!({ "id": "2", "action": "navigate", "url": "about:blank" });
        let resp = execute_command(&plain, &mut state).await;
        let error = resp["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("Auto-launch failed") || error.contains("nonexistent"),
            "{var}: a plain command must launch locally: {resp}"
        );
        assert!(!error.contains("CDP connection failed"), "{var}: {resp}");
        assert!(!error.contains("not-a-provider-for-test"), "{var}: {resp}");
    }
}

#[tokio::test]
async fn test_resetting_auto_connect_returns_the_session_to_a_local_launch() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::AutoConnect, json!(true));
    state.attached_target = Some(AttachedTarget::AutoConnect);
    let patch = patch_with(vec![(Key::AutoConnect, Requested::Default)]);

    let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    assert_eq!(state.settings.connection(), Connection::Local);
    assert_eq!(state.attached_target, None);
    assert!(outcome.pending.is_some(), "the local launch is pending");
    assert_eq!(outcome.changes.len(), 1);
    assert_eq!(outcome.changes[0]["option"], "auto-connect");
    assert_eq!(outcome.changes[0]["requested"], Value::Null);
    assert_eq!(outcome.changes[0]["running"], json!(true));
}

#[tokio::test]
async fn test_failed_local_launch_after_an_auto_connect_reset_restores_the_target() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::AutoConnect, json!(true));
    state.attached_target = Some(AttachedTarget::AutoConnect);
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": { "auto-connect": null, "executable-path": "/nonexistent/chrome" }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.settings.connection(), Connection::AutoConnect);
    assert_eq!(state.attached_target, Some(AttachedTarget::AutoConnect));
}

#[tokio::test]
async fn test_resetting_to_a_local_launch_gates_the_launch_mutators() {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("deny.json");
    fs::write(&policy, r#"{"deny": ["plugin:stealth:launch.mutate"]}"#).unwrap();
    // `-p ""` and a raw null both reset the session to a local launch.
    for reset in [json!({ "provider": "" }), json!({ "cdp": null })] {
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        state.settings.set(Key::Cdp, json!("9222"));
        state.attached_target = Some(AttachedTarget::CdpPort(9222));
        let mut settings = reset.clone();
        settings["action-policy"] = json!(policy.to_str().unwrap());
        let cmd = json!({
            "id": "1",
            "action": "navigate",
            "url": "about:blank",
            "plugins": provider_plugins(),
            "settings": settings
        });

        let resp = execute_command(&cmd, &mut state).await;

        assert!(
            resp["error"]
                .as_str()
                .is_some_and(|e| e.contains("denied by policy")),
            "{reset}: {resp}"
        );
        assert!(state.browser.is_none());
        assert_eq!(
            state.settings.get(Key::Cdp),
            Some(&json!("9222")),
            "not committed"
        );
    }
}

#[test]
fn test_an_empty_provider_names_no_browser() {
    let mut settings = Running::defaults();
    settings.set(Key::Provider, json!(""));
    assert_eq!(settings.connection(), Connection::Local);
    assert!(settings_launch_target(&settings).is_none());
}

#[tokio::test]
async fn test_an_external_launch_installs_no_proxy_credentials() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    // Inherited local launch settings that a stale session could carry.
    state.settings.set(Key::ProxyUsername, json!("user"));
    state.settings.set(Key::ProxyPassword, json!("pw"));
    state
        .settings
        .set(Key::StorageState, json!("/tmp/state.json"));
    state.settings.set(Key::Cdp, json!("1"));
    *state.proxy_credentials.write().await = Some(("old".to_string(), "old".to_string()));

    // Nothing listens on port 1, so the attach fails; the credentials are
    // decided before it is tried.
    assert!(auto_launch(&mut state, Vec::new()).await.is_err());

    assert!(state.proxy_credentials.read().await.is_none());
}

#[tokio::test]
async fn test_a_local_launch_without_proxy_credentials_drops_the_previous_ones() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state
        .settings
        .set(Key::Proxy, json!("http://other-proxy.example:8080"));
    state.settings.set(
        Key::ExecutablePath,
        json!("/nonexistent/agent-browser-chrome"),
    );
    *state.proxy_credentials.write().await = Some(("old".to_string(), "old".to_string()));

    assert!(auto_launch(&mut state, Vec::new()).await.is_err());

    assert!(state.proxy_credentials.read().await.is_none());
}

/// The Firefox network dispatcher answers proxy challenges from the daemon's credential
/// slot, so a Firefox launch must rebind that slot to its own proxy before the dispatcher
/// exists. A Chrome session's credentials must never reach a different proxy.
#[tokio::test]
async fn test_a_firefox_launch_replaces_the_previous_browsers_proxy_credentials() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Engine, json!("firefox"));
    state
        .settings
        .set(Key::Proxy, json!("http://proxy-b.example:8080"));
    state.settings.set(
        Key::ExecutablePath,
        json!("/nonexistent/agent-browser-firefox"),
    );
    *state.proxy_credentials.write().await = Some(("userA".to_string(), "passA".to_string()));

    let error = auto_launch(&mut state, Vec::new()).await.unwrap_err();
    assert!(error.contains("Firefox executable not found"), "{error}");
    assert!(state.proxy_credentials.read().await.is_none());

    state.settings.set(Key::ProxyUsername, json!("userB"));
    state.settings.set(Key::ProxyPassword, json!("passB"));
    let error = auto_launch(&mut state, Vec::new()).await.unwrap_err();
    assert!(error.contains("Firefox executable not found"), "{error}");
    assert_eq!(
        *state.proxy_credentials.read().await,
        Some(("userB".to_string(), "passB".to_string()))
    );
}

#[tokio::test]
async fn test_switching_to_an_external_browser_drops_inherited_local_settings() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state
        .settings
        .set(Key::StorageState, json!("/tmp/state.json"));
    state.settings.set(Key::ProxyUsername, json!("user"));
    state.settings.set(Key::ProxyPassword, json!("pw"));

    let patch = patch_with(vec![set_to(Key::Cdp, json!("ws://127.0.0.1:9999/x"))]);
    let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();

    let options = state.settings.launch_options();
    assert_eq!(options.storage_state, None);
    assert_eq!(options.proxy_username, None);
    assert_eq!(options.proxy_password, None);
    let dropped: Vec<&str> = outcome
        .changes
        .iter()
        .filter(|c| c["effect"] == "ignored")
        .filter_map(|c| c["option"].as_str())
        .collect();
    assert!(dropped.contains(&"storage-state") && dropped.contains(&"proxy-password"));
}

#[test]
fn test_blank_targets_name_no_browser_anywhere() {
    for cmd in [
        json!({ "action": "launch", "cdpUrl": "" }),
        json!({ "action": "launch", "cdpUrl": "  " }),
        json!({ "action": "launch", "cdpPort": 0 }),
        json!({ "action": "launch", "provider": " " }),
        json!({ "action": "launch", "autoConnect": false }),
    ] {
        assert_eq!(AttachedTarget::named_by(&cmd), None, "{cmd}");
        assert_eq!(AttachedTarget::from_launch_command(&cmd), None, "{cmd}");
        assert!(
            launch_envelope_patch(&cmd, None).unwrap().is_noop(),
            "{cmd}"
        );
    }
    let mut settings = Running::defaults();
    settings.set(Key::Cdp, json!(" "));
    settings.set(Key::Provider, json!(""));
    assert_eq!(settings.connection(), Connection::Local);
    assert!(settings_launch_target(&settings).is_none());
}

#[tokio::test]
async fn test_a_launch_with_a_blank_cdp_url_is_gated_as_local() {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("deny.json");
    fs::write(&policy, r#"{"deny": ["plugin:stealth:launch.mutate"]}"#).unwrap();
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "id": "1",
        "action": "launch",
        "cdpUrl": "",
        "plugins": provider_plugins(),
        "settings": { "action-policy": policy.to_str().unwrap() }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert!(
        resp["error"]
            .as_str()
            .is_some_and(|e| e.contains("denied by policy")),
        "{resp}"
    );
    assert!(state.browser.is_none());
    assert_eq!(state.attached_target, None);
}

#[tokio::test]
async fn test_a_failed_switch_to_an_external_target_keeps_the_local_settings() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let before = [
        (Key::StorageState, json!("/tmp/state.json")),
        (Key::Proxy, json!("http://proxy:8080")),
        (Key::ProxyUsername, json!("user")),
        (Key::ProxyPassword, json!("pw")),
    ];
    for (key, value) in &before {
        state.settings.set(*key, value.clone());
    }
    // State the attempt replaces: the switch drops the attached target and
    // the endpoint's headers, and clearing CA trust drops the bundle.
    state.settings.set(Key::CaCert, json!("/tmp/ca.pem"));
    state.effective_ca_cert = Some(EffectiveCaCert {
        path: "/tmp/ca.pem".to_string(),
        bundle: crate::ca_bundle::test_bundle(b"ca"),
    });
    state.attached_target = Some(AttachedTarget::CdpPort(9222));
    state.cdp_headers = Some((
        "9222".to_string(),
        vec![("Authorization".to_string(), "Bearer a".to_string())],
    ));
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": { "cdp": "1", "clear-ca-cert": true }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.settings.get(Key::Cdp), None);
    for (key, value) in &before {
        assert_eq!(state.settings.get(*key), Some(value), "{key:?}");
    }
    assert_eq!(
        state.effective_ca_cert.as_ref().map(|ca| ca.path.as_str()),
        Some("/tmp/ca.pem")
    );
    assert!(matches!(
        state.attached_target,
        Some(AttachedTarget::CdpPort(9222))
    ));
    assert_eq!(
        state.cdp_headers,
        Some((
            "9222".to_string(),
            vec![("Authorization".to_string(), "Bearer a".to_string())],
        ))
    );
}

#[test]
fn test_an_inherited_engine_does_not_label_an_attached_browser() {
    let mut settings = Running::defaults();
    settings.set(Key::Engine, json!("lightpanda"));
    // CDP and auto-connect drop it; a plugin provider keeps it.
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/x")),
        (Key::AutoConnect, json!(true)),
    ] {
        let plan = settings.plan(&patch_with(vec![set_to(target.0, target.1)]));
        assert_eq!(plan.next.engine(), None);
    }
    let plan = settings.plan(&patch_with(vec![set_to(
        Key::Provider,
        json!("browserbox"),
    )]));
    assert_eq!(plan.next.engine().as_deref(), Some("lightpanda"));
}

#[tokio::test]
async fn test_attaching_over_cdp_never_labels_the_browser_with_the_engine() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Engine, json!("lightpanda"));
    state.settings.set(Key::Cdp, json!("1"));

    // Nothing listens on port 1; the label is set before the attach.
    assert!(auto_launch(&mut state, Vec::new()).await.is_err());

    assert_eq!(state.engine, "chrome");
}
