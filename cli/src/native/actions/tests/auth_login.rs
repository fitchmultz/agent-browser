use super::super::*;
use super::support::mock_cdp;
use crate::test_utils::EnvGuard;

#[tokio::test]
async fn test_auth_login_releases_remote_objects_after_failures() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    for failure in [
        "ok",
        "describe-transient",
        "probe-exception",
        "write-changed",
        "write-exception",
        "write-protocol",
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut releases = Vec::new();
            let mut issued: Vec<String> = Vec::new();
            let mut evaluations = 0;
            let mut calls = 0;
            let mut resolves = 0;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let mut response = json!({ "id": request["id"] });
                response["result"] = match request["method"].as_str().unwrap() {
                    "Runtime.evaluate" => {
                        evaluations += 1;
                        let object_id = format!("node-{evaluations}");
                        issued.push(object_id.clone());
                        json!({ "result": { "type": "object", "subtype": "node",
                            "objectId": object_id } })
                    }
                    "DOM.describeNode" if failure == "describe-transient" && evaluations == 1 => {
                        response["error"] =
                            json!({ "code": -32000, "message": "No node with given id found" });
                        Value::Null
                    }
                    "DOM.describeNode" => json!({ "node": { "backendNodeId": 42 } }),
                    "DOM.resolveNode" => {
                        resolves += 1;
                        let object_id = format!("auth-node-{resolves}");
                        issued.push(object_id.clone());
                        json!({ "object": { "type": "object", "objectId": object_id } })
                    }
                    "Runtime.callFunctionOn" => {
                        calls += 1;
                        if calls == 1 {
                            if failure == "probe-exception" {
                                issued.push("probe-result".to_string());
                                issued.push("probe-exception".to_string());
                                json!({
                                    "result": { "type": "object", "objectId": "probe-result" },
                                    "exceptionDetails": { "text": "Page exception",
                                        "exception": { "type": "object", "objectId": "probe-exception" } }
                                })
                            } else {
                                json!({ "result": { "type": "string", "value": "ready-exec" } })
                            }
                        } else if failure == "write-exception" {
                            issued.push("write-result".to_string());
                            issued.push("write-exception".to_string());
                            json!({
                                "result": { "type": "object", "objectId": "write-result" },
                                "exceptionDetails": { "text": "Page exception",
                                    "exception": { "type": "object", "objectId": "write-exception" } }
                            })
                        } else if failure == "write-protocol" {
                            response["error"] = json!({ "code": -32000, "message": "CDP failure" });
                            Value::Null
                        } else if failure == "write-changed" {
                            json!({ "result": { "type": "string", "value": "document-changed" } })
                        } else {
                            json!({ "result": { "type": "string", "value": "filled" } })
                        }
                    }
                    "Runtime.releaseObject" => {
                        releases.push(request["params"]["objectId"].as_str().unwrap().to_string());
                        json!({})
                    }
                    other => panic!("Unexpected command: {other}"),
                };
                ws.send(Message::Text(response.to_string())).await.unwrap();
            }
            (issued, releases)
        });
        let client = CdpClient::connect(&url).await.unwrap();
        let element = super::super::wait_for_any_selector(&client, "session", &["input"], 1_000)
            .await
            .unwrap();
        let origin =
            super::super::auth_login_origin("https://example.com/login", "credential").unwrap();
        let world = super::super::AuthLoginPinnedWorld {
            execution_context_id: 7,
            loader_id: "loader-1".to_string(),
        };
        let filled = element
            .fill(&client, "session", &origin, &world, "test-value")
            .await;
        client.close().await;
        let (mut issued, mut releases) = server.await.unwrap();
        assert_eq!(
            filled.is_ok(),
            matches!(failure, "ok" | "describe-transient"),
            "{failure}"
        );
        issued.sort();
        releases.sort();
        assert_eq!(releases, issued, "{failure}");
    }
}

/// A mid-login CDP disconnect must stop the selector wait immediately with a
/// fixed diagnostic, not poll every selector to the deadline and then report
/// a missing field.
#[tokio::test]
async fn test_auth_login_wait_stops_on_dead_cdp_session() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let session_not_found = "Session with given id not found.";
    let target_closed = "Target closed";
    for (label, message) in [
        ("channel-closed", None),
        ("session-not-found", Some(session_not_found)),
        ("target-closed", Some(target_closed)),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let Some(message) = message else {
                // Drop the socket the way a crashed browser would.
                return;
            };
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let response = json!({
                    "id": request["id"],
                    "error": { "code": -32000, "message": message },
                });
                if ws.send(Message::Text(response.to_string())).await.is_err() {
                    return;
                }
            }
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let started = tokio::time::Instant::now();
        let error = super::super::wait_for_any_selector(&client, "session", &["input"], 5_000)
            .await
            .err()
            .expect("a dead session should stop the wait");
        let elapsed = started.elapsed();
        assert_eq!(error, AUTH_LOGIN_SESSION_CLOSED_ERROR, "{label}");
        assert!(
            elapsed < std::time::Duration::from_millis(1_500),
            "{label} polled for {elapsed:?}"
        );
    }
}

/// A destroyed execution context is transient: the wait keeps polling.
#[tokio::test]
async fn test_auth_login_wait_retries_transient_navigation_errors() {
    let (client, calls) = mock_cdp(|_| Err("Execution context was destroyed.".to_string())).await;
    let started = tokio::time::Instant::now();
    let error = super::super::wait_for_any_selector(&client, "session", &["input"], 400)
        .await
        .err()
        .expect("the wait should time out");
    assert_eq!(error, "Wait timed out after 400ms");
    assert!(started.elapsed() >= std::time::Duration::from_millis(400));
    assert!(
        calls.lock().unwrap().len() > 1,
        "the wait should poll again after a transient navigation error"
    );
}

#[tokio::test]
async fn test_auth_login_submit_outcomes_are_sanitized_and_release_objects() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    for (outcome, expected_error) in [
        ("submitted", None),
        ("disabled", Some(AUTH_LOGIN_SUBMIT_DISABLED_ERROR)),
        ("document-changed", Some(AUTH_LOGIN_PAGE_CHANGED_ERROR)),
        (
            "origin-mismatch",
            Some(AUTH_LOGIN_PAGE_ORIGIN_CHANGED_ERROR),
        ),
        ("unusable", Some(AUTH_LOGIN_SUBMIT_ERROR)),
        ("exception", Some(AUTH_LOGIN_SUBMIT_ERROR)),
        ("protocol-error", Some(AUTH_LOGIN_SUBMIT_ERROR)),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut releases = Vec::new();
            let mut resolve_params = None;
            let mut call_params = None;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let mut response = json!({ "id": request["id"] });
                response["result"] = match request["method"].as_str().unwrap() {
                    "DOM.resolveNode" => {
                        resolve_params = Some(request["params"].clone());
                        json!({ "object": { "type": "object", "objectId": "auth-submit" } })
                    }
                    "Runtime.callFunctionOn" => {
                        call_params = Some(request["params"].clone());
                        match outcome {
                            "exception" => json!({
                                "result": { "type": "object", "objectId": "submit-result" },
                                "exceptionDetails": {
                                    "text": "Page exception",
                                    "exception": { "type": "object", "objectId": "submit-exception" }
                                }
                            }),
                            "protocol-error" => {
                                response["error"] = json!({
                                    "code": -32000,
                                    "message": "submit failed: https://example.com/secret-path-sentinel?credential-query-sentinel#credential-fragment-sentinel"
                                });
                                Value::Null
                            }
                            other => json!({ "result": { "type": "string", "value": other } }),
                        }
                    }
                    "Runtime.releaseObject" => {
                        releases.push(request["params"]["objectId"].as_str().unwrap().to_string());
                        json!({})
                    }
                    other => panic!("Unexpected command: {other}"),
                };
                ws.send(Message::Text(response.to_string())).await.unwrap();
            }
            (resolve_params, call_params, releases)
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let origin =
            super::super::auth_login_origin("https://example.com/login", "credential").unwrap();
        let world = super::super::AuthLoginPinnedWorld {
            execution_context_id: 7,
            loader_id: "loader-1".to_string(),
        };
        let element = super::super::AuthLoginElement {
            backend_node_id: 42,
        };
        let submitted = element.submit(&client, "session", &origin, &world).await;
        client.close().await;
        let (resolve_params, call_params, releases) = server.await.unwrap();

        let error = submitted.as_ref().err().map(String::as_str);
        assert_eq!(error, expected_error, "{outcome}");
        for sentinel in [
            "secret-path-sentinel",
            "credential-query-sentinel",
            "credential-fragment-sentinel",
            "submit-exception",
            "CDP error",
        ] {
            if let Some(error) = error {
                assert!(
                    !error.contains(sentinel),
                    "{outcome} leaked {sentinel}: {error}"
                );
            }
        }

        let resolve_params = resolve_params.expect("submit should resolve the node");
        assert_eq!(resolve_params["backendNodeId"], 42, "{outcome}");
        assert_eq!(resolve_params["executionContextId"], 7, "{outcome}");
        let call_params = call_params.expect("submit should call the pinned node");
        assert_eq!(
            call_params["functionDeclaration"], AUTH_LOGIN_SUBMIT_JS,
            "{outcome}"
        );
        assert_eq!(call_params["objectId"], "auth-submit", "{outcome}");
        assert_eq!(call_params["arguments"][0]["value"], origin.0, "{outcome}");
        assert!(releases.contains(&"auth-submit".to_string()), "{outcome}");
        if outcome == "exception" {
            assert!(
                releases.contains(&"submit-exception".to_string()),
                "{outcome}"
            );
        }
    }
}

#[tokio::test]
async fn test_auth_login_pinned_world_rechecks_frame_tree() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    for (case, expected_error) in [
        ("matching", None),
        ("loader-changed", Some(AUTH_LOGIN_PAGE_CHANGED_ERROR)),
        ("security-changed", Some(AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR)),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let case = case.to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let mut response = json!({ "id": request["id"] });
                response["result"] = match request["method"].as_str().unwrap() {
                    "Page.createIsolatedWorld" => json!({ "executionContextId": 5 }),
                    "Page.getFrameTree" => {
                        let loader_id = if case == "loader-changed" {
                            "loader-2"
                        } else {
                            "loader-1"
                        };
                        let security_origin = if case == "security-changed" {
                            "https://attacker.example"
                        } else {
                            "https://example.com"
                        };
                        json!({ "frameTree": { "frame": {
                            "id": "frame-1",
                            "loaderId": loader_id,
                            "url": "https://example.com/login",
                            "securityOrigin": security_origin
                        } } })
                    }
                    other => panic!("Unexpected command: {other}"),
                };
                ws.send(Message::Text(response.to_string())).await.unwrap();
            }
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let bound = super::super::AuthLoginBoundPage {
            target_id: "target-1".to_string(),
            session_id: "session".to_string(),
        };
        let authorized = super::super::auth_login_live_page(
            &bound,
            &super::super::AuthLoginFrame {
                frame_id: "frame-1".to_string(),
                loader_id: "loader-1".to_string(),
                url: "https://example.com/login".to_string(),
                security_origin: "https://example.com".to_string(),
            },
        )
        .unwrap();
        let pinned = super::super::pin_auth_login_world(&client, &authorized, None).await;
        client.close().await;
        server.await.unwrap();
        match expected_error {
            None => assert_eq!(pinned.unwrap().execution_context_id, 5),
            Some(expected) => assert_eq!(pinned.unwrap_err(), expected),
        }
    }
}

#[test]
fn test_auth_login_pinned_world_reuses_only_same_loader() {
    let authorized = super::super::auth_login_live_page(
        &super::super::AuthLoginBoundPage {
            target_id: "target-1".to_string(),
            session_id: "session".to_string(),
        },
        &super::super::AuthLoginFrame {
            frame_id: "frame-1".to_string(),
            loader_id: "loader-1".to_string(),
            url: "https://example.com/login".to_string(),
            security_origin: "https://example.com".to_string(),
        },
    )
    .unwrap();
    let mut world = super::super::AuthLoginPinnedWorld {
        execution_context_id: 5,
        loader_id: "loader-1".to_string(),
    };
    assert!(world.still_pinned_to(&authorized));
    world.loader_id = "loader-2".to_string();
    assert!(!world.still_pinned_to(&authorized));
}

#[cfg(unix)]
#[tokio::test]
async fn test_auth_login_does_not_resolve_plugin_without_browser() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let marker_path = dir.path().join("credential-plugin-invoked");
    let plugin_path = dir.path().join("mock-credential-plugin");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
printf invoked > "$1"
cat >/dev/null
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"credential":{"username":"user","password":"pass","url":"https://example.com/login"}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();

    let mut state = DaemonState::new();
    let cmd = json!({
        "id": "auth-plugin-no-browser",
        "action": "auth_login",
        "name": "example",
        "credentialProvider": "mock",
        "plugins": [
            {
                "name": "mock",
                "command": plugin_path.to_string_lossy(),
                "args": [marker_path.to_string_lossy()],
                "capabilities": ["credential.read"]
            }
        ]
    });

    let err = handle_auth_login(&cmd, &mut state).await.unwrap_err();

    assert_eq!(err, "Browser not launched");
    assert!(!marker_path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn test_auth_login_no_navigate_rejects_missing_page_before_plugin_resolution() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let marker_path = dir.path().join("credential-plugin-invoked");
    let plugin_path = dir.path().join("mock-credential-plugin");
    fs::write(
        &plugin_path,
        r#"#!/bin/sh
printf invoked > "$1"
cat >/dev/null
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"credential":{"username":"user","password":"pass","url":"https://example.com/login"}}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&plugin_path, perms).unwrap();

    let mut state = DaemonState::new();
    let cmd = json!({
        "id": "auth-plugin-no-page",
        "action": "auth_login",
        "name": "example",
        "noNavigate": true,
        "credentialProvider": "mock",
        "plugins": [
            {
                "name": "mock",
                "command": plugin_path.to_string_lossy(),
                "args": [marker_path.to_string_lossy()],
                "capabilities": ["credential.read"]
            }
        ]
    });

    let err = handle_auth_login(&cmd, &mut state).await.unwrap_err();

    assert_eq!(err, AUTH_LOGIN_NO_NAVIGATE_PAGE_ERROR);
    assert!(!marker_path.exists());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn test_credentials_roundtrip_via_actions() {
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::new(&["HOME", "USERPROFILE", "AGENT_BROWSER_ENCRYPTION_KEY"]);
    _env.set("HOME", home.path().to_str().unwrap());
    _env.set("USERPROFILE", home.path().to_str().unwrap());
    _env.set("AGENT_BROWSER_ENCRYPTION_KEY", &"a".repeat(64));

    let mut state = DaemonState::new();

    let set_cmd = json!({
        "action": "credentials_set",
        "name": "test-cred-action",
        "username": "user",
        "password": "pass",
        "id": "c1"
    });
    let result = execute_command(&set_cmd, &mut state).await;
    assert_eq!(result["success"], true);

    let get_cmd = json!({
        "action": "credentials_get",
        "name": "test-cred-action",
        "id": "c2"
    });
    let result = execute_command(&get_cmd, &mut state).await;
    assert_eq!(result["success"], true);
    assert_eq!(result["data"]["username"], "user");

    let list_cmd = json!({ "action": "credentials_list", "id": "c3" });
    let result = execute_command(&list_cmd, &mut state).await;
    assert_eq!(result["success"], true);

    let del_cmd = json!({
        "action": "credentials_delete",
        "name": "test-cred-action",
        "id": "c4"
    });
    let result = execute_command(&del_cmd, &mut state).await;
    assert_eq!(result["success"], true);
}

#[test]
fn test_auth_login_origin_mismatch_error_is_sanitized() {
    let current = auth_login_origin(
        "https://login.example.com/current-path-sentinel?current-query-sentinel#current-fragment-sentinel",
        "current page",
    )
    .unwrap();
    let expected = auth_login_origin(
        "https://example.com/credential-path-sentinel?credential-query-sentinel#credential-fragment-sentinel",
        "credential",
    )
    .unwrap();
    let error = ensure_auth_login_origin_matches(&current, &expected).unwrap_err();

    assert_eq!(
        error,
        "Current page origin https://login.example.com does not match credential origin https://example.com"
    );
    for sentinel in [
        "current-path-sentinel",
        "current-query-sentinel",
        "current-fragment-sentinel",
        "credential-path-sentinel",
        "credential-query-sentinel",
        "credential-fragment-sentinel",
    ] {
        assert!(!error.contains(sentinel));
    }
}

fn auth_login_test_bound_page() -> AuthLoginBoundPage {
    AuthLoginBoundPage {
        target_id: "target-1".to_string(),
        session_id: "session-1".to_string(),
    }
}

fn auth_login_test_frame(url: &str, security_origin: &str, loader_id: &str) -> AuthLoginFrame {
    AuthLoginFrame {
        frame_id: "frame-1".to_string(),
        loader_id: loader_id.to_string(),
        url: url.to_string(),
        security_origin: security_origin.to_string(),
    }
}

fn auth_login_test_live_page(origin: &str, loader_id: &str) -> AuthLoginLivePage {
    auth_login_live_page(
        &auth_login_test_bound_page(),
        &auth_login_test_frame(&format!("{origin}/login"), origin, loader_id),
    )
    .expect("test frame should be authorized")
}

#[test]
fn test_auth_login_rejects_unverifiable_bound_document() {
    let expected = auth_login_origin("https://example.com/login", "credential").unwrap();
    assert_eq!(
        check_auth_login_live_page(None, &expected, None).unwrap_err(),
        AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR
    );

    for (url, security_origin) in [
        ("about:blank", "null"),
        ("data:text/html,login", "null"),
        ("blob:https://example.com/id", "null"),
        ("https://example.com/login", "null"),
        ("https://example.com/login", "://"),
        ("https://example.com/login", "file://"),
        ("https://example.com/login", ""),
        ("https://example.com/login", "https://attacker.example"),
        ("blob:https://example.com/id", "https://example.com"),
        ("https://attacker.example/login", "https://example.com"),
    ] {
        let frame = auth_login_test_frame(url, security_origin, "loader-1");
        assert_eq!(
            auth_login_live_page(&auth_login_test_bound_page(), &frame).unwrap_err(),
            AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR,
            "{url} {security_origin}"
        );
    }

    let frame = auth_login_test_frame("https://example.com/login", "https://example.com", "");
    assert_eq!(
        auth_login_live_page(&auth_login_test_bound_page(), &frame).unwrap_err(),
        AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR
    );
}

#[test]
fn test_auth_login_default_navigation_enforces_credential_origin() {
    let provider_url = auth_login_credential_url(
        None,
        Some("https://id.example.com/provider/login".to_string()),
    );
    let provider_origin = auth_login_origin(&provider_url, "credential").unwrap();
    assert_eq!(provider_origin.0, "https://id.example.com");
    assert!(check_auth_login_live_page(
        Some(&auth_login_test_live_page(
            "https://id.example.com",
            "loader-1"
        )),
        &provider_origin,
        None,
    )
    .is_ok());

    let override_url = auth_login_credential_url(
        Some("https://login.example.com/override"),
        Some("https://id.example.com/provider/login".to_string()),
    );
    assert_eq!(
        auth_login_origin(&override_url, "credential").unwrap().0,
        "https://login.example.com"
    );
}

#[test]
fn test_auth_login_rejects_cross_origin_redirect() {
    let expected = auth_login_origin("https://example.com/login", "credential").unwrap();
    let redirected = auth_login_test_live_page("https://attacker.example", "loader-2");
    assert_eq!(
        check_auth_login_live_page(Some(&redirected), &expected, None).unwrap_err(),
        "Current page origin https://attacker.example does not match credential origin https://example.com"
    );
}

#[test]
fn test_auth_login_rejects_document_change_between_checks() {
    let expected = auth_login_origin("https://example.com/login", "credential").unwrap();
    let authorized = auth_login_test_live_page("https://example.com", "loader-1");
    let replaced = auth_login_test_live_page("https://example.com", "loader-2");
    assert_eq!(
        check_auth_login_live_page(Some(&replaced), &expected, Some(&authorized)).unwrap_err(),
        AUTH_LOGIN_PAGE_CHANGED_ERROR
    );
    assert!(check_auth_login_live_page(Some(&authorized), &expected, Some(&authorized)).is_ok());
}

/// Every stage diagnostic comes from the function that produces it, driven
/// by CDP errors that carry URL, selector, and credential sentinels. None of
/// those sentinels may reach the caller.
#[tokio::test]
async fn test_auth_login_live_page_errors_are_sanitized() {
    const SENTINELS: [&str; 8] = [
        "credential-path-sentinel",
        "credential-query-sentinel",
        "credential-fragment-sentinel",
        "current-path-sentinel",
        "current-query-sentinel",
        "username-secret-sentinel",
        "password-secret-sentinel",
        "selector-sentinel",
    ];
    fn assert_sanitized(error: &str, expected: &str) {
        assert_eq!(error, expected);
        for sentinel in SENTINELS {
            assert!(!error.contains(sentinel), "leaked {sentinel}: {error}");
        }
    }

    let expected = auth_login_origin(
        "https://example.com/credential-path-sentinel?credential-query-sentinel#credential-fragment-sentinel",
        "credential",
    )
    .unwrap();
    assert_sanitized(
        &check_auth_login_live_page(None, &expected, None).unwrap_err(),
        AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR,
    );
    assert_sanitized(
        &check_auth_login_live_page(
            Some(&auth_login_test_live_page(
                "https://login.example.com",
                "loader-2",
            )),
            &expected,
            None,
        )
        .unwrap_err(),
        "Current page origin https://login.example.com does not match credential origin https://example.com",
    );
    assert_sanitized(
        &check_auth_login_live_page(
            Some(&auth_login_test_live_page(
                "https://example.com",
                "loader-2",
            )),
            &expected,
            Some(&auth_login_test_live_page(
                "https://example.com",
                "loader-1",
            )),
        )
        .unwrap_err(),
        AUTH_LOGIN_PAGE_CHANGED_ERROR,
    );
    assert_sanitized(
        &auth_login_live_page(
            &auth_login_test_bound_page(),
            &auth_login_test_frame(
                "https://example.com/current-path-sentinel?current-query-sentinel",
                "null",
                "loader-2",
            ),
        )
        .map(|_| ())
        .unwrap_err(),
        AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR,
    );

    let secret =
        "https://example.com/current-path-sentinel?credential-query-sentinel#credential-fragment-sentinel";
    let credential = "password-secret-sentinel";

    // Live page read failure.
    let (client, _) = mock_cdp(move |_| Err(format!("getFrameTree failed for {secret}"))).await;
    assert_sanitized(
        &read_auth_login_live_page(&client, &auth_login_test_bound_page())
            .await
            .unwrap_err(),
        AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR,
    );
    client.close().await;

    // Pinned isolated world failure.
    let (client, _) =
        mock_cdp(move |_| Err(format!("createIsolatedWorld failed for {secret}"))).await;
    assert_sanitized(
        &pin_auth_login_world(
            &client,
            &auth_login_test_live_page("https://example.com", "loader-1"),
            None,
        )
        .await
        .unwrap_err(),
        AUTH_LOGIN_UNVERIFIABLE_PAGE_ERROR,
    );
    client.close().await;

    // Navigation failure.
    let (client, _) = mock_cdp(move |_| Err(format!("net::ERR_ABORTED at {secret}"))).await;
    let mut mgr = BrowserManager::for_test(client, "ws://mock".to_string());
    mgr.add_page(crate::native::browser::PageInfo {
        tab_id: 1,
        label: None,
        target_id: "target-1".to_string(),
        session_id: "session".to_string(),
        url: "https://example.com/login".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    assert_sanitized(
        &auth_login_navigate(&mut mgr, secret, 25_000)
            .await
            .unwrap_err(),
        AUTH_LOGIN_NAVIGATION_ERROR,
    );
    mgr.client.close().await;

    // Selector discovery failure, and the same failure for a dead session.
    let (client, _) = mock_cdp(move |_| Err(format!("evaluate failed for {secret}"))).await;
    assert_sanitized(
        &auth_login_locate(
            &client,
            "session",
            &["input.selector-sentinel"],
            2_000,
            AUTH_LOGIN_USERNAME_FIELD_ERROR,
        )
        .await
        .err()
        .expect("selector discovery should fail"),
        AUTH_LOGIN_USERNAME_FIELD_ERROR,
    );
    client.close().await;

    let (client, _) = mock_cdp(|_| Err("Session with given id not found.".to_string())).await;
    assert_sanitized(
        &auth_login_locate(
            &client,
            "session",
            &["input.selector-sentinel"],
            2_000,
            AUTH_LOGIN_PASSWORD_FIELD_ERROR,
        )
        .await
        .err()
        .expect("a dead session should fail"),
        AUTH_LOGIN_SESSION_CLOSED_ERROR,
    );
    client.close().await;

    let origin = auth_login_origin("https://example.com/login", "credential").unwrap();
    let world = AuthLoginPinnedWorld {
        execution_context_id: 7,
        loader_id: "loader-1".to_string(),
    };
    let element = AuthLoginElement {
        backend_node_id: 42,
    };

    // Fill failure.
    let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
        Some("DOM.resolveNode") => Ok(json!({ "object": { "objectId": "auth-field" } })),
        Some("Runtime.callFunctionOn") => Err(format!("probe failed for {credential}")),
        Some("Runtime.releaseObject") => Ok(json!({})),
        other => panic!("Unexpected command: {other:?}"),
    })
    .await;
    assert_sanitized(
        &element
            .fill(&client, "session", &origin, &world, credential)
            .await
            .unwrap_err(),
        AUTH_LOGIN_FILL_ERROR,
    );
    client.close().await;

    // Submit failure.
    let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
        Some("DOM.resolveNode") => Ok(json!({ "object": { "objectId": "auth-submit" } })),
        Some("Runtime.callFunctionOn") => Err(format!("submit failed for {credential}")),
        Some("Runtime.releaseObject") => Ok(json!({})),
        other => panic!("Unexpected command: {other:?}"),
    })
    .await;
    assert_sanitized(
        &element
            .submit(&client, "session", &origin, &world)
            .await
            .unwrap_err(),
        AUTH_LOGIN_SUBMIT_ERROR,
    );
    client.close().await;
}

#[test]
fn auth_login_origin_normalization_and_rejection() {
    let first = auth_login_origin(
        "https://example.com/login?credential-path-sentinel#credential-fragment-sentinel",
        "credential",
    )
    .unwrap();
    let second = auth_login_origin(
        "https://example.com/consent?current-path-sentinel#current-fragment-sentinel",
        "current page",
    )
    .unwrap();
    assert_eq!(first, second);
    assert_eq!(first.0, "https://example.com");

    for (a, b) in [
        ("http://example.com:80/login", "http://example.com/flow"),
        ("https://example.com:443/login", "https://example.com/flow"),
    ] {
        assert_eq!(
            auth_login_origin(a, "credential").unwrap(),
            auth_login_origin(b, "current page").unwrap(),
            "{a} vs {b}"
        );
    }

    let expected = auth_login_origin("https://example.com/login", "credential").unwrap();
    for mismatched in [
        "http://example.com/login",
        "https://id.example.com/login",
        "https://example.com:8443/login",
    ] {
        assert_ne!(
            expected,
            auth_login_origin(mismatched, "current page").unwrap(),
            "{mismatched}"
        );
    }

    for invalid in [
        "not a url",
        "about:blank",
        "data:text/html,login",
        "file:///tmp/login.html",
        "https://",
        "https:///login",
        "https:example.com/login",
    ] {
        let error = auth_login_origin(invalid, "credential").unwrap_err();
        assert!(
            error.contains("absolute HTTP(S) URL with a host"),
            "{invalid}: {error}"
        );
        assert!(!error.contains(invalid), "{invalid}: {error}");
    }
}
