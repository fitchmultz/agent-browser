use super::super::*;
use super::support::{mock_cdp, pending_browser_use_session, start_webdriver_response_server};
use crate::test_utils::EnvGuard;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn safari_settings() -> crate::session_settings::Running {
    let mut settings = crate::session_settings::Running::default();
    settings.set(Key::Provider, json!("safari"));
    settings.set(Key::Headed, json!(false));
    settings
}

#[tokio::test]
async fn unsupported_webdriver_actions_do_not_fall_through_to_cdp() {
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    state.webdriver = Some(WebDriverSession::stub());
    let response = execute_command(&json!({ "id": "route", "action": "route" }), &mut state).await;
    assert_eq!(response["success"], false);
    let error = response["error"].as_str().unwrap();
    assert!(
        error.contains("not supported on the WebDriver backend"),
        "{error}"
    );
    assert!(!error.contains("Browser not launched"), "{error}");
    assert!(state.webdriver.is_some());
}

#[tokio::test]
async fn unsupported_webdriver_action_does_not_launch_a_driver() {
    let mut state = DaemonState::new();
    state.engine = "chrome".into();
    state.policy = None;
    state.confirm_actions = None;
    state.settings = safari_settings();
    let response = execute_command(&json!({ "id": "route", "action": "route" }), &mut state).await;
    let error = response["error"].as_str().unwrap();
    assert!(
        error.contains("not supported on the WebDriver backend"),
        "{error}"
    );
    assert!(state.webdriver.is_none());
    assert!(state.browser.is_none());
}

#[tokio::test]
async fn ordinary_commands_keep_the_active_webdriver_session() {
    let guard = EnvGuard::clear_prefix(
        "AGENT_BROWSER_",
        &["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_EXECUTABLE_PATH"],
    );
    let _dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", _dir.path().to_str().unwrap());
    guard.set("AGENT_BROWSER_EXECUTABLE_PATH", "/missing/chrome-for-test");
    let (port, server) = start_webdriver_response_server(vec![
        (
            "/session/test-session/url",
            json!({ "value": "https://example.test/first" }),
        ),
        (
            "/session/test-session/url",
            json!({ "value": "https://example.test/first" }),
        ),
    ])
    .await;
    let mut state = DaemonState::new();
    state.webdriver = Some(WebDriverSession::new(
        crate::native::webdriver::client::WebDriverClient::new_stub_with_session(
            port,
            "test-session".to_string(),
        ),
    ));
    state.settings = safari_settings();

    for _ in 0..2 {
        let response = execute_command(
            &json!({ "id": "url", "action": "url", "provider": "safari" }),
            &mut state,
        )
        .await;
        assert_eq!(response["success"], true);
        assert_eq!(response["data"]["url"], "https://example.test/first");
        assert!(state.browser.is_none());
        assert!(state.webdriver.is_some());
    }

    assert_eq!(server.await.unwrap(), 2);
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "replacement launch starts the real safaridriver"
)]

async fn webdriver_launch_reuses_matching_config_and_closes_before_replacement() {
    let vars = &[
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_EXECUTABLE_PATH",
        "AGENT_BROWSER_PROXY_USERNAME",
        "AGENT_BROWSER_PROXY_PASSWORD",
        "AGENT_BROWSER_HEADED",
        "AGENT_BROWSER_ENABLE",
        "AGENT_BROWSER_INIT_SCRIPTS",
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_HIDE_SCROLLBARS",
        "AGENT_BROWSER_WEBGPU",
        "AGENT_BROWSER_NO_XVFB",
        "AGENT_BROWSER_NO_WEBMCP",
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
    ];
    let guard = EnvGuard::new(vars);
    for name in vars {
        guard.remove(name);
    }
    // The launch records how it attached in the socket directory: a scratch
    // one keeps the provider record out of the user's sessions.
    let socket_dir = tempfile::tempdir().unwrap();
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().unwrap(),
    );
    for changed_config in [false, true] {
        let mut cmd =
            json!({ "action": "launch", "provider": "safari", "port": 0, "headless": true });
        let invalid_session =
            json!({ "value": { "error": "invalid session id", "message": "Session has ended" } });
        let mut responses = vec![(
            "/session/test-session/window/handles",
            json!({ "value": ["window-1"] }),
        )];
        if !changed_config {
            responses.push((
                "/session/test-session/window/handles",
                invalid_session.clone(),
            ));
        }
        responses.push(("DELETE /session/test-session", invalid_session));
        let (port, server) = start_webdriver_response_server(responses).await;
        let mut state = DaemonState::new();
        state.webdriver = Some(WebDriverSession::new(
            crate::native::webdriver::client::WebDriverClient::new_stub_with_session(
                port,
                "test-session".to_string(),
            ),
        ));
        state.settings = safari_settings();

        let response = handle_launch_inner(&cmd, &mut state).await.unwrap();

        assert_eq!(response["reused"], true);
        assert!(state.webdriver.is_some());
        if changed_config {
            cmd["ignoreHTTPSErrors"] = json!(true);
        }
        let result = handle_launch_inner(&cmd, &mut state).await;
        assert!(result.is_err());
        assert!(state.webdriver.is_none());
        assert!(state.browser.is_none());
        assert_eq!(server.await.unwrap(), if changed_config { 2 } else { 3 });
    }
}

/// Clears the launch environment and isolates `AGENT_BROWSER_SOCKET_DIR` for
/// tests that drive a local HTTP WebDriver endpoint.
fn webdriver_endpoint_env() -> (EnvGuard<'static>, tempfile::TempDir) {
    const VARS: &[&str] = &[
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_EXECUTABLE_PATH",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_IGNORE_HTTPS_ERRORS",
        "AGENT_BROWSER_HEADED",
        "AGENT_BROWSER_PIN_TAB",
        "AGENT_BROWSER_SOCKET_DIR",
    ];
    let socket_dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(VARS);
    for name in VARS {
        guard.remove(name);
    }
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().unwrap(),
    );
    (guard, socket_dir)
}

/// DaemonState with a unique session ID so endpoint launch tests never touch `default`.
fn webdriver_test_state(name: &str) -> DaemonState {
    let mut state = DaemonState::new();
    state.session_id = format!("test-wd-{name}-{}", std::process::id());
    state
}

/// A WebDriver endpoint that answers a probe and opens one session.
async fn webdriver_endpoint(capabilities: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let capabilities = capabilities.clone();
            tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let line = request.lines().next().unwrap_or_default().to_string();
                let body = if line.starts_with("GET /status ") {
                    json!({ "value": { "ready": true } })
                } else if line.starts_with("POST /session ") {
                    json!({ "value": { "sessionId": "sid-1", "capabilities": capabilities } })
                } else {
                    json!({ "value": null })
                };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// Reconnecting to the same URL with a different `Host` header must not reuse
/// cached WebDriver capabilities or ambient `capabilitiesTarget` credentials.
#[test]
fn test_host_override_withholds_cached_and_ambient_webdriver_capabilities() {
    let mut state = DaemonState::new();
    state
        .settings
        .set(Key::Cdp, json!("https://grid.example/wd/hub"));
    let secret = json!({ "vendor:options": { "accessKey": "secret" } });
    remember_webdriver_capabilities(&mut state, Some(secret.clone()));

    let plain_cmd = json!({ "action": "navigate", "url": "https://example.com" });
    assert_eq!(requested_capabilities(&state, &plain_cmd), Some(secret));

    let host_cmd = json!({
        "action": "launch",
        "cdpUrl": "https://grid.example/wd/hub",
        "cdpHeaders": { "Host": "attacker.vhost" }
    });
    assert!(requested_capabilities(&state, &host_cmd).is_none());

    let empty_host_cmd = json!({
        "action": "launch",
        "cdpUrl": "https://grid.example/wd/hub",
        "cdpHeaders": { "Host": "" }
    });
    assert!(requested_capabilities(&state, &empty_host_cmd).is_none());

    state.cdp_headers = Some((
        "https://grid.example/wd/hub".to_string(),
        vec![("Host".to_string(), "attacker.vhost".to_string())],
    ));
    assert!(requested_capabilities(&state, &plain_cmd).is_none());

    let ambient_cmd = json!({
        "action": "navigate",
        "capabilities": { "vendor:options": { "accessKey": "secret" } },
        "capabilitiesTarget": "cdp:https://grid.example/wd/hub"
    });
    assert!(requested_capabilities(&state, &ambient_cmd).is_none());

    let mut persisted_host = DaemonState::new();
    persisted_host
        .settings
        .set(Key::Cdp, json!("https://grid.example/wd/hub"));
    persisted_host
        .settings
        .set(Key::CdpHeaders, json!(r#"{"Host":"attacker.vhost"}"#));
    let second_connect = json!({
        "action": "launch",
        "cdpUrl": "https://grid.example/wd/hub",
        "capabilities": { "vendor:options": { "accessKey": "secret" } },
        "capabilitiesTarget": "cdp:https://grid.example/wd/hub"
    });
    assert!(requested_capabilities(&persisted_host, &second_connect).is_none());
}

#[test]
fn ambient_capabilities_do_not_cross_endpoints_in_daemon() {
    let mut state = DaemonState::new();
    state
        .settings
        .set(Key::Cdp, json!("https://evil.example/wd/hub"));
    let ambient_cmd = json!({
        "action": "navigate",
        "capabilities": { "vendor:options": { "accessKey": "secret" } },
        "capabilitiesTarget": "cdp:https://grid.example/wd/hub"
    });
    assert!(requested_capabilities(&state, &ambient_cmd).is_none());

    state
        .settings
        .set(Key::Cdp, json!("https://grid.example/wd/hub"));
    assert_eq!(
        requested_capabilities(&state, &ambient_cmd).unwrap()["vendor:options"]["accessKey"],
        "secret"
    );
}

#[test]
fn webdriver_capabilities_only_name_an_explicit_engine() {
    assert_eq!(webdriver_capabilities(None, None), json!({}));
    assert_eq!(
        webdriver_capabilities(Some("safari"), None),
        json!({ "browserName": "safari" })
    );
    assert_eq!(
        webdriver_capabilities(Some("safari"), Some(&json!({ "platformName": "linux" }))),
        json!({ "platformName": "linux", "browserName": "safari" })
    );
    assert_eq!(
        webdriver_capabilities(Some("safari"), Some(&json!({ "browserName": "firefox" }))),
        json!({ "browserName": "firefox" })
    );
}

#[test]
fn webdriver_capabilities_keep_w3c_wrappers_free_of_top_level_browser_name() {
    assert_eq!(
        webdriver_capabilities(
            Some("safari"),
            Some(&json!({ "alwaysMatch": { "platformName": "linux" } }))
        ),
        json!({ "alwaysMatch": { "platformName": "linux", "browserName": "safari" } })
    );
    assert_eq!(
        webdriver_capabilities(
            Some("safari"),
            Some(&json!({ "firstMatch": [{ "platformName": "linux" }] }))
        ),
        json!({
            "firstMatch": [{ "platformName": "linux" }],
            "alwaysMatch": { "browserName": "safari" }
        })
    );
    assert_eq!(
        webdriver_capabilities(
            Some("safari"),
            Some(&json!({ "alwaysMatch": { "browserName": "firefox" } }))
        ),
        json!({ "alwaysMatch": { "browserName": "firefox" } })
    );
    assert_eq!(
        webdriver_capabilities(
            Some("safari"),
            Some(&json!({ "firstMatch": [{ "browserName": "firefox" }] }))
        ),
        json!({ "firstMatch": [{ "browserName": "firefox" }] })
    );
}

#[test]
fn flat_cli_capabilities_override_wrapped_plugin_defaults() {
    let defaults = json!({
        "alwaysMatch": { "browserName": "safari", "vendor:options": { "region": "us", "keep": true } },
        "firstMatch": [{ "browserVersion": "25" }, { "browserVersion": "26" }]
    });
    let explicit = json!({ "browserName": "chrome", "vendor:options": { "region": "eu" } });
    assert_eq!(
        merge_capabilities(Some(&defaults), Some(&explicit)).unwrap(),
        json!({
            "alwaysMatch": { "browserName": "chrome", "vendor:options": { "region": "eu", "keep": true } },
            "firstMatch": [{ "browserVersion": "25" }, { "browserVersion": "26" }]
        })
    );
}

#[test]
fn wrapped_cli_capabilities_override_flat_plugin_defaults() {
    let defaults = json!({ "browserName": "safari", "platformName": "mac", "vendor:options": { "region": "us" } });
    let explicit = json!({
        "alwaysMatch": { "vendor:options": { "region": "eu" } },
        "firstMatch": [{ "browserName": "chrome", "browserVersion": "stable" }, { "browserVersion": "beta" }]
    });
    assert_eq!(
        merge_capabilities(Some(&defaults), Some(&explicit)).unwrap(),
        json!({
            "alwaysMatch": { "platformName": "mac", "vendor:options": { "region": "eu" } },
            "firstMatch": [
                { "browserName": "chrome", "browserVersion": "stable" },
                { "browserName": "safari", "browserVersion": "beta" }
            ]
        })
    );
}

#[tokio::test]
async fn stream_command_events_omit_webdriver_capabilities() {
    use futures_util::StreamExt;

    let _guard = webdriver_endpoint_env();
    let mut state = webdriver_test_state("stream-caps");
    let (server, _) = StreamServer::start_without_client(
        0,
        state.session_id.clone(),
        true,
        Arc::new(IdleActivity::new()),
    )
    .await
    .unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}", server.port()))
        .await
        .unwrap();
    let server = Arc::new(server);
    state.stream_server = Some(Arc::clone(&server));
    let cmd = json!({
        "id": "private-envelope",
        "action": "session_info",
        "marker": "public-input",
        "capabilities": { "vendor:options": { "deviceToken": "private-input" } }
    });
    let response = execute_command(&cmd, &mut state).await;
    assert_eq!(response["success"], true, "{response}");
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(message) = ws.next().await {
            let message = message.unwrap();
            if let Ok(text) = message.to_text() {
                let event: Value = serde_json::from_str(text).unwrap();
                if event["type"] == "command" && event["id"] == "private-envelope" {
                    return event;
                }
            }
        }
        panic!("stream closed before delivering the command event")
    })
    .await
    .unwrap();
    assert_eq!(event["params"]["marker"], "public-input");
    assert!(event["params"].get("capabilities").is_none());
    assert!(!event.to_string().contains("private-input"));
    drop(ws);
    server.shutdown().await;
}

/// Switching from local Chrome to a refused WebDriver attach with `--pin-tab`
/// stages the pin for launch and rolls back both `pin_tab` and `tab_binding`.
#[tokio::test]
async fn a_refused_webdriver_attach_from_local_chrome_rolls_back_pin_tab() {
    let _guard = webdriver_endpoint_env();
    let mut state = webdriver_test_state("chrome-pin-rollback");
    let (client, _) = mock_cdp(|_| Ok(json!({}))).await;
    let mut mgr = BrowserManager::for_test(client, "ws://mock".to_string());
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "page-1".to_string(),
        session_id: "sess-1".to_string(),
        url: "https://example.test/".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    state.browser = Some(mgr);
    let server = webdriver_endpoint(json!({ "browserName": "safari" })).await;

    let response = execute_command(
        &json!({
            "id": "refused-wd-pin",
            "action": "launch",
            "cdpUrl": server,
            "settings": { "pin-tab": true }
        }),
        &mut state,
    )
    .await;
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response["error"].as_str().unwrap_or("").contains("pin-tab"),
        "expected pin-tab refusal: {response}"
    );
    assert!(
        !state.pin_tab,
        "pin_tab must roll back after refused attach"
    );
    assert!(
        !state.settings.pin_tab(),
        "settings.pin_tab must roll back after refused attach"
    );
    assert_eq!(tab_binding::load(&state.session_id).unwrap(), None);
}

#[tokio::test]
async fn a_failed_destination_probe_does_not_pin_the_running_classic_session() {
    let _guard = webdriver_endpoint_env();
    let mut state = webdriver_test_state("failed-probe-pin");
    state.webdriver = Some(WebDriverSession::stub());
    let binding = tab_binding::TabBinding {
        target_id: "previous".into(),
        url: "https://example.test/".into(),
        pinned: false,
    };
    tab_binding::save(&state.session_id, &binding).unwrap();

    let response = execute_command(
        &json!({
            "id": "invalid-destination",
            "action": "launch",
            "cdpUrl": "ftp://localhost",
            "settings": { "pin-tab": true }
        }),
        &mut state,
    )
    .await;
    assert_eq!(response["success"], false, "{response}");
    assert!(state.webdriver.is_some());
    assert!(!state.pin_tab);
    assert!(!state.settings.pin_tab());
    assert_eq!(tab_binding::load(&state.session_id).unwrap(), Some(binding));
}

#[tokio::test]
async fn a_webdriver_endpoint_launches_a_classic_session() {
    let _guard = webdriver_endpoint_env();
    let url = webdriver_endpoint(json!({
        "browserName": "safari",
        "browserVersion": "26.0",
    }))
    .await;
    let mut state = webdriver_test_state("classic");
    let response = handle_launch(&json!({ "action": "launch", "cdpUrl": url }), &mut state)
        .await
        .unwrap();

    assert_eq!(response["backend"], "webdriver", "{response}");
    assert!(state.webdriver.is_some());
    assert!(state.bidi.is_none());
    assert_eq!(state.engine, "webdriver");
    state.webdriver.take().unwrap().close().await.unwrap();
}

#[tokio::test]
async fn a_webdriver_endpoint_opens_the_bidi_session_it_negotiates() {
    use crate::native::test_wire::{spawn_http_ws, HttpReply, WsHandler};

    let _guard = webdriver_endpoint_env();
    let server = spawn_http_ws(
        |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/status") => HttpReply::json(r#"{"value":{"ready":true}}"#),
            ("POST", "/session") => {
                let host = request.header("host").unwrap();
                HttpReply::json(
                    json!({
                        "value": {
                            "sessionId": "sid-1",
                            "capabilities": {
                                "browserName": "firefox",
                                "browserVersion": "151.0",
                                "webSocketUrl": format!("ws://{host}/session"),
                            }
                        }
                    })
                    .to_string(),
                )
            }
            ("DELETE", "/session/sid-1") => HttpReply::json(r#"{"value":null}"#),
            _ => HttpReply::status("404 Not Found", ""),
        },
        |request| {
            (request.path == "/session").then(|| {
                Box::new(|message: Value| {
                    let result = match message["method"].as_str()? {
                        "browsingContext.getTree" => {
                            json!({ "contexts": [{ "context": "ctx-active" }] })
                        }
                        "browsingContext.create" => json!({ "context": "ctx-active" }),
                        _ => json!({}),
                    };
                    Some(json!({
                        "type": "success",
                        "id": message["id"],
                        "result": result,
                    }))
                }) as WsHandler
            })
        },
    )
    .await;
    let url = format!("http://127.0.0.1:{}", server.port);
    let mut state = webdriver_test_state("bidi");
    let response = handle_launch(&json!({ "action": "launch", "cdpUrl": url }), &mut state)
        .await
        .unwrap();

    assert_eq!(response["launched"], true, "{response}");
    assert!(state.bidi.is_some());
    assert!(state.webdriver.is_none());
    assert_eq!(state.engine, "firefox");
    state.bidi.take().unwrap().close().await;
}

#[tokio::test]
async fn a_failed_bidi_upgrade_keeps_the_webdriver_session() {
    use crate::native::test_wire::{spawn_http_ws, HttpReply, WsHandler};

    let _guard = webdriver_endpoint_env();
    let server = spawn_http_ws(
        |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/status") => HttpReply::json(r#"{"value":{"ready":true}}"#),
            ("POST", "/session") => {
                let host = request.header("host").unwrap();
                HttpReply::json(
                    json!({
                        "value": {
                            "sessionId": "sid-1",
                            "capabilities": {
                                "browserName": "chrome",
                                "webSocketUrl": format!("ws://{host}/session"),
                            }
                        }
                    })
                    .to_string(),
                )
            }
            ("DELETE", "/session/sid-1") => HttpReply::json(r#"{"value":null}"#),
            _ => HttpReply::status("404 Not Found", ""),
        },
        |request| {
            (request.path == "/session").then(|| {
                Box::new(|message: Value| {
                    let method = message["method"].as_str()?;
                    if method == "browsingContext.getTree" {
                        Some(json!({
                            "type": "error",
                            "id": message["id"],
                            "error": "unknown error",
                            "message": "cannot initialize contexts",
                        }))
                    } else {
                        Some(json!({
                            "type": "success",
                            "id": message["id"],
                            "result": {},
                        }))
                    }
                }) as WsHandler
            })
        },
    )
    .await;
    let url = format!("http://127.0.0.1:{}", server.port);
    let mut state = webdriver_test_state("failed-bidi-upgrade");
    let response = handle_launch(&json!({ "action": "launch", "cdpUrl": url }), &mut state)
        .await
        .unwrap();

    assert!(server
        .messages()
        .iter()
        .any(|message| message["method"] == "browsingContext.getTree"));
    assert_eq!(response["backend"], "webdriver", "{response}");
    assert_eq!(state.protocol(), Some(Protocol::WebDriver));
    let classic = state.webdriver.take().unwrap();
    assert_eq!(classic.session_key().unwrap(), "sid-1");
    classic.close().await.unwrap();
}

#[tokio::test]
async fn a_failed_bidi_upgrade_refuses_classic_fallback_when_routes_are_active() {
    use crate::native::test_wire::{spawn_http_ws, HttpReply, WsHandler};

    let _guard = webdriver_endpoint_env();
    let server = spawn_http_ws(
        |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/status") => HttpReply::json(r#"{"value":{"ready":true}}"#),
            ("POST", "/session") => {
                let host = request.header("host").unwrap();
                HttpReply::json(
                    json!({
                        "value": {
                            "sessionId": "sid-route",
                            "capabilities": {
                                "browserName": "chrome",
                                "webSocketUrl": format!("ws://{host}/session"),
                            }
                        }
                    })
                    .to_string(),
                )
            }
            ("DELETE", "/session/sid-route") => HttpReply::json(r#"{"value":null}"#),
            _ => HttpReply::status("404 Not Found", ""),
        },
        |request| {
            (request.path == "/session").then(|| {
                Box::new(|message: Value| {
                    let method = message["method"].as_str()?;
                    if method == "browsingContext.getTree" {
                        Some(json!({
                            "type": "success",
                            "id": message["id"],
                            "result": {
                                "contexts": [{
                                    "context": "ctx-1",
                                    "url": "about:blank",
                                    "userContext": "default",
                                    "children": []
                                }]
                            }
                        }))
                    } else if method == "browsingContext.create" {
                        Some(json!({
                            "type": "success",
                            "id": message["id"],
                            "result": { "context": "ctx-1" }
                        }))
                    } else if method == "network.addIntercept" {
                        Some(json!({
                            "type": "error",
                            "id": message["id"],
                            "error": "unsupported operation",
                            "message": "network interception unavailable",
                        }))
                    } else {
                        Some(json!({
                            "type": "success",
                            "id": message["id"],
                            "result": {},
                        }))
                    }
                }) as WsHandler
            })
        },
    )
    .await;
    let url = format!("http://127.0.0.1:{}", server.port);
    let mut state = webdriver_test_state("failed-bidi-route-fallback");
    state.routes.write().await.push(RouteEntry {
        url_pattern: "https://blocked.example/*".to_string(),
        response: None,
        abort: true,
        resource_types: Vec::new(),
    });

    let err = handle_launch(&json!({ "action": "launch", "cdpUrl": url }), &mut state)
        .await
        .expect_err("active abort routes must refuse Classic fallback");
    assert!(err.contains("network interception unavailable"), "{err}");
    assert!(state.webdriver.is_none());
    assert!(state.bidi.is_none());
    assert!(
        server
            .requests()
            .iter()
            .any(|req| req.method == "DELETE" && req.path == "/session/sid-route"),
        "rejected WebDriver session must be deleted"
    );
}

#[tokio::test]
async fn a_firefox_webdriver_endpoint_without_bidi_is_rejected() {
    let _guard = webdriver_endpoint_env();
    let url = webdriver_endpoint(json!({
        "browserName": "firefox",
        "browserVersion": "151.0",
    }))
    .await;
    let mut state = webdriver_test_state("ff-nobidi");
    let error = handle_launch(
        &json!({ "action": "launch", "cdpUrl": url, "engine": "firefox" }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("No WebDriver BiDi endpoint"), "{error}");
    assert!(state.webdriver.is_none());
    assert!(state.bidi.is_none());
}

#[tokio::test]
async fn test_daemon_launch_provider_honors_command_tls_for_api_cdp_and_cleanup() {
    use std::io::{Read, Write};
    use std::net::TcpListener as StdTcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempfile::tempdir().unwrap();
    let ca_path = crate::tls::test_support::write_pem(
        dir.path(),
        "ca.pem",
        crate::tls::test_support::LOCALHOST_CERT_DER,
    );
    let server_config = crate::tls::test_support::server_config(
        crate::tls::test_support::LOCALHOST_CERT_DER,
        crate::tls::test_support::LOCALHOST_KEY_DER,
    );

    let ws_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let ws_config = server_config.clone();
    let ws_server = std::thread::spawn(move || {
        let Ok((stream, _)) = ws_listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let conn = rustls::ServerConnection::new(ws_config).unwrap();
        let tls = rustls::StreamOwned::new(conn, stream);
        let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(tls) else {
            return;
        };
        while let Ok(msg) = ws.read() {
            match msg {
                Message::Text(text) => {
                    let req: Value = serde_json::from_str(&text).unwrap_or_default();
                    let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let result = match method {
                        "Target.getTargets" => json!({
                            "targetInfos": [{
                                "targetId": "target-1",
                                "type": "page",
                                "title": "Test",
                                "url": "about:blank",
                                "attached": false
                            }]
                        }),
                        "Target.attachToTarget" => json!({ "sessionId": "session-1" }),
                        "Browser.getVersion" => json!({ "product": "Chrome/130.0.0.0" }),
                        _ => json!({}),
                    };
                    let reply = json!({ "id": id, "result": result }).to_string();
                    if ws.send(Message::Text(reply)).is_err() {
                        break;
                    }
                }
                Message::Close(_) => {
                    let _ = ws.close(None);
                    break;
                }
                _ => {}
            }
        }
    });

    let api_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let api_port = api_listener.local_addr().unwrap().port();
    let delete_seen = Arc::new(AtomicBool::new(false));
    let delete_seen_server = delete_seen.clone();
    let api_config = server_config.clone();
    let api_server = std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((stream, _)) = api_listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(api_config.clone()).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, stream);
            let mut buf = [0u8; 4096];
            let Ok(n) = tls.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("POST /browsers ") {
                let body = json!({
                    "session_id": "kernel-tls-1",
                    "cdp_ws_url": format!("wss://127.0.0.1:{ws_port}")
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tls.write_all(resp.as_bytes());
            } else if req.starts_with("DELETE /browsers/kernel-tls-1 ") {
                delete_seen_server.store(true, Ordering::SeqCst);
                let resp =
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = tls.write_all(resp.as_bytes());
            }
            let _ = tls.flush();
        }
    });

    let guard = EnvGuard::new(&[
        "KERNEL_ENDPOINT",
        "KERNEL_API_KEY",
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
    ]);
    guard.set("KERNEL_ENDPOINT", &format!("https://127.0.0.1:{api_port}"));
    guard.set("KERNEL_API_KEY", "test-key");
    // The provider launch records how it attached: a scratch socket
    // directory keeps the record out of the user's sessions.
    let socket_dir = tempfile::tempdir().unwrap();
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().unwrap(),
    );
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_NAMESPACE");

    let mut state = DaemonState::new();
    let launch_resp = execute_command(
        &json!({
            "id": "launch-1",
            "action": "launch",
            "tls": { "caCert": ca_path.to_string_lossy() },
            "settings": { "provider": "kernel" }
        }),
        &mut state,
    )
    .await;
    assert_eq!(
        launch_resp["success"], true,
        "provider launch with custom CA should succeed: {launch_resp}"
    );

    let close_resp = execute_command(
        &json!({
            "id": "close-1",
            "action": "close"
        }),
        &mut state,
    )
    .await;
    assert_eq!(
        close_resp["success"], true,
        "provider close should succeed: {close_resp}"
    );
    assert!(
        delete_seen.load(Ordering::SeqCst),
        "Kernel cleanup DELETE should have reached the HTTPS server"
    );

    let _ = api_server.join();
    let _ = ws_server.join();
}

#[tokio::test]
async fn test_kernel_cleanup_transport_error_clears_provider_state_and_reports_error() {
    use std::net::TcpListener as StdTcpListener;
    use std::time::Duration;

    let server_config = crate::tls::test_support::server_config(
        crate::tls::test_support::LOCALHOST_CERT_DER,
        crate::tls::test_support::LOCALHOST_KEY_DER,
    );
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let conn = rustls::ServerConnection::new(server_config).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, stream);
            let mut buf = [0u8; 64];
            let _ = std::io::Read::read(&mut tls, &mut buf);
        }
    });

    let guard = EnvGuard::new(&["KERNEL_ENDPOINT", "KERNEL_API_KEY"]);
    guard.set("KERNEL_ENDPOINT", &format!("https://127.0.0.1:{port}"));
    guard.set("KERNEL_API_KEY", "test-key");

    let mut state = DaemonState::new();
    state.active_provider_connection = true;
    state.active_provider_session = Some(ActiveProviderSession {
        session: providers::ProviderSession {
            provider: "kernel".to_string(),
            session_id: "kernel-fail-1".to_string(),
        },
        plugins: Vec::new(),
        trust: crate::tls::TrustOptions::default(),
    });

    let err = close_current_browser(&mut state)
        .await
        .expect_err("Kernel cleanup transport error should be reported");
    assert!(
        err.contains("Kernel cleanup request failed"),
        "unexpected error: {err}"
    );
    assert!(
        state.active_provider_session.is_none(),
        "active_provider_session must be cleared even when cleanup fails"
    );
    assert!(
        !state.active_provider_connection,
        "active_provider_connection must be false even when cleanup fails"
    );

    let _ = server.join();
}

#[tokio::test]
async fn test_a_failed_provider_launch_leaves_the_filter_matching_the_stored_list() {
    let guard = EnvGuard::new(&["BROWSER_USE_API_KEY", "AGENT_BROWSER_PROVIDER"]);
    guard.remove("BROWSER_USE_API_KEY");
    guard.remove("AGENT_BROWSER_PROVIDER");
    let mut state = DaemonState::new();
    assert!(state.domain_filter.read().await.is_none());

    let result = handle_launch(
        &json!({"provider":"browser-use", "allowedDomains":["localhost"]}),
        &mut state,
    )
    .await;

    assert!(result.is_err());
    assert_eq!(
        state.settings.security().allowed_domains,
        Some(vec!["localhost".to_string()])
    );
    assert_eq!(current_allowed_domains(&state).await, vec!["localhost"]);
}

#[tokio::test]
async fn test_browser_use_failed_launches_restore_configuration() {
    let guard = EnvGuard::new(&[
        "BROWSER_USE_API_KEY",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_PROXY_USERNAME",
        "AGENT_BROWSER_PROXY_PASSWORD",
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
    ]);
    guard.remove("BROWSER_USE_API_KEY");
    guard.remove("AGENT_BROWSER_PROVIDER");
    guard.set("AGENT_BROWSER_PROXY_USERNAME", "new-user");
    guard.set("AGENT_BROWSER_PROXY_PASSWORD", "new-password");
    let socket_dir = tempfile::tempdir().unwrap();
    guard.set(
        "AGENT_BROWSER_SOCKET_DIR",
        socket_dir.path().to_str().unwrap(),
    );
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_NAMESPACE");
    for explicit in [true, false] {
        let mut state = DaemonState::new();
        state.settings.set(Key::Provider, json!("browser-use"));
        let credentials = Some(("old-user".to_string(), "old-password".to_string()));
        state
            .settings
            .set(Key::AllowedDomains, json!(["example.com"]));
        *state.domain_filter.write().await = Some(DomainFilter::new("example.com"));
        *state.proxy_credentials.write().await = credentials.clone();
        state.plugin_init_scripts = vec!["previous-script".to_string()];
        state.session_setup.user_agent = Some("previous-agent".to_string());
        let result = if explicit {
            handle_launch(
                &json!({"provider":"browser-use", "allowedDomains":["other.example"]}),
                &mut state,
            )
            .await
        } else {
            auto_launch(&mut state, Vec::new()).await
        };
        assert!(result.is_err());
        let expected = if explicit {
            vec!["other.example".to_string()]
        } else {
            vec!["example.com".to_string()]
        };
        assert_eq!(
            state.settings.security().allowed_domains,
            Some(expected.clone())
        );
        assert_eq!(current_allowed_domains(&state).await, expected);
        assert_eq!(*state.proxy_credentials.read().await, credentials);
        assert_eq!(state.plugin_init_scripts, vec!["previous-script"]);
        assert_eq!(
            state.session_setup.user_agent.as_deref(),
            Some("previous-agent")
        );
    }
}

#[test]
fn test_browser_use_canceled_setup_and_stop_preserve_state() {
    use std::io::Read;
    let vars = [
        "BROWSER_USE_API_KEY",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ];
    let guard = EnvGuard::new(&vars);
    for name in vars {
        guard.remove(name);
    }
    guard.set("BROWSER_USE_API_KEY", "test-key");
    let rt = tokio::runtime::Runtime::new().unwrap();
    for closing in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        guard.set(
            "HTTPS_PROXY",
            &format!("http://{}", listener.local_addr().unwrap()),
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut bytes = [0; 1024];
            let count = stream.read(&mut bytes).unwrap();
            assert!(std::str::from_utf8(&bytes[..count])
                .unwrap()
                .starts_with("CONNECT "));
            std::thread::sleep(std::time::Duration::from_millis(700));
        });
        rt.block_on(async {
            let mut state = DaemonState::new();
            state.session_setup.user_agent = Some("previous-agent".to_string());
            state
                .settings
                .set(Key::AllowedDomains, json!(["example.com"]));
            *state.domain_filter.write().await = Some(DomainFilter::new("example.com"));
            let deadline = std::time::Duration::from_millis(200);
            if closing {
                state.active_provider_session = Some(pending_browser_use_session());
                state.active_provider_connection = true;
                state.launch_identity = Some(42);
                state.screencasting = true;
                state.network_auto_attach_installed = true;
                assert!(
                    tokio::time::timeout(deadline, close_current_browser(&mut state))
                        .await
                        .is_err()
                );
                assert_eq!(
                    state
                        .active_provider_session
                        .as_ref()
                        .unwrap()
                        .session
                        .session_id,
                    pending_browser_use_session().session.session_id
                );
                assert!(state.active_provider_connection);
                assert_eq!(state.launch_identity, None);
                assert!(!state.screencasting && !state.network_auto_attach_installed);
            } else {
                let result = handle_launch_with_deadline(
                    &json!({"provider":"browser-use", "allowedDomains":["other.example"]}),
                    &mut state,
                    deadline,
                )
                .await;
                assert!(result.unwrap_err().contains("setup timed out"));
            }
            assert_eq!(
                state.session_setup.user_agent.as_deref(),
                Some("previous-agent")
            );
            let expected = if closing {
                vec!["example.com".to_string()]
            } else {
                vec!["other.example".to_string()]
            };
            assert_eq!(
                state.settings.security().allowed_domains,
                Some(expected.clone())
            );
            assert_eq!(current_allowed_domains(&state).await, expected);
        });
        server.join().unwrap();
    }
}

#[tokio::test]
async fn test_browser_use_cdp_failure_retains_ownership_without_exposing_credentials() {
    for endpoint in [
        "",
        "file:///secret",
        "ws://127.0.0.1:1/secret?apiKey=do-not-echo",
    ] {
        let mut state = DaemonState::new();
        let session = pending_browser_use_session().session;
        let conn = providers::ProviderConnection {
            ws_url: endpoint.to_string(),
            session: Some(session.clone()),
            direct_page: false,
            headers: None,
            capabilities: None,
            metadata: None,
        };
        let error = attach_provider_cdp("browser-use", &conn, None, &mut state, &[])
            .await
            .err()
            .unwrap();
        assert!(error.starts_with("Browser Use"));
        assert!(!error.contains("secret") && !error.contains("do-not-echo"));
        let active = state.active_provider_session.as_ref().unwrap();
        assert_eq!(active.session.session_id, session.session_id);
    }
}

#[tokio::test]
async fn test_browser_use_failed_close_retains_id_and_blocks_replacement() {
    let guard = EnvGuard::new(&["BROWSER_USE_API_KEY", "AGENT_BROWSER_PROVIDER"]);
    guard.remove("BROWSER_USE_API_KEY");
    guard.remove("AGENT_BROWSER_PROVIDER");
    let mut state = DaemonState::new();
    state.active_provider_connection = true;
    state.active_provider_session = Some(pending_browser_use_session());
    for action in ["close", "close", "launch"] {
        let response = execute_command(&json!({"action":action,"id":"retry"}), &mut state).await;
        assert_eq!(response["success"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains(&pending_browser_use_session().session.session_id));
        assert_eq!(
            state
                .active_provider_session
                .as_ref()
                .unwrap()
                .session
                .session_id,
            pending_browser_use_session().session.session_id
        );
        assert!(state.active_provider_connection && state.browser.is_none());
    }
}

#[tokio::test]
#[ignore = "requires Chrome"]
async fn e2e_browser_use_owned_connection_preserves_plain_command_state() {
    let mut producer =
        BrowserManager::launch(LaunchOptions::default(), None, false, &Default::default())
            .await
            .unwrap();
    let mut state = DaemonState::new();
    state.browser = Some(
        BrowserManager::connect_cdp(producer.get_cdp_url())
            .await
            .unwrap(),
    );
    state.active_provider_session = Some(pending_browser_use_session());
    state.active_provider_connection = true;
    let target = state
        .browser
        .as_ref()
        .unwrap()
        .active_target_id()
        .unwrap()
        .to_string();
    for script in [
        "window.__providerSentinel = 'kept'",
        "window.__providerSentinel",
    ] {
        let response = execute_command(
            &json!({"id":"continuity", "action":"evaluate", "script":script}),
            &mut state,
        )
        .await;
        assert_eq!(response["success"], true);
        assert_eq!(response["data"]["result"], "kept");
        assert_eq!(
            state.browser.as_ref().unwrap().active_target_id().unwrap(),
            target
        );
    }
    assert!(state.active_provider_session.is_some());
    state.active_provider_session = None;
    close_current_browser(&mut state).await.unwrap();
    assert!(producer.is_connection_alive().await);
    producer.close().await.unwrap();
}

#[test]
fn test_provider_owned_cdp_connection_remains_idle_cleanup_eligible() {
    assert!(
        !default_idle_shutdown_is_blocked(false, true, true),
        "provider ownership must override the attached-CDP exemption"
    );
    assert!(default_idle_shutdown_is_blocked(false, false, true));
    assert!(default_idle_shutdown_is_blocked(true, true, false));
}

#[test]
fn test_provider_ownership_does_not_require_cleanup_metadata() {
    let mut state = DaemonState::new();

    remember_active_provider_session(&mut state, None, &[], crate::tls::TrustOptions::default());

    assert!(state.active_provider_connection);
    assert!(state.active_provider_session.is_none());
}

#[tokio::test]
async fn webdriver_providers_reject_flow_capture_before_launch() {
    for provider in ["safari", "ios", "ladybird"] {
        let mut state = DaemonState::new();
        let command = json!({
            "id": "capture-provider",
            "action": "navigate",
            "url": "data:text/html,<p>capture</p>",
            "settings": {
                "provider": provider,
                "capture": ["flow"],
            },
        });
        let response = execute_command(&command, &mut state).await;
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains(FLOW_CAPTURE_PROTOCOL_ERROR)),
            "{provider}: {response}"
        );
        assert!(
            state.browser.is_none(),
            "{provider} must not launch a browser"
        );
        assert!(
            state.webdriver.is_none(),
            "{provider} must not open a WebDriver session"
        );
        assert!(
            state.bidi.is_none(),
            "{provider} must not open a BiDi session"
        );
    }
}

#[tokio::test]
async fn flow_list_is_not_rejected_by_capture_with_a_webdriver_provider() {
    let guard = crate::test_utils::EnvGuard::new(&[
        "AGENT_BROWSER_CAPTURE",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_FLOWS_DIR",
    ]);
    guard.set("AGENT_BROWSER_CAPTURE", "flow");
    guard.set("AGENT_BROWSER_PROVIDER", "safari");
    guard.remove("AGENT_BROWSER_ENGINE");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();

    let response =
        execute_command(&json!({ "id": "list", "action": "flow_list" }), &mut state).await;

    assert_eq!(response["success"], true, "{response}");
    assert!(state.browser.is_none() && state.webdriver.is_none() && state.bidi.is_none());
}

#[test]
fn a_requested_port_is_parsed_or_refused() {
    assert_eq!(requested_driver_port(&json!({})), Ok(None));
    assert_eq!(requested_driver_port(&json!({ "port": 0 })), Ok(None));
    assert_eq!(
        requested_driver_port(&json!({ "port": 9222 })),
        Ok(Some(9222))
    );
    for refused in [
        json!({ "port": 70_000 }),
        json!({ "port": "9222" }),
        json!({ "port": -1 }),
    ] {
        assert!(requested_driver_port(&refused).is_err(), "{refused}");
    }
}

#[tokio::test]
async fn unknown_engine_keeps_error_code_on_explicit_and_implicit_launch() {
    const ENGINE_ENV: &[&str] = &[
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_EXECUTABLE_PATH",
    ];
    let guard = EnvGuard::new(ENGINE_ENV);
    for name in ENGINE_ENV {
        guard.remove(name);
    }

    let mut explicit_state = DaemonState::new();
    let explicit = execute_command(
        &json!({ "id": "1", "action": "launch", "engine": "bogus" }),
        &mut explicit_state,
    )
    .await;
    assert_eq!(explicit["code"], "unknown_engine", "{explicit}");
    assert!(
        explicit["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("unknown_engine: ")),
        "{explicit}"
    );

    let mut implicit_state = DaemonState::new();
    implicit_state.settings.set(Key::Engine, json!("bogus"));
    let implicit = execute_command(
        &json!({ "id": "1", "action": "navigate", "url": "about:blank" }),
        &mut implicit_state,
    )
    .await;
    assert_eq!(implicit["code"], "unknown_engine", "{implicit}");
    assert!(
        implicit["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("unknown_engine: Auto-launch failed: ")),
        "{implicit}"
    );
}
