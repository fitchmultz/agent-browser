use super::super::*;
use super::support::{bare_cdp_server, isolated_state};
use crate::native::bidi::session::tests::{fake_session, fake_session_dead};
use crate::test_utils::EnvGuard;

#[test]
fn test_bidi_attach_does_not_persist_an_inferred_engine() {
    let attached = AttachedTarget::BiDi("9333".to_string());
    let reconnect = resolve_launch_target(&json!({ "action": "launch" }), Some(&attached)).unwrap();
    assert_eq!(reconnect, json!({ "action": "launch", "cdpUrl": "9333" }));
    assert_eq!(
        launch_envelope_patch(&reconnect, None)
            .unwrap()
            .get(Key::Engine),
        None
    );
    assert!(launch_targets_bidi(None, Some(&attached)));
    assert!(launch_targets_bidi(
        Some("firefox"),
        Some(&AttachedTarget::CdpPort(9333))
    ));
    assert!(!launch_targets_bidi(Some("chrome"), Some(&attached)));
    let configured =
        launch_envelope_patch(&json!({ "action": "launch", "engine": "firefox" }), None).unwrap();
    assert_eq!(configured.value(Key::Engine), Some(&json!("firefox")));

    let chrome = json!({ "action": "launch", "cdpPort": 9333 });
    let patch = launch_envelope_patch(&chrome, None).unwrap();
    assert_eq!(patch.get(Key::Engine), None);
}

#[tokio::test]
async fn test_chrome_launch_replaces_an_inferred_firefox_attachment() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Cdp, json!("9333"));
    state.attached_target = Some(AttachedTarget::BiDi("9333".to_string()));
    state.engine = "firefox".to_string();
    let reconnect = resolve_launch_target(
        &json!({ "action": "launch" }),
        state.attached_target.as_ref(),
    )
    .unwrap();
    let reconnect_patch = launch_envelope_patch(&reconnect, None).unwrap();
    apply_settings_patch(&mut state, &reconnect_patch, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(state.settings.engine(), None);
    let (target, server) = bare_cdp_server().await;

    let result = handle_launch(
        &json!({ "action": "launch", "cdpUrl": target.clone() }),
        &mut state,
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(state.attached_target, Some(AttachedTarget::CdpUrl(target)));
    assert_eq!(state.settings.engine(), None);
    assert_eq!(state.engine, "chrome");
    server.abort();
}

#[test]
fn test_firefox_attach_target_keeps_an_explicit_engine_switch() {
    let target = AttachedTarget::BiDi("9333".to_string());
    let command = json!({ "action": "launch", "engine": "chrome" });
    assert_eq!(
        resolve_launch_target(&command, Some(&target)),
        Some(json!({ "action": "launch", "engine": "chrome", "cdpUrl": "9333" }))
    );
}

async fn bidi_only_server() -> (
    u16,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handshakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = handshakes.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let reply = match request["method"].as_str() {
                    Some("browsingContext.getTree") => json!({
                        "type": "error",
                        "id": request["id"],
                        "error": "invalid session id",
                        "message": "no BiDi session on this endpoint",
                    }),
                    _ => json!({
                        "type": "success",
                        "id": request["id"],
                        "result": { "ready": true, "message": "ready" },
                    }),
                };
                if ws.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        }
    });
    (port, handshakes, server)
}

#[tokio::test]
async fn test_firefox_only_modes_are_refused_before_the_live_session_closes() {
    let (port, handshakes, server) = bidi_only_server().await;
    let direct = json!({
        "id": "1",
        "action": "launch",
        "cdpUrl": format!("ws://127.0.0.1:{port}/session"),
        "restoreKey": "next-session",
    });
    let probed =
        json!({ "id": "1", "action": "launch", "cdpPort": port, "restoreKey": "next-session" });

    for cmd in [&direct, &probed] {
        for (key, value, expected) in [
            (Key::Capture, json!(["flow"]), "--capture flow"),
            (Key::Enable, json!(["downloads"]), "--enable"),
            (
                Key::InitScripts,
                json!(["window.marker = 1"]),
                "--init-script",
            ),
        ] {
            let (_env, mut state) = isolated_state();
            state.settings = Running::defaults();
            state.settings.set(key, value.clone());
            let previous = state.settings.clone();
            let session_name = state.session_name.clone();
            let (ff, _, calls) = bidi::session::tests::fake_session().await;
            state.bidi = Some(ff);

            let resp = execute_command(cmd, &mut state).await;

            assert_eq!(resp["success"], false, "{key:?} {resp}");
            let error = resp["error"].as_str().unwrap_or("");
            assert!(error.contains(expected), "{key:?} {resp}");
            assert!(state.bidi.is_some(), "{key:?} {error}");
            assert!(
                !calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|call| call == "session.end"),
                "{key:?} closed the live session before refusing the launch"
            );
            assert_eq!(state.settings.get(key), Some(&value), "{key:?}");
            assert_eq!(state.settings, previous, "{key:?}");
            assert_eq!(state.session_name, session_name, "{key:?}");
        }
    }

    assert!(handshakes.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    server.abort();
}

#[tokio::test]
async fn test_a_positional_attach_carries_the_user_agent_and_ignores_launch_only_flags() {
    use crate::native::bidi::session::tests::fake_bidi_with;

    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let (cdp_url, cdp_server) = bare_cdp_server().await;
    state.browser = Some(BrowserManager::connect_cdp(&cdp_url).await.unwrap());
    state.engine = "chrome".into();
    state.settings.set(Key::Cdp, json!(cdp_url.clone()));
    state.settings.set(Key::Engine, json!("chrome"));
    state.settings.set(Key::UserAgent, json!("CarriedUA/1.0"));
    state.attached_target = Some(AttachedTarget::CdpUrl(cdp_url));

    let (bidi_url, _tx, _calls, messages) =
        fake_bidi_with(|v: &Value| match v["method"].as_str() {
            Some("session.new") => json!({"capabilities": {"browserVersion": "150.0"}}),
            Some("browsingContext.getTree") => json!({"contexts": [
                {"context": "ctx-1", "url": "https://a.example/", "userContext": "default"},
            ]}),
            Some("script.callFunction") => {
                json!({"type": "success", "result": {"type": "number", "value": 7}})
            }
            _ => json!({}),
        })
        .await;

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "launch",
            "cdpUrl": format!("{bidi_url}/session"),
            "settings": {
                "user-agent": "CarriedUA/1.0",
                "allow-file-access": true,
                "webgpu": true,
            }
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");

    let sent: Vec<Value> = messages
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m["method"] == "emulation.setUserAgentOverride")
        .map(|m| m["params"]["userAgent"].clone())
        .collect();
    assert!(
        !sent.is_empty(),
        "the attach applies the user agent: {resp}"
    );
    assert!(
        sent.iter().all(|value| *value == json!("CarriedUA/1.0")),
        "{sent:?}"
    );

    let reported = |resp: &Value, option: &str| -> Value {
        resp["data"]["lifecycle"]["settings"]["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|change| change["option"] == option)
            .cloned()
            .unwrap_or_else(|| panic!("{option} is reported in {resp}"))
    };
    let user_agent = reported(&resp, "user-agent");
    assert_eq!(user_agent["applied"], true, "{resp}");
    assert_ne!(user_agent["effect"], "ignored", "{resp}");
    for option in ["allow-file-access", "webgpu"] {
        assert_eq!(reported(&resp, option)["effect"], "ignored", "{resp}");
        assert_eq!(reported(&resp, option)["applied"], false, "{resp}");
    }
    cdp_server.abort();

    let (next_cdp, next_server) = bare_cdp_server().await;
    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "launch",
            "cdpUrl": next_cdp,
            "settings": { "user-agent": "CarriedUA/2.0" }
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(reported(&resp, "user-agent")["effect"], "ignored", "{resp}");
    assert_eq!(reported(&resp, "user-agent")["applied"], false, "{resp}");

    let unchanged = execute_command(
        &json!({
            "id": "3",
            "action": "launch",
            "cdpUrl": next_cdp,
            "settings": { "user-agent": "CarriedUA/1.0" }
        }),
        &mut state,
    )
    .await;
    assert_eq!(unchanged["success"], true, "{unchanged}");
    assert!(
        unchanged["data"]["lifecycle"]["settings"]["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|change| change["option"] != "user-agent"),
        "{unchanged}"
    );
    next_server.abort();
}

#[tokio::test]
async fn test_a_local_session_attaching_to_firefox_ignores_launch_only_flags() {
    use crate::native::bidi::session::tests::fake_bidi_with;

    for (named, settings) in [
        (true, json!({ "allow-file-access": true, "webgpu": true })),
        (false, json!({})),
    ] {
        let (_env, mut state) = isolated_state();
        state.settings = Running::defaults();
        state.engine = "chrome".into();
        if !named {
            state.settings.set(Key::AllowFileAccess, json!(true));
            state.settings.set(Key::Webgpu, json!(true));
        }

        let (bidi_url, _tx, _calls, _messages) =
            fake_bidi_with(|v: &Value| match v["method"].as_str() {
                Some("session.new") => json!({"capabilities": {"browserVersion": "150.0"}}),
                Some("browsingContext.getTree") => json!({"contexts": [
                    {"context": "ctx-1", "url": "https://a.example/", "userContext": "default"},
                ]}),
                Some("script.callFunction") => {
                    json!({"type": "success", "result": {"type": "number", "value": 7}})
                }
                _ => json!({}),
            })
            .await;
        let target = format!("{bidi_url}/session");

        let resp = execute_command(
            &json!({
                "id": "1",
                "action": "launch",
                "cdpUrl": target.clone(),
                "settings": settings,
            }),
            &mut state,
        )
        .await;

        assert_eq!(resp["success"], true, "{named} {resp}");
        assert!(state.bidi.is_some(), "{named} {resp}");
        assert_eq!(state.attached_target, Some(AttachedTarget::BiDi(target)));
        let reported = |option: &str| -> Value {
            resp["data"]["lifecycle"]["settings"]["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|change| change["option"] == option)
                .cloned()
                .unwrap_or_else(|| panic!("{option} is reported in {resp}"))
        };
        for option in ["allow-file-access", "webgpu"] {
            assert_eq!(reported(option)["effect"], "ignored", "{named} {resp}");
            assert_eq!(reported(option)["applied"], false, "{named} {resp}");
        }
    }
}

const ENV: &[&str] = &[
    "AGENT_BROWSER_ENGINE",
    "AGENT_BROWSER_CDP",
    "AGENT_BROWSER_AUTO_CONNECT",
    "AGENT_BROWSER_PROVIDER",
    "AGENT_BROWSER_PROFILE",
    "AGENT_BROWSER_ARGS",
    "AGENT_BROWSER_ALLOWED_DOMAINS",
    "AGENT_BROWSER_CONFIRM_ACTIONS",
    "AGENT_BROWSER_EXECUTABLE_PATH",
    "AGENT_BROWSER_ACTION_POLICY",
    "AGENT_BROWSER_POLICY",
    "AGENT_BROWSER_PROXY",
    "AGENT_BROWSER_PROXY_BYPASS",
    "AGENT_BROWSER_PROXY_USERNAME",
    "AGENT_BROWSER_PROXY_PASSWORD",
    "AGENT_BROWSER_SOCKET_DIR",
    "AGENT_BROWSER_PIN_TAB",
];

/// The cleared environment of a routing test, with session files going to a scratch directory
/// instead of the user's. The directory outlives the environment guard's restore.
struct RoutingEnv {
    _guard: EnvGuard<'static>,
    _dir: tempfile::TempDir,
}

impl std::ops::Deref for RoutingEnv {
    type Target = EnvGuard<'static>;

    fn deref(&self) -> &Self::Target {
        &self._guard
    }
}

fn clean_env() -> RoutingEnv {
    let guard = EnvGuard::new(ENV);
    for name in ENV {
        guard.remove(name);
    }
    guard.set("AGENT_BROWSER_ENGINE", "firefox");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    RoutingEnv {
        _guard: guard,
        _dir: dir,
    }
}

async fn firefox_state() -> (DaemonState, Arc<std::sync::Mutex<Vec<String>>>) {
    let mut state = DaemonState::new();
    let (ff, tx, calls) = fake_session().await;
    std::mem::forget(tx);
    state.bidi = Some(ff);
    (state, calls)
}

#[tokio::test]
async fn attached_firefox_liveness_checks_the_bidi_connection() {
    let _guard = clean_env();
    let (mut session, _tx, calls) = fake_session().await;
    assert!(!session.has_exited());
    assert!(calls.lock().unwrap().is_empty());

    let mut session = fake_session_dead().await;
    assert!(session.has_exited());
}

fn navigations(calls: &Arc<std::sync::Mutex<Vec<String>>>) -> usize {
    let calls = calls.lock().unwrap();
    calls
        .iter()
        .filter(|m| *m == "browsingContext.navigate")
        .count()
}

#[tokio::test]
async fn firefox_session_info_counts_live_contexts_and_rejects_missing_tree() {
    let _guard = clean_env();
    let (mut state, _) = firefox_state().await;
    let (ff, _events, _) = bidi::session::tests::fake_session_with_trees(vec![
        json!({"contexts": [{"context":"one", "children":[{"context":"frame"}]}, {"context":"two"}]}),
        json!({"contexts": []}),
        json!({}),
    ]).await;
    state.bidi = Some(ff);
    assert_eq!(handle_session_info(&state).await.unwrap()["pageCount"], 2);
    assert_eq!(handle_session_info(&state).await.unwrap()["pageCount"], 0);
    assert!(handle_session_info(&state)
        .await
        .unwrap_err()
        .contains("browsing contexts"));
}

#[tokio::test]
async fn firefox_live_dialog_listener_survives_disabled_start_and_accepts_each_prompt_once() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    state.settings = Running::defaults();
    state.settings.set(Key::NoAutoDialog, json!(true));
    state.auto_dialog = false;
    let (ff, events, calls) = fake_session().await;
    state.bidi = Some(ff);
    state.start_dialog_handler();
    let task_id = state.dialog_handler_task.as_ref().unwrap().id();
    let accepts = || {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|method| *method == "browsingContext.handleUserPrompt")
            .count()
    };
    let prompt = |kind: &str| {
        json!({"type":"event", "method":"browsingContext.userPromptOpened",
        "params":{"context":"ctx-active", "type":kind, "handler":"ignore"}})
    };
    events.send(prompt("alert")).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(accepts(), 0);
    let patch = Patch::from_entries(vec![(Key::NoAutoDialog, Requested::Set(json!(false)))]);
    let outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    assert!(!outcome.relaunched_browser);
    assert_eq!(state.dialog_handler_task.as_ref().unwrap().id(), task_id);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while accepts() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    events.send(prompt("confirm")).unwrap();
    for _ in 0..3 {
        state
            .bidi
            .as_ref()
            .unwrap()
            .auto_dialog_changed
            .notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(accepts(), 1);
    let patch = Patch::from_entries(vec![(Key::NoAutoDialog, Requested::Set(json!(true)))]);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    events.send(prompt("alert")).unwrap();
    events
        .send(
            json!({"type":"event", "method":"browsingContext.userPromptClosed",
        "params":{"context":"ctx-active"}}),
        )
        .unwrap();
    events.send(prompt("prompt")).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let patch = Patch::from_entries(vec![(Key::NoAutoDialog, Requested::Set(json!(false)))]);
    apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(accepts(), 1);
    assert_eq!(state.dialog_handler_task.as_ref().unwrap().id(), task_id);
    let client = Arc::downgrade(&state.bidi.as_ref().unwrap().bidi);
    close_all_browser_backends(&mut state).await.unwrap();
    assert!(state.dialog_handler_task.is_none());
    assert!(client.upgrade().is_none());
}

#[tokio::test]
async fn implicit_launch_rejects_cdp_settings_before_launching() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({"id":"1","action":"navigate","url":"https://a.test","settings":{"engine":"firefox","cdp":"ws://127.0.0.1:9222"}}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false);
    let error = resp["error"].as_str().unwrap();
    assert!(error.contains("No WebDriver BiDi endpoint"), "{error}");
    assert!(state.bidi.is_none());
}

#[tokio::test]
async fn pin_tab_is_refused_for_an_attached_firefox_before_anything_changes() {
    let _guard = clean_env();
    let (mut state, _calls) = firefox_state().await;
    assert!(state.bidi.as_ref().unwrap().is_attached());
    let before = state.settings.clone();
    let patch = Patch::from_entries(vec![(Key::PinTab, Requested::Set(json!(true)))]);

    let error = match apply_settings_patch(&mut state, &patch, SettingsPass::BeforeGates).await {
        Ok(_) => panic!("the pin was accepted"),
        Err(error) => error,
    };

    assert_eq!(error, ATTACH_PIN_TAB_ERROR);
    assert!(!state.pin_tab);
    assert_eq!(state.settings, before);
}

#[tokio::test]
async fn set_session_pin_follows_whether_the_webdriver_session_is_owned() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    state.webdriver = Some(WebDriverSession::stub());
    assert_eq!(
        set_session_pin(&mut state, true).unwrap_err(),
        ATTACH_PIN_TAB_ERROR
    );
    assert!(!state.pin_tab);

    let mut state = DaemonState::new();
    state.webdriver = Some(WebDriverSession::stub_owned());
    set_session_pin(&mut state, true).unwrap();
    assert!(state.pin_tab);
}

#[tokio::test]
async fn a_relaunch_rejected_for_its_allowlist_leaves_the_running_firefox_alone() {
    let _guard = clean_env();
    let (mut state, _calls) = firefox_state().await;
    state.settings.set(Key::Engine, json!("firefox"));
    state.session_name = Some("k".into());
    *state.domain_filter.write().await = Some(network::DomainFilter::new("a.test"));

    let error = auto_launch(&mut state, Vec::new()).await.unwrap_err();

    assert!(
        error.contains("--allowed-domains") && error.contains("--restore"),
        "{error}"
    );
    assert!(state.bidi.is_some(), "the running Firefox was closed");
}

#[tokio::test]
async fn explicit_launch_rejects_unsupported_options() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    let launch = |extra: Value| {
        let mut cmd = json!({"action":"launch","engine":"firefox"});
        cmd.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        cmd
    };
    let e = handle_launch(&launch(json!({"provider":"browserbase"})), &mut state)
        .await
        .unwrap_err();
    assert!(e.contains("--provider"), "{e}");
    let mut state = DaemonState::new();
    let e = handle_launch(&launch(json!({"profile":"/tmp/p"})), &mut state)
        .await
        .unwrap_err();
    assert!(e.contains("--profile"), "{e}");
    let e = handle_launch(&launch(json!({"args":["--x"]})), &mut state)
        .await
        .unwrap_err();
    assert!(e.contains("--args"), "{e}");
    state.session_name = Some("k".into());
    let e = handle_launch(
        &launch(json!({"allowedDomains":"a.test","restoreKey":"k"})),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(
        e.contains("--allowed-domains") && e.contains("--restore"),
        "{e}"
    );
    assert!(state.bidi.is_none());
}

#[tokio::test]
async fn explicit_launch_reuses_a_live_session_with_the_same_options() {
    let guard = clean_env();
    guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/nonexistent/firefox");
    let mut implicit_state = DaemonState::new();
    let resp = execute_command(&json!({"id":"1","action":"url"}), &mut implicit_state).await;
    let error = resp["error"].as_str().unwrap();
    assert!(error.contains("Firefox executable not found"), "{error}");

    let (mut implicit_state, _calls) = firefox_state().await;
    let resp = execute_command(&json!({"id":"2","action":"tab_list"}), &mut implicit_state).await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(resp["data"]["lifecycle"]["reused"], true);
    assert_eq!(resp["data"]["lifecycle"]["launched"], false);

    guard.remove("AGENT_BROWSER_EXECUTABLE_PATH");
    let (mut state, _calls) = firefox_state().await;
    state
        .settings
        .set(Key::ExecutablePath, json!("/nonexistent/firefox"));
    state.launch_identity = Some(state.settings.launch_identity());
    let command =
        json!({"action":"launch", "engine":"firefox", "executablePath":"/nonexistent/firefox"});
    let result = handle_launch(&command, &mut state).await.unwrap();
    assert_eq!(result["reused"], true);
    let error = handle_launch(&json!({"action":"launch", "storageState":"{}"}), &mut state)
        .await
        .unwrap_err();
    assert!(error.contains("Firefox executable not found"), "{error}");
}

/// Firefox enforces the allowlist through its own network intercepts, so the launch keeps the
/// filter installed and only fails on the browser it cannot find.
#[tokio::test]
async fn firefox_allowed_domains_launch_keeps_the_filter() {
    let _guard = clean_env();
    let (mut state, _calls) = firefox_state().await;
    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "launch",
            "engine": "firefox",
            "allowedDomains": ["example.com"],
            "executablePath": "/nonexistent/firefox",
        }),
        &mut state,
    )
    .await;
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(error.contains("Firefox executable not found"), "{error}");
    let filter = state.domain_filter.read().await.clone();
    let filter = filter.expect("the allowlist stays installed");
    assert!(filter.is_allowed("example.com"));
    assert!(!filter.is_allowed("evil.example"));
}

#[tokio::test]
async fn failed_launch_keeps_the_existing_proxy_credentials() {
    let _guard = clean_env();
    let (mut state, _calls) = firefox_state().await;
    *state.proxy_credentials.write().await = Some(("old".into(), "secret".into()));

    let error = handle_launch(
        &json!({
            "action": "launch",
            "engine": "firefox",
            "profile": "/tmp/profile",
            "proxy": {"username": "new", "password": "new-secret"}
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("--profile"), "{error}");
    assert_eq!(
        *state.proxy_credentials.read().await,
        Some(("old".to_string(), "secret".to_string()))
    );

    let (mut state, _calls) = firefox_state().await;
    state.settings.set(Key::Proxy, json!("http://proxy:3128"));
    state.settings.set(Key::ProxyUsername, json!("old"));
    state.settings.set(Key::ProxyPassword, json!("secret"));
    state.launch_identity = Some(state.settings.launch_identity());
    *state.proxy_credentials.write().await = Some(("old".into(), "secret".into()));
    let result = handle_launch(
        &json!({"action": "launch", "engine": "firefox", "executablePath": "/nonexistent/firefox", "proxy": {"server": "http://proxy:3128", "username": "new", "password": "new-secret"}}),
        &mut state,
    ).await;
    assert!(result.unwrap_err().contains("Firefox executable not found"));
    assert_eq!(
        *state.proxy_credentials.read().await,
        Some(("old".into(), "secret".into()))
    );
}

#[tokio::test]
async fn launch_rejects_allowed_domains_with_a_session_name() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    state.session_name = Some("k".into());
    *state.domain_filter.write().await = Some(network::DomainFilter::new("a.test"));
    let options = state.settings.launch_options();
    let e = launch_firefox(
        &mut state,
        options,
        Vec::new(),
        Connection::Local,
        true,
        true,
    )
    .await
    .unwrap_err();
    assert!(
        e.contains("--allowed-domains") && e.contains("--restore"),
        "{e}"
    );
}

#[tokio::test]
async fn retained_cdp_target_is_checked_before_firefox_allowlist_validation() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    state.settings.set(Key::Cdp, json!("9333"));

    let error = handle_launch(
        &json!({
            "action": "launch",
            "engine": "firefox",
            "allowedDomains": ["a.test"]
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("not supported with --cdp"), "{error}");
}

#[tokio::test]
async fn firefox_attach_rejects_conflicting_connection_options() {
    let _guard = clean_env();
    for (connection, expected) in [
        (Connection::AutoConnect, "--auto-connect"),
        (Connection::Provider("browserbox".to_string()), "--provider"),
    ] {
        let mut state = DaemonState::new();
        let options = state.settings.launch_options();
        let error = launch_firefox(&mut state, options, Vec::new(), connection, false, false)
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn unsupported_action_errors_after_checking_attached_firefox_liveness() {
    let _guard = clean_env();
    let (mut state, calls) = firefox_state().await;
    state.webdriver = Some(WebDriverSession::stub());
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "alert".into(),
        message: "hi".into(),
        session_id: Some("ctx-active".into()),
        ..Default::default()
    });
    let resp = execute_command(&json!({"id":"1","action":"trace_start"}), &mut state).await;
    let error = resp["error"].as_str().unwrap();
    assert!(
        error.contains("`trace_start` requires Chrome (CDP) and is not supported on BiDi"),
        "{error}"
    );
    assert!(!error.contains("WebDriver backend"), "{error}");
    let resp = execute_command(&json!({"id":"2","action":"vitals"}), &mut state).await;
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("not supported on BiDi"));
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_action_firefox_cannot_run_fails_before_launching_a_browser() {
    let _guard = clean_env();
    let mut state = DaemonState::new();
    state.engine = "firefox".into();
    state.settings.set(Key::Engine, json!("firefox"));
    let resp = execute_command(&json!({"id":"1","action":"vitals"}), &mut state).await;
    assert_eq!(
        resp["error"],
        "action_unsupported: `vitals` requires Chrome (CDP) and is not supported on BiDi"
    );
    assert!(state.bidi.is_none(), "no browser was launched");
}

#[tokio::test]
async fn dialog_on_a_background_tab_does_not_block_the_active_tab() {
    let _guard = clean_env();
    let (mut state, calls) = firefox_state().await;
    let ff = state.bidi.as_mut().unwrap();
    ff.contexts.record(&json!({"context": "ctx-background"}));
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "confirm".into(),
        message: "sure?".into(),
        session_id: Some("ctx-background".into()),
        owner_context: Some("ctx-background".into()),
        ..Default::default()
    });
    let nav = json!({"id":"1","action":"navigate","url":"https://a.test"});
    let resp = execute_command(&nav, &mut state).await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(navigations(&calls), 1);

    let dialog = state.pending_dialog.as_mut().unwrap();
    dialog.session_id = Some("ctx-active".into());
    dialog.owner_context = Some("ctx-active".into());
    let resp = execute_command(&nav, &mut state).await;
    assert_eq!(resp["success"], false);
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("confirm dialog is blocking the page"));
    assert_eq!(navigations(&calls), 1);
}

#[tokio::test]
async fn confirm_runs_the_command_once_and_deny_never() {
    let guard = clean_env();
    guard.set("AGENT_BROWSER_CONFIRM_ACTIONS", "navigate");
    let (mut state, calls) = firefox_state().await;
    state.confirm_actions = ConfirmActions::parse("navigate");
    let nav = json!({"id":"1","action":"navigate","url":"https://a.test"});

    let resp = execute_command(&nav, &mut state).await;
    assert_eq!(resp["data"]["confirmation_required"], true);
    assert_eq!(navigations(&calls), 0);
    let resp = execute_command(&json!({"id":"2","action":"confirm"}), &mut state).await;
    assert_eq!(resp["data"]["result"]["success"], true, "{resp}");
    assert_eq!(navigations(&calls), 1);

    execute_command(&nav, &mut state).await;
    let resp = execute_command(&json!({"id":"3","action":"deny"}), &mut state).await;
    assert_eq!(resp["data"]["denied"], true);
    assert_eq!(navigations(&calls), 1);
}

#[tokio::test]
async fn firefox_attach_rejects_pin_tab_and_keeps_domains() {
    let guard = clean_env();
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    *state.domain_filter.write().await = Some(DomainFilter::new("blocked.test"));
    let (bidi_url, _tx, _calls, _messages) =
        bidi::session::tests::fake_bidi_with(|v: &Value| match v["method"].as_str() {
            Some("browsingContext.getTree") => json!({ "contexts": [] }),
            _ => json!({}),
        })
        .await;

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "launch",
            "settings": { "pin-tab": true },
            "cdpUrl": format!("{bidi_url}/session")
        }),
        &mut state,
    )
    .await;

    let error = resp["error"].as_str().unwrap();
    assert!(
        error.contains("--pin-tab") && error.contains("--no-pin-tab"),
        "{error}"
    );
    assert!(state.pin_tab);
    assert_eq!(
        state
            .domain_filter
            .read()
            .await
            .as_ref()
            .unwrap()
            .allowed_domains,
        vec!["blocked.test".to_string()]
    );
}

#[tokio::test]
async fn dead_attached_firefox_reattaches_when_in_place_settings_change() {
    let _guard = clean_env();
    let created = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let created_in_mock = created.clone();
    let (bidi_url, _tx, _calls, messages) =
        bidi::session::tests::fake_bidi_with_replies(move |v: &Value| match v["method"].as_str() {
            Some("session.status") => {
                bidi::session::tests::FakeReply::Result(json!({"ready": true, "message": ""}))
            }
            Some("session.new") => {
                created_in_mock.store(true, std::sync::atomic::Ordering::SeqCst);
                bidi::session::tests::FakeReply::Result(
                    json!({"capabilities": {"browserName": "firefox", "browserVersion": "150.0"}}),
                )
            }
            Some("browsingContext.getTree") => {
                if !created_in_mock.load(std::sync::atomic::Ordering::SeqCst) {
                    bidi::session::tests::FakeReply::Error {
                        error: "invalid session id",
                        message: "no session",
                    }
                } else {
                    bidi::session::tests::FakeReply::Result(json!({"contexts": [
                        {"context": "ctx-1", "url": "https://a.example/", "userContext": "default"},
                        {"context": "ctx-2", "url": "https://b.example/", "userContext": "default"},
                    ]}))
                }
            }
            Some("script.callFunction") => bidi::session::tests::FakeReply::Result(
                json!({"type": "success", "result": {"type": "number", "value": 7}}),
            ),
            Some("script.evaluate") => bidi::session::tests::FakeReply::Result(
                json!({"type": "success", "result": {"type": "string", "value": "Reattached"}}),
            ),
            _ => bidi::session::tests::FakeReply::Result(json!({})),
        })
        .await;
    let target = format!("{bidi_url}/session");

    let mut state = DaemonState::new();
    state.engine = "firefox".to_string();
    state.settings.set(Key::Engine, json!("firefox"));
    state.settings.set(Key::Cdp, json!(target.clone()));
    state
        .settings
        .set(Key::UserAgent, json!("ReattachedAgent/1.0"));
    state.attached_target = Some(AttachedTarget::BiDi(target));
    state.bidi = Some(bidi::session::tests::fake_session_dead().await);

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "title",
            "settings": {
                "user-agent": "ReattachedAgent/1.0",
                "download-path": "/tmp/reattached-downloads"
            }
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(resp["data"]["title"], "Reattached");
    assert!(resp["data"]["lifecycle"]["settings"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|change| change["option"] == "user-agent" && change["applied"] == true));
    assert_eq!(
        state.settings.get(Key::UserAgent),
        Some(&json!("ReattachedAgent/1.0"))
    );
    assert_eq!(
        state.settings.get(Key::DownloadPath),
        Some(&json!("/tmp/reattached-downloads"))
    );

    let ua_overrides: Vec<Value> = messages
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m["method"] == "emulation.setUserAgentOverride")
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(ua_overrides.len(), 2, "{ua_overrides:?}");
    assert!(messages.lock().unwrap().iter().any(|m| {
        m["method"] == "browser.setDownloadBehavior"
            && m["params"]["downloadBehavior"]["destinationFolder"] == "/tmp/reattached-downloads"
    }));

    let unreachable = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("ws://127.0.0.1:{port}/session")
    };
    state.settings.set(Key::Cdp, json!(unreachable.clone()));
    state.attached_target = Some(AttachedTarget::BiDi(unreachable));
    state.bidi = Some(bidi::session::tests::fake_session_dead().await);

    let failed = execute_command(
        &json!({
            "id": "2",
            "action": "title",
            "settings": {
                "user-agent": "ShouldRollback/2.0",
                "download-path": "/tmp/rollback-downloads"
            }
        }),
        &mut state,
    )
    .await;
    assert_eq!(failed["success"], false, "{failed}");
    let error = failed["error"].as_str().unwrap_or("");
    assert!(
        !error.contains("BiDi connection closed"),
        "must try re-attaching instead of writing to dead session: {error}"
    );
    assert_eq!(
        state.settings.get(Key::UserAgent),
        Some(&json!("ReattachedAgent/1.0"))
    );
    assert_eq!(
        state.settings.get(Key::DownloadPath),
        Some(&json!("/tmp/reattached-downloads"))
    );
}

#[tokio::test]
async fn pin_tab_propagates_to_firefox_and_reports_structured_tab_gone() {
    let _guard = clean_env();
    let (mut state, calls) = firefox_state().await;
    state.bidi.as_mut().unwrap().mark_owned();
    let activity = Arc::new(IdleActivity::new());
    let (server, slot) =
        StreamServer::start_without_client(0, "firefox-pin-test".into(), true, activity)
            .await
            .unwrap();
    let server = Arc::new(server);
    state.stream_server = Some(Arc::clone(&server));
    state.stream_client = Some(slot);
    state.update_stream_client().await;
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some("ctx-active")
    );

    let resp = execute_command(
        &json!({"id": "1", "action": "url", "settings": {"pin-tab": true}}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert!(state.pin_tab);
    assert!(state.bidi.as_ref().unwrap().contexts.pinned());

    {
        let ff = state.bidi.as_mut().unwrap();
        ff.contexts
            .set_url("ctx-active", "https://u:p@app.test/timeout?secret=1");
        assert!(!ff.contexts.record(&json!({
            "context": "ctx-popup",
            "parent": null,
            "originalOpener": "ctx-active",
        })));
        assert_eq!(ff.contexts.active(), "ctx-active");
        ff.contexts.remove("ctx-active");
    }
    state.update_stream_client().await;
    assert_eq!(server.firefox_live_context().await.as_deref(), Some(""));

    let before_calls = calls.lock().unwrap().len();
    let resp = execute_command(
        &json!({"id": "2", "action": "evaluate", "script": "document.cookie"}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(resp["code"], "tab_gone", "{resp}");
    assert_eq!(resp["data"]["targetId"], "ctx-active", "{resp}");
    assert_eq!(
        resp["data"]["lastUrl"], "https://app.test/timeout",
        "{resp}"
    );
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .starts_with(crate::native::browser::TAB_GONE_PREFIX));
    assert_eq!(calls.lock().unwrap().len(), before_calls);

    let resp = execute_command(
        &json!({"id": "3", "action": "url", "settings": {"pin-tab": false}}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert!(!state.pin_tab);
    assert!(!state.bidi.as_ref().unwrap().contexts.pinned());
    assert_eq!(state.bidi.as_ref().unwrap().contexts.active(), "ctx-popup");
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some("ctx-popup")
    );
}

/// A Firefox session answers `poppy join` with the documented code instead of
/// a generic BiDi error.
#[tokio::test]
async fn poppy_join_on_a_firefox_session_returns_browser_not_owned() {
    let _guard = clean_env();
    let (mut state, _calls) = firefox_state().await;
    state.engine = "firefox".to_string();

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "poppy_join",
            "url": "https://example.com/",
            "authorizer": "true",
        }),
        &mut state,
    )
    .await;

    assert_eq!(resp["success"], json!(false), "{resp}");
    assert_eq!(resp["code"], json!("browser_not_owned"), "{resp}");
    assert_eq!(resp["data"]["experimental"], json!(true), "{resp}");
    assert_eq!(resp["data"]["joined"], json!(false), "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Chrome browser launched by this session"),
        "{resp}"
    );
}
