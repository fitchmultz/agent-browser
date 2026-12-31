use super::super::*;
use super::support::{isolated_state, provider_plugins, start_webdriver_response_server};
use crate::test_utils::EnvGuard;

#[tokio::test]
async fn firefox_dispatch_preserves_confirmation_until_confirmed_or_denied() {
    let mut state = DaemonState::new();
    state.engine = "firefox".into();
    state.settings.set(Key::Engine, json!("firefox"));
    state.policy = None;
    state.confirm_actions = None;
    let pending = || PendingConfirmation {
        action: "session_info".into(),
        cmd: json!({"action": "session_info", "id": "pending"}),
        approved_actions: Vec::new(),
        flow: None,
    };
    state.pending_confirmation = Some(pending());

    let error = bidi::actions::execute("unknown_action", &json!({}), &mut state)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "action_unsupported: `unknown_action` is not supported on BiDi"
    );
    assert!(state.pending_confirmation.is_some());
    let error = bidi::actions::execute("confirm", &json!({}), &mut state)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "action_unsupported: `confirm` is not supported on BiDi"
    );
    assert!(state.pending_confirmation.is_some());

    let response = execute_command(
        &json!({"action": "webmcp_result", "id": "unsupported"}),
        &mut state,
    )
    .await;
    assert_eq!(response["success"], false);
    assert_eq!(
        response["error"],
        "action_unsupported: `webmcp_result` requires Chrome (CDP) and is not supported on BiDi"
    );
    assert!(state.pending_confirmation.is_some());

    let response =
        execute_command(&json!({"action": "confirm", "id": "confirm"}), &mut state).await;
    assert_eq!(response["data"]["confirmed"], true);
    assert_eq!(response["data"]["result"]["success"], true);
    assert_eq!(response["data"]["result"]["data"]["engine"], "firefox");
    assert!(state.pending_confirmation.is_none());

    state.pending_confirmation = Some(pending());
    let response = execute_command(&json!({"action": "deny", "id": "deny"}), &mut state).await;
    assert_eq!(response["data"]["denied"], true);
    assert_eq!(response["data"]["action"], "session_info");
    assert!(state.pending_confirmation.is_none());
    assert!(state.bidi.is_none());
}

#[test]
fn test_policy_actions_use_command_plugins_for_auto_launch_mutators() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROVIDER"]);
    guard.remove("AGENT_BROWSER_PROVIDER");
    let cmd = json!({
        "action": "navigate",
        "id": "policy-plugin-1",
        "url": "https://example.com",
        "plugins": [
            {
                "name": "stealth",
                "command": "agent-browser-plugin-stealth",
                "capabilities": ["launch.mutate"]
            }
        ]
    });

    let actions = policy_actions_for_command(
        &cmd,
        "navigate",
        true,
        None,
        None,
        &Running::from_env(),
        None,
    );

    assert_eq!(actions[0], "navigate");
    assert!(actions.contains(&"plugin:stealth:launch.mutate".to_string()));
}

#[test]
fn test_policy_actions_skip_auto_launch_mutators_when_browser_is_healthy() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROVIDER"]);
    guard.remove("AGENT_BROWSER_PROVIDER");
    let cmd = json!({
        "action": "navigate",
        "id": "policy-plugin-healthy",
        "url": "https://example.com",
        "plugins": [
            {
                "name": "stealth",
                "command": "agent-browser-plugin-stealth",
                "capabilities": ["launch.mutate"]
            }
        ]
    });

    let actions = policy_actions_for_command(
        &cmd,
        "navigate",
        false,
        None,
        None,
        &Running::from_env(),
        None,
    );

    assert_eq!(actions, vec!["navigate".to_string()]);
}

#[test]
fn test_a11y_url_policy_actions_include_navigation() {
    let with_url = json!({
        "action": "a11y",
        "id": "a11y-policy-url",
        "url": "https://example.com"
    });
    // The handler navigates for any URL string, so an empty one is gated too.
    let with_empty_url = json!({
        "action": "a11y",
        "id": "a11y-policy-empty-url",
        "url": ""
    });
    let current_page = json!({
        "action": "a11y",
        "id": "a11y-policy-current"
    });

    for cmd in [with_url, with_empty_url] {
        assert_eq!(
            policy_actions_for_command(&cmd, "a11y", false, None, None, &Running::from_env(), None),
            vec!["a11y".to_string(), "navigate".to_string()],
            "{cmd} navigates"
        );
    }
    assert_eq!(
        policy_actions_for_command(
            &current_page,
            "a11y",
            false,
            None,
            None,
            &Running::from_env(),
            None
        ),
        vec!["a11y".to_string()]
    );
}

#[test]
fn test_policy_actions_include_nested_actions() {
    let actions = |cmd: Value| {
        let action = cmd["action"].as_str().unwrap().to_string();
        policy_actions_for_command(&cmd, &action, false, None, None, &Running::from_env(), None)
    };
    assert_eq!(
        actions(json!({ "action": "getbyrole" })),
        ["getbyrole", "click"]
    );
    assert_eq!(
        actions(json!({ "action": "nth", "subaction": "fill" })),
        ["nth", "fill"]
    );
    assert_eq!(
        actions(json!({ "action": "getbytext", "subaction": "text" })),
        ["getbytext", "gettext"]
    );
    assert_eq!(
        actions(json!({ "action": "vitals", "url": "https://example.com" })),
        ["vitals", "navigate"]
    );
    // Without a URL, `vitals` reloads the current page, which is a navigation.
    assert_eq!(
        actions(json!({ "action": "vitals" })),
        ["vitals", "navigate"]
    );
    assert_eq!(
        actions(json!({ "action": "diff_url" })),
        ["diff_url", "navigate"]
    );
    assert_eq!(
        actions(json!({
            "action": "wait",
            "locator": { "role": "button", "name": "Secret", "exact": true }
        })),
        ["wait", "getbyrole"]
    );
}

#[tokio::test]
async fn locator_metadata_is_denied_when_get_is_denied_and_refused_on_non_locator_actions() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    fs::write(
        &policy_path,
        r#"{"default":"deny","allow":["wait","navigate","flow_run"],"deny":["get","snapshot"]}"#,
    )
    .unwrap();

    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
    let resp = execute_command(
        &json!({
            "id": "locator-policy-deny",
            "action": "wait",
            "locator": { "role": "button", "name": "Secret", "exact": true }
        }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert!(
        resp["error"].as_str().unwrap_or("").contains("denied"),
        "{resp}"
    );

    let mut open_state = DaemonState::new();
    let bad = execute_command(
        &json!({
            "id": "locator-non-element",
            "action": "url",
            "locator": { "role": "button", "name": "Secret", "exact": true }
        }),
        &mut open_state,
    )
    .await;
    assert_eq!(bad["success"], false, "{bad}");
    assert!(
        bad["error"]
            .as_str()
            .unwrap_or("")
            .contains("does not accept a semantic locator"),
        "{bad}"
    );
}

#[test]
fn test_policy_actions_check_script_waits_as_eval() {
    let actions = |cmd: Value| {
        let action = cmd["action"].as_str().unwrap().to_string();
        policy_actions_for_command(&cmd, &action, false, None, None, &Running::from_env(), None)
    };
    assert_eq!(
        actions(json!({ "action": "waitforfunction", "expression": "window.ready" })),
        ["waitforfunction", "evaluate"]
    );
    // Plain `wait` reads its `function` field after text, a selector, and a
    // URL, and passes even an empty string to the page probe.
    assert_eq!(
        actions(json!({ "action": "wait", "function": "window.ready" })),
        ["wait", "evaluate"]
    );
    assert_eq!(
        actions(json!({ "action": "wait", "function": "" })),
        ["wait", "evaluate"]
    );
    assert_eq!(
        actions(json!({ "action": "wait", "function": "window.ready", "loadState": "load" })),
        ["wait", "evaluate"]
    );
    // `expression` belongs to `waitforfunction`, and `fn` to the
    // waitforfunction route, so a plain `wait` never runs either.
    assert_eq!(
        actions(json!({ "action": "wait", "expression": "window.ready" })),
        ["wait"]
    );
    assert_eq!(
        actions(json!({ "action": "wait", "fn": "window.ready" })),
        ["wait"]
    );
    for cmd in [
        json!({ "action": "wait", "selector": "h1" }),
        json!({ "action": "wait", "timeout": 50 }),
        json!({ "action": "wait", "text": "Welcome" }),
        json!({ "action": "wait", "url": "**/dashboard" }),
        json!({ "action": "wait", "loadState": "networkidle" }),
        json!({ "action": "wait", "text": "Welcome", "function": "window.ready" }),
        json!({ "action": "wait", "selector": "h1", "function": "window.ready" }),
        json!({ "action": "wait", "url": "**/dashboard", "function": "window.ready" }),
        json!({ "action": "waitforurl", "url": "**/dashboard" }),
    ] {
        assert_eq!(
            actions(cmd.clone()),
            [cmd["action"].as_str().unwrap().to_string()],
            "{cmd} is not a script wait"
        );
    }
}

#[test]
fn test_policy_actions_check_navigation_before_the_command() {
    let actions = |cmd: Value| {
        let action = cmd["action"].as_str().unwrap().to_string();
        policy_actions_for_command(&cmd, &action, false, None, None, &Running::from_env(), None)
    };
    for action in ["recording_start", "recording_restart"] {
        assert_eq!(
            actions(json!({ "action": action, "path": "take.webm", "url": "https://example.com" })),
            [action, "navigate"],
            "{action} with a URL navigates"
        );
        for cmd in [
            json!({ "action": action, "path": "take.webm" }),
            json!({ "action": action, "path": "take.webm", "url": "" }),
        ] {
            assert_eq!(actions(cmd.clone()), [action], "{cmd} does not navigate");
        }
    }
    assert_eq!(
        actions(json!({ "action": "auth_login", "name": "site" })),
        ["auth_login", "navigate"]
    );
    assert_eq!(
        actions(json!({ "action": "auth_login", "name": "site", "noNavigate": true })),
        ["auth_login"]
    );
}

#[test]
fn test_policy_actions_split_keyboard_by_subcommand() {
    let actions = |cmd: Value| {
        let action = cmd["action"].as_str().unwrap().to_string();
        policy_actions_for_command(&cmd, &action, false, None, None, &Running::from_env(), None)
    };
    for subaction in ["type", "insertText"] {
        assert_eq!(
            actions(json!({ "action": "keyboard", "subaction": subaction, "text": "hi" })),
            ["keyboard_type"],
            "keyboard {subaction} types text"
        );
    }
    for cmd in [
        json!({ "action": "keyboard", "eventType": "keyDown", "key": "Enter" }),
        json!({ "action": "keyboard", "eventType": "keyUp", "key": "Enter" }),
    ] {
        assert_eq!(
            actions(cmd.clone()),
            ["keyboard_key"],
            "{cmd} dispatches a raw key event"
        );
    }
}

#[test]
fn test_policy_actions_cover_a_tab_url_and_a_script() {
    let actions = |cmd: Value| {
        let action = cmd["action"].as_str().unwrap().to_string();
        policy_actions_for_command(&cmd, &action, false, None, None, &Running::from_env(), None)
    };
    assert_eq!(
        actions(json!({ "action": "tab_new", "url": "https://example.com" })),
        ["tab_new", "navigate"]
    );
    assert_eq!(actions(json!({ "action": "tab_new" })), ["tab_new"]);
    assert_eq!(
        actions(json!({ "action": "wait", "function": "() => true" })),
        ["wait", "evaluate"]
    );
    assert_eq!(
        actions(json!({ "action": "waitforfunction", "expression": "() => true" })),
        ["waitforfunction", "evaluate"]
    );
    assert_eq!(
        actions(json!({ "action": "addscript", "source": "1" })),
        ["addscript", "evaluate"]
    );
    assert_eq!(
        actions(json!({ "action": "setcontent", "html": "<script>1</script>" })),
        ["setcontent", "evaluate"]
    );
    assert_eq!(
        actions(json!({ "action": "wait", "selector": "#ready" })),
        ["wait"]
    );
    assert_eq!(
        actions(json!({ "action": "wait", "fn": null, "function": "1+1" })),
        ["wait", "evaluate"]
    );
}

#[test]
fn test_policy_actions_gate_state_load_as_navigate() {
    let cmd = json!({ "action": "state_load", "path": "state.json" });
    let actions = |protocol| {
        policy_actions_for_command(
            &cmd,
            "state_load",
            false,
            None,
            None,
            &Running::from_env(),
            protocol,
        )
    };
    assert_eq!(
        actions(Some(Protocol::WebDriver)),
        ["state_load", "navigate"]
    );
    assert_eq!(actions(Some(Protocol::Cdp)), ["state_load", "navigate"]);
    assert_eq!(actions(None), ["state_load", "navigate"]);
}

#[test]
fn test_policy_actions_use_command_plugins_for_provider_auto_launch() {
    let mut settings = Running::from_env();
    settings.set(Key::Provider, json!("browserbox"));
    let cmd = json!({
        "action": "navigate",
        "id": "policy-plugin-2",
        "url": "https://example.com",
        "plugins": [
            {
                "name": "browserbox",
                "command": "agent-browser-plugin-browserbox",
                "capabilities": ["browser.provider"]
            },
            {
                "name": "stealth",
                "command": "agent-browser-plugin-stealth",
                "capabilities": ["launch.mutate"]
            }
        ]
    });

    let actions = policy_actions_for_command(&cmd, "navigate", true, None, None, &settings, None);

    assert!(actions.contains(&"plugin:browserbox:browser.provider".to_string()));
    assert!(!actions.contains(&"plugin:stealth:launch.mutate".to_string()));
}

#[test]
fn test_policy_actions_follow_inherited_provider_attach() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROVIDER"]);
    guard.remove("AGENT_BROWSER_PROVIDER");
    let plugins = json!([
        {
            "name": "browserbox",
            "command": "agent-browser-plugin-browserbox",
            "capabilities": ["browser.provider"]
        },
        {
            "name": "stealth",
            "command": "agent-browser-plugin-stealth",
            "capabilities": ["launch.mutate"]
        }
    ]);
    let attached = AttachedTarget::Provider("browserbox".to_string());
    let launch = json!({ "action": "launch", "headless": false, "plugins": plugins });
    let navigate =
        json!({ "action": "navigate", "url": "https://example.com", "plugins": plugins });

    for actions in [
        policy_actions_for_command(
            &launch,
            "launch",
            false,
            Some(&attached),
            None,
            &Running::from_env(),
            None,
        ),
        policy_actions_for_command(
            &navigate,
            "navigate",
            true,
            Some(&attached),
            None,
            &Running::from_env(),
            None,
        ),
    ] {
        assert!(actions.contains(&"plugin:browserbox:browser.provider".to_string()));
        assert!(!actions.contains(&"plugin:stealth:launch.mutate".to_string()));
    }
}

#[test]
fn test_policy_actions_use_resolved_provider_plugin_capability() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROVIDER"]);
    guard.set("AGENT_BROWSER_PROVIDER", "browserbox");
    let cmd = json!({
        "action": "navigate",
        "id": "policy-plugin-duplicate-provider",
        "url": "https://example.com",
        "plugins": [
            {
                "name": "browserbox",
                "command": "global-browserbox",
                "capabilities": ["browser.provider"]
            },
            {
                "name": "browserbox",
                "command": "project-browserbox",
                "capabilities": ["command.run"]
            }
        ]
    });

    let actions = policy_actions_for_command(
        &cmd,
        "navigate",
        true,
        None,
        None,
        &Running::from_env(),
        None,
    );

    assert_eq!(actions, vec!["navigate".to_string()]);
}

#[test]
fn test_policy_actions_use_resolved_credential_plugin_capability() {
    let cmd = json!({
        "action": "auth_login",
        "id": "policy-plugin-duplicate-credential",
        "name": "example",
        "credentialProvider": "vault",
        "plugins": [
            {
                "name": "vault",
                "command": "global-vault",
                "capabilities": ["credential.read"]
            },
            {
                "name": "vault",
                "command": "project-vault",
                "capabilities": ["command.run"]
            }
        ]
    });

    let actions = policy_actions_for_command(
        &cmd,
        "auth_login",
        false,
        None,
        None,
        &Running::from_env(),
        None,
    );

    assert_eq!(
        actions,
        vec!["auth_login".to_string(), "navigate".to_string()]
    );
}

#[tokio::test]
async fn test_policy_denies_plugin_action_before_base_confirmation() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROVIDER"]);
    guard.remove("AGENT_BROWSER_PROVIDER");
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    fs::write(
        &policy_path,
        r#"{"confirm":["navigate"],"deny":["plugin:stealth:launch.mutate"]}"#,
    )
    .unwrap();

    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
    let cmd = json!({
        "action": "navigate",
        "id": "policy-plugin-deny",
        "url": "https://example.com",
        "plugins": [
            {
                "name": "stealth",
                "command": "agent-browser-plugin-stealth",
                "capabilities": ["launch.mutate"]
            }
        ]
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("plugin:stealth:launch.mutate"));
    assert!(state.pending_confirmation.is_none());
}

#[tokio::test]
async fn test_policy_denies_read_before_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    fs::write(&policy_path, r#"{"deny":["read"]}"#).unwrap();

    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
    let cmd = json!({
        "action": "read",
        "id": "read-denied",
        "url": "https://example.com/docs"
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    assert!(resp["error"].as_str().unwrap().contains("read"));
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn test_policy_denies_a11y_url_as_navigation_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    fs::write(&policy_path, r#"{"deny":["navigate"]}"#).unwrap();

    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
    let cmd = json!({
        "action": "a11y",
        "id": "a11y-navigation-denied",
        "url": "https://example.com"
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    assert!(resp["error"].as_str().unwrap().contains("navigate"));
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn test_restore_config_is_not_applied_before_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    fs::write(&policy_path, r#"{"confirm":["navigate"]}"#).unwrap();

    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
    state.session_name = Some("old-key".to_string());
    state.restore_status = "loaded".to_string();

    let cmd = json!({
        "action": "navigate",
        "id": "restore-confirm",
        "url": "https://example.com",
        "settings": { "restore-key": "new-key" }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], true);
    assert_eq!(resp["data"]["confirmation_required"], true);
    assert_eq!(state.session_name.as_deref(), Some("old-key"));
    assert_eq!(state.restore_status, "loaded");
}

#[tokio::test]
async fn test_read_with_url_uses_session_domain_filter_before_fetch() {
    let mut state = DaemonState::new();
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }
    let cmd = json!({
        "action": "read",
        "id": "read-url-denied",
        "url": "https://evil.example/private"
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    let error = resp["error"].as_str().unwrap();
    assert!(error.contains("evil.example"));
    assert!(error.contains("allowed domains"));
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn test_rejected_navigation_preserves_webmcp_invocations() {
    let mut state = DaemonState::new();
    state
        .webmcp
        .insert(webmcp::InvocationRecord::pending(
            "pending-1".to_string(),
            "pending-tool".to_string(),
            "frame-1".to_string(),
            "https://example.com".to_string(),
        ))
        .unwrap();
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }

    let error = handle_navigate(
        &json!({
            "action": "navigate",
            "url": "https://evil.example/private"
        }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("evil.example"));
    assert_eq!(state.webmcp.invocations["pending-1"].status, "pending");
}

#[tokio::test]
async fn test_read_with_url_cannot_broaden_session_domain_filter() {
    let mut state = DaemonState::new();
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }
    let cmd = json!({
        "action": "read",
        "id": "read-url-denied",
        "url": "https://evil.example/private",
        "allowedDomains": ["evil.example"]
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    let error = resp["error"].as_str().unwrap();
    assert!(error.contains("evil.example"));
    assert!(error.contains("allowed domains"));
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn test_read_without_url_does_not_auto_launch() {
    let mut state = DaemonState::new();
    let cmd = json!({ "action": "read", "id": "read-active-tab" });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("Browser not launched"));
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn test_read_without_url_blocks_disallowed_active_tab_before_content() {
    let (_env, mut state) = isolated_state();
    let (port, server) = start_webdriver_response_server(vec![(
        "/session/test-session/url",
        json!({ "value": "https://evil.example/private" }),
    )])
    .await;
    state.webdriver = Some(WebDriverSession::new(
        crate::native::webdriver::client::WebDriverClient::new_stub_with_session(
            port,
            "test-session".to_string(),
        ),
    ));
    let cmd = json!({
        "action": "read",
        "id": "read-active-tab-denied",
        "allowedDomains": ["example.com"]
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    let error = resp["error"].as_str().unwrap();
    assert!(error.contains("evil.example"));
    assert!(error.contains("allowed domains"));
    assert_eq!(server.await.unwrap(), 1);
}

#[tokio::test]
async fn test_read_without_url_uses_session_domain_filter_before_content() {
    let (_env, mut state) = isolated_state();
    let (port, server) = start_webdriver_response_server(vec![(
        "/session/test-session/url",
        json!({ "value": "https://evil.example/private" }),
    )])
    .await;
    {
        let mut df = state.domain_filter.write().await;
        *df = Some(DomainFilter::new("example.com"));
    }
    state.webdriver = Some(WebDriverSession::new(
        crate::native::webdriver::client::WebDriverClient::new_stub_with_session(
            port,
            "test-session".to_string(),
        ),
    ));
    let cmd = json!({
        "action": "read",
        "id": "read-active-tab-denied"
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false);
    let error = resp["error"].as_str().unwrap();
    assert!(error.contains("evil.example"));
    assert!(error.contains("allowed domains"));
    assert_eq!(server.await.unwrap(), 1);
}

#[tokio::test]
async fn test_read_without_url_allows_matching_active_tab() {
    let (_env, mut state) = isolated_state();
    let (port, server) = start_webdriver_response_server(vec![
        (
            "/session/test-session/url",
            json!({ "value": "https://example.com/app" }),
        ),
        (
            "/session/test-session/source",
            json!({ "value": "<html><body><h1>Account</h1><p>Signed in.</p></body></html>" }),
        ),
    ])
    .await;
    state.webdriver = Some(WebDriverSession::new(
        crate::native::webdriver::client::WebDriverClient::new_stub_with_session(
            port,
            "test-session".to_string(),
        ),
    ));
    let cmd = json!({
        "action": "read",
        "id": "read-active-tab-allowed",
        "allowedDomains": ["example.com"]
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], true);
    assert_eq!(resp["data"]["source"], "active-tab-html");
    let content = resp["data"]["content"].as_str().unwrap();
    assert!(content.contains("# Account"));
    assert!(content.contains("Signed in."));
    assert_eq!(server.await.unwrap(), 2);
}

#[tokio::test]
async fn test_a_policy_change_drops_the_pending_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let confirm_read = dir.path().join("a.json");
    let deny_read = dir.path().join("b.json");
    fs::write(&confirm_read, r#"{"confirm":["read"]}"#).unwrap();
    fs::write(&deny_read, r#"{"deny":["read"]}"#).unwrap();
    let mut state = DaemonState::new();

    let parked = execute_command(
        &json!({
            "id": "parked",
            "action": "read",
            "url": "http://127.0.0.1:9/",
            "settings": { "action-policy": confirm_read.to_str().unwrap() }
        }),
        &mut state,
    )
    .await;
    assert_eq!(parked["data"]["confirmation_required"], true);
    assert!(state.pending_confirmation.is_some());

    // The operator switches to the stricter policy, riding on any command.
    let switched = execute_command(
        &json!({
            "id": "switch",
            "action": "state_list",
            "settings": { "action-policy": deny_read.to_str().unwrap() }
        }),
        &mut state,
    )
    .await;
    assert_eq!(switched["success"], true);
    assert!(state.pending_confirmation.is_none());

    let confirmed =
        execute_command(&json!({ "id": "confirm", "action": "confirm" }), &mut state).await;
    assert_eq!(confirmed["success"], false);
    assert!(state.policy.is_some());
    assert_eq!(
        state.settings.security().action_policy_path.as_deref(),
        deny_read.to_str()
    );
}

/// An observation never rides a parked confirmation: approving it later must
/// not capture a page state nobody asked to render (O2).
#[tokio::test]
async fn test_a_parked_confirmation_drops_the_observation() {
    let mut state = DaemonState::new();
    let parked = execute_command(
        &json!({
            "id": "parked",
            "action": "navigate",
            "url": "https://a.test/",
            "observe": true,
            "settings": { "confirm-actions": "navigate" }
        }),
        &mut state,
    )
    .await;
    assert_eq!(parked["data"]["confirmation_required"], true, "{parked}");
    let pending = state.pending_confirmation.as_ref().expect("parked");
    assert!(pending.cmd.get("observe").is_none(), "{}", pending.cmd);
    assert_eq!(pending.cmd["url"], "https://a.test/");
    state.pending_confirmation = None;

    let cmd = json!({ "action": "click", "selector": "@e1", "observe": true });
    let parked = parked_confirmation_cmd(&cmd);
    assert!(parked.get("observe").is_none(), "{parked}");
    assert_eq!(parked["selector"], "@e1");
    assert_eq!(cmd["observe"], true, "the caller's command stays intact");
    assert!(confirmation_replay_command(&parked)
        .get("observe")
        .is_none());
}

#[test]
fn test_a_confirmation_replay_drops_only_the_policy_settings() {
    let replay = confirmation_replay_command(&json!({
        "action": "launch",
        "allowedDomains": ["a.example"],
        "settings": {
            "action-policy": "/tmp/a.json",
            "confirm-actions": "read",
            "allowed-domains": ["a.example"],
            "profile": "/tmp/p",
            "relaunch": true
        }
    }));
    assert_eq!(replay["allowedDomains"], json!(["a.example"]));
    assert_eq!(
        replay["settings"],
        json!({ "allowed-domains": ["a.example"], "profile": "/tmp/p", "relaunch": true })
    );

    let only_security = confirmation_replay_command(&json!({
        "action": "read",
        "settings": { "action-policy": "/tmp/a.json" }
    }));
    assert!(only_security.get("settings").is_none());
}

#[tokio::test]
async fn test_auto_launch_wrapper_does_not_inline_the_launch_future() {
    let (_env, mut state) = isolated_state();
    let cmd = Value::Null;
    let inner = std::mem::size_of_val(&auto_launch_with_settings(
        &mut state,
        Vec::new(),
        &cmd,
        false,
        None,
    ));
    let outer = std::mem::size_of_val(&auto_launch_with(&mut state, Vec::new(), &cmd, false, None));
    assert!(
        outer < inner,
        "auto_launch_with embeds the launch future ({outer} >= {inner} bytes)"
    );
}

#[tokio::test]
async fn test_a_confirmed_launch_keeps_the_allowed_domains_it_was_parked_with() {
    let (_env, mut state) = isolated_state();
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("policy.json");
    fs::write(&policy, r#"{"confirm":["navigate"]}"#).unwrap();

    let parked = execute_command(
        &json!({
            "id": "parked",
            "action": "navigate",
            "url": "https://a.example",
            "settings": {
                "action-policy": policy.to_str().unwrap(),
                "allowed-domains": ["a.example"],
                "executable-path": "/missing/chrome-for-test"
            }
        }),
        &mut state,
    )
    .await;
    assert_eq!(parked["data"]["confirmation_required"], true);
    assert!(
        state.domain_filter.read().await.is_none(),
        "deferred to the launch"
    );

    // The launch fails (no browser binary) after the settings apply.
    let _ = execute_command(&json!({ "id": "c", "action": "confirm" }), &mut state).await;

    assert_eq!(
        state.settings.security().allowed_domains,
        Some(vec!["a.example".to_string()])
    );
    assert!(state.domain_filter.read().await.is_some());
}

#[tokio::test]
async fn test_confirm_rechecks_unapproved_plugin_action() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROVIDER"]);
    guard.remove("AGENT_BROWSER_PROVIDER");
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    fs::write(
        &policy_path,
        r#"{"confirm":["navigate","plugin:stealth:launch.mutate"]}"#,
    )
    .unwrap();

    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
    let cmd = json!({
        "action": "navigate",
        "id": "policy-plugin-confirm",
        "url": "https://example.com",
        "plugins": [
            {
                "name": "stealth",
                "command": "agent-browser-plugin-stealth",
                "capabilities": ["launch.mutate"]
            }
        ]
    });

    let first = execute_command(&cmd, &mut state).await;
    assert_eq!(first["data"]["confirmation_required"], true);
    assert_eq!(first["data"]["action"], "navigate");

    let second = execute_command(
        &json!({ "id": "policy-plugin-confirm-2", "action": "confirm" }),
        &mut state,
    )
    .await;

    assert_eq!(second["success"], true);
    assert_eq!(
        second["data"]["result"]["data"]["confirmation_required"],
        true
    );
    assert_eq!(
        second["data"]["result"]["data"]["action"],
        "plugin:stealth:launch.mutate"
    );
    let pending = state.pending_confirmation.as_ref().unwrap();
    assert_eq!(pending.action, "plugin:stealth:launch.mutate");
    assert!(pending.approved_actions.iter().any(|a| a == "navigate"));
}

#[tokio::test]
async fn test_policy_denial_leaves_launch_settings_uncommitted() {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("policy.json");
    fs::write(&policy, r#"{"default":"allow","deny":["navigate"]}"#).unwrap();
    let (_env, mut state) = isolated_state();
    state.settings = Running::defaults();
    let cmd = json!({
        "id": "1",
        "action": "navigate",
        "url": "about:blank",
        "settings": { "action-policy": policy.to_str().unwrap(), "profile": "/tmp/p3" }
    });

    let resp = execute_command(&cmd, &mut state).await;

    assert_eq!(resp["success"], false, "{resp}");
    assert!(resp["error"].as_str().unwrap().contains("denied"), "{resp}");
    assert_eq!(state.settings.get(Key::Profile), None);
    assert_eq!(
        resp["data"]["lifecycle"]["settings"]["changes"][1]["applied"],
        false
    );
}

#[test]
fn test_policy_follows_a_provider_switched_through_settings() {
    let (_env, _) = isolated_state();
    let attached = AttachedTarget::CdpPort(9222);
    let mut settings = Running::defaults();
    settings.set(Key::Provider, json!("browserbox"));
    let navigate = json!({ "action": "navigate", "url": "https://example.com", "plugins": provider_plugins() });
    let launch = json!({ "action": "launch", "plugins": provider_plugins() });

    for (cmd, action, implicit) in [(&navigate, "navigate", true), (&launch, "launch", false)] {
        let actions = policy_actions_for_command(
            cmd,
            action,
            implicit,
            Some(&attached),
            None,
            &settings,
            None,
        );
        assert!(
            actions.contains(&"plugin:browserbox:browser.provider".to_string()),
            "{action}: {actions:?}"
        );
    }
    // Without a settings target the attachment still decides.
    let attached = AttachedTarget::Provider("browserbox".to_string());
    let actions = policy_actions_for_command(
        &navigate,
        "navigate",
        true,
        Some(&attached),
        None,
        &Running::defaults(),
        None,
    );
    assert!(actions.contains(&"plugin:browserbox:browser.provider".to_string()));
}
