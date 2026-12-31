use super::*;
use crate::test_utils::EnvGuard;
use std::io::{Read, Write};

const TEST_BROWSER_ID: &str = "0e6ae5d0-93cf-4b9c-8c62-2c9c07b6c0f7";

fn browser_use_env() -> EnvGuard<'static> {
    let vars = [
        "BROWSER_USE_API_KEY",
        "BROWSER_USE_PROFILE_ID",
        "BROWSER_USE_PROXY_COUNTRY",
        "BROWSER_USE_ENABLE_RECORDING",
    ];
    let guard = EnvGuard::new(&vars);
    for name in vars {
        guard.remove(name);
    }
    guard.set("BROWSER_USE_API_KEY", "test-key-do-not-echo");
    guard
}

fn browser_use_server(
    status: u16,
    body: &str,
    stall: bool,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let body = body.to_string();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = String::new();
        let mut reader = std::io::BufReader::new(&stream);
        loop {
            let mut line = String::new();
            if std::io::BufRead::read_line(&mut reader, &mut line).is_err() {
                return request;
            }
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let length = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut bytes = vec![0; length];
        if reader.read_exact(&mut bytes).is_err() {
            return request;
        }
        request.push_str(std::str::from_utf8(&bytes).unwrap());
        let response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            if stall { body.len() + 10 } else { body.len() }
        );
        let _ = stream.write_all(response.as_bytes());
        if stall {
            std::thread::sleep(Duration::from_millis(500));
        }
        request
    });
    (base, server)
}

#[tokio::test]
async fn test_browser_use_v4_protocol() {
    let guard = browser_use_env();
    guard.set("BROWSER_USE_PROFILE_ID", "profile-123");
    guard.set("BROWSER_USE_PROXY_COUNTRY", "DE");
    guard.set("BROWSER_USE_ENABLE_RECORDING", "true");
    for endpoint in ["wss://example.com/cdp", "http://127.0.0.1:1", ""] {
        let body = json!({"id":TEST_BROWSER_ID,"cdpUrl":endpoint});
        let (base, server) = browser_use_server(201, &body.to_string(), false);
        let (url, session) = connect_browser_use_at(&base, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(url, endpoint);
        assert_eq!(session.unwrap().session_id, TEST_BROWSER_ID);
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /browsers HTTP/1.1"));
        assert!(request
            .to_lowercase()
            .contains("x-browser-use-api-key: test-key-do-not-echo"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            json!({"profileId":"profile-123","proxyCountryCode":"de","enableRecording":true})
        );
    }
    for (input, expected) in [
        (None, json!({})),
        (Some("direct"), json!({"proxyCountryCode":null})),
        (Some("none"), json!({"proxyCountryCode":null})),
    ] {
        assert_eq!(
            browser_use_create_body_from_lookup(|name| (name == "BROWSER_USE_PROXY_COUNTRY")
                .then(|| input.map(str::to_string))
                .flatten()),
            expected
        );
    }
    for (status, body, success) in [
        (
            200,
            json!({"id":TEST_BROWSER_ID,"status":"stopped"}).to_string(),
            true,
        ),
        (
            200,
            json!({"id":TEST_BROWSER_ID,"status":"active"}).to_string(),
            false,
        ),
        (
            200,
            json!({"id":uuid::Uuid::nil().to_string(),"status":"stopped"}).to_string(),
            false,
        ),
        (200, "not json".to_string(), false),
        (500, "hostile-secret-body".to_string(), false),
    ] {
        let (base, server) = browser_use_server(status, &body, false);
        let result =
            stop_browser_use_session_at(&base, TEST_BROWSER_ID, Duration::from_secs(2)).await;
        assert_eq!(result.is_ok(), success, "{result:?}");
        if let Err(error) = result {
            assert!(error.contains(TEST_BROWSER_ID));
            assert!(
                !error.contains("hostile-secret-body") && !error.contains("test-key-do-not-echo")
            );
        }
        let request = server.join().unwrap();
        assert!(request.starts_with(&format!("PATCH /browsers/{TEST_BROWSER_ID} HTTP/1.1")));
        assert!(request.ends_with(r#"{"action":"stop"}"#));
    }
}

#[tokio::test]
async fn test_browser_use_rejects_invalid_identity_without_exposing_secrets() {
    let guard = browser_use_env();
    for (status, body) in [
        (500, "secret-response"),
        (200, "not-json"),
        (200, r#"{"cdpUrl":"ws://secret"}"#),
        (200, r#"{"id":"../secret"}"#),
    ] {
        let (base, server) = browser_use_server(status, body, false);
        let error = connect_browser_use_at(&base, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.contains("inspect Browser Use Cloud"));
        assert!(!error.contains("secret") && !error.contains("test-key-do-not-echo"));
        server.join().unwrap();
    }
    guard.set("BROWSER_USE_API_KEY", TEST_BROWSER_ID);
    let (base, server) = browser_use_server(
        201,
        &json!({"id":TEST_BROWSER_ID.to_uppercase()}).to_string(),
        false,
    );
    let error = connect_browser_use_at(&base, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(!error.to_lowercase().contains(TEST_BROWSER_ID));
    server.join().unwrap();
    guard.remove("BROWSER_USE_API_KEY");
    for id in ["../secret", TEST_BROWSER_ID] {
        let error = stop_browser_use_session_at("http://127.0.0.1:1", id, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(!error.contains("secret"));
    }
}

#[tokio::test]
async fn test_browser_use_create_and_stop_body_deadlines() {
    let _guard = browser_use_env();
    for create in [true, false] {
        let (base, server) = browser_use_server(200, "{", true);
        let deadline = Duration::from_millis(50);
        let started = std::time::Instant::now();
        let result = if create {
            connect_browser_use_at(&base, deadline).await.map(|_| ())
        } else {
            stop_browser_use_session_at(&base, TEST_BROWSER_ID, deadline).await
        };
        assert!(result.unwrap_err().contains("timed out"));
        assert!(started.elapsed() < Duration::from_millis(400));
        server.join().unwrap();
    }
}

#[tokio::test]
async fn test_connect_provider_unknown() {
    let _guard = EnvGuard::clear_prefix("AGENT_BROWSER_", &["AGENT_BROWSER_PLUGINS"]);

    let result = connect_provider("unknown-provider").await;
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("Unknown provider"));
}

fn kernel_env() -> EnvGuard<'static> {
    EnvGuard::clear_prefix(
        "KERNEL_",
        &[
            "KERNEL_API_KEY",
            "KERNEL_ENDPOINT",
            "KERNEL_PROFILE_NAME",
            "KERNEL_PROFILE_SAVE_CHANGES",
        ],
    )
}

#[test]
fn test_kernel_profile_from_env() {
    let guard = kernel_env();
    assert_eq!(kernel_profile_from_env(), None);

    guard.set("KERNEL_PROFILE_NAME", "");
    assert_eq!(kernel_profile_from_env(), None);

    guard.set("KERNEL_PROFILE_NAME", "my-profile");
    assert_eq!(
        kernel_profile_from_env(),
        Some(json!({ "name": "my-profile", "save_changes": false }))
    );

    guard.set("KERNEL_PROFILE_SAVE_CHANGES", "true");
    assert_eq!(
        kernel_profile_from_env(),
        Some(json!({ "name": "my-profile", "save_changes": true }))
    );
}

#[tokio::test]
async fn test_kernel_sends_profile_as_object() {
    let guard = kernel_env();
    guard.set("KERNEL_PROFILE_NAME", "my-profile");
    let (base, server) = browser_use_server(
        200,
        r#"{"session_id":"s1","cdp_ws_url":"wss://example.com/cdp"}"#,
        false,
    );
    guard.set("KERNEL_ENDPOINT", &base);

    let (ws_url, session) = connect_kernel(&crate::tls::TrustOptions::default())
        .await
        .unwrap();
    assert_eq!(ws_url, "wss://example.com/cdp");
    assert_eq!(session.unwrap().session_id, "s1");

    let request = server.join().unwrap();
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body["profile"],
        json!({ "name": "my-profile", "save_changes": false })
    );
}

#[tokio::test]
async fn test_connect_provider_with_supplied_registry_does_not_fallback_to_env_plugins() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PLUGINS"]);
    guard.set(
        "AGENT_BROWSER_PLUGINS",
        r#"[{"name":"env-cloud","command":"should-not-run","capabilities":["browser.provider"]}]"#,
    );

    let result = connect_provider_with_plugins("env-cloud", &[], &Running::defaults()).await;
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("Unknown provider"));
}

#[test]
fn test_agentcore_ws_headers_storage() {
    let headers = vec![
        (
            "Authorization".to_string(),
            "AWS4-HMAC-SHA256...".to_string(),
        ),
        ("X-Amz-Date".to_string(), "20260304T180000Z".to_string()),
    ];

    agentcore::set_agentcore_ws_headers(headers);
    let taken = take_agentcore_ws_headers();
    assert!(taken.is_some());
    assert_eq!(taken.unwrap().len(), 2);

    // Should be None after take
    assert!(take_agentcore_ws_headers().is_none());
}

#[cfg(unix)]
fn mock_plugin_provider(
    dir: &std::path::Path,
    script_name: &str,
    response: &str,
) -> (std::path::PathBuf, Vec<crate::plugins::PluginConfig>) {
    use std::os::unix::fs::PermissionsExt;

    let capture_path = dir.join(format!("{script_name}.json"));
    let plugin_path = dir.join(script_name);
    std::fs::write(
        &plugin_path,
        format!("#!/bin/sh\ncat > \"$1\"\nprintf '%s' '{response}'\n"),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&plugin_path, perms).unwrap();

    let plugins = vec![crate::plugins::PluginConfig {
        name: "cloud-browser".to_string(),
        command: plugin_path.to_string_lossy().to_string(),
        args: vec![capture_path.to_string_lossy().to_string()],
        capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
        ..crate::plugins::PluginConfig::default()
    }];
    (capture_path, plugins)
}

#[cfg(unix)]
#[tokio::test]
async fn test_plugin_provider_cleanup_uses_supplied_registry() {
    let dir = tempfile::tempdir().unwrap();
    let (marker_path, plugins) = mock_plugin_provider(
        dir.path(),
        "mock-cleanup-plugin",
        r#"{"protocol":"agent-browser.plugin.v1","success":true,"data":{}}"#,
    );

    let session = ProviderSession {
        provider: "plugin:cloud-browser".to_string(),
        session_id: r#"{"sessionId":"s1"}"#.to_string(),
    };
    close_provider_session_with_plugins(&session, &plugins)
        .await
        .unwrap();

    let request = std::fs::read_to_string(marker_path).unwrap();
    assert!(request.contains(r#""type":"browser.close""#));
    assert!(request.contains(r#""sessionId":"s1""#));
}

#[cfg(unix)]
#[tokio::test]
async fn test_plugin_provider_headed_env_parsing() {
    let guard = EnvGuard::clear_prefix(
        "AGENT_BROWSER_",
        &[
            "AGENT_BROWSER_HEADED",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_SESSION",
        ],
    );
    guard.set("AGENT_BROWSER_ENGINE", "chrome");
    guard.set("AGENT_BROWSER_SESSION", "provider-test");

    let dir = tempfile::tempdir().unwrap();
    let (request_path, plugins) = mock_plugin_provider(
        dir.path(),
        "mock-provider-plugin",
        r#"{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:9222/devtools/browser/test"}}"#,
    );

    for (raw, expected) in [("false", false), ("yes", true)] {
        guard.set("AGENT_BROWSER_HEADED", raw);
        connect_provider_with_plugins("cloud-browser", &plugins, &Running::from_env())
            .await
            .unwrap();
        let request: Value =
            serde_json::from_str(&std::fs::read_to_string(&request_path).unwrap()).unwrap();
        assert_eq!(
            request["request"]["launchOptions"]["headed"], expected,
            "AGENT_BROWSER_HEADED={raw}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_plugin_provider_receives_command_launch_options() {
    let guard = EnvGuard::clear_prefix(
        "AGENT_BROWSER_",
        &[
            "AGENT_BROWSER_COLOR_SCHEME",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_HEADED",
            "AGENT_BROWSER_SESSION",
            "AGENT_BROWSER_USER_AGENT",
        ],
    );
    guard.set("AGENT_BROWSER_COLOR_SCHEME", "light");
    guard.set("AGENT_BROWSER_ENGINE", "chrome");
    guard.set("AGENT_BROWSER_HEADED", "false");
    guard.set("AGENT_BROWSER_SESSION", "provider-test");
    guard.set("AGENT_BROWSER_USER_AGENT", "env-agent");

    let dir = tempfile::tempdir().unwrap();
    let (request_path, plugins) = mock_plugin_provider(
        dir.path(),
        "mock-provider-plugin",
        r#"{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:9222/devtools/browser/test"}}"#,
    );

    connect_provider_with_plugins_and_options(
        "cloud-browser",
        &plugins,
        &Running::from_env(),
        Some(json!({
            "colorScheme": "dark",
            "engine": "lightpanda",
            "headed": true,
            "userAgent": "cli-agent"
        })),
    )
    .await
    .unwrap();

    let request: Value =
        serde_json::from_str(&std::fs::read_to_string(request_path).unwrap()).unwrap();
    assert_eq!(request["request"]["launchOptions"]["colorScheme"], "dark");
    assert_eq!(request["request"]["launchOptions"]["engine"], "lightpanda");
    assert_eq!(request["request"]["launchOptions"]["headed"], true);
    assert_eq!(
        request["request"]["launchOptions"]["userAgent"],
        "cli-agent"
    );
}

fn spawn_https_kernel_server(
    cert_b64: &str,
    key_b64: &str,
    connections: usize,
) -> (
    u16,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let config = crate::tls::test_support::server_config(cert_b64, key_b64);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let delete_count = Arc::new(AtomicUsize::new(0));
    let delete_count_server = delete_count.clone();

    let handle = std::thread::spawn(move || {
        for _ in 0..connections {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, stream);
            let mut buf = [0u8; 4096];
            let Ok(n) = tls.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("POST /browsers ") {
                let body = json!({
                    "session_id": "k-123",
                    "cdp_ws_url": "wss://127.0.0.1:9999/devtools/browser/k-123"
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tls.write_all(resp.as_bytes());
            } else if req.starts_with("DELETE /browsers/k-123 ") {
                delete_count_server.fetch_add(1, Ordering::SeqCst);
                let resp =
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = tls.write_all(resp.as_bytes());
            }
            let _ = tls.flush();
        }
    });

    (port, delete_count, handle)
}

#[tokio::test]
async fn test_kernel_connect_and_cleanup_honor_custom_ca_and_reject_untrusted() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let ca_path = crate::tls::test_support::write_pem(
        dir.path(),
        "ca.pem",
        crate::tls::test_support::LOCALHOST_CERT_DER,
    );
    let (port, delete_count, server) = spawn_https_kernel_server(
        crate::tls::test_support::LOCALHOST_CERT_DER,
        crate::tls::test_support::LOCALHOST_KEY_DER,
        4,
    );

    let guard = kernel_env();
    guard.set("KERNEL_ENDPOINT", &format!("https://127.0.0.1:{port}"));
    guard.set("KERNEL_API_KEY", "test-key");

    let untrusted = crate::tls::TrustOptions::default();
    let trusted = crate::tls::TrustOptions {
        ca_cert: Some(ca_path.to_string_lossy().into_owned()),
        ..crate::tls::TrustOptions::default()
    };

    let untrusted_err =
        connect_provider_with_plugins_and_trust("kernel", &[], &Running::defaults(), &untrusted)
            .await
            .unwrap_err();
    assert!(
        untrusted_err.contains("Kernel request failed"),
        "unexpected error: {untrusted_err}"
    );

    let conn =
        connect_provider_with_plugins_and_trust("kernel", &[], &Running::defaults(), &trusted)
            .await
            .expect("connect_kernel should succeed with custom CA");
    let session = conn.session.expect("kernel session");
    assert_eq!(session.session_id, "k-123");

    let cleanup_err = close_provider_session_with_plugins_and_trust(&session, &[], &untrusted)
        .await
        .unwrap_err();
    assert!(
        cleanup_err.contains("Kernel cleanup request failed"),
        "unexpected cleanup error: {cleanup_err}"
    );
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);

    close_provider_session_with_plugins_and_trust(&session, &[], &trusted)
        .await
        .expect("kernel cleanup should succeed with custom CA");
    assert_eq!(delete_count.load(Ordering::SeqCst), 1);

    let _ = server.join();
}

#[tokio::test]
async fn test_kernel_connect_rejects_hostname_mismatch_even_with_trusted_ca() {
    let dir = tempfile::tempdir().unwrap();
    let ca_path = crate::tls::test_support::write_pem(
        dir.path(),
        "wrong-host-ca.pem",
        crate::tls::test_support::WRONG_HOST_CERT_DER,
    );
    let (port, _, server) = spawn_https_kernel_server(
        crate::tls::test_support::WRONG_HOST_CERT_DER,
        crate::tls::test_support::WRONG_HOST_KEY_DER,
        1,
    );

    let guard = kernel_env();
    guard.set("KERNEL_ENDPOINT", &format!("https://127.0.0.1:{port}"));
    guard.set("KERNEL_API_KEY", "test-key");

    let trusted_wrong_host = crate::tls::TrustOptions {
        ca_cert: Some(ca_path.to_string_lossy().into_owned()),
        ..crate::tls::TrustOptions::default()
    };

    let err = connect_provider_with_plugins_and_trust(
        "kernel",
        &[],
        &Running::defaults(),
        &trusted_wrong_host,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("Kernel request failed"),
        "hostname mismatch must still fail: {err}"
    );

    let _ = server.join();
}

#[tokio::test]
async fn test_best_effort_provider_cleanup_ignores_unreadable_ca_cert() {
    let guard = EnvGuard::new(&[
        "BROWSERBASE_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AGENTCORE_REGION",
        "AGENTCORE_BROWSER_ID",
    ]);
    for name in [
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AGENTCORE_REGION",
        "AGENTCORE_BROWSER_ID",
    ] {
        guard.remove(name);
    }
    guard.set("BROWSERBASE_API_KEY", "test-key");
    guard.set("AWS_ACCESS_KEY_ID", "test-access-key");
    guard.set("AWS_SECRET_ACCESS_KEY", "test-secret-key");

    let missing_ca = crate::tls::TrustOptions {
        ca_cert: Some("/nonexistent/tri2-missing-ca.pem".to_string()),
        ..crate::tls::TrustOptions::default()
    };

    for provider in ["browserbase", "browserless", "agentcore"] {
        let session = ProviderSession {
            provider: provider.to_string(),
            session_id: "https://127.0.0.1:1/stop".to_string(),
        };
        close_provider_session_with_plugins_and_trust(&session, &[], &missing_ca)
            .await
            .unwrap_or_else(|e| panic!("{provider} cleanup should ignore unreadable CA: {e}"));
    }
}
