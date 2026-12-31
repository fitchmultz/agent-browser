use super::super::*;
use super::support::{isolated_state, mock_cdp, patch_with, set_to, tab_page};
use crate::session_settings::{FsStore, MemStore, SecurityView, StoreError};
use crate::test_utils::EnvGuard;
use std::sync::atomic::AtomicUsize;

#[tokio::test]
async fn cdp_url_without_browser_does_not_launch() {
    let mut state = super::super::DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;

    let response = super::super::execute_command(
        &serde_json::json!({ "id": "cdp", "action": "cdp_url" }),
        &mut state,
    )
    .await;

    assert_eq!(response["success"], false);
    assert_eq!(response["error"], "Browser not launched");
    assert!(state.browser.is_none());
}

#[test]
fn test_browser_metadata_from_version_parses_product() {
    let metadata = browser_metadata_from_version(&json!({
        "product": "HeadlessChrome/123.0.6312.0"
    }))
    .unwrap();

    assert_eq!(metadata["name"], "HeadlessChrome");
    assert_eq!(metadata["version"], "123.0.6312.0");
}

#[tokio::test]
async fn test_execute_command_reports_cdp_connection_context() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_CDP"]);
    guard.remove("AGENT_BROWSER_CDP");
    let mut state = DaemonState::new();
    state.settings.set(Key::Cdp, json!("invalid-cdp-target"));
    let cmd = json!({ "action": "snapshot", "id": "cdp-error-context" });

    let result = execute_command(&cmd, &mut state).await;

    assert_eq!(result["success"], false);
    assert!(result["error"]
        .as_str()
        .unwrap()
        .starts_with("CDP connection failed: Invalid endpoint."));
}

/// A store that counts saves and can start failing them.
struct FlakyStore {
    inner: MemStore,
    saves: AtomicUsize,
    fail_from: usize,
}

impl FlakyStore {
    fn new(fail_from: usize) -> Arc<FlakyStore> {
        Arc::new(FlakyStore {
            inner: MemStore::default(),
            saves: AtomicUsize::new(0),
            fail_from,
        })
    }

    fn counting() -> Arc<FlakyStore> {
        FlakyStore::new(usize::MAX)
    }

    fn saves(&self) -> usize {
        self.saves.load(Ordering::SeqCst)
    }
}

impl Store for FlakyStore {
    fn load(&self) -> Result<Option<SecurityView>, StoreError> {
        self.inner.load()
    }

    fn save(&self, view: &SecurityView) -> Result<(), StoreError> {
        let attempt = self.saves.fetch_add(1, Ordering::SeqCst);
        if attempt >= self.fail_from {
            return Err(StoreError::PersistFailed("disk full".to_string()));
        }
        self.inner.save(view)
    }

    fn clear(&self) -> Result<(), StoreError> {
        self.inner.clear()
    }
}

fn write_private(path: &std::path::Path, contents: &str) {
    fs::write(path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// A daemon start for `session`: the settings come from `store`, as in
/// `run_daemon`.
fn boot_state(store: Arc<dyn Store>, session: &str) -> DaemonState {
    let settings = Running::boot(store.as_ref(), session).unwrap();
    DaemonState::with_store(settings, store)
}

fn domains(list: &[&str]) -> (Key, Requested) {
    set_to(Key::AllowedDomains, json!(list))
}

fn security_patch(policy_path: &str) -> Patch {
    patch_with(vec![
        domains(&["example.com"]),
        set_to(Key::ActionPolicy, json!(policy_path)),
        set_to(Key::ConfirmActions, json!("navigate,click")),
    ])
}

#[tokio::test]
async fn test_a_stored_empty_domain_list_restores_as_no_filter() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    write_private(&dir.path().join("s.settings"), r#"{"allowedDomains":[]}"#);
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));

    let state = boot_state(store, "s");

    assert!(state.domain_filter.read().await.is_none());
}

#[tokio::test]
async fn test_a_respawned_daemon_keeps_the_filter_policy_and_confirm_categories() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("policy.json");
    fs::write(&policy, r#"{"default":"deny"}"#).unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    let mut first = DaemonState::with_store(Running::defaults(), store.clone());
    let patch = security_patch(policy.to_str().unwrap());
    apply_settings_patch(&mut first, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    drop(first);

    // A new process over the same files, with no flags and an empty env.
    let second = boot_state(store.clone(), "s");

    assert_eq!(current_allowed_domains(&second).await, vec!["example.com"]);
    assert!(second.policy.is_some(), "the action policy is back");
    assert!(
        second.confirm_actions.is_some(),
        "the confirm categories are back"
    );
    assert_eq!(
        second.settings.security().action_policy_path.as_deref(),
        policy.to_str(),
        "the policy path is kept as given"
    );
}

#[tokio::test]
async fn test_a_respawned_daemon_still_rejects_state_while_the_filter_is_active() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    let mut first = DaemonState::with_store(Running::defaults(), store.clone());
    apply_settings_patch(
        &mut first,
        &patch_with(vec![domains(&["example.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    drop(first);

    let mut second = boot_state(store, "s");

    let replay = ensure_state_replay_supported_by_active_domain_filter(&second, "state load")
        .await
        .unwrap_err();
    assert!(
        replay.contains("--allowed-domains is not supported"),
        "{replay}"
    );
    let launch = json!({ "action": "launch", "storageState": "/tmp/s.json" });
    let err = handle_launch(&launch, &mut second).await.unwrap_err();
    assert!(
        err.contains("--allowed-domains is not supported with --state"),
        "{err}"
    );
}

#[tokio::test]
async fn test_a_restart_without_close_keeps_the_stored_settings() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    let mut first = boot_state(store.clone(), "s");
    apply_settings_patch(
        &mut first,
        &patch_with(vec![domains(&["example.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();

    // Idle expiry, a crash and a kill all end the process without `close`.
    drop(first);
    drop(boot_state(store.clone(), "s"));
    let third = boot_state(store.clone(), "s");

    assert_eq!(current_allowed_domains(&third).await, vec!["example.com"]);
    assert!(dir.path().join("s.settings").exists());
}

#[tokio::test]
async fn close_session_keeps_the_pin_until_explicit_close() {
    let (_env, mut state) = isolated_state();
    let mut binding = tab_binding::TabBinding {
        target_id: "tab-1".into(),
        url: "about:blank".into(),
        pinned: true,
    };
    tab_binding::save(&state.session_id, &binding).unwrap();

    close_session(&mut state, false).await.unwrap();
    assert_eq!(
        tab_binding::load(&state.session_id).unwrap(),
        Some(binding.clone())
    );

    close_session(&mut state, true).await.unwrap();
    binding.pinned = false;
    assert_eq!(tab_binding::load(&state.session_id).unwrap(), Some(binding));
}

#[tokio::test]
async fn test_close_clears_the_stored_settings() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    let mut first = boot_state(store.clone(), "s");
    apply_settings_patch(
        &mut first,
        &patch_with(vec![domains(&["example.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    assert!(dir.path().join("s.settings").exists());

    let reply = handle_close(&mut first).await.unwrap();

    assert_eq!(reply["closed"], true, "{reply}");
    assert!(reply.get("settingsClearError").is_none(), "{reply}");
    assert!(!dir.path().join("s.settings").exists());
    let next = boot_state(store, "s");
    assert!(next.domain_filter.read().await.is_none());
}

#[tokio::test]
async fn test_the_internal_shutdown_of_a_restart_keeps_the_stored_settings() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    let mut first = boot_state(store.clone(), "s");
    apply_settings_patch(
        &mut first,
        &patch_with(vec![domains(&["example.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();

    // What ensure_daemon sends before it starts a replacement daemon.
    let resp = execute_command(
        &json!({ "id": "restart-close", "action": INTERNAL_DAEMON_SHUTDOWN_ACTION }),
        &mut first,
    )
    .await;

    assert_eq!(resp["success"], true, "{resp}");
    assert!(dir.path().join("s.settings").exists());
    let next = boot_state(store, "s");
    assert_eq!(current_allowed_domains(&next).await, vec!["example.com"]);
}

/// A state holding an allowlist and a policy file with `policy`.
async fn contained_state_with_policy(
    dir: &std::path::Path,
    policy: &str,
) -> (DaemonState, Arc<dyn Store>) {
    let file = dir.join("policy.json");
    fs::write(&file, policy).unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir, "s"));
    let mut state = boot_state(store.clone(), "s");
    let patch = patch_with(vec![
        domains(&["example.com"]),
        set_to(Key::ActionPolicy, json!(file.to_str().unwrap())),
    ]);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    (state, store)
}

#[tokio::test]
async fn test_a_close_denied_by_policy_keeps_the_stored_settings() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let (mut state, _) = contained_state_with_policy(dir.path(), r#"{"deny":["close"]}"#).await;

    let resp = execute_command(&json!({ "id": "1", "action": "close" }), &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert!(dir.path().join("s.settings").exists());
}

#[tokio::test]
async fn test_a_close_parked_for_confirmation_keeps_the_settings_until_confirmed() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let (mut state, _) = contained_state_with_policy(dir.path(), r#"{"confirm":["close"]}"#).await;

    let parked = execute_command(&json!({ "id": "1", "action": "close" }), &mut state).await;
    assert_eq!(parked["data"]["confirmation_required"], true, "{parked}");
    assert!(dir.path().join("s.settings").exists());

    let confirmed = execute_command(&json!({ "id": "2", "action": "confirm" }), &mut state).await;
    assert_eq!(confirmed["success"], true, "{confirmed}");
    assert!(!dir.path().join("s.settings").exists());
}

#[tokio::test]
async fn test_close_clears_a_file_the_daemon_could_not_read() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    write_private(&dir.path().join("s.settings"), "{not json");
    assert!(Running::boot(store.as_ref(), "s").is_err());
    let mut state = DaemonState::with_store(Running::defaults(), store.clone());

    handle_close(&mut state).await.unwrap();

    assert!(Running::boot(store.as_ref(), "s").is_ok());
}

#[tokio::test]
async fn test_an_unchanged_value_does_not_write() {
    let (_env, _) = isolated_state();
    let store = FlakyStore::counting();
    let mut state = DaemonState::with_store(Running::defaults(), store.clone());
    let patch = patch_with(vec![domains(&["example.com"])]);

    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(store.saves(), 1);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    apply_settings_patch(&mut state, &Patch::default(), SettingsPass::Launch)
        .await
        .unwrap();
    let other = patch_with(vec![set_to(Key::UserAgent, json!("ua"))]);
    apply_settings_patch(&mut state, &other, SettingsPass::Launch)
        .await
        .unwrap();

    assert_eq!(store.saves(), 1, "only the first change was written");
}

#[tokio::test]
async fn test_a_launch_rejected_for_containment_restores_the_stored_value() {
    let (_env, _) = isolated_state();
    let store = FlakyStore::counting();
    let mut state = DaemonState::with_store(Running::defaults(), store.clone());
    apply_settings_patch(
        &mut state,
        &patch_with(vec![domains(&["a.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    let cmd = json!({
        "action": "launch",
        "cdpUrl": "ws://127.0.0.1:9222/devtools/browser/test",
        "allowedDomains": ["b.com"]
    });

    assert!(handle_launch(&cmd, &mut state).await.is_err());

    assert_eq!(current_allowed_domains(&state).await, vec!["a.com"]);
    let stored = store.load().unwrap().unwrap();
    assert_eq!(stored.allowed_domains, Some(vec!["a.com".to_string()]));
}

#[tokio::test]
async fn test_a_failed_launch_that_is_not_a_rejection_keeps_the_new_stored_value() {
    let (_env, _) = isolated_state();
    let store = FlakyStore::counting();
    let mut state = DaemonState::with_store(Running::defaults(), store.clone());
    let cmd = json!({
        "action": "launch",
        "executablePath": "/nonexistent/chrome",
        "allowedDomains": ["example.com"]
    });

    assert!(handle_launch(&cmd, &mut state).await.is_err());

    let stored = store.load().unwrap().unwrap();
    assert_eq!(
        stored.allowed_domains,
        Some(vec!["example.com".to_string()])
    );
}

#[tokio::test]
async fn test_a_rejection_reports_a_stored_value_that_could_not_be_restored() {
    let (_env, _) = isolated_state();
    let store = FlakyStore::new(2);
    let mut state = DaemonState::with_store(Running::defaults(), store.clone());
    apply_settings_patch(
        &mut state,
        &patch_with(vec![domains(&["a.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();
    let cmd = json!({
        "action": "launch",
        "cdpUrl": "ws://127.0.0.1:9222/devtools/browser/test",
        "allowedDomains": ["b.com"]
    });

    let err = handle_launch(&cmd, &mut state).await.unwrap_err();

    // Save 0 (a.com) and save 1 (b.com) succeed; the restore (save 2) fails.
    assert!(
        err.contains("the stored security settings could not be restored")
            && err.contains("disk full"),
        "{err}"
    );
    assert_eq!(store.saves(), 3, "the restore was attempted");
    assert_eq!(current_allowed_domains(&state).await, vec!["a.com"]);
}

#[tokio::test]
async fn test_an_empty_list_is_rejected_and_the_filter_is_kept() {
    let (_env, _) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(dir.path(), "s"));
    let mut first = boot_state(store.clone(), "s");
    apply_settings_patch(
        &mut first,
        &patch_with(vec![domains(&["example.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();

    let err = apply_settings_patch(
        &mut first,
        &patch_with(vec![domains(&[])]),
        SettingsPass::Launch,
    )
    .await
    .err()
    .expect("empty allowlist must be rejected");
    assert_eq!(err, network::EMPTY_ALLOWED_DOMAINS_ERROR);
    assert_eq!(current_allowed_domains(&first).await, vec!["example.com"]);
    drop(first);

    let second = boot_state(store, "s");
    assert_eq!(current_allowed_domains(&second).await, vec!["example.com"]);
}

#[tokio::test]
async fn test_a_failing_store_leaves_the_session_untouched() {
    let (_env, _) = isolated_state();
    let store = FlakyStore::new(0);
    let mut state = DaemonState::with_store(Running::defaults(), store.clone());
    let before = state.settings.clone();

    let err = apply_settings_patch(&mut state, &security_patch("/p.json"), SettingsPass::Launch)
        .await
        .err()
        .expect("the write fails");

    assert!(err.contains("disk full"), "{err}");
    assert!(state.domain_filter.read().await.is_none());
    assert!(state.policy.is_none());
    assert!(state.confirm_actions.is_none());
    assert_eq!(state.settings, before);
    assert_eq!(store.load().unwrap(), None);
}

#[tokio::test]
async fn test_a_failing_store_restores_the_pin_binding_written_before_it() {
    use crate::native::tab_binding::{load, save, TabBinding};
    let (_env, _) = isolated_state();
    let mut state = DaemonState::with_store(Running::defaults(), FlakyStore::new(0));
    let session = state.session_id.clone();
    save(
        &session,
        &TabBinding {
            target_id: "ABCDEF0123456789".to_string(),
            url: "https://example.com".to_string(),
            pinned: false,
        },
    )
    .unwrap();
    let before = state.settings.clone();
    let patch = patch_with(vec![
        set_to(Key::PinTab, json!(true)),
        set_to(Key::ActionPolicy, json!("/p.json")),
    ]);

    let err = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .err()
        .expect("the store write fails");

    assert!(err.contains("disk full"), "{err}");
    assert!(!load(&session).unwrap().unwrap().pinned, "pin write undone");
    assert!(!state.pin_tab);
    assert_eq!(state.settings, before);
}

#[tokio::test]
async fn test_a_failing_store_fails_the_command_before_it_runs() {
    let (_env, _) = isolated_state();
    let mut state = DaemonState::with_store(Running::defaults(), FlakyStore::new(0));
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": { "allowed-domains": ["example.com"] }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert!(
        resp["error"].as_str().unwrap().contains("disk full"),
        "{resp}"
    );
    assert!(state.domain_filter.read().await.is_none());
}

#[tokio::test]
async fn test_stores_in_other_namespaces_do_not_leak_settings() {
    let (_env, _) = isolated_state();
    let one = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::new(one.path(), "s"));
    let mut state = boot_state(store, "s");
    apply_settings_patch(
        &mut state,
        &patch_with(vec![domains(&["example.com"])]),
        SettingsPass::Launch,
    )
    .await
    .unwrap();

    let elsewhere = boot_state(Arc::new(FsStore::new(other.path(), "s")), "s");
    let sibling = boot_state(Arc::new(FsStore::new(one.path(), "t")), "t");

    assert!(elsewhere.domain_filter.read().await.is_none());
    assert!(sibling.domain_filter.read().await.is_none());
}

#[test]
fn error_response_codes_and_plain_errors() {
    let plain = error_response("cmd-2", "Something went wrong");
    assert_eq!(plain["id"], "cmd-2");
    assert_eq!(plain["success"], false);
    assert_eq!(plain["error"], "Something went wrong");
    assert!(plain.get("code").is_none());

    let tab_gone_err = format!(
        "{} bound tab is gone (target ABC). Run `agent-browser tab new <url>`",
        crate::native::browser::TAB_GONE_PREFIX
    );
    let tab_gone = error_response("cmd-3", &tab_gone_err);
    assert_eq!(tab_gone["success"], false);
    assert_eq!(tab_gone["code"], "tab_gone");

    let webmcp_err = webmcp::unsupported_error("active backend is lightpanda");
    let webmcp_resp = error_response("cmd-webmcp", &webmcp_err);
    assert_eq!(webmcp_resp["success"], false);
    assert_eq!(webmcp_resp["code"], webmcp::ERR_UNSUPPORTED);
    assert!(webmcp_err.contains("current agent-browser-managed Chrome"));
    assert!(webmcp_err.contains("without --no-webmcp"));
    assert!(webmcp_err.contains("active backend is lightpanda"));
}

#[test]
fn daemon_state_new_defaults_and_env_seeding() {
    let vars = [
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_SESSION_NAME",
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_RESTORE_SAVE",
        "AGENT_BROWSER_DEFAULT_TIMEOUT",
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_NO_AUTO_DIALOG",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_POLICY",
        "AGENT_BROWSER_PIN_TAB",
    ];
    let guard = EnvGuard::new(&vars);
    for var in vars {
        guard.remove(var);
    }

    let defaults = DaemonState::new();
    assert!(defaults.browser.is_none());
    assert!(defaults.domain_filter.try_read().unwrap().is_none());
    assert_eq!(defaults.session_id, "default");
    assert_eq!(defaults.default_timeout_ms, 25_000);
    assert!(defaults.auto_dialog);

    let policy_dir = tempfile::tempdir().unwrap();
    let policy_path = policy_dir.path().join("policy.json");
    fs::write(
        &policy_path,
        r#"{"default": "allow", "deny": ["evaluate"]}"#,
    )
    .unwrap();
    guard.set("AGENT_BROWSER_ACTION_POLICY", policy_path.to_str().unwrap());
    guard.set("AGENT_BROWSER_ALLOWED_DOMAINS", "a.test, *.b.test");
    guard.set("AGENT_BROWSER_SESSION_NAME", "work");
    guard.set("AGENT_BROWSER_RESTORE_SAVE", "never");
    guard.set("AGENT_BROWSER_DEFAULT_TIMEOUT", "7000");
    guard.set("AGENT_BROWSER_ENGINE", "lightpanda");
    guard.set("AGENT_BROWSER_NO_AUTO_DIALOG", "1");
    guard.set("AGENT_BROWSER_CONFIRM_ACTIONS", "click,fill");

    let seeded = DaemonState::new();
    assert_eq!(seeded.session_name.as_deref(), Some("work"));
    assert_eq!(seeded.restore_save, "never");
    assert_eq!(seeded.default_timeout_ms, 7000);
    assert_eq!(seeded.engine, "lightpanda");
    assert!(!seeded.auto_dialog);
    let policy = seeded.policy.as_ref().expect("action policy");
    assert!(matches!(policy.check("evaluate"), PolicyResult::Deny(_)));
    assert_eq!(policy.check("click"), PolicyResult::Allow);
    let confirm = seeded.confirm_actions.as_ref().expect("confirm actions");
    assert!(confirm.requires_confirmation("click"));
    assert!(!confirm.requires_confirmation("navigate"));
    let filter = seeded.domain_filter.try_read().unwrap();
    let filter = filter.as_ref().expect("domain filter");
    assert!(filter.is_allowed("a.test"));
    assert!(filter.is_allowed("x.b.test"));
    assert!(!filter.is_allowed("c.test"));

    guard.set("AGENT_BROWSER_DEFAULT_TIMEOUT", "not-a-number");
    assert_eq!(DaemonState::new().default_timeout_ms, 25_000);
}

#[test]
fn launch_options_from_env_cases() {
    let vars = [
        "AGENT_BROWSER_HEADED",
        "AGENT_BROWSER_HIDE_SCROLLBARS",
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_ARGS",
        "AGENT_BROWSER_WEBGPU",
    ];
    let guard = EnvGuard::new(&vars);
    for var in vars {
        guard.remove(var);
    }

    let defaults = Running::from_env().launch_options();
    assert!(defaults.headless);
    assert!(defaults.args.is_empty());
    assert!(!defaults.allow_file_access);
    assert!(defaults.hide_scrollbars);
    assert!(!defaults.restrict_webrtc);
    assert!(!defaults.webgpu);

    guard.set("AGENT_BROWSER_HEADED", "1");
    guard.set("AGENT_BROWSER_HIDE_SCROLLBARS", "false");
    guard.set("AGENT_BROWSER_WEBGPU", "1");
    guard.set(
        "AGENT_BROWSER_ARGS",
        "--disable-features=HttpsUpgrades,Translate,--no-first-run\n--window-size=1280,720",
    );
    let configured = Running::from_env().launch_options();
    assert!(!configured.headless);
    assert!(!configured.hide_scrollbars);
    assert!(configured.webgpu);
    assert_eq!(
        configured.args,
        vec![
            "--disable-features=HttpsUpgrades,Translate",
            "--no-first-run",
            "--window-size=1280,720",
        ]
    );
}

#[test]
fn auto_launch_error_context_cases() {
    assert_eq!(
        auto_launch_error_context(&Connection::Cdp("invalid-cdp-target".into()), None),
        "CDP connection failed"
    );
    assert_eq!(
        auto_launch_error_context(&Connection::Local, None),
        "Auto-launch failed"
    );
    assert_eq!(
        auto_launch_error_context(&Connection::Cdp("9333".into()), Some("firefox")),
        "Firefox attach failed"
    );
}

#[tokio::test]
async fn execute_unknown_and_empty_actions_return_not_implemented() {
    let (_env, mut state) = isolated_state();
    let (client, _) = mock_cdp(|_| Ok(json!({}))).await;
    let mut browser = BrowserManager::for_test(client, "ws://mock".to_string());
    browser.add_page(tab_page(1, "page"));
    state.browser = Some(browser);

    for (cmd, expected) in [
        (
            json!({ "action": "unknown_action_xyz", "id": "test-1" }),
            "Not yet implemented: unknown_action_xyz",
        ),
        (json!({ "id": "test-2" }), "Not yet implemented: "),
    ] {
        let result = execute_command(&cmd, &mut state).await;
        assert_eq!(result["success"], false, "{result}");
        assert_eq!(result["error"].as_str(), Some(expected), "{result}");
    }
}

#[tokio::test]
async fn state_list_via_actions_returns_array() {
    let (_env, mut state) = isolated_state();
    let result = execute_command(&json!({ "action": "state_list", "id": "s1" }), &mut state).await;
    assert_eq!(result["success"], true);
    assert!(result["data"]["files"].is_array());
}

#[test]
fn write_extensions_file_from_paths_explicit_and_env_fallback() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_EXTENSIONS"]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.set("AGENT_BROWSER_EXTENSIONS", "/env/ext");

    let extensions = vec![
        " /plugin/ext ".to_string(),
        String::new(),
        "/plugin/other".to_string(),
    ];
    write_extensions_file_from_paths("metadata-test", &Running::from_env(), Some(&extensions));
    assert_eq!(
        fs::read_to_string(extensions_file_path("metadata-test")).unwrap(),
        "/plugin/ext,/plugin/other"
    );

    write_extensions_file_from_paths("metadata-env-test", &Running::from_env(), None);
    assert_eq!(
        fs::read_to_string(extensions_file_path("metadata-env-test")).unwrap(),
        "/env/ext"
    );
}
