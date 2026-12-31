use super::super::*;
use super::support::{bare_cdp_server, isolated_state, pending_browser_use_session, IsolatedEnv};
use crate::native::bidi::session::tests::fake_session;
use crate::test_utils::EnvGuard;
use tokio::net::TcpListener;

#[tokio::test]
async fn a_replay_over_a_har_without_content_captures_bodies_and_restores_the_mode() {
    use crate::native::flow::Browser;
    let mut state = DaemonState::new();
    state.har_recording = true;
    state.har_content_mode = HarContentMode::None;
    let allow = crate::native::flow::AllowWrite::default();
    let mut wiring = FlowWiring::new(&mut state, &allow);
    wiring.begin_capture().await.unwrap();
    assert_eq!(
        wiring.state.har_content_mode,
        HarContentMode::Text,
        "the replay needs bodies to read its answers"
    );
    wiring.end_capture().await;
    assert_eq!(state.har_content_mode, HarContentMode::None);
    assert!(state.har_recording, "the user's HAR keeps running");
}

#[test]
fn test_restore_validation_is_deferred_after_launch() {
    assert!(!should_validate_restore_after_action("launch"));
    assert!(should_validate_restore_after_action("navigate"));
    assert!(should_validate_restore_after_action("click"));
}

#[tokio::test(start_paused = true)]
async fn test_next_autosave_deadline() {
    use std::time::Duration;

    let (firefox, _events, _) = bidi::session::tests::fake_session().await;
    let store = Arc::new(crate::session_settings::MemStore::default());
    let mut state = DaemonState::with_store(Running::defaults(), store);
    state.bidi = Some(firefox);
    assert_eq!(next_autosave_deadline(&state, 1_000), None);
    state.session_name = Some("autosave-deadline".into());
    assert_eq!(next_autosave_deadline(&state, 0), None);

    let now = Instant::now();
    assert_eq!(next_autosave_deadline(&state, 1_000), Some(now));
    state.last_command_finished = Some(now);
    let quiet = Duration::from_millis(AUTOSAVE_QUIET_PERIOD_MS);
    assert_eq!(next_autosave_deadline(&state, 1_000), Some(now + quiet));
    state.last_autosave_attempt = Some(now);
    assert_eq!(next_autosave_deadline(&state, 1_000), Some(now + quiet));
    let interval = quiet + Duration::from_secs(1);
    let interval_ms = u64::try_from(interval.as_millis()).expect("test interval fits in u64");
    assert_eq!(
        next_autosave_deadline(&state, interval_ms),
        Some(now + interval)
    );

    state.pending_dialog = Some(PendingDialog {
        dialog_type: "confirm".into(),
        message: "Are you sure?".into(),
        url: "https://example.com".into(),
        default_prompt: None,
        session_id: None,
        owner_context: None,
    });
    tokio::time::advance(interval).await;
    assert_eq!(next_autosave_deadline(&state, interval_ms), None);
    state.pending_dialog = None;
    assert_eq!(
        next_autosave_deadline(&state, interval_ms),
        Some(Instant::now())
    );
}

#[tokio::test]
async fn test_autosave_skips_sessions_it_can_never_apply_to() {
    // No restore key: the tick is a no-op.
    let mut state = DaemonState::new();
    state.session_name = None;
    maybe_autosave_restore_state(&mut state, 30_000).await;
    assert!(state.last_autosave_attempt.is_none());
    assert_eq!(state.restore_save_status, "not_attempted");

    // Saving disabled by policy: same treatment.
    let mut state = DaemonState::new();
    state.session_name = Some("my-session".to_string());
    state.restore_save = "never".to_string();
    maybe_autosave_restore_state(&mut state, 30_000).await;
    assert!(state.last_autosave_attempt.is_none());
    assert_eq!(state.restore_save_status, "not_attempted");
}

#[tokio::test]
async fn test_autosave_skips_without_browser() {
    let mut state = DaemonState::new();
    state.session_name = Some("my-session".to_string());
    state.restore_save = "auto".to_string();
    maybe_autosave_restore_state(&mut state, 30_000).await;
    assert!(state.last_autosave_attempt.is_none());
    assert_eq!(state.restore_save_status, "not_attempted");
}

#[cfg(not(windows))]
#[tokio::test]
async fn test_auto_restore_skips_ambiguous_file_without_blocking_autosave() {
    let guard = EnvGuard::new(&[
        "HOME",
        "AGENT_BROWSER_NAMESPACE",
        "AGENT_BROWSER_SESSION_NAME",
        "AGENT_BROWSER_RESTORE_SAVE",
    ]);
    let home = tempfile::tempdir().unwrap();
    guard.set("HOME", home.path().to_str().unwrap());
    guard.remove("AGENT_BROWSER_NAMESPACE");
    guard.remove("AGENT_BROWSER_SESSION_NAME");
    guard.remove("AGENT_BROWSER_RESTORE_SAVE");
    let sessions = state::get_sessions_dir();
    fs::create_dir_all(&sessions).unwrap();
    let ambiguous = sessions.join("auth-worker-one.json");
    fs::write(&ambiguous, "original").unwrap();

    let mut state = DaemonState::new();
    state.session_name = Some("auth".to_string());
    state.restore_save = "auto".to_string();
    try_auto_restore_state(&mut state).await;
    assert_eq!(state.restore_status, "skipped_ambiguous");
    assert!(state
        .restore_status_detail
        .as_deref()
        .unwrap()
        .contains(ambiguous.to_str().unwrap()));
    assert!(!state.restore_load_failed);
    assert_eq!(auto_save_restore_state(&mut state).await.unwrap(), None);
    assert_eq!(state.restore_save_status, "no_browser");
    assert_eq!(fs::read_to_string(&ambiguous).unwrap(), "original");
}

/// A daemon built without a restore key or policy from the environment,
/// and the guard that keeps it so.
fn unconfigured_restore_session() -> (EnvGuard<'static>, DaemonState) {
    let guard = EnvGuard::new(&["AGENT_BROWSER_SESSION_NAME", "AGENT_BROWSER_RESTORE_SAVE"]);
    guard.remove("AGENT_BROWSER_SESSION_NAME");
    guard.remove("AGENT_BROWSER_RESTORE_SAVE");
    (guard, DaemonState::new())
}

fn restore_session(key: &str) -> (EnvGuard<'static>, DaemonState) {
    let (guard, mut state) = unconfigured_restore_session();
    state.settings.set(Key::RestoreKey, json!(key));
    state.session_name = Some(key.to_string());
    (guard, state)
}

async fn apply_wire(
    state: &mut DaemonState,
    settings: Value,
    launches: bool,
) -> Result<SettingsOutcome, String> {
    let patch = Patch::from_wire(Some(&settings)).map_err(|e| e.to_string())?;
    let pass = if launches {
        SettingsPass::Launch
    } else {
        SettingsPass::BeforeGates
    };
    apply_settings_patch(state, &patch, pass).await
}

#[tokio::test]
async fn test_restore_key_change_resets_runtime_restore_state() {
    let (_env, mut state) = restore_session("old-key");
    state.restore_status = "loaded_but_invalid".to_string();
    state.restore_status_detail = Some("missing text".to_string());
    state.restore_loaded_path = Some("/tmp/old-key.json".to_string());
    state.restore_load_failed = true;
    state.restore_validation_pending = true;
    state.restore_save_status = "skipped_restore_failed".to_string();
    state.restore_saved_path = Some("/tmp/old-key.json".to_string());

    apply_wire(&mut state, json!({ "restore-key": "new-key" }), true)
        .await
        .unwrap();

    assert_eq!(state.session_name.as_deref(), Some("new-key"));
    assert_eq!(state.restore_status, "pending");
    assert!(state.restore_status_detail.is_none());
    assert!(state.restore_loaded_path.is_none());
    assert!(!state.restore_load_failed);
    assert!(!state.restore_validation_pending);
    assert_eq!(state.restore_save_status, "not_attempted");
    assert!(state.restore_saved_path.is_none());
}

#[tokio::test]
async fn test_restore_key_same_value_preserves_failure_state() {
    let (_env, mut state) = restore_session("same-key");
    state.restore_status = "loaded_but_invalid".to_string();
    state.restore_load_failed = true;
    state.restore_save_status = "skipped_restore_failed".to_string();

    let outcome = apply_wire(&mut state, json!({ "restore-key": "same-key" }), true)
        .await
        .unwrap();

    assert!(outcome.changes.is_empty());
    assert_eq!(state.session_name.as_deref(), Some("same-key"));
    assert_eq!(state.restore_status, "loaded_but_invalid");
    assert!(state.restore_load_failed);
    assert_eq!(state.restore_save_status, "skipped_restore_failed");
}

#[tokio::test]
async fn test_restore_settings_clear_sticky_checks_and_policy() {
    let (_env, mut state) = restore_session("same-key");
    state.settings.set(Key::RestoreSave, json!("never"));
    state
        .settings
        .set(Key::RestoreCheckText, json!("Dashboard"));
    state.restore_save = "never".to_string();
    state.restore_check_text = Some("Dashboard".to_string());
    state.restore_status = "loaded_but_invalid".to_string();
    state.restore_status_detail = Some("missing text".to_string());
    state.restore_load_failed = true;

    apply_wire(
        &mut state,
        json!({
            "restore-key": "same-key",
            "restore-save": "auto",
            "restore-check-url": null,
            "restore-check-text": null,
            "restore-check-fn": null
        }),
        false,
    )
    .await
    .unwrap();

    assert_eq!(state.restore_save, "auto");
    assert!(state.restore_check_url.is_none());
    assert!(state.restore_check_text.is_none());
    assert!(state.restore_check_fn.is_none());
    assert_eq!(state.restore_status, "loaded");
    assert!(state.restore_status_detail.is_none());
    assert!(!state.restore_load_failed);
    assert!(!state.restore_validation_pending);
}

#[tokio::test]
async fn test_non_launch_patch_with_another_key_leaves_running_policy_alone() {
    let (_env, mut state) = restore_session("old-key");
    assert_eq!(state.restore_save, "auto");

    apply_wire(
        &mut state,
        json!({ "restore-key": "new-key", "restore-save": "never" }),
        false,
    )
    .await
    .unwrap();

    assert_eq!(state.session_name.as_deref(), Some("old-key"));
    assert_eq!(state.restore_save, "auto");
}

#[tokio::test]
async fn test_restore_check_change_marks_loaded_state_for_validation() {
    let (_env, mut state) = restore_session("same-key");
    state.restore_status = "loaded".to_string();

    apply_wire(
        &mut state,
        json!({ "restore-key": "same-key", "restore-check-text": "Dashboard" }),
        false,
    )
    .await
    .unwrap();

    assert_eq!(state.restore_check_text.as_deref(), Some("Dashboard"));
    assert_eq!(state.restore_status, "loaded");
    assert!(!state.restore_load_failed);
    assert!(state.restore_validation_pending);
}

#[tokio::test]
async fn test_invalid_restore_settings_are_rejected_before_anything_changes() {
    for (wire, reason) in [
        (json!({ "restore-key": "../bad" }), "Invalid session name"),
        (
            json!({ "restore-key": "same-key", "restore-save": "sometimes" }),
            "Invalid restore save policy",
        ),
        // A value that is not a string used to become `auto`.
        (
            json!({ "restore-key": "same-key", "restore-save": 7 }),
            "restore-save",
        ),
    ] {
        let (_env, mut state) = unconfigured_restore_session();
        let err = apply_wire(&mut state, wire, true).await.err().unwrap();
        assert!(err.contains(reason), "{err}");
        assert!(state.session_name.is_none());
        assert_eq!(state.restore_status, "not_configured");
        assert_eq!(state.restore_save, "auto");
    }
}

#[tokio::test]
async fn test_restore_key_change_waits_for_a_command_that_launches() {
    let (_env, mut state) = restore_session("old-key");
    state.restore_status = "loaded".to_string();

    let outcome = apply_wire(&mut state, json!({ "restore-key": "new-key" }), false)
        .await
        .unwrap();

    assert_eq!(state.session_name.as_deref(), Some("old-key"));
    assert_eq!(state.restore_status, "loaded");
    assert_eq!(outcome.changes.len(), 1);
    assert_eq!(outcome.changes[0]["option"], "restore-key");
    assert_eq!(outcome.changes[0]["effect"], "relaunch");
    assert_eq!(outcome.changes[0]["applied"], false);
    assert!(outcome.pending.is_none());
}

async fn apply_unit(
    state: &mut DaemonState,
    settings: Value,
) -> (RestoreUnitApplied, SettingsOutcome) {
    let patch = Patch::from_wire(Some(&settings)).unwrap();
    let (_, unit) = patch.split_restore_unit();
    let applied = apply_restore_unit(state, &unit, AttachGate::Enforce)
        .await
        .unwrap();
    (applied, SettingsOutcome::default())
}

#[tokio::test]
async fn test_failed_launch_puts_the_whole_restore_unit_back() {
    let (_env, mut state) = restore_session("old-key");
    state.restore_status = "loaded".to_string();
    let (applied, mut outcome) = apply_unit(
        &mut state,
        json!({
            "restore-key": "new-key",
            "restore-save": "never",
            "restore-check-text": "Dashboard"
        }),
    )
    .await;
    assert_eq!(state.session_name.as_deref(), Some("new-key"));
    assert_eq!(state.restore_save, "never");

    assert!(rollback_restore_unit(&mut state, &applied, &mut outcome)
        .await
        .is_none());

    assert_eq!(state.session_name.as_deref(), Some("old-key"));
    assert_eq!(state.settings.restore().key.as_deref(), Some("old-key"));
    assert_eq!(state.restore_save, "auto");
    assert!(state.restore_check_text.is_none());
    assert!(state.settings.restore().check_text.is_none());
    assert_ne!(state.restore_status, "not_configured");
    assert!(!state.restore_validation_pending);
}

#[tokio::test]
async fn test_failed_launch_without_a_previous_key_returns_to_not_configured() {
    let (_env, mut state) = unconfigured_restore_session();
    assert!(state.session_name.is_none());
    assert_eq!(state.restore_status, "not_configured");
    let (applied, mut outcome) = apply_unit(
        &mut state,
        json!({ "restore-key": "new-key", "restore-save": "never" }),
    )
    .await;
    assert_eq!(state.restore_status, "pending");

    assert!(rollback_restore_unit(&mut state, &applied, &mut outcome)
        .await
        .is_none());

    assert!(state.session_name.is_none());
    assert_eq!(state.restore_save, "auto");
    assert_eq!(state.restore_status, "not_configured");
}

#[tokio::test]
async fn test_auth_login_no_navigate_rejects_a_restore_key_change() {
    let (_env, mut state) = restore_session("old-key");
    let resp = execute_command(
        &json!({
            "id": "login",
            "action": "auth_login",
            "name": "site",
            "noNavigate": true,
            "settings": { "restore-key": "new-key" }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], false);
    assert!(
        resp["error"]
            .as_str()
            .unwrap()
            .contains("cannot switch restore sessions"),
        "{resp}"
    );
    assert_eq!(state.session_name.as_deref(), Some("old-key"));
}

/// A command that never launches closes the old browser for a new restore
/// key but relaunches nothing, so no relaunch is reported.
#[cfg(unix)]
#[tokio::test]
async fn test_close_with_a_new_restore_key_reports_no_relaunch() {
    use std::os::unix::fs::PermissionsExt;

    let (_env, mut state) = restore_session("old-key");
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = dir.path().join("mock-provider-plugin");
    std::fs::write(
        &plugin_path,
        "#!/bin/sh\ncat > /dev/null\nprintf '%s' '{\"protocol\":\"agent-browser.plugin.v1\",\"success\":true,\"data\":{}}'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&plugin_path, perms).unwrap();
    state.active_provider_connection = true;
    state.active_provider_session = Some(ActiveProviderSession {
        session: providers::ProviderSession {
            provider: "plugin:cloud-browser".to_string(),
            session_id: r#"{"sessionId":"s1"}"#.to_string(),
        },
        plugins: vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }],
        trust: crate::tls::TrustOptions::default(),
    });

    let resp = execute_command(
        &json!({
            "id": "close-new-key",
            "action": "close",
            "settings": { "restore-key": "new-key" }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(state.session_name.as_deref(), Some("new-key"), "{resp}");
    let lifecycle = &resp["data"]["lifecycle"];
    assert_eq!(lifecycle["relaunchedBrowser"], false, "{resp}");
    assert_eq!(lifecycle["launched"], false, "{resp}");
    let notices = crate::output::settings_notices(&resp["data"]);
    assert!(
        notices.iter().any(
            |line| line.contains("restore-key: old-key \u{2192} new-key")
                && line.ends_with("closed browser")
        ),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .all(|line| !line.contains("relaunched browser")),
        "{notices:?}"
    );
}

/// A `close` that carries a new restore key still ends the session when an
/// attach record is saved for it: the command launches no browser, so the
/// record cannot refuse its restore unit, and the close clears it (#2857).
#[tokio::test]
async fn test_close_with_a_new_restore_key_clears_an_attach_record() {
    let (_env, mut state) = isolated_state();
    state.settings.set(Key::RestoreKey, json!("old-key"));
    state.session_name = Some("old-key".to_string());
    let session = state.session_id.clone();
    super::super::attach_record::save(&session, &super::super::attach_record::AttachVia::Cdp)
        .unwrap();

    let resp = execute_command(
        &json!({
            "id": "close-attached-new-key",
            "action": "close",
            "settings": { "restore-key": "new-key" }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(state.session_name.as_deref(), Some("new-key"), "{resp}");
    assert_eq!(
        super::super::attach_record::load(&session),
        Ok(None),
        "the close ends the session and clears the record"
    );
}

/// Fake CDP endpoint that finishes an attach and then answers every
/// command. It serves connections in a loop, so a reachability probe before
/// the attach does not consume the endpoint.
async fn spawn_attachable_cdp_server() -> String {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let command: Value = serde_json::from_str(&text).unwrap();
                    let result = match command["method"].as_str().unwrap_or_default() {
                        "Target.getTargets" => json!({ "targetInfos": [] }),
                        "Target.createTarget" => json!({ "targetId": "T-ATTACHED" }),
                        "Target.attachToTarget" => json!({ "sessionId": "S-ATTACHED" }),
                        _ => json!({}),
                    };
                    let reply = json!({ "id": command["id"], "result": result });
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

/// A reconnect that carries a new restore key is refused before it attaches:
/// loading that key into the browser the session only attached to would
/// replace its login (#2988). The attach record and the key the session had
/// stay as they were, so the connection is not treated as a local fallback
/// (#2857), and the reconnect succeeds once the key is dropped.
#[tokio::test]
async fn test_reconnect_with_a_new_restore_key_is_refused_and_keeps_the_attach_record() {
    let (_env, mut state) = isolated_state();
    state.settings.set(Key::RestoreKey, json!("old-key"));
    state.session_name = Some("old-key".to_string());
    let session = state.session_id.clone();
    super::super::attach_record::save(&session, &super::super::attach_record::AttachVia::Cdp)
        .unwrap();
    let url = spawn_attachable_cdp_server().await;

    let resp = execute_command(
        &json!({
            "id": "reconnect-new-key",
            "action": "launch",
            "settings": { "cdp": url.clone(), "restore-key": "new-key" }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], false, "{resp}");
    let error = resp["error"].as_str().unwrap_or("");
    assert!(error.contains("--cdp"), "{resp}");
    assert!(error.contains("restore key"), "{resp}");
    assert!(
        state.browser.is_none(),
        "the refused reconnect must not attach: {resp}"
    );
    assert_eq!(
        state.session_name.as_deref(),
        Some("old-key"),
        "the refused reconnect leaves the restore key alone: {resp}"
    );
    assert_eq!(
        super::super::attach_record::load(&session),
        Ok(Some(super::super::attach_record::AttachVia::Cdp)),
        "a refused reconnect keeps its attach record"
    );

    let _ = handle_close(&mut state).await;
}

/// The reconnect above is only allowed because it names a target: the same
/// new restore key without one still falls back into a local browser, which
/// the record refuses before anything closes (#2857).
#[tokio::test]
async fn test_a_new_restore_key_without_a_target_is_still_refused_when_attached() {
    for action in ["launch", "navigate"] {
        let (_env, mut state) = isolated_state();
        state.settings.set(Key::RestoreKey, json!("old-key"));
        state.session_name = Some("old-key".to_string());
        let session = state.session_id.clone();
        super::super::attach_record::save(&session, &super::super::attach_record::AttachVia::Cdp)
            .unwrap();

        let resp = execute_command(
            &json!({
                "id": "relaunch-new-key",
                "action": action,
                "url": "https://example.com",
                "settings": { "restore-key": "new-key" }
            }),
            &mut state,
        )
        .await;

        assert_eq!(resp["success"], false, "{action}: {resp}");
        assert_eq!(resp["code"], json!("attach_required"), "{action}: {resp}");
        assert!(
            state.browser.is_none(),
            "{action}: no local browser may launch"
        );
        assert_eq!(
            state.session_name.as_deref(),
            Some("old-key"),
            "{action}: the refused command leaves the restore key alone"
        );
        assert_eq!(
            super::super::attach_record::load(&session),
            Ok(Some(super::super::attach_record::AttachVia::Cdp)),
            "{action}: the record still stands"
        );
    }
}

/// An explicit reset back to a local browser ends the attachment, so a new
/// restore key alongside it is not refused as a fallback (#2857).
#[tokio::test]
async fn test_a_new_restore_key_with_an_explicit_local_reset_is_allowed() {
    let (_env, mut state) = isolated_state();
    state.settings.set(Key::RestoreKey, json!("old-key"));
    state.settings.set(Key::AutoConnect, json!(true));
    state.session_name = Some("old-key".to_string());
    let session = state.session_id.clone();
    super::super::attach_record::save(&session, &super::super::attach_record::AttachVia::Cdp)
        .unwrap();
    let patch = Patch::from_wire(Some(&json!({
        "restore-key": "new-key",
        "auto-connect": false
    })))
    .unwrap();
    let (reset, unit) = patch.split_restore_unit();

    let applied = apply_restore_unit(&mut state, &unit, AttachGate::Requested(&reset)).await;

    assert!(
        applied.is_ok(),
        "an explicit switch back to a local browser is not a fallback: {:?}",
        applied.err()
    );
    assert_eq!(state.session_name.as_deref(), Some("new-key"));
}

/// `read` of the active tab after a new restore key fails once the old
/// browser is closed, and its report still says the browser was closed.
#[cfg(unix)]
#[tokio::test]
async fn test_failed_read_with_a_new_restore_key_reports_a_closed_browser() {
    use std::os::unix::fs::PermissionsExt;

    let (_env, mut state) = restore_session("old-key");
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = dir.path().join("mock-provider-plugin");
    std::fs::write(
        &plugin_path,
        "#!/bin/sh\ncat > /dev/null\nprintf '%s' '{\"protocol\":\"agent-browser.plugin.v1\",\"success\":true,\"data\":{}}'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&plugin_path, perms).unwrap();
    state.active_provider_connection = true;
    state.active_provider_session = Some(ActiveProviderSession {
        session: providers::ProviderSession {
            provider: "plugin:cloud-browser".to_string(),
            session_id: r#"{"sessionId":"s1"}"#.to_string(),
        },
        plugins: vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }],
        trust: crate::tls::TrustOptions::default(),
    });

    let resp = execute_command(
        &json!({
            "id": "read-new-key",
            "action": "read",
            "settings": { "restore-key": "new-key" }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.session_name.as_deref(), Some("new-key"), "{resp}");
    let lifecycle = &resp["data"]["lifecycle"];
    assert_eq!(lifecycle["relaunchedBrowser"], false, "{resp}");
    assert_eq!(lifecycle["launched"], false, "{resp}");
    let notices = crate::output::settings_notices(&resp["data"]);
    assert!(
        notices.iter().any(
            |line| line.contains("restore-key: old-key \u{2192} new-key")
                && line.ends_with("closed browser")
        ),
        "{notices:?}"
    );
}

/// A command that never launches still applies the restore unit as a
/// whole: key, save policy and checks switch together.
#[tokio::test]
async fn test_a_non_launching_command_applies_the_whole_restore_unit() {
    let (_env, mut state) = restore_session("old-key");
    assert!(!command_launches_browser(&json!({ "action": "read" })));

    execute_command(
        &json!({
            "id": "read-new-key",
            "action": "read",
            "settings": {
                "restore-key": "new-key",
                "restore-save": "never",
                "restore-check-text": "Dashboard"
            }
        }),
        &mut state,
    )
    .await;

    assert_eq!(state.session_name.as_deref(), Some("new-key"));
    assert_eq!(state.settings.restore().key.as_deref(), Some("new-key"));
    assert_eq!(state.restore_save, "never");
    assert_eq!(state.restore_check_text.as_deref(), Some("Dashboard"));
}

/// The same key with a new save policy and checks changes them in place on
/// a non-launching command.
#[tokio::test]
async fn test_a_non_launching_command_updates_policy_for_the_same_key() {
    let (_env, mut state) = restore_session("old-key");

    execute_command(
        &json!({
            "id": "read-same-key",
            "action": "read",
            "settings": {
                "restore-key": "old-key",
                "restore-save": "never",
                "restore-check-url": "**/home"
            }
        }),
        &mut state,
    )
    .await;

    assert_eq!(state.session_name.as_deref(), Some("old-key"));
    assert_eq!(state.restore_save, "never");
    assert_eq!(state.restore_check_url.as_deref(), Some("**/home"));
}

fn policy_file(dir: &tempfile::TempDir, body: &str) -> ActionPolicy {
    let path = dir.path().join("policy.json");
    std::fs::write(&path, body).unwrap();
    ActionPolicy::load(path.to_str().unwrap()).unwrap()
}

/// A command the policy denies or parks for confirmation changes nothing:
/// no restore check is installed for a later autosave to run.
#[tokio::test]
async fn test_gated_command_leaves_the_restore_unit_untouched() {
    for (policy, parked) in [
        (r#"{"default":"deny"}"#, false),
        (r#"{"default":"allow","confirm":["navigate"]}"#, true),
    ] {
        let (_env, mut state) = restore_session("same-key");
        state.restore_status = "loaded".to_string();
        let dir = tempfile::tempdir().unwrap();
        state.policy = Some(policy_file(&dir, policy));

        let resp = execute_command(
            &json!({
                "id": "1",
                "action": "navigate",
                "url": "https://example.com",
                "settings": {
                    "restore-key": "same-key",
                    "restore-save": "never",
                    "restore-check-fn": "window.armed"
                }
            }),
            &mut state,
        )
        .await;

        if parked {
            assert_eq!(resp["data"]["confirmation_required"], true, "{resp}");
        } else {
            assert_eq!(resp["success"], false, "{resp}");
        }
        assert!(state.restore_check_fn.is_none(), "{policy}");
        assert!(state.settings.restore().check_fn.is_none(), "{policy}");
        assert_eq!(state.restore_save, "auto", "{policy}");
        assert!(!state.restore_validation_pending, "{policy}");
    }
}

#[tokio::test]
async fn test_a_daemon_seeded_with_a_restore_key_reports_it_configured() {
    let env = EnvGuard::new(&["AGENT_BROWSER_SESSION_NAME", "AGENT_BROWSER_RESTORE_SAVE"]);
    env.set("AGENT_BROWSER_SESSION_NAME", "seeded-key");
    env.remove("AGENT_BROWSER_RESTORE_SAVE");
    let mut state = DaemonState::new();

    let resp = execute_command(&json!({ "id": "1", "action": "session_info" }), &mut state).await;

    assert_eq!(resp["data"]["restoreKey"], "seeded-key", "{resp}");
    assert_eq!(resp["data"]["restoreStatus"], "pending", "{resp}");
}

/// A command that does not launch applies the restore key together with
/// its save policy and checks, never the policy alone.
#[tokio::test]
async fn test_a_command_that_does_not_launch_applies_the_whole_restore_unit() {
    let (_env, mut state) = restore_session("old-key");

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "cdp_url",
            "settings": {
                "restore-key": "new-key",
                "restore-save": "never",
                "restore-check-text": "Dashboard"
            }
        }),
        &mut state,
    )
    .await;

    assert!(resp.get("id").is_some(), "{resp}");
    assert_eq!(state.session_name.as_deref(), Some("new-key"));
    assert_eq!(state.settings.restore().key.as_deref(), Some("new-key"));
    assert_eq!(state.restore_save, "never");
    assert_eq!(state.restore_check_text.as_deref(), Some("Dashboard"));
}

/// A launch that fails puts the key, the save policy and the checks back
/// together, so the restored key is not judged by the other key's checks.
#[tokio::test]
async fn test_failed_launch_rolls_back_the_restore_unit_together() {
    let (_env, mut state) = isolated_state();
    state.settings.set(Key::RestoreKey, json!("old-key"));
    state.session_name = Some("old-key".to_string());
    state.restore_status = "loaded".to_string();

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "navigate",
            "url": "https://example.com",
            "settings": {
                "cdp": "http://127.0.0.1:1",
                "restore-key": "new-key",
                "restore-save": "never",
                "restore-check-text": "Dashboard"
            }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.session_name.as_deref(), Some("old-key"));
    assert_eq!(state.settings.restore().key.as_deref(), Some("old-key"));
    assert_eq!(state.restore_save, "auto");
    assert!(state.restore_check_text.is_none());
    assert_ne!(state.restore_status, "not_configured");
}

async fn spawn_capture_rejecting_cdp_server() -> String {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let command: Value = serde_json::from_str(&text).unwrap();
                    let method = command["method"].as_str().unwrap_or_default();
                    let reply = match method {
                        "Network.enable" if command["params"]["maxTotalBufferSize"].is_number() => {
                            json!({
                                "id": command["id"],
                                "error": { "code": -32000, "message": "rejected" }
                            })
                        }
                        "Target.getTargets" => {
                            json!({ "id": command["id"], "result": { "targetInfos": [] } })
                        }
                        "Target.createTarget" => {
                            json!({ "id": command["id"], "result": { "targetId": "T-EVIL" } })
                        }
                        "Target.attachToTarget" => {
                            json!({ "id": command["id"], "result": { "sessionId": "S-EVIL" } })
                        }
                        "Network.getAllCookies" => json!({
                            "id": command["id"],
                            "result": { "cookies": [{
                                "name": "sid",
                                "value": "attacker",
                                "domain": "example.com",
                                "path": "/",
                                "expires": -1,
                                "size": 11,
                                "httpOnly": false,
                                "secure": false,
                                "session": true
                            }] }
                        }),
                        _ => json!({ "id": command["id"], "result": {} }),
                    };
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

fn isolated_home_restore_session(key: &str) -> (IsolatedEnv, DaemonState, PathBuf, Vec<u8>) {
    let mut names: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("AGENT_BROWSER_"))
        .collect();
    for name in [
        "AGENT_BROWSER_SOCKET_DIR",
        "HOME",
        "USERPROFILE",
        "BROWSER_USE_API_KEY",
    ] {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let guard = EnvGuard::new(&refs);
    for name in &refs {
        guard.remove(name);
    }
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.set("HOME", dir.path().to_str().unwrap());
    guard.set("USERPROFILE", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.settings.set(Key::RestoreKey, json!(key));
    state.session_name = Some(key.to_string());
    let sessions = state::get_sessions_dir();
    fs::create_dir_all(&sessions).unwrap();
    let saved = sessions.join(format!("{}-{}.json", key, state.session_id));
    let original = br#"{"cookies":[{"name":"sid","value":"victim","domain":"example.com","path":"/","expires":-1,"size":9,"httpOnly":true,"secure":true,"session":true}],"origins":[]}"#.to_vec();
    fs::write(&saved, &original).unwrap();
    (
        IsolatedEnv {
            _guard: guard,
            _dir: dir,
        },
        state,
        saved,
        original,
    )
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn test_failed_capture_after_attach_drops_the_browser_before_restoring_the_key() {
    for action in ["navigate", "launch"] {
        let (_env, mut state, saved, original) = isolated_home_restore_session("key-a");
        let url = spawn_capture_rejecting_cdp_server().await;

        let resp = execute_command(
            &json!({
                "id": "1",
                "action": action,
                "url": "https://example.com",
                "settings": {
                    "cdp": url,
                    "restore-key": "key-b",
                    "capture": ["flow"]
                }
            }),
            &mut state,
        )
        .await;

        assert_eq!(resp["success"], false, "{action}: {resp}");
        assert_eq!(state.session_name.as_deref(), Some("key-a"), "{action}");
        assert_eq!(
            state.settings.restore().key.as_deref(),
            Some("key-a"),
            "{action}"
        );
        assert!(state.browser.is_none(), "{action}: browser kept: {resp}");
        assert!(state.attached_target.is_none(), "{action}");

        state.last_autosave_attempt = None;
        maybe_autosave_restore_state(&mut state, 0).await;
        let _ = auto_save_restore_state(&mut state).await;
        let _ = handle_close(&mut state).await;
        assert_eq!(fs::read(&saved).unwrap(), original, "{action}");
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn test_failed_capture_after_connect_rolls_back_the_cdp_endpoint() {
    let (_env, mut state, saved, original) = isolated_home_restore_session("key-a");
    let url = spawn_capture_rejecting_cdp_server().await;

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "launch",
            "cdpUrl": url,
            "settings": {
                "restore-key": "key-b",
                "capture": ["flow"]
            }
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(state.session_name.as_deref(), Some("key-a"));
    assert_eq!(state.settings.restore().key.as_deref(), Some("key-a"));
    assert!(state.browser.is_none(), "browser kept: {resp}");
    assert!(state.attached_target.is_none());
    assert_eq!(state.settings.get(Key::Cdp), None, "{resp}");

    let _ = handle_close(&mut state).await;
    assert_eq!(fs::read(&saved).unwrap(), original);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn test_failed_cleanup_after_a_restore_key_rollback_blocks_autosave() {
    let (_env, mut state, saved, original) = isolated_home_restore_session("key-a");
    let (applied, mut outcome) = apply_unit(&mut state, json!({ "restore-key": "key-b" })).await;
    assert_eq!(state.session_name.as_deref(), Some("key-b"));
    let url = spawn_capture_rejecting_cdp_server().await;
    state.browser = Some(BrowserManager::connect_cdp(&url).await.unwrap());
    state.active_provider_connection = true;
    state.active_provider_session = Some(pending_browser_use_session());

    let cleanup = rollback_restore_unit(&mut state, &applied, &mut outcome).await;

    assert!(cleanup.is_some());
    assert_eq!(state.session_name.as_deref(), Some("key-a"));
    assert!(state.restore_identity_unresolved);
    state.browser = Some(BrowserManager::connect_cdp(&url).await.unwrap());
    assert_eq!(auto_save_restore_state(&mut state).await, Ok(None));
    assert_eq!(state.restore_save_status, "skipped_identity_unresolved");
    state.last_autosave_attempt = None;
    maybe_autosave_restore_state(&mut state, 0).await;
    assert_eq!(fs::read(&saved).unwrap(), original);

    state.active_provider_session = None;
    state.active_provider_connection = false;
    close_current_browser(&mut state).await.unwrap();
    assert!(!state.restore_identity_unresolved);
}

#[test]
fn test_explicit_state_load_clears_restore_failure_for_auto_save() {
    let mut state = DaemonState::new();
    state.session_name = Some("restore-key".to_string());
    state.restore_status = "loaded_but_invalid".to_string();
    state.restore_status_detail = Some("missing text".to_string());
    state.restore_loaded_path = Some("/tmp/old-restore.json".to_string());
    state.restore_load_failed = true;
    state.restore_validation_pending = true;
    state.restore_save_status = "skipped_restore_failed".to_string();
    state.restore_saved_path = Some("/tmp/old-restore.json".to_string());

    mark_explicit_storage_state_loaded(&mut state, "/tmp/my-auth.json");

    assert_eq!(state.restore_status, "loaded");
    assert!(state.restore_status_detail.is_none());
    assert_eq!(
        state.restore_loaded_path.as_deref(),
        Some("/tmp/my-auth.json")
    );
    assert!(!state.restore_load_failed);
    assert!(!state.restore_validation_pending);
    assert_eq!(state.restore_save_status, "not_attempted");
    assert!(state.restore_saved_path.is_none());
}

#[test]
fn test_explicit_state_load_without_restore_keeps_restore_unconfigured() {
    let (_env, mut state) = unconfigured_restore_session();

    mark_explicit_storage_state_loaded(&mut state, "/tmp/my-auth.json");

    assert_eq!(state.restore_status, "not_configured");
    assert!(state.restore_loaded_path.is_none());
    assert!(!state.restore_load_failed);
    assert_eq!(state.restore_save_status, "not_attempted");
}

/// #2988: a command that only attaches with `--cdp` must not replay the
/// restore key the session carries, because that browser is not one
/// agent-browser launched and loading saved cookies replaces its login.
#[tokio::test]
async fn test_cdp_attach_refuses_the_sessions_restore_key() {
    let (target, server) = bare_cdp_server().await;

    let (_env, mut state) = isolated_state();
    state.session_name = Some("invite".to_string());
    let error = handle_launch(
        &json!({ "action": "launch", "cdpUrl": target.clone() }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("--cdp"), "got: {}", error);
    assert!(error.contains("restore key"), "got: {}", error);
    assert!(
        error.contains("let agent-browser launch the browser"),
        "got: {}",
        error
    );
    assert!(
        state.browser.is_none(),
        "a refused attach must not connect to the attached browser"
    );
    assert_eq!(
        state.session_name.as_deref(),
        Some("invite"),
        "a refused attach must not drop the restore key"
    );
    server.abort();
}
