use super::super::*;
use super::support::{isolated_state, mock_cdp_endpoint, patch_with};
use crate::test_utils::EnvGuard;

/// A successful attach is recorded so a later command cannot fall back to
/// a local browser, and a local connection clears the record (#2780).
#[tokio::test]
async fn a_cdp_attach_is_recorded_across_daemon_restarts() {
    let session = "attach-recorded";
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_CDP",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.set("AGENT_BROWSER_SESSION", session);
    guard.remove("AGENT_BROWSER_CDP");

    let mut state = DaemonState::new();
    state
        .settings
        .set(Key::Cdp, json!("ws://127.0.0.1:9/devtools/browser/x"));
    super::super::record_attachment(&mut state);
    assert_eq!(
        super::super::attach_record::load(session),
        Ok(Some(super::super::attach_record::AttachVia::Cdp))
    );

    state.settings = Running::defaults();
    super::super::record_attachment(&mut state);
    assert_eq!(super::super::attach_record::load(session), Ok(None));
}

/// A session recorded as attached fails its command after a restart
/// instead of launching a local browser, and says how to attach again
/// (#2780).
#[tokio::test]
async fn an_attached_session_does_not_launch_a_local_browser_after_a_restart() {
    let session = "attached-restart";
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.set("AGENT_BROWSER_SESSION", session);
    guard.remove("AGENT_BROWSER_CDP");
    guard.remove("AGENT_BROWSER_AUTO_CONNECT");
    guard.remove("AGENT_BROWSER_PROVIDER");

    super::super::attach_record::save(session, &super::super::attach_record::AttachVia::Cdp)
        .unwrap();
    let mut state = DaemonState::new();

    let response = execute_command(&json!({ "id": "u", "action": "url" }), &mut state).await;

    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["code"], json!("attach_required"), "{response}");
    let error = response["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("attach_required:"), "{error}");
    assert!(error.contains("--cdp <endpoint>"), "{error}");
    assert!(state.browser.is_none(), "no local browser may be launched");
}

/// After a daemon restart only the security settings survive, so the session
/// is local while the attach record still says it drives another browser.
/// An explicit switch back (`--no-auto-connect`, `--cdp ""`) is then a patch
/// that changes nothing; it must reach the local launch instead of being
/// refused, and a plain command must still be refused (#2857).
#[tokio::test]
async fn an_explicit_local_switch_after_a_restart_bypasses_attach_required() {
    for (key, value) in [("auto-connect", Value::Null), ("cdp", json!(""))] {
        let session = "attached-local-switch";
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
            "AGENT_BROWSER_SESSION",
            "AGENT_BROWSER_CDP",
            "AGENT_BROWSER_AUTO_CONNECT",
            "AGENT_BROWSER_PROVIDER",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_EXECUTABLE_PATH",
        ]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("XDG_RUNTIME_DIR");
        guard.remove("AGENT_BROWSER_NAMESPACE");
        guard.set("AGENT_BROWSER_SESSION", session);
        guard.remove("AGENT_BROWSER_CDP");
        guard.remove("AGENT_BROWSER_AUTO_CONNECT");
        guard.remove("AGENT_BROWSER_PROVIDER");
        guard.remove("AGENT_BROWSER_ENGINE");
        guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/nonexistent/chrome");

        super::super::attach_record::save(
            session,
            &super::super::attach_record::AttachVia::AutoConnect,
        )
        .unwrap();
        let mut state = DaemonState::new();
        assert_eq!(state.settings.connection(), Connection::Local);

        let plain = json!({ "id": "1", "action": "navigate", "url": "about:blank" });
        let refused = execute_command(&plain, &mut state).await;
        assert_eq!(refused["code"], json!("attach_required"), "{refused}");
        assert_eq!(
            super::super::attach_record::load(session),
            Ok(Some(super::super::attach_record::AttachVia::AutoConnect)),
            "a plain command leaves the record in place"
        );

        let mut switch = json!({
            "id": "2",
            "action": "navigate",
            "url": "about:blank",
            "settings": {},
        });
        switch["settings"][key] = value;
        let response = execute_command(&switch, &mut state).await;
        let error = response["error"].as_str().unwrap_or_default();
        assert_ne!(
            response["code"],
            json!("attach_required"),
            "{key}: an explicit switch is allowed: {response}"
        );
        assert!(
            error.contains("nonexistent") || error.contains("Auto-launch failed"),
            "{key}: the switch reaches the local launch: {response}"
        );
        // The launch failed, so the switch did not happen: the record stays
        // and a plain command is still refused.
        assert_eq!(
            super::super::attach_record::load(session),
            Ok(Some(super::super::attach_record::AttachVia::AutoConnect)),
            "{key}: a failed local launch keeps the attachment"
        );
        let plain = json!({ "id": "3", "action": "navigate", "url": "about:blank" });
        let refused = execute_command(&plain, &mut state).await;
        assert_eq!(
            refused["code"],
            json!("attach_required"),
            "{key}: {refused}"
        );
    }
}

/// A local switch whose launch the containment check rejects did not
/// happen: the attach record must survive, so the next plain command is
/// still refused instead of silently launching a local browser (#2857).
#[tokio::test]
async fn a_containment_rejected_local_switch_keeps_the_attach_record() {
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_EXECUTABLE_PATH",
        "AGENT_BROWSER_ALLOWED_DOMAINS",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_NAMESPACE");
    guard.remove("AGENT_BROWSER_CDP");
    guard.remove("AGENT_BROWSER_AUTO_CONNECT");
    guard.remove("AGENT_BROWSER_PROVIDER");
    guard.remove("AGENT_BROWSER_ENGINE");
    guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/nonexistent/chrome");
    guard.remove("AGENT_BROWSER_ALLOWED_DOMAINS");

    for (key, value) in [("auto-connect", Value::Null), ("cdp", json!(""))] {
        let session = format!("attached-contained-{key}");
        guard.set("AGENT_BROWSER_SESSION", &session);
        super::super::attach_record::save(
            &session,
            &super::super::attach_record::AttachVia::AutoConnect,
        )
        .unwrap();
        let mut state = DaemonState::new();
        assert_eq!(state.settings.connection(), Connection::Local);

        // The switch is accepted by the restore transition, then the launch
        // is rejected because a restore key cannot run under an allowlist.
        let mut switch = json!({
            "id": "1",
            "action": "navigate",
            "url": "about:blank",
            "settings": {
                "restore-key": "contained-other",
                "allowed-domains": ["example.com"],
            },
        });
        switch["settings"][key] = value;
        let rejected = execute_command(&switch, &mut state).await;
        let error = rejected["error"].as_str().unwrap_or_default();
        assert_eq!(rejected["success"], false, "{key}: {rejected}");
        assert!(
            error.contains("--allowed-domains is not supported with --restore"),
            "{key}: {rejected}"
        );
        assert_eq!(
            super::super::attach_record::load(&session),
            Ok(Some(super::super::attach_record::AttachVia::AutoConnect)),
            "{key}: the rejected switch leaves the attachment in place: {rejected}"
        );

        let plain = json!({ "id": "2", "action": "navigate", "url": "about:blank" });
        let refused = execute_command(&plain, &mut state).await;
        assert_eq!(
            refused["code"],
            json!("attach_required"),
            "{key}: {refused}"
        );
    }
}

/// The switch clears the attach record before its launch, so a launch that
/// fails must put the record back with the settings it rolls back to.
#[tokio::test]
async fn a_failed_switch_back_to_local_restores_the_attach_record() {
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::AutoConnect, json!(true));
    super::super::record_attachment(&mut state);
    let session = state.session_id.clone();

    let patch = patch_with(vec![(Key::AutoConnect, Requested::Default)]);
    let mut outcome = apply_settings_patch(&mut state, &patch, SettingsPass::Launch)
        .await
        .unwrap();
    assert_eq!(super::super::attach_record::load(&session), Ok(None));

    super::super::rollback_launch_settings(&mut state, &mut outcome, "launch failed").await;

    assert_eq!(state.settings.connection(), Connection::AutoConnect);
    assert_eq!(
        super::super::attach_record::load(&session),
        Ok(Some(super::super::attach_record::AttachVia::AutoConnect)),
        "the rolled back session is still attached"
    );
}

async fn pin_tab_endpoint(
    empty: bool,
    fail: Option<&'static str>,
) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    mock_cdp_endpoint(move |cmd| {
        let method = cmd["method"].as_str().unwrap();
        if fail == Some(method)
            && (cmd["params"]["targetId"] == "new" || cmd["sessionId"] == "S-new")
        {
            return Err("new tab failed".into());
        }
        Ok(match method {
            "Target.getTargets" if empty => json!({ "targetInfos": [] }),
            "Target.getTargets" => json!({ "targetInfos": [{
                "targetId": "existing", "type": "page", "title": "", "url": "about:blank"
            }] }),
            "Target.createTarget" => json!({ "targetId": "new" }),
            "Target.attachToTarget" => {
                let target = cmd["params"]["targetId"].as_str().unwrap();
                json!({ "sessionId": format!("S-{target}") })
            }
            "Page.addScriptToEvaluateOnNewDocument" => json!({ "identifier": "init" }),
            "Page.navigate" => json!({ "frameId": "main" }),
            _ => json!({}),
        })
    })
    .await
}

#[tokio::test]
async fn first_pin_tab_command_creates_one_fresh_target() {
    for (empty, mut cmd) in [
        (false, json!({"action": "tab_new"})),
        (true, json!({"action": "tab_new", "url": "about:blank"})),
        (
            false,
            json!({"action": "tab_new", "url": "https://example.com/", "label": "work"}),
        ),
        (false, json!({"action": "tab_list"})),
    ] {
        let (env, mut state) = isolated_state();
        let (endpoint, calls) = pin_tab_endpoint(empty, None).await;
        cmd["id"] = json!("first");
        let script = env._dir.path().join("init.js");
        fs::write(&script, "window.ready = true").unwrap();
        cmd["settings"] = json!({"cdp": endpoint, "pin-tab": true, "init-scripts": [script]});
        let resp = execute_command(&cmd, &mut state).await;
        assert_eq!(resp["success"], true, "{resp}");
        let binding = tab_binding::load(&state.session_id).unwrap().unwrap();
        assert!(binding.pinned);
        assert_eq!(binding.target_id, "new");
        let calls = calls.lock().unwrap();
        let creates: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "Target.createTarget")
            .collect();
        assert_eq!(creates.len(), 1, "{cmd}: {creates:?}");
        assert_eq!(creates[0]["params"]["url"], "about:blank");
        let scripts: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "Page.addScriptToEvaluateOnNewDocument")
            .collect();
        assert_eq!(scripts.len(), 1, "{cmd}: {scripts:?}");
        assert_eq!(scripts[0]["sessionId"], "S-new");
        if cmd["action"] == "tab_new" {
            let data = &resp["data"];
            assert_eq!(data["targetId"], binding.target_id);
            assert_eq!(data["tabId"], if empty { "t1" } else { "t2" });
            assert_eq!(data["total"], if empty { 1 } else { 2 });
            assert_eq!(data["label"], cmd["label"]);
            assert_eq!(data["url"], cmd["url"].as_str().unwrap_or("about:blank"));
            assert_eq!(data["url"], binding.url);
        }
        if cmd["label"] == "work" {
            assert!(state.browser.as_ref().unwrap().has_label("work"));
            assert!(calls.iter().any(|c| c["method"] == "Page.navigate"
                && c["sessionId"] == "S-new"
                && c["params"]["url"] == cmd["url"]));
        }
    }
}

#[tokio::test]
async fn first_pin_tab_new_retries_failed_init_script_before_navigation() {
    let (env, mut state) = isolated_state();
    let register = "Page.addScriptToEvaluateOnNewDocument";
    let (endpoint, calls) = pin_tab_endpoint(false, Some(register)).await;
    let script = env._dir.path().join("init.js");
    fs::write(&script, "window.ready = true").unwrap();
    let response = execute_command(
        &json!({
            "id": "init", "action": "tab_new", "url": "https://example.com/",
            "settings": {"cdp": endpoint, "pin-tab": true, "init-scripts": [script]}
        }),
        &mut state,
    )
    .await;
    assert_eq!(response["success"], false, "{response}");
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("new tab failed"));
    let calls = calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|c| c["method"] == register).count(), 2);
    assert!(!calls.iter().any(|c| c["method"] == "Page.navigate"));
}

#[tokio::test]
async fn background_pin_tab_new_skips_a_discarded_previous_binding() {
    for live_neighbor in [true, false] {
        let (_env, mut state) = isolated_state();
        tab_binding::save(
            &state.session_id,
            &tab_binding::TabBinding {
                target_id: "old".into(),
                url: "about:blank".into(),
                pinned: true,
            },
        )
        .unwrap();
        let (endpoint, calls) = mock_cdp_endpoint(move |cmd| {
            let method = cmd["method"].as_str().unwrap();
            Ok(match method {
                "Target.getTargets" => {
                    let mut pages = vec![
                        json!({"targetId":"old","type":"page","title":"","url":"about:blank"}),
                    ];
                    if live_neighbor {
                        pages.insert(
                            0,
                            json!({"targetId":"live","type":"page","title":"","url":"about:blank"}),
                        );
                    }
                    json!({"targetInfos":pages})
                }
                "Target.attachToTarget" => json!({"sessionId":cmd["params"]["targetId"]}),
                "Target.createTarget" => json!({"targetId":"new"}),
                "Runtime.evaluate" | "Page.enable" if cmd["sessionId"] == "old" => {
                    return Err(
                        "Target crashed: reload the page or navigate to bring it back".into(),
                    );
                }
                _ => json!({}),
            })
        })
        .await;
        let response = execute_command(
            &json!({
                "id":"replace", "action":"tab_new",
                "settings":{"cdp":endpoint, "pin-tab":true, "background":true}
            }),
            &mut state,
        )
        .await;
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["data"]["targetId"], "new");
        assert_eq!(
            tab_binding::load(&state.session_id)
                .unwrap()
                .unwrap()
                .target_id,
            "new"
        );
        let calls = calls.lock().unwrap();
        assert!(!calls
            .iter()
            .any(|c| c["method"] == "Target.activateTarget" || c["method"] == "Page.bringToFront"));
    }
}

#[tokio::test]
async fn pin_tab_failure_closes_only_the_new_external_target() {
    for (restore, fail) in [
        (false, Some("Target.attachToTarget")),
        (false, Some("Page.enable")),
        (false, None),
        (true, None),
    ] {
        let (_env, mut state) = isolated_state();
        let (endpoint, calls) = pin_tab_endpoint(false, fail).await;
        if restore {
            tab_binding::save(
                &state.session_id,
                &tab_binding::TabBinding {
                    target_id: "existing".into(),
                    url: "about:blank".into(),
                    pinned: true,
                },
            )
            .unwrap();
        }
        if fail.is_none() {
            // Leave the binding readable but block its atomic replacement.
            let tmp = tab_binding::binding_path(&state.session_id)
                .with_extension(format!("target.tmp.{}", std::process::id()));
            fs::create_dir(tmp).unwrap();
        }
        let resp = execute_command(
            &json!({
                "id": "fail", "action": "tab_new", "settings": {"cdp": endpoint, "pin-tab": true}
            }),
            &mut state,
        )
        .await;
        let expected = if fail.is_some() {
            "new tab failed"
        } else {
            "cannot persist the pinned tab binding"
        };
        assert!(resp["error"].as_str().unwrap().contains(expected), "{resp}");
        assert!(state.browser.is_none());
        let calls = calls.lock().unwrap();
        let closed: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "Target.closeTarget")
            .map(|c| c["params"]["targetId"].as_str().unwrap())
            .collect();
        if restore {
            assert!(closed.is_empty());
        } else {
            assert_eq!(closed, ["new"]);
        }
    }
}

#[tokio::test]
async fn pin_tab_false_disables_a_pin_read_from_disk_on_attach() {
    use crate::native::tab_binding::{load, save, TabBinding};
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_PIN_TAB",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_PIN_TAB");
    // Tests that do not take the env lock write `default.target` into whatever
    // socket dir is current, so this binding lives under its own session name.
    guard.set("AGENT_BROWSER_SESSION", "pin-false-read-from-disk");
    let mut state = DaemonState::new();
    assert!(!state.pin_tab);
    let session = state.session_id.clone();
    // A binding written after boot, read back on attach.
    save(
        &session,
        &TabBinding {
            target_id: "ABCDEF0123456789".to_string(),
            url: "https://example.com".to_string(),
            pinned: true,
        },
    )
    .unwrap();
    apply_tab_binding_on_attach(&mut state, &Value::Null)
        .await
        .unwrap();
    assert!(state.pin_tab);

    let off = json!({ "action": "state_list", "id": "off", "settings": { "pin-tab": false } });
    let resp = execute_command(&off, &mut state).await;
    assert_eq!(resp["success"], true);
    assert!(!state.pin_tab);
    assert!(!load(&session).unwrap().unwrap().pinned);
}

/// A binding-recovery failure must tear the connection down: the attach
/// paths set `state.browser` before calling this, so returning the error
/// alone would let the next command skip the attach path and act on
/// whatever tab is selected. Force-red: drop `rollback_failed_launch`
/// from the error arm and `launch_identity` survives the error.
#[tokio::test]
async fn apply_tab_binding_rollback_clears_launch_state_on_recovery_failure() {
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_SESSION",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.set("AGENT_BROWSER_SESSION", "rollback-recovery-failure");

    let mut state = DaemonState::new();
    fs::write(
        super::super::tab_binding::binding_path(&state.session_id),
        "{not valid json",
    )
    .unwrap();
    state.launch_identity = Some(42);

    let err = apply_tab_binding_on_attach_or_rollback(&mut state, &Value::Null)
        .await
        .expect_err("a corrupt binding file is a recovery failure");

    assert!(
        err.contains("corrupt tab binding file"),
        "unexpected error: {}",
        err
    );
    assert!(
        state.launch_identity.is_none(),
        "the failed attach must be rolled back, not left committed"
    );
}

#[test]
fn should_follow_opened_tabs_limits_follow_to_activating_commands() {
    for (action, cmd) in [
        ("click", json!({})),
        ("dblclick", json!({})),
        ("tap", json!({})),
        ("press", json!({ "key": "Enter" })),
        ("keydown", json!({ "key": "Enter" })),
        ("keyup", json!({ "key": "Enter" })),
        ("mousedown", json!({})),
        ("mouseup", json!({})),
        ("mouse", json!({ "eventType": "mousePressed" })),
        ("mouse", json!({ "eventType": "mouseReleased" })),
        ("input_mouse", json!({ "type": "mousePressed" })),
        ("input_mouse", json!({ "type": "mouseReleased" })),
        ("input_touch", json!({})),
        ("input_touch", json!({ "type": "touchEnd" })),
        ("input_keyboard", json!({ "type": "keyDown" })),
        ("keyboard", json!({ "eventType": "keyDown" })),
        ("dispatch", json!({ "event": "click" })),
        ("evaluate", json!({ "script": "window.open('/x')" })),
        ("evalhandle", json!({ "script": "window.open('/x')" })),
        ("getbyrole", json!({})),
        ("getbytext", json!({ "subaction": "click" })),
    ] {
        assert!(
            should_follow_opened_tabs(action, &cmd),
            "{action} {cmd} should follow tabs"
        );
    }

    for (action, cmd) in [
        (
            "type",
            json!({ "selector": "#name", "text": "hello", "delay": 100 }),
        ),
        ("fill", json!({ "selector": "#name", "value": "hello" })),
        ("hover", json!({ "selector": "#name" })),
        ("scroll", json!({ "direction": "down" })),
        ("scrollintoview", json!({ "selector": "#name" })),
        ("focus", json!({ "selector": "#name" })),
        ("clear", json!({ "selector": "#name" })),
        ("selectall", json!({ "selector": "#name" })),
        ("setvalue", json!({ "selector": "#name", "value": "hello" })),
        ("inserttext", json!({ "text": "hello" })),
        ("upload", json!({ "selector": "input", "files": [] })),
        ("check", json!({ "selector": "#agree" })),
        ("uncheck", json!({ "selector": "#agree" })),
        (
            "select",
            json!({ "selector": "#country", "values": ["us"] }),
        ),
        (
            "multiselect",
            json!({ "selector": "#tags", "values": ["a"] }),
        ),
        ("mousemove", json!({ "x": 10, "y": 10 })),
        ("wheel", json!({ "deltaY": 100 })),
        ("drag", json!({})),
        ("swipe", json!({})),
        ("clipboard", json!({ "operation": "paste" })),
        ("mouse", json!({ "eventType": "mouseMoved" })),
        ("input_mouse", json!({ "type": "mouseMoved" })),
        ("input_mouse", json!({ "type": "mouseWheel" })),
        ("input_touch", json!({ "type": "touchMove" })),
        ("keyboard", json!({ "subaction": "type", "text": "hello" })),
        (
            "keyboard",
            json!({ "subaction": "insertText", "text": "hello" }),
        ),
        ("getbyrole", json!({ "subaction": "fill" })),
        ("getbyrole", json!({ "subaction": "check" })),
        ("getbyrole", json!({ "subaction": "hover" })),
        ("getbyrole", json!({ "subaction": "text" })),
        ("wait", json!({ "timeout": 1000 })),
    ] {
        assert!(
            !should_follow_opened_tabs(action, &cmd),
            "{action} {cmd} must not follow tabs"
        );
    }
}

#[tokio::test]
async fn execute_command_drops_tab_notices_for_closed_tabs() {
    let mut state = DaemonState::new();
    state.tab_notices.push(TabNotice::Background(2));
    state.tab_notices.push(TabNotice::Active(2));
    let resp = execute_command(&json!({ "id": "1", "action": "stream_status" }), &mut state).await;
    assert_eq!(resp["success"], true);
    assert!(resp.get("warning").is_none(), "{resp}");
}

#[tokio::test]
async fn test_close_clears_attached_target() {
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
        "AGENT_BROWSER_SESSION",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_NAMESPACE");
    guard.set("AGENT_BROWSER_SESSION", "close-clears-attached-target");
    let mut state = DaemonState::new();
    state.attached_target = Some(AttachedTarget::CdpPort(9222));
    handle_close(&mut state).await.unwrap();
    assert_eq!(state.attached_target, None);
}

#[test]
fn test_connection_setting_maps_to_attached_target() {
    assert_eq!(attached_target_for(&Connection::Local, "chrome"), None);
    assert_eq!(
        attached_target_for(&Connection::AutoConnect, "chrome"),
        Some(AttachedTarget::AutoConnect)
    );
    assert_eq!(
        attached_target_for(
            &Connection::Cdp("http://0.0.0.0:9222".to_string()),
            "chrome"
        ),
        Some(AttachedTarget::CdpUrl("http://0.0.0.0:9222".to_string()))
    );
    assert_eq!(
        attached_target_for(
            &Connection::Cdp("ws://127.0.0.1:9222/session".to_string()),
            "firefox"
        ),
        Some(AttachedTarget::BiDi(
            "ws://127.0.0.1:9222/session".to_string()
        ))
    );
    assert_eq!(
        attached_target_for(&Connection::Provider("Browserless".to_string()), "chrome"),
        Some(AttachedTarget::Provider("browserless".to_string()))
    );
    assert_eq!(
        attached_target_for(&Connection::Provider("ios".to_string()), "chrome"),
        None
    );
}

#[test]
fn attached_target_is_remote_cases() {
    assert!(AttachedTarget::Provider("browserless".to_string()).is_remote());
    assert!(!AttachedTarget::CdpPort(9222).is_remote());
    assert!(!AttachedTarget::AutoConnect.is_remote());

    for (raw, expected_remote) in [
        ("9222", false),
        ("4444", false),
        ("http://127.0.0.1:9222", false),
        ("http://localhost:4444", false),
        ("ws://[::1]:9222/devtools/browser/x", false),
        ("localhost:9222", true),
        ("http://3232235777:4444", true),
        ("wss://chrome.example.com/?token=t", true),
        ("ws://user:pw@10.0.0.5:9222", true),
        ("http://browser.internal:9222", true),
        ("https://grid.example.com:4444", true),
    ] {
        assert_eq!(
            AttachedTarget::CdpUrl(raw.to_string()).is_remote(),
            expected_remote,
            "{raw}"
        );
    }
}
