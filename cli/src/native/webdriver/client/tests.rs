use super::*;
use crate::native::test_wire::{spawn_http, spawn_scripted_http, HttpReply};

fn endpoint(port: u16, path: &str, headers: Vec<(String, String)>) -> Endpoint {
    Endpoint::parse(
        &format!("http://127.0.0.1:{}{}", port, path),
        headers,
        TrustOptions::default(),
    )
    .unwrap()
}

#[test]
fn only_safaris_automation_refusal_is_classified_as_disabled() {
    let refusal = "You must enable the 'Allow Remote Automation' option in Safari's Develop menu";
    for (code, message, expected) in [
        ("session not created", refusal, true),
        ("invalid argument", refusal, false),
        ("session not created", "no such element", false),
    ] {
        let error = ProtocolError::command(code, message, 500, "/session");
        assert_eq!(
            error.is_remote_automation_disabled(),
            expected,
            "{code}: {message}"
        );
    }
}

#[test]
fn test_session_id_none() {
    let client = WebDriverClient::new_stub();
    assert_eq!(
        client.session_id().unwrap_err(),
        "No active WebDriver session"
    );
}

#[test]
fn test_find_element_id_extracted_from_w3c_payload() {
    let payload = json!({ "element-6066-11e4-a52e-4f735466cecf": "abc123" });
    assert_eq!(element_id_from_value(&payload).unwrap(), "abc123");
}

/// A payload with neither an error nor an element id is genuinely
/// malformed; it keeps the protocol-shaped message, which
/// `to_ai_friendly_error` deliberately passes through unchanged.
#[test]
fn test_find_element_malformed_payload_keeps_protocol_message() {
    let payload = json!({ "unexpected": true });
    let err = element_id_from_value(&payload).expect_err("no id is malformed");
    assert_eq!(err, "No element ID in response");
}

/// A 200 OK evaluation returning `{error: ...}` is a JS value, while a non-2xx
/// WebDriver error payload is an error.
#[tokio::test]
async fn test_http_200_error_property_is_value_while_non_2xx_is_error() {
    let server = spawn_scripted_http([
        HttpReply::json(r#"{"value":{"error":"boom"}}"#),
        HttpReply::status(
            "404 Not Found",
            r#"{"value":{"error":"no such element","message":"Missing"}}"#,
        ),
    ])
    .await;

    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());
    let val = client
        .execute_script("return ({error: 'boom'})", vec![])
        .await
        .expect("200 OK with error field should return the JS object");
    assert_eq!(val, json!({ "error": "boom" }));

    let err = client
        .find_element("css selector", ".missing")
        .await
        .expect_err("404 WebDriver error should fail");
    assert_eq!(err, "No element found by css selector '.missing'");
}

/// Session creation must keep the endpoint's base path, send its headers, and
/// name the capabilities as `alwaysMatch`.
#[tokio::test]
async fn new_session_posts_capabilities_below_the_endpoint_path() {
    let server = spawn_http(|_| {
        HttpReply::json(r#"{"value":{"sessionId":"abc","capabilities":{"browserName":"safari"}}}"#)
    })
    .await;
    let endpoint = endpoint(
        server.port,
        "/wd/hub",
        vec![("authorization".to_string(), "Bearer token".to_string())],
    );

    let client = WebDriverClient::new_session(&endpoint, json!({ "browserName": "safari" }))
        .await
        .unwrap();

    assert_eq!(client.session_id_pub(), Some("abc"));
    assert_eq!(client.negotiated_capabilities()["browserName"], "safari");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/wd/hub/session");
    assert_eq!(requests[0].header("authorization"), Some("Bearer token"));
    assert_eq!(
        requests[0].body["capabilities"]["alwaysMatch"]["browserName"],
        "safari"
    );
}

#[tokio::test]
async fn new_session_preserves_a_capabilities_wrapper() {
    let server =
        spawn_http(|_| HttpReply::json(r#"{"value":{"sessionId":"abc","capabilities":{}}}"#)).await;
    let endpoint = endpoint(server.port, "/wd/hub", Vec::new());
    let capabilities = json!({"alwaysMatch": {"browserName": "firefox"}, "firstMatch": [{}]});
    WebDriverClient::new_session(&endpoint, capabilities.clone())
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].body["capabilities"], capabilities);
}

#[tokio::test]
async fn a_session_response_without_an_id_fails() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":{}}"#)).await;
    let endpoint = endpoint(server.port, "", Vec::new());

    let error = match WebDriverClient::new_session(&endpoint, json!({})).await {
        Ok(_) => panic!("a session without an id must fail"),
        Err(error) => error,
    };

    assert_eq!(error.to_string(), "No sessionId in response");
    assert!(error.error.is_none());
}

/// A trailing slash and a query on the endpoint survive, so grid tokens and
/// `/wd/hub` prefixes reach every command, including the session-scoped ones.
#[tokio::test]
async fn session_commands_keep_the_endpoint_path_and_query() {
    let server = spawn_scripted_http([
        HttpReply::json(r#"{"value":{"sessionId":"abc"}}"#),
        HttpReply::json(r#"{"value":null}"#),
    ])
    .await;
    let endpoint = endpoint(server.port, "/wd/hub/?token=secret", Vec::new());

    let client = WebDriverClient::new_session(&endpoint, json!({}))
        .await
        .unwrap();
    client.navigate("https://example.test/").await.unwrap();

    let requests = server.requests();
    assert_eq!(requests[0].path, "/wd/hub/session?token=secret");
    assert_eq!(requests[1].path, "/wd/hub/session/abc/url?token=secret");
    assert_eq!(requests[1].body["url"], "https://example.test/");
}

#[tokio::test]
async fn w3c_error_payload_becomes_a_typed_command_error() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "404 Not Found",
            r#"{"value":{"error":"no such element","message":"Missing"}}"#,
        )
    })
    .await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .request(Method::GET, "/url", None)
        .await
        .expect_err("a 404 must fail");

    assert_eq!(error.error.as_deref(), Some("no such element"));
    assert_eq!(error.to_string(), "no such element: Missing");
}

/// A driver error code is only trusted when it has the W3C shape, so stray text
/// cannot pose as a protocol error.
#[tokio::test]
async fn an_invalid_error_code_becomes_unknown_error() {
    let long_code = "a".repeat(MAX_ERROR_CODE_CHARS + 1);
    let server = spawn_scripted_http([
        HttpReply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"Session Not Created","message":"boom"}}"#,
        ),
        HttpReply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"","message":"boom"}}"#,
        ),
        HttpReply::status(
            "500 Internal Server Error",
            format!(r#"{{"value":{{"error":"{long_code}","message":"boom"}}}}"#),
        ),
    ])
    .await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    for _ in 0..3 {
        let error = client
            .call(Method::GET, "/url", None)
            .await
            .expect_err("a 500 must fail");
        assert_eq!(error, "unknown error: boom");
    }
}

/// Session creation and status can echo the request in their text, so only the
/// validated code is shown, while the capability flag still reads the raw text.
#[tokio::test]
async fn session_errors_suppress_the_driver_message_and_keep_the_classification() {
    let server = spawn_http(|_| {
            HttpReply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"session not created","message":"Unable to find a matching set of capabilities token=abc123"}}"#,
            )
        })
        .await;
    let endpoint = endpoint(server.port, "", Vec::new());

    let error = match WebDriverClient::new_session(&endpoint, json!({})).await {
        Ok(_) => panic!("a 500 must fail session creation"),
        Err(error) => error,
    };

    assert_eq!(error.error.as_deref(), Some("session not created"));
    assert_eq!(error.to_string(), "session not created");
    assert!(error.rejects_bidi_capability());
}

#[tokio::test]
async fn status_errors_suppress_the_driver_message() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"leaked upstream detail"}}"#,
        )
    })
    .await;
    let endpoint = endpoint(server.port, "", Vec::new());

    let error = WebDriverClient::status(&endpoint)
        .await
        .expect_err("a 500 must fail the status read");

    assert_eq!(error, "unknown error");
}

/// Session creation is retried without BiDi only for a capability refusal, never
/// for an operational failure that a retry cannot fix.
#[test]
fn capability_rejections_are_classified_from_the_driver_text() {
    for (code, message, expected) in [
        ("invalid argument", "", true),
        (
            "session not created",
            "Unrecognized capability: webSocketUrl",
            true,
        ),
        (
            "session not created",
            "Chrome failed to start: exited abnormally",
            false,
        ),
        ("unknown error", "websocketurl rejected", false),
    ] {
        let error = ProtocolError::command(code, message, 500, "/session");
        assert_eq!(
            error.rejects_bidi_capability(),
            expected,
            "{code}: {message}"
        );
    }
}

/// A driver can echo the request body in a non-JSON failure, so only the status is shown.
#[tokio::test]
async fn a_non_json_error_body_shows_only_the_http_status() {
    let server = spawn_http(|_| HttpReply::status("502 Bad Gateway", "upstream said no")).await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .call(Method::GET, "/url", None)
        .await
        .expect_err("a 502 must fail");

    assert_eq!(error, "WebDriver request failed with HTTP 502");
}

#[tokio::test]
async fn a_non_json_success_body_is_an_invalid_body_error() {
    let server = spawn_http(|_| HttpReply::status("200 OK", "not json")).await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .request(Method::GET, "/status", None)
        .await
        .expect_err("a non-JSON body must fail");

    assert!(error.error.is_none());
    assert!(
        error.to_string().starts_with("Invalid JSON response: "),
        "got: {}",
        error
    );
    assert!(!error.to_string().contains("not json"), "got: {error}");
}

#[tokio::test]
async fn an_empty_success_body_is_an_empty_object() {
    let server = spawn_http(|_| HttpReply::empty()).await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    assert_eq!(
        client.request(Method::GET, "/status", None).await.unwrap(),
        json!({})
    );
}

/// Endpoint headers carry credentials, so a redirect to another origin is
/// reported instead of followed.
#[tokio::test]
async fn a_cross_origin_redirect_is_not_followed() {
    let target = spawn_scripted_http([]).await;
    let location = format!("http://127.0.0.1:{}/wd/hub/session", target.port);
    let server = spawn_http(move |_| HttpReply::redirect(location.clone())).await;
    let endpoint = endpoint(
        server.port,
        "/wd/hub",
        vec![("authorization".to_string(), "Bearer token".to_string())],
    );

    let error = match WebDriverClient::new_session(&endpoint, json!({})).await {
        Ok(_) => panic!("a cross-origin redirect must fail"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("HTTP 302"), "got: {}", error);
    let requests = server.requests();
    assert_eq!(requests[0].header("authorization"), Some("Bearer token"));
    assert!(
        target.requests().is_empty(),
        "the redirect target must not receive the request"
    );
}

#[tokio::test]
async fn a_same_origin_redirect_keeps_the_endpoint_headers() {
    let server = spawn_scripted_http([
        HttpReply::json(r#"{"value":{"sessionId":"abc"}}"#),
        HttpReply::redirect("status"),
        HttpReply::json(r#"{"value":{"ready":true}}"#),
    ])
    .await;
    let endpoint = endpoint(
        server.port,
        "/wd/hub",
        vec![("authorization".to_string(), "Bearer token".to_string())],
    );

    WebDriverClient::new_session(&endpoint, json!({}))
        .await
        .unwrap();
    let status = WebDriverClient::status(&endpoint).await.unwrap();

    assert!(status);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].path, "/wd/hub/status");
    assert_eq!(requests[2].header("authorization"), Some("Bearer token"));
}

/// An oversized reply is a protocol failure, so the session is not marked dead.
#[tokio::test]
async fn an_oversized_reply_is_a_protocol_error_and_keeps_the_session_alive() {
    let server =
        spawn_http(|_| HttpReply::status("200 OK", "x".repeat(MAX_SMALL_RESPONSE + 1))).await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .call(Method::GET, "/url", None)
        .await
        .expect_err("an oversized reply must fail");

    assert_eq!(error, "WebDriver response exceeded the 2 MiB limit");
    assert!(!client.is_dead());
}

/// The wait deadline must cover the status request itself, not only the pauses between polls.
#[tokio::test]
async fn wait_until_ready_is_bounded_by_its_deadline() {
    let server = spawn_http(|_| HttpReply::Hang).await;
    let endpoint = endpoint(server.port, "/wd/hub", Vec::new());

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        WebDriverClient::wait_until_ready(&endpoint, Duration::from_millis(200)),
    )
    .await
    .expect("the wait must cancel its in-flight status request")
    .expect_err("a hung endpoint must not become ready");
    assert_eq!(
        error,
        "Timed out waiting for the WebDriver endpoint to become ready"
    );
    assert_eq!(server.requests()[0].path, "/wd/hub/status");
}

#[tokio::test]
async fn wait_until_ready_polls_until_the_endpoint_reports_ready() {
    let server = spawn_scripted_http([
        HttpReply::json(r#"{"value":{"ready":false}}"#),
        HttpReply::json(r#"{"value":{"ready":true}}"#),
    ])
    .await;
    let endpoint = endpoint(server.port, "/wd/hub", Vec::new());

    WebDriverClient::wait_until_ready(&endpoint, Duration::from_secs(2))
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| request.path == "/wd/hub/status"));
}

#[tokio::test]
async fn execute_actions_targets_the_stored_session() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
    let client = WebDriverClient::new_stub_with_session(server.port, "abc".to_string());
    let actions = json!({"actions":[{"type":"pointer","id":"mouse","actions":[{"type":"pointerDown","button":0}]}]});

    client.execute_actions(&actions).await.unwrap();

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/session/abc/actions");
    assert_eq!(requests[0].body, actions);
}

/// A transient transport failure leaves the session usable.
#[tokio::test]
async fn a_transport_failure_leaves_the_session_alive() {
    let server = spawn_http(|_| HttpReply::Hang).await;
    let mut client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());
    client.timeout = Duration::from_millis(100);

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        client.call(Method::GET, "/url", None),
    )
    .await
    .expect("the request must honor its timeout")
    .expect_err("a hung endpoint must fail");

    assert_eq!(error, "WebDriver request timed out");
    assert!(!client.is_dead());
}

#[tokio::test]
async fn an_invalid_session_id_marks_the_session_dead() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "404 Not Found",
            r#"{"value":{"error":"invalid session id","message":"no such session"}}"#,
        )
    })
    .await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .call(Method::GET, "/url", None)
        .await
        .expect_err("an invalid session id must fail");

    assert_eq!(error, "invalid session id: no such session");
    assert!(client.is_dead());
}

#[tokio::test]
async fn a_command_error_leaves_the_session_alive() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"boom"}}"#,
        )
    })
    .await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    client
        .call(Method::GET, "/url", None)
        .await
        .expect_err("a 500 must fail");

    assert!(!client.is_dead());
}

/// An error message reaches the CLI, so URLs lose their userinfo and query and secret
/// values are replaced without leaking the text they carried.
#[test]
fn details_redact_credentials_query_tokens_and_secret_values() {
    let detail = sanitize_detail(
        "failed at https://user:secret@grid.test/wd/hub?token=abc123 Authorization: Bearer tok123",
    );
    assert_eq!(
        detail,
        "failed at https://<redacted>@grid.test/wd/hub?<redacted> Authorization: <redacted>"
    );
    assert_eq!(
        sanitize_detail("token=abc api_key=def password=ghi"),
        "token=<redacted> api_key=<redacted> password=<redacted>"
    );
    assert_eq!(sanitize_detail("upstream said no"), "upstream said no");
}

#[test]
fn long_details_are_cut_to_a_bounded_length() {
    let detail = sanitize_detail(&"x".repeat(4096));
    assert_eq!(detail.chars().count(), MAX_DETAIL_CHARS);
    assert!(detail.ends_with("..."));
}

#[test]
fn bulk_payloads_are_the_only_ones_allowed_a_large_body() {
    assert_eq!(response_limit("/session/s1/screenshot"), MAX_LARGE_RESPONSE);
    assert_eq!(
        response_limit("/session/s1/element/e1/screenshot"),
        MAX_LARGE_RESPONSE
    );
    assert_eq!(response_limit("/session/s1/print"), MAX_LARGE_RESPONSE);
    assert_eq!(response_limit("/session/s1/source"), MAX_LARGE_RESPONSE);
    assert_eq!(
        response_limit("/session/s1/execute/sync"),
        MAX_LARGE_RESPONSE
    );
    assert_eq!(
        response_limit("/session/s1/execute/async"),
        MAX_LARGE_RESPONSE
    );
    assert_eq!(response_limit("/session/s1/url"), MAX_SMALL_RESPONSE);
}

/// The driver's own message is the part a proxy or a capability echo leaks through.
#[tokio::test]
async fn a_w3c_error_message_is_sanitized() {
    let server = spawn_http(|_| {
            HttpReply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"unknown error","message":"failed at https://user:secret@grid.test/wd?token=abc123 Authorization: Bearer tok123"}}"#,
            )
        })
        .await;
    let client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .request(Method::GET, "/url", None)
        .await
        .expect_err("a 500 must fail");

    assert_eq!(error.error.as_deref(), Some("unknown error"));
    let message = error.to_string();
    assert!(message.contains("<redacted>"), "got: {message}");
    for secret in ["secret", "abc123", "tok123"] {
        assert!(!message.contains(secret), "{secret} leaked: {message}");
    }
}

/// A driver that already dropped the session needs no teardown, so close succeeds.
#[tokio::test]
async fn deleting_a_gone_session_counts_as_closed() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "404 Not Found",
            r#"{"value":{"error":"invalid session id","message":"no such session"}}"#,
        )
    })
    .await;
    let mut client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    assert_eq!(client.delete_session().await, Ok(()));
    assert!(client.session_id_pub().is_none());
    let requests = server.requests();
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/session/s1");
}

/// A real teardown failure must surface instead of looking like a clean close.
#[tokio::test]
async fn deleting_a_session_reports_a_server_error() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"driver crashed"}}"#,
        )
    })
    .await;
    let mut client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .delete_session()
        .await
        .expect_err("a 500 must fail teardown");
    assert!(error.contains("driver crashed"), "got: {error}");
    assert!(client.session_id_pub().is_none());
}

/// A 404 that names a different WebDriver error is a real teardown failure, not a
/// closed session, so it must surface.
#[tokio::test]
async fn deleting_a_session_reports_a_404_unknown_command() {
    let server = spawn_http(|_| {
        HttpReply::status(
            "404 Not Found",
            r#"{"value":{"error":"unknown command","message":"no such link"}}"#,
        )
    })
    .await;
    let mut client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .delete_session()
        .await
        .expect_err("a 404 unknown command must fail teardown");
    assert!(error.contains("unknown command"), "got: {error}");
}

/// A bodyless 404 is unconfirmed, so it must not count as a closed session either.
#[tokio::test]
async fn deleting_a_session_reports_a_404_without_a_session_error() {
    let server = spawn_http(|_| HttpReply::status("404 Not Found", "")).await;
    let mut client = WebDriverClient::new_stub_with_session(server.port, "s1".to_string());

    let error = client
        .delete_session()
        .await
        .expect_err("an unconfirmed 404 must fail teardown");
    assert_eq!(error, "WebDriver request failed with HTTP 404");
}

const PROXY_VARS: [&str; 8] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

#[tokio::test]
async fn environment_proxy_routes_only_remote_webdriver_requests() {
    const CHILD: &str = "AGENT_BROWSER_TEST_WEBDRIVER_PROXY_CHILD";
    const REMOTE: &str = "http://wd.proxy.test:4444/wd/hub";
    if std::env::var_os(CHILD).is_some() {
        let driver = spawn_scripted_http([
            HttpReply::json(r#"{"value":{"sessionId":"s-local","capabilities":{}}}"#),
            HttpReply::json(r#"{"value":null}"#),
        ])
        .await;
        let local = endpoint(driver.port, "", Vec::new());
        let client = WebDriverClient::new_session(&local, json!({}))
            .await
            .expect("loopback session must bypass the proxy");
        client.send_keys("e1", "fixture").await.unwrap();
        let requests = driver.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/session");
        assert_eq!(requests[1].path, "/session/s-local/element/e1/value");

        let remote = Endpoint::parse(REMOTE, Vec::new(), TrustOptions::default()).unwrap();
        let client = WebDriverClient::new_session(&remote, json!({}))
            .await
            .expect("remote session must go through the proxy");
        assert_eq!(client.session_id_pub(), Some("s-proxy"));
        return;
    }

    let proxy = spawn_scripted_http([HttpReply::json(
        r#"{"value":{"sessionId":"s-proxy","capabilities":{}}}"#,
    )])
    .await;
    let module = module_path!().split_once("::").unwrap().1;
    let test = format!("{module}::environment_proxy_routes_only_remote_webdriver_requests");
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    for name in PROXY_VARS {
        child.env_remove(name);
    }
    // An empty uppercase variable must fall through to the lowercase proxy.
    child
        .args(["--exact", test.as_str(), "--nocapture"])
        .env(CHILD, "1")
        .env("HTTP_PROXY", "")
        .env("http_proxy", format!("http://127.0.0.1:{}", proxy.port))
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), child.output())
        .await
        .expect("the proxy child test timed out")
        .expect("run the proxy child test");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = proxy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, format!("{REMOTE}/session"));
}
