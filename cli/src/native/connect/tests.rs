use super::*;
use crate::native::test_wire::{
    spawn_http, spawn_http_ws, spawn_ws, HttpReply, MockServer, RecordedRequest, WsHandler,
};
use serde_json::{json, Value};

fn route(request: &RecordedRequest) -> &str {
    request.path.split('?').next().unwrap_or_default()
}

fn paths(server: &MockServer) -> Vec<String> {
    server
        .requests()
        .iter()
        .map(|request| route(request).to_string())
        .collect()
}

fn not_found() -> HttpReply {
    HttpReply::status("404 Not Found", "")
}

fn version_info(request: &RecordedRequest, path: &str) -> HttpReply {
    if route(request) != "/json/version" {
        return not_found();
    }
    let host = request.header("host").unwrap_or_default();
    HttpReply::json(json!({"webSocketDebuggerUrl": format!("ws://{host}{path}")}).to_string())
}

fn status_reply(ready: bool) -> HttpReply {
    HttpReply::json(json!({"value": {"ready": ready}}).to_string())
}

fn status_server(
    path: &'static str,
    reply: fn() -> HttpReply,
) -> impl Fn(RecordedRequest) -> HttpReply + Send + Sync + 'static {
    move |request: RecordedRequest| {
        if route(&request) == path {
            reply()
        } else {
            not_found()
        }
    }
}

fn handler_at<H>(
    path: &'static str,
    handler: H,
) -> impl Fn(&RecordedRequest) -> Option<WsHandler> + Send + Sync + 'static
where
    H: Clone + Fn(Value) -> Option<Value> + Send + Sync + 'static,
{
    move |request: &RecordedRequest| {
        if route(request) == path {
            Some(Box::new(handler.clone()))
        } else {
            None
        }
    }
}

fn request_id(message: &Value) -> Value {
    message.get("id").cloned().unwrap_or_else(|| json!(0))
}

fn cdp_reply(message: Value) -> Option<Value> {
    let id = request_id(&message);
    match message.get("method").and_then(Value::as_str) {
        Some("session.status") => Some(json!({
            "id": id,
            "error": {"code": -32601, "message": "'session.status' wasn't found"}
        })),
        _ => Some(json!({"id": id, "result": {}})),
    }
}

fn bidi_reply(bound: bool) -> impl Clone + Fn(Value) -> Option<Value> + Send + Sync + 'static {
    move |message: Value| {
        let id = request_id(&message);
        let reply = match (message.get("method").and_then(Value::as_str), bound) {
            (Some("session.status"), _) => json!({
                "type": "success",
                "id": id,
                "result": {"ready": true, "message": ""}
            }),
            (Some("browsingContext.getTree"), true) => json!({
                "type": "success",
                "id": id,
                "result": {"contexts": []}
            }),
            (Some("browsingContext.getTree"), false) => json!({
                "type": "error",
                "id": id,
                "error": "invalid session id",
                "message": "no session"
            }),
            _ => json!({"type": "success", "id": id, "result": {}}),
        };
        Some(reply)
    }
}

fn bidi_error_reply(
    code: &'static str,
    detail: &'static str,
) -> impl Clone + Fn(Value) -> Option<Value> + Send + Sync + 'static {
    move |message: Value| {
        let id = request_id(&message);
        let reply = match message.get("method").and_then(Value::as_str) {
            Some("browsingContext.getTree") => json!({
                "type": "error",
                "id": id,
                "error": code,
                "message": detail
            }),
            _ => json!({
                "type": "success",
                "id": id,
                "result": {"ready": true, "message": ""}
            }),
        };
        Some(reply)
    }
}

fn endpoint(target: &str) -> Endpoint {
    Endpoint::parse(target, Vec::new(), TrustOptions::default()).unwrap()
}

const PROXY_VARS: [&str; 9] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "REQUEST_METHOD",
];

fn clean_proxy_env() -> crate::test_utils::EnvGuard<'static> {
    let guard = crate::test_utils::EnvGuard::new(&PROXY_VARS);
    for name in PROXY_VARS {
        guard.remove(name);
    }
    guard
}

#[tokio::test]
async fn a_proxy_routing_failure_stops_protocol_detection() {
    let guard = clean_proxy_env();
    guard.set("HTTPS_PROXY", "socks5://proxy.corp:1080");

    // `cdp.proxy.invalid` never resolves, so a direct probe would fail with
    // a name error instead of the proxy setting this must report.
    let Err(error) = probe(&endpoint("https://cdp.proxy.invalid:9222")).await else {
        panic!("a proxied attach must not connect");
    };
    assert!(
        crate::native::cdp::proxy::is_routing_error(&error),
        "{error}"
    );
    assert!(error.contains("SOCKS proxy"), "{error}");
    assert!(!error.contains("WebDriver"), "{error}");
}

#[tokio::test]
async fn a_healthy_proxy_keeps_protocol_detection_on_the_proxy() {
    let guard = clean_proxy_env();

    // A forward proxy that answers the CDP discovery paths with 404 and the
    // WebDriver status path with a ready browser. The endpoint itself never
    // resolves, so reaching it proves the proxy carried every request.
    let proxy = spawn_http(|request: RecordedRequest| {
        if request.method == "CONNECT" {
            return HttpReply::status("405 Method Not Allowed", "");
        }
        if request.path.ends_with("/status") {
            status_reply(true)
        } else {
            not_found()
        }
    })
    .await;
    // An empty uppercase variable falls through to the lowercase one.
    guard.set("HTTP_PROXY", "");
    guard.set("http_proxy", &format!("http://127.0.0.1:{}", proxy.port));

    let Probe::WebDriver = probe(&endpoint("http://cdp.proxy.test:9222"))
        .await
        .unwrap()
    else {
        panic!("a healthy proxy must let protocol detection continue");
    };

    let seen = paths(&proxy);
    assert!(
        seen.iter().any(|path| path.ends_with("/json/version")),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|path| path.ends_with("/status")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn bare_port_json_version_probes_cdp() {
    let server = spawn_http_ws(
        |request: RecordedRequest| version_info(&request, "/devtools/browser/test"),
        handler_at("/devtools/browser/test", cdp_reply),
    )
    .await;

    let probe = probe(&endpoint(&server.port.to_string())).await.unwrap();
    let Probe::Cdp(prepared) = probe else {
        panic!("expected a CDP probe");
    };
    let expected = format!("ws://127.0.0.1:{}/devtools/browser/test", server.port);
    assert_eq!(prepared.ws_url(), expected.as_str());
    prepared.close().await;
}

#[tokio::test]
async fn webdriver_status_probes_ready_and_not_ready_endpoints() {
    let ready = spawn_http(status_server("/wd/hub/status", || status_reply(true))).await;
    let target = format!("http://127.0.0.1:{}/wd/hub", ready.port);
    let result = probe(&endpoint(&target)).await.unwrap();
    assert!(matches!(result, Probe::WebDriver));
    assert!(paths(&ready).iter().any(|path| path == "/wd/hub/status"));

    let not_ready = spawn_http(status_server("/status", || {
        HttpReply::json(
            json!({"value": {
                "ready": false,
                "message": "starting"
            }})
            .to_string(),
        )
    }))
    .await;
    let target = format!("http://127.0.0.1:{}", not_ready.port);
    let result = probe(&endpoint(&target)).await.unwrap();
    assert!(matches!(result, Probe::WebDriver));
}

#[tokio::test]
async fn root_http_endpoint_without_explicit_port_probes_webdriver() {
    let server = spawn_http(status_server("/status", || status_reply(true))).await;
    let mut endpoint = endpoint(&format!("http://127.0.0.1:{}", server.port));
    endpoint.explicit_port = false;
    let probe = probe(&endpoint).await.unwrap();
    assert!(matches!(probe, Probe::WebDriver));
    assert!(paths(&server).iter().any(|path| path == "/status"));
}

#[tokio::test]
async fn root_http_endpoint_without_explicit_port_probes_cdp_discovery() {
    let server = spawn_http_ws(
        |request: RecordedRequest| {
            if route(&request) == "/status" {
                status_reply(true)
            } else {
                version_info(&request, "/devtools/browser/root")
            }
        },
        handler_at("/devtools/browser/root", cdp_reply),
    )
    .await;
    let mut endpoint = endpoint(&format!("http://127.0.0.1:{}", server.port));
    endpoint.explicit_port = false;
    let probe = probe(&endpoint).await.unwrap();
    assert!(matches!(&probe, Probe::Cdp(_)));
    let paths = paths(&server);
    assert!(
        paths.iter().any(|path| path == "/json/version"),
        "{paths:?}"
    );
    assert!(!paths.iter().any(|path| path == "/status"), "{paths:?}");
    probe.close().await;
}

#[tokio::test]
async fn webdriver_auth_failure_is_terminal() {
    let server = spawn_http(status_server("/status", || {
        HttpReply::status("401 Unauthorized", "")
    }))
    .await;
    let target = format!("http://127.0.0.1:{}", server.port);
    let error = match probe(&endpoint(&target)).await {
        Ok(_) => panic!("an authenticated server must stop the probe"),
        Err(error) => error,
    };
    assert!(error.contains("authentication failed"), "{error}");
    assert!(!paths(&server).iter().any(|path| path == "/session"));
}

#[tokio::test]
async fn speculative_json_version_auth_does_not_block_webdriver_status() {
    let status = status_server("/wd/hub/status", || status_reply(true));
    let server = spawn_http(move |request: RecordedRequest| {
        if route(&request) == "/json/version" {
            HttpReply::status("403 Forbidden", "")
        } else {
            status(request)
        }
    })
    .await;

    let target = format!("http://127.0.0.1:{}/wd/hub", server.port);
    let probe = probe(&endpoint(&target)).await.unwrap();
    assert!(matches!(probe, Probe::WebDriver));
    let paths = paths(&server);
    let version = paths
        .iter()
        .position(|path| path == "/json/version")
        .unwrap_or_else(|| panic!("no /json/version request: {paths:?}"));
    let status = paths
        .iter()
        .position(|path| path == "/wd/hub/status")
        .unwrap_or_else(|| panic!("no /status request: {paths:?}"));
    assert!(version < status, "{paths:?}");
}

#[tokio::test]
async fn http_fallback_reuses_the_unbound_bidi_socket() {
    let server = spawn_http_ws(
        |_request: RecordedRequest| not_found(),
        handler_at("/session", bidi_reply(false)),
    )
    .await;
    let target = format!("http://127.0.0.1:{}", server.port);
    let headers = vec![("Authorization".to_string(), "Bearer token".to_string())];
    let endpoint = Endpoint::parse(&target, headers, TrustOptions::default()).unwrap();
    let Probe::Bidi { client, bound } = probe(&endpoint).await.unwrap() else {
        panic!("expected a BiDi probe");
    };
    assert!(!bound);

    client.send("session.new", json!({})).await.unwrap();
    let ids: Vec<u64> = server
        .messages()
        .iter()
        .filter_map(|message| message.get("id").and_then(Value::as_u64))
        .collect();
    assert_eq!(ids, vec![1, 2, 3]);
    assert_eq!(
        paths(&server)
            .iter()
            .filter(|path| path.as_str() == "/session")
            .count(),
        1
    );
    let record = server
        .requests()
        .into_iter()
        .find(|request| route(request) == "/session")
        .expect("no /session request");
    assert!(record.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("authorization") && value.as_str() == "Bearer token"
    }));
}

#[tokio::test]
async fn http_fallback_keeps_the_base_path_for_bidi() {
    let server = spawn_http_ws(
        |_request: RecordedRequest| not_found(),
        handler_at("/proxy/session", bidi_reply(false)),
    )
    .await;
    let target = format!("http://127.0.0.1:{}/proxy", server.port);
    let probe = probe(&endpoint(&target)).await.unwrap();
    assert!(matches!(&probe, Probe::Bidi { bound: false, .. }));
    assert_eq!(
        paths(&server)
            .iter()
            .filter(|path| path.as_str() == "/proxy/session")
            .count(),
        1
    );
    probe.close().await;
}

#[tokio::test]
async fn websocket_root_falls_back_to_the_session_url() {
    let server = spawn_http_ws(
        |_request: RecordedRequest| not_found(),
        handler_at("/session", bidi_reply(false)),
    )
    .await;
    let target = format!("ws://127.0.0.1:{}", server.port);
    let Probe::Bidi { bound, .. } = probe(&endpoint(&target)).await.unwrap() else {
        panic!("expected a BiDi probe");
    };
    assert!(!bound);
    assert!(paths(&server).iter().any(|path| path == "/"));
    assert_eq!(
        paths(&server)
            .iter()
            .filter(|path| path.as_str() == "/session")
            .count(),
        1
    );
}

#[tokio::test]
async fn direct_websocket_path_can_be_bound_bidi() {
    let server = spawn_ws(bidi_reply(true)).await;
    let target = format!("ws://127.0.0.1:{}/custom/proxy/path", server.port);
    let probe = probe(&endpoint(&target)).await.unwrap();
    match &probe {
        Probe::Bidi { bound, .. } => assert!(bound),
        _ => panic!("expected a BiDi probe"),
    }
    assert_eq!(paths(&server), vec!["/custom/proxy/path".to_string()]);
    probe.close().await;
    assert!(!server
        .messages()
        .iter()
        .any(|message| { message.get("method").and_then(Value::as_str) == Some("session.end") }));
}

#[tokio::test]
async fn direct_websocket_path_can_be_cdp() {
    let server = spawn_ws(cdp_reply).await;
    let target = format!("ws://127.0.0.1:{}/custom/cdp", server.port);
    let Probe::Cdp(prepared) = probe(&endpoint(&target)).await.unwrap() else {
        panic!("expected a CDP probe");
    };
    assert_eq!(prepared.ws_url(), target.as_str());
    assert_eq!(paths(&server).len(), 1);
    prepared.close().await;
}

#[tokio::test]
async fn websocket_endpoint_waits_for_a_late_port() {
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);

    let server = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        let mut websocket = loop {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(websocket) = tokio_tungstenite::accept_async(stream).await {
                break websocket;
            }
        };
        while let Some(Ok(message)) = websocket.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if let Some(reply) = cdp_reply(message) {
                websocket
                    .send(Message::Text(reply.to_string()))
                    .await
                    .unwrap();
            }
        }
    });

    let target = format!("ws://127.0.0.1:{port}/devtools/browser/late");
    let probe = probe(&endpoint(&target)).await.unwrap();
    assert!(matches!(probe, Probe::Cdp(_)));
    probe.close().await;
    server.abort();
}

#[tokio::test]
async fn upstream_errors_do_not_echo_endpoint_secrets() {
    let server = spawn_http(status_server("/status", || {
        HttpReply::json(
            json!({"value": {
                "message": "rejected token=topsecret pass=hunter2"
            }})
            .to_string(),
        )
    }))
    .await;
    let target = format!(
        "http://user:hunter2@127.0.0.1:{}/?token=topsecret",
        server.port
    );
    let error = match probe(&endpoint(&target)).await {
        Ok(_) => panic!("an unrecognized status must exhaust the probe"),
        Err(error) => error,
    };
    assert!(error.contains("Could not connect"), "{error}");
    assert!(!error.contains("topsecret"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
}

#[tokio::test]
async fn bidi_probe_errors_sanitize_codes_and_secrets() {
    for (code, detail, expected) in [
        ("unknown command", "echo topsecret", "unknown command"),
        ("x token=topsecret", "", "protocol error"),
    ] {
        let server = spawn_ws(bidi_error_reply(code, detail)).await;
        let target = format!("ws://127.0.0.1:{}/custom/path?token=topsecret", server.port);
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("{code}: BiDi error must fail the probe"),
            Err(error) => error,
        };
        assert!(error.contains(expected), "{code}: {error}");
        assert!(!error.contains("topsecret"), "{code}: {error}");
    }
}

#[tokio::test]
async fn bounded_body_accepts_the_exact_limit_and_rejects_one_more_byte() {
    let server =
        spawn_http(|_request: RecordedRequest| HttpReply::CloseDelimited("12345678".to_string()))
            .await;
    let base = format!("http://127.0.0.1:{}", server.port);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let response = client.get(format!("{base}/exact")).send().await.unwrap();
    assert!(response.content_length().is_none());
    let body = read_bounded_body(response, 8, "test body").await.unwrap();
    assert_eq!(body, b"12345678".to_vec());

    let response = client.get(format!("{base}/over")).send().await.unwrap();
    assert!(response.content_length().is_none());
    let error = read_bounded_body(response, 7, "test body")
        .await
        .unwrap_err();
    assert_eq!(error, "test body exceeded 7 bytes");
}

#[tokio::test]
async fn transport_failures_do_not_echo_request_url_secrets() {
    let server = spawn_http(|_| HttpReply::status("invalid", "")).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let error = client
        .get(format!("http://127.0.0.1:{}/?token=topsecret", server.port))
        .send()
        .await
        .unwrap_err();
    assert!(error
        .url()
        .is_some_and(|url| url.query() == Some("token=topsecret")));
    let message = format_transport_error(&error, "CDP");
    assert!(message.starts_with("CDP failed"), "{message}");
    assert!(!message.contains("topsecret"), "{message}");
}

#[test]
fn headers_stay_on_origin_and_labels_hide_secrets() {
    let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];
    let explicit = Endpoint::parse(
        "https://user:pass@example.com:8443/wd/hub?token=shh",
        headers.clone(),
        TrustOptions::default(),
    )
    .unwrap();

    assert_eq!(explicit.label(), "https://example.com:8443");
    assert!(!explicit.label().contains("user"));
    assert!(!explicit.label().contains("pass"));
    assert!(!explicit.label().contains("token"));

    let same = Url::parse("https://example.com:8443/status").unwrap();
    assert_eq!(explicit.headers_for(&same), headers.as_slice());
    for other in [
        "https://other.example:8443/status",
        "https://example.com:9443/status",
        "http://example.com:8443/status",
        "ws://example.com:8443/session",
    ] {
        let target = Url::parse(other).unwrap();
        assert!(explicit.headers_for(&target).is_empty(), "{other}");
    }

    let default_port = Endpoint::parse(
        "https://grid.example/wd/hub",
        headers.clone(),
        TrustOptions::default(),
    )
    .unwrap();
    assert_eq!(default_port.label(), "https://grid.example:443");
    assert_eq!(
        default_port.headers_for(&Url::parse("https://grid.example:443/json/version").unwrap()),
        headers.as_slice()
    );
    assert!(default_port
        .headers_for(&Url::parse("https://grid.example:9222/json/version").unwrap())
        .is_empty());
    assert_eq!(
        default_port.headers_for_derived(&Url::parse("wss://grid.example:443/session").unwrap()),
        headers
    );
    assert!(default_port
        .headers_for_derived(&Url::parse("ws://grid.example:443/session").unwrap())
        .is_empty());
}

#[test]
fn derived_headers_need_a_matching_transport_pair() {
    let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];

    for (origin, target) in [
        (
            "http://grid.example:9222",
            "http://grid.example:9222/json/version",
        ),
        (
            "http://grid.example:9222",
            "ws://grid.example:9222/devtools/browser",
        ),
        (
            "https://grid.example:4443",
            "https://grid.example:4443/json/version",
        ),
        (
            "https://grid.example:4443",
            "wss://grid.example:4443/devtools/browser",
        ),
    ] {
        let origin = Url::parse(origin).unwrap();
        let target = Url::parse(target).unwrap();
        assert_eq!(
            headers_on_origin(&origin, &target, &headers),
            headers,
            "{origin} -> {target}"
        );
    }

    for (origin, target) in [
        (
            "http://grid.example:9222",
            "https://grid.example:9222/devtools/browser",
        ),
        (
            "http://grid.example:9222",
            "wss://grid.example:9222/devtools/browser",
        ),
        (
            "https://grid.example:4443",
            "http://grid.example:4443/devtools/browser",
        ),
        (
            "https://grid.example:4443",
            "ws://grid.example:4443/devtools/browser",
        ),
        (
            "http://grid.example:9222",
            "ws://grid.example:9223/devtools/browser",
        ),
        (
            "http://grid.example:9222",
            "ws://other.example:9222/devtools/browser",
        ),
    ] {
        let origin = Url::parse(origin).unwrap();
        let target = Url::parse(target).unwrap();
        assert!(
            headers_on_origin(&origin, &target, &headers).is_empty(),
            "{origin} -> {target}"
        );
    }
}

#[test]
fn endpoint_parsing_validates_targets_headers_and_loopback() {
    let parsed = Endpoint::parse(
        " http://[::1]:9222/wd/hub?x=1 ",
        Vec::new(),
        TrustOptions::default(),
    )
    .unwrap();
    assert_eq!(parsed.url().path(), "/wd/hub");
    assert_eq!(parsed.url().query(), Some("x=1"));
    assert_eq!(parsed.label(), "http://[::1]:9222");
    assert!(parsed.explicit_port);
    assert!(
        Endpoint::parse(
            "https://example.com:443",
            Vec::new(),
            TrustOptions::default()
        )
        .unwrap()
        .explicit_port
    );
    assert!(
        !Endpoint::parse("https://example.com", Vec::new(), TrustOptions::default())
            .unwrap()
            .explicit_port
    );

    for bad_target in ["0", "ftp://example.com", "http://example.com/#frag"] {
        assert!(
            Endpoint::parse(bad_target, Vec::new(), TrustOptions::default()).is_err(),
            "{bad_target}"
        );
    }
    assert!(Endpoint::parse(
        "http://127.0.0.1:9222",
        vec![("bad name".to_string(), "value".to_string())],
        TrustOptions::default()
    )
    .is_err());

    for name in ["Sec-WebSocket-Key", "Transfer-Encoding", ":authority"] {
        let error = Endpoint::parse(
            "9222",
            vec![(name.to_string(), "x".to_string())],
            TrustOptions::default(),
        )
        .err()
        .expect("reserved header should fail");
        assert!(error.contains("reserved"), "{name}: {error}");
    }
    for (name, val) in [("Host", "localhost"), ("Authorization", "Bearer token")] {
        assert!(
            Endpoint::parse(
                "9222",
                vec![(name.to_string(), val.to_string())],
                TrustOptions::default(),
            )
            .is_ok(),
            "{name} should be allowed"
        );
    }

    for (url, expected) in [
        ("http://127.0.0.1:4444/", true),
        ("http://localhost:4444/", true),
        ("http://[::1]:4444/", true),
        ("https://grid.example/wd/hub", false),
    ] {
        assert_eq!(
            is_loopback_url(&Url::parse(url).unwrap()),
            expected,
            "{url}"
        );
    }
}
