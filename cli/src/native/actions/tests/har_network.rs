use super::super::*;
use super::support::isolated_state;
use crate::test_utils::EnvGuard;

#[tokio::test]
async fn a_replay_leaves_no_bodies_on_the_entries_a_content_none_har_held_before_it() {
    use crate::native::flow::Browser;
    let entry = |id: &str, body: Option<&str>| HarEntry {
        request_id: id.to_string(),
        wall_time: 0.0,
        method: "GET".to_string(),
        url: "https://example.com/".to_string(),
        request_headers: Vec::new(),
        post_data: None,
        request_body_size: 0,
        resource_type: "Fetch".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        error: None,
        http_version: "HTTP/2.0".to_string(),
        response_headers: Vec::new(),
        mime_type: "application/json".to_string(),
        redirect_url: String::new(),
        response_body_size: 2,
        cdp_timing: None,
        response_started_timestamp: None,
        response_completed_timestamp: None,
        loading_finished_timestamp: Some(1.0),
        response_body: body.map(String::from),
        response_body_base64: false,
        remote_addr: None,
    };
    let mut state = DaemonState::new();
    state.har_recording = true;
    state.har_content_mode = HarContentMode::None;
    state.har_entries.push(entry("before", None));
    let allow = crate::native::flow::AllowWrite::default();
    let mut wiring = FlowWiring::new(&mut state, &allow);
    let mark = wiring.begin_capture().await.unwrap();
    // A body fetched while the replay ran, for a request that began earlier.
    wiring.state.har_entries[0].response_body = Some("{}".to_string());
    wiring.state.har_body_total_bytes = 2;
    wiring.state.har_entries.push(entry("during", Some("{}")));
    assert_eq!(mark, 1);
    wiring.end_capture().await;
    assert_eq!(state.har_entries.len(), 1);
    assert_eq!(state.har_entries[0].response_body, None);
    assert_eq!(state.har_body_total_bytes, 0);
}

#[test]
fn test_har_entry_to_json_enriches_request_and_response() {
    // wall_time: 2026-03-15T12:00:00Z = 1_773_576_000
    let entry = HarEntry {
        request_id: "req-1".to_string(),
        wall_time: 1773576000.0,
        method: "POST".to_string(),
        url: "https://example.com/api?foo=bar&baz=qux".to_string(),
        request_headers: vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Cookie".to_string(), "session=abc; theme=dark".to_string()),
        ],
        post_data: Some(r#"{"x":1}"#.to_string()),
        request_body_size: 7,
        resource_type: "XHR".to_string(),
        status: Some(201),
        status_text: "Created".to_string(),
        error: None,
        http_version: "HTTP/2.0".to_string(),
        response_headers: vec![
            ("content-type".to_string(), "application/json".to_string()),
            (
                "location".to_string(),
                "https://example.com/api/1".to_string(),
            ),
            (
                "set-cookie".to_string(),
                "token=xyz; Path=/; HttpOnly".to_string(),
            ),
        ],
        mime_type: "application/json".to_string(),
        redirect_url: "https://example.com/api/1".to_string(),
        response_body_size: 42,
        cdp_timing: None,
        loading_finished_timestamp: None,
        response_started_timestamp: Some(1773576000.4),
        response_completed_timestamp: Some(1773576000.42),
        response_body: None,
        response_body_base64: false,
        remote_addr: None,
    };

    let har = har_entry_to_json(&entry);
    assert_eq!(har["startedDateTime"], "2026-03-15T12:00:00Z");
    assert_eq!(har["request"]["method"], "POST");
    assert_eq!(har["request"]["httpVersion"], "HTTP/2.0");
    assert_eq!(har["request"]["queryString"][0]["name"], "foo");
    assert_eq!(har["request"]["queryString"][0]["value"], "bar");
    assert_eq!(har["request"]["bodySize"], 7);
    assert_eq!(har["request"]["postData"]["mimeType"], "application/json");
    assert_eq!(har["request"]["postData"]["text"], r#"{"x":1}"#);
    assert_eq!(har["request"]["cookies"][0]["name"], "session");
    assert_eq!(har["request"]["cookies"][0]["value"], "abc");
    assert_eq!(har["request"]["cookies"][1]["name"], "theme");
    assert_eq!(har["request"]["cookies"][1]["value"], "dark");
    assert_eq!(har["response"]["status"], 201);
    assert_eq!(har["response"]["statusText"], "Created");
    assert_eq!(har["response"]["content"]["mimeType"], "application/json");
    assert_eq!(har["response"]["content"]["size"], 42);
    assert_eq!(har["response"]["redirectURL"], "https://example.com/api/1");
    assert_eq!(har["response"]["cookies"][0]["name"], "token");
    assert_eq!(har["response"]["cookies"][0]["value"], "xyz");
    assert_eq!(har["_resourceType"], "XHR");
    assert_eq!(har["timings"]["send"], 0);
    assert!((har["timings"]["wait"].as_f64().unwrap() - 400.0).abs() < 0.001);
    assert!((har["timings"]["receive"].as_f64().unwrap() - 20.0).abs() < 0.001);
    assert!((har["time"].as_f64().unwrap() - 420.0).abs() < 0.001);
    // No body captured: content carries size/MIME only.
    assert!(har["response"]["content"].get("text").is_none());
    assert!(har["response"]["content"].get("encoding").is_none());
}

#[test]
fn test_har_entry_to_json_embeds_response_body() {
    let mut entry = HarEntry {
        request_id: "req-2".to_string(),
        wall_time: 1773576000.0,
        method: "GET".to_string(),
        url: "https://example.com/api/items".to_string(),
        request_headers: vec![],
        post_data: None,
        request_body_size: 0,
        resource_type: "XHR".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        error: None,
        http_version: "HTTP/2.0".to_string(),
        response_headers: vec![],
        mime_type: "application/json".to_string(),
        redirect_url: String::new(),
        response_body_size: 13,
        cdp_timing: None,
        loading_finished_timestamp: None,
        response_started_timestamp: None,
        response_completed_timestamp: None,
        response_body: Some(r#"{"items":[1]}"#.to_string()),
        response_body_base64: false,
        remote_addr: None,
    };

    let har = har_entry_to_json(&entry);
    assert_eq!(har["response"]["content"]["text"], r#"{"items":[1]}"#);
    assert!(har["response"]["content"].get("encoding").is_none());
    assert_eq!(har["timings"]["send"], 0);
    assert_eq!(har["timings"]["wait"], 0);
    assert_eq!(har["timings"]["receive"], 0);
    assert_eq!(har["time"], 0.0);

    entry.response_body = Some("aGVsbG8=".to_string());
    entry.response_body_base64 = true;
    let har = har_entry_to_json(&entry);
    assert_eq!(har["response"]["content"]["text"], "aGVsbG8=");
    assert_eq!(har["response"]["content"]["encoding"], "base64");
}

#[tokio::test]
async fn test_handle_har_stop_requires_active_recording() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inactive.har");
    let mut state = DaemonState::new();

    let err = handle_har_stop(&json!({ "path": path }), &mut state)
        .await
        .unwrap_err();
    assert_eq!(
        crate::native::browser::precondition_code(&err),
        Some("no_har_recording")
    );
    assert_eq!(error_response("1", &err)["code"], "no_har_recording");
    assert!(!path.exists());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn test_handle_har_stop_without_path_uses_default_location() {
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::new(&["HOME", "USERPROFILE"]);
    _env.set("HOME", home.path().to_str().unwrap());
    _env.set("USERPROFILE", home.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.har_recording = true;
    state.har_entries.push(HarEntry {
        request_id: "req-2".to_string(),
        wall_time: 1773576000.0,
        method: "GET".to_string(),
        url: "https://example.com/".to_string(),
        request_headers: vec![("Accept".to_string(), "text/html".to_string())],
        post_data: None,
        request_body_size: 0,
        resource_type: "Document".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        error: None,
        http_version: "HTTP/2.0".to_string(),
        response_headers: vec![("content-type".to_string(), "text/html".to_string())],
        mime_type: "text/html".to_string(),
        redirect_url: String::new(),
        response_body_size: 128,
        cdp_timing: None,
        loading_finished_timestamp: None,
        response_started_timestamp: None,
        response_completed_timestamp: None,
        response_body: None,
        response_body_base64: false,
        remote_addr: None,
    });

    let result = handle_har_stop(&json!({ "action": "har_stop" }), &mut state)
        .await
        .unwrap();

    let path = result["path"].as_str().unwrap();
    assert!(path.ends_with(".har"));
    assert!(std::path::Path::new(path).starts_with(get_har_dir()));
    assert_eq!(result["requestCount"], 1);
    assert!(!state.har_recording);
    assert!(state.har_entries.is_empty());

    let har: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(har["log"]["version"], "1.2");
    assert_eq!(har["log"]["creator"]["name"], "agent-browser");
    assert!(har["log"].get("browser").is_none());
    assert_eq!(har["log"]["entries"][0]["response"]["content"]["size"], 128);

    let _ = fs::remove_file(path);
}

#[tokio::test]
async fn har_commands_are_refused_while_capture_owns_the_recorder() {
    let mut state = DaemonState::new();
    state.har_recording = true;
    state.flow.begin_capture(None);
    let stop = handle_har_stop(&json!({}), &mut state).await.unwrap_err();
    assert_eq!(stop, "capture is owned by --capture flow; use flow save");
    assert!(state.har_recording);
    let start = handle_har_start(&json!({}), &mut state).await.unwrap_err();
    assert!(start.contains("--capture flow"), "{start}");
}

#[tokio::test]
async fn test_handle_har_stop_can_retry_after_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let invalid_path = dir.path().join("missing/retry.har");
    let valid_path = dir.path().join("retry.har");
    let response_body = r#"{"ok":true}"#;
    let mut state = DaemonState::new();
    state.har_recording = true;
    state.har_body_total_bytes = 123;
    state.har_entries.push(HarEntry {
        request_id: "retry-request".to_string(),
        wall_time: 1773576000.0,
        method: "POST".to_string(),
        url: "https://example.com/retry".to_string(),
        request_headers: vec![],
        post_data: Some("request body".to_string()),
        request_body_size: 12,
        resource_type: "XHR".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        error: None,
        http_version: "HTTP/1.1".to_string(),
        response_headers: vec![],
        mime_type: "application/json".to_string(),
        redirect_url: String::new(),
        response_body_size: response_body.len() as i64,
        cdp_timing: None,
        loading_finished_timestamp: None,
        response_started_timestamp: None,
        response_completed_timestamp: None,
        response_body: Some(response_body.to_string()),
        response_body_base64: false,
        remote_addr: None,
    });

    let error = handle_har_stop(
        &json!({ "path": invalid_path.to_string_lossy() }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("Failed to write HAR"));
    assert!(state.har_recording);
    assert_eq!(state.har_entries.len(), 1);
    assert_eq!(
        state.har_entries[0].response_body.as_deref(),
        Some(response_body)
    );
    assert_eq!(state.har_body_total_bytes, 123);

    let result = handle_har_stop(&json!({ "path": valid_path.to_string_lossy() }), &mut state)
        .await
        .unwrap();

    assert_eq!(result["path"], valid_path.to_string_lossy().as_ref());
    assert_eq!(result["requestCount"], 1);
    assert!(!state.har_recording);
    assert!(state.har_entries.is_empty());
    assert_eq!(state.har_body_total_bytes, 0);

    let har: Value = serde_json::from_str(&fs::read_to_string(valid_path).unwrap()).unwrap();
    assert_eq!(har["log"]["entries"][0]["request"]["method"], "POST");
    assert_eq!(
        har["log"]["entries"][0]["request"]["url"],
        "https://example.com/retry"
    );
    assert_eq!(
        har["log"]["entries"][0]["request"]["postData"]["text"],
        "request body"
    );
    assert_eq!(
        har["log"]["entries"][0]["response"]["content"]["text"],
        response_body
    );
}

#[tokio::test]
async fn test_execute_har_stop_skips_browser_auto_launch() {
    let path = std::env::temp_dir().join(format!(
        "agent-browser-har-stop-{}.har",
        unix_timestamp_millis()
    ));
    let (_env, mut state) = isolated_state();
    state.har_recording = true;
    state.har_entries.push(HarEntry {
        request_id: "req-3".to_string(),
        wall_time: 1773576000.0,
        method: "GET".to_string(),
        url: "https://example.com/".to_string(),
        request_headers: vec![],
        post_data: None,
        request_body_size: 0,
        resource_type: "Document".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        error: None,
        http_version: "HTTP/1.1".to_string(),
        response_headers: vec![],
        mime_type: "text/html".to_string(),
        redirect_url: String::new(),
        response_body_size: 64,
        cdp_timing: None,
        loading_finished_timestamp: None,
        response_started_timestamp: None,
        response_completed_timestamp: None,
        response_body: None,
        response_body_base64: false,
        remote_addr: None,
    });

    let result = execute_command(
        &json!({
            "action": "har_stop",
            "id": "har-stop-1",
            "path": path.to_string_lossy().to_string()
        }),
        &mut state,
    )
    .await;

    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["data"]["requestCount"], 1);
    let _ = fs::remove_file(path);
}

fn route(pattern: &str, types: &[&str], response: bool, abort: bool) -> RouteEntry {
    RouteEntry {
        url_pattern: pattern.to_string(),
        response: response.then(|| RouteResponse {
            status: Some(201),
            body: Some(pattern.to_string()),
            content_type: None,
            headers: None,
            allow_origin: None,
        }),
        abort,
        resource_types: types.iter().map(|t| t.to_string()).collect(),
    }
}

#[test]
fn test_route_selection_table() {
    let order = "http://h/api/order";
    // (routes, url, resource type, expected body, "abort", or none)
    let cases: Vec<(Vec<RouteEntry>, &str, &str, Option<&str>)> = vec![
        (
            vec![route("*/api/order", &["fetch"], true, false)],
            order,
            "XHR",
            None,
        ),
        (
            vec![route("*/api/order", &["xhr"], true, false)],
            order,
            "XHR",
            Some("*/api/order"),
        ),
        (
            vec![route("*/api/order", &["XHR"], true, false)],
            order,
            "XHR",
            Some("*/api/order"),
        ),
        (
            vec![route("*/api/order", &[], true, false)],
            order,
            "XHR",
            Some("*/api/order"),
        ),
        (
            vec![route("*/api/order", &["document"], true, false)],
            order,
            "XHR",
            None,
        ),
        (
            vec![route("*/api/other", &[], true, false)],
            order,
            "XHR",
            None,
        ),
        (
            vec![route("*/api/order", &[], false, true)],
            order,
            "XHR",
            Some("abort"),
        ),
        // a matching route with no response and no abort does not stop the scan
        (
            vec![
                route("*/api/*", &[], false, false),
                route("*/api/order", &[], true, false),
            ],
            order,
            "XHR",
            Some("*/api/order"),
        ),
        // the first answering route wins; a fetch-only route earlier is skipped
        (
            vec![
                route("*/api/order", &["fetch"], true, false),
                route("*/api/*", &["xhr"], true, false),
            ],
            order,
            "XHR",
            Some("*/api/*"),
        ),
        (
            vec![
                route("*/api/*", &[], true, false),
                route("*/api/order", &[], false, true),
            ],
            order,
            "XHR",
            Some("*/api/*"),
        ),
        // the browser's own types go through the same predicate
        (
            vec![route("*/a", &["fetch"], true, false)],
            "http://h/a",
            "Fetch",
            Some("*/a"),
        ),
        (
            vec![route("*/a", &["xhr"], true, false)],
            "http://h/a",
            "Fetch",
            None,
        ),
    ];
    for (i, (routes, url, rt, want)) in cases.iter().enumerate() {
        let got = select_route(routes, url, rt).map(|r| {
            if r.abort {
                "abort".to_string()
            } else {
                r.response.as_ref().unwrap().body.clone().unwrap()
            }
        });
        assert_eq!(got.as_deref(), *want, "case {i}");
        // The flow's direct request is classified as the page's fetch().
        if *rt == FLOW_DIRECT_RESOURCE_TYPE {
            let flow = flow_route_answer(routes, url).map(|r| {
                if r.abort {
                    "abort".to_string()
                } else {
                    r.body
                }
            });
            assert_eq!(flow.as_deref(), *want, "flow case {i}");
        }
    }
}

fn header_value<'a>(headers: &'a [Value], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h["name"].as_str() == Some(name))
        .and_then(|h| h["value"].as_str())
}

#[test]
fn test_mocked_response_passes_cors_for_cross_origin_requests() {
    let resp = RouteResponse {
        status: None,
        body: Some(r#"{"mock":true}"#.to_string()),
        content_type: None,
        headers: None,
        allow_origin: Some("https://www.example.com".to_string()),
    };
    let request = json!({ "Origin": "https://www.example.com" });
    let (status, headers, body) = mocked_response(&resp, request.as_object());
    assert_eq!(status, 200);
    assert!(!body.is_empty());
    assert_eq!(
        header_value(&headers, "Content-Type"),
        Some("application/json")
    );
    assert_eq!(
        header_value(&headers, "Access-Control-Allow-Origin"),
        Some("https://www.example.com")
    );

    let preflight = json!({
        "Referer": "https://www.example.com/page",
        "Access-Control-Request-Method": "POST",
        "Access-Control-Request-Headers": "content-type,x-client",
    });
    let (status, headers, body) = mocked_response(&resp, preflight.as_object());
    assert_eq!(status, 204);
    assert!(body.is_empty());
    assert_eq!(
        header_value(&headers, "Access-Control-Allow-Origin"),
        Some("https://www.example.com")
    );
    assert_eq!(
        header_value(&headers, "Access-Control-Allow-Methods"),
        Some("POST")
    );
    assert_eq!(
        header_value(&headers, "Access-Control-Allow-Headers"),
        Some("content-type,x-client")
    );
}

#[test]
fn test_mocked_response_gives_other_origins_no_cors() {
    let resp = RouteResponse {
        status: None,
        body: Some(r#"{"private":true}"#.to_string()),
        content_type: None,
        headers: None,
        allow_origin: Some("https://www.example.com".to_string()),
    };
    let request = json!({ "Origin": "https://attacker.test" });
    let (_, headers, _) = mocked_response(&resp, request.as_object());
    assert!(header_value(&headers, "Access-Control-Allow-Origin").is_none());
    let preflight = json!({
        "Origin": "https://attacker.test",
        "Access-Control-Request-Method": "GET",
    });
    let (status, _, _) = mocked_response(&resp, preflight.as_object());
    assert_eq!(status, 200);

    let closed = RouteResponse {
        allow_origin: None,
        ..resp
    };
    let request = json!({ "Origin": "https://www.example.com" });
    let (_, headers, _) = mocked_response(&closed, request.as_object());
    assert!(header_value(&headers, "Access-Control-Allow-Origin").is_none());
    assert_eq!(
        header_value(&headers, "Content-Type"),
        Some("application/json")
    );
}

#[test]
fn test_mocked_response_does_not_duplicate_route_headers() {
    let mut own = HashMap::new();
    own.insert(
        "Access-Control-Allow-Credentials".to_string(),
        "true".to_string(),
    );
    own.insert(
        "content-type".to_string(),
        "application/vnd.api+json".to_string(),
    );
    let resp = RouteResponse {
        status: None,
        body: Some(r#"{"a":1}"#.to_string()),
        content_type: None,
        headers: Some(own),
        allow_origin: Some("https://www.example.com".to_string()),
    };
    let request = json!({ "Origin": "https://www.example.com" });
    let (_, headers, _) = mocked_response(&resp, request.as_object());
    let count = |name: &str| {
        headers
            .iter()
            .filter(|h| {
                h["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .count()
    };
    assert_eq!(count("Access-Control-Allow-Credentials"), 1);
    assert_eq!(count("Content-Type"), 1);
    assert_eq!(count("Access-Control-Allow-Origin"), 1);
}

#[test]
fn test_mocked_response_keeps_explicit_cors_and_content_type() {
    let mut own = HashMap::new();
    own.insert("Access-Control-Allow-Origin".to_string(), "*".to_string());
    let resp = RouteResponse {
        status: Some(201),
        body: Some("plain".to_string()),
        content_type: Some("text/plain".to_string()),
        headers: Some(own),
        allow_origin: None,
    };
    let request = json!({ "Origin": "https://www.example.com" });
    let (status, headers, _) = mocked_response(&resp, request.as_object());
    assert_eq!(status, 201);
    assert_eq!(header_value(&headers, "Content-Type"), Some("text/plain"));
    assert_eq!(
        headers
            .iter()
            .filter(|h| h["name"] == "Access-Control-Allow-Origin")
            .count(),
        1
    );
    let (_, headers, _) = mocked_response(&resp, None);
    assert!(header_value(&headers, "Access-Control-Allow-Credentials").is_none());
}

#[test]
fn har_entries_serialize_a_failure_as_error() {
    let entry = HarEntry {
        request_id: "r1".to_string(),
        status: Some(0),
        status_text: "net::ERR_FAILED".to_string(),
        error: Some("net::ERR_FAILED".to_string()),
        ..HarEntry::default()
    };
    assert_eq!(har_entry_to_json(&entry)["_error"], "net::ERR_FAILED");
}

#[test]
fn har_helper_formatting_and_parsing() {
    for (mime, expected) in [
        ("application/json", true),
        ("application/json; charset=utf-8", true),
        ("application/vnd.api+json", true),
        ("text/html", true),
        ("text/plain", true),
        ("image/svg+xml", true),
        ("application/x-www-form-urlencoded", true),
        ("image/png", false),
        ("application/octet-stream", false),
        ("video/mp4", false),
        ("", false),
    ] {
        assert_eq!(har_mime_is_text(mime), expected, "{mime}");
    }

    assert_eq!(HarContentMode::default(), HarContentMode::Text);
    assert_eq!(HarContentMode::parse("text"), Ok(HarContentMode::Text));
    assert_eq!(HarContentMode::parse("all"), Ok(HarContentMode::All));
    assert_eq!(HarContentMode::parse("none"), Ok(HarContentMode::None));
    assert!(HarContentMode::parse("everything").is_err());

    assert!(har_wall_time_to_rfc3339(1773576000.0).starts_with("2026-03-15T12:00:00"));
    assert!(har_wall_time_to_rfc3339(1773576000.456).contains("456"));

    for (proto, expected) in [
        ("h2", "HTTP/2.0"),
        ("h3", "HTTP/3.0"),
        ("http/1.0", "HTTP/1.0"),
        ("http/1.1", "HTTP/1.1"),
        ("unknown", "HTTP/1.1"),
    ] {
        assert_eq!(har_cdp_protocol_to_http_version(proto), expected, "{proto}");
    }
}

#[test]
fn har_timings_and_cookies() {
    let cookies = har_parse_request_cookies("session=abc; theme=dark; empty=");
    assert_eq!(cookies.len(), 3);
    assert_eq!(cookies[0]["name"], "session");
    assert_eq!(cookies[0]["value"], "abc");
    assert_eq!(cookies[1]["name"], "theme");
    assert_eq!(cookies[1]["value"], "dark");
    assert_eq!(cookies[2]["name"], "empty");
    assert_eq!(cookies[2]["value"], "");

    let entry = HarEntry {
        request_id: "r".to_string(),
        wall_time: 1773576000.0,
        method: "GET".to_string(),
        url: "https://example.com/".to_string(),
        resource_type: "Document".to_string(),
        status: Some(200),
        status_text: "OK".to_string(),
        http_version: "HTTP/1.1".to_string(),
        response_headers: vec![(
            "set-cookie".to_string(),
            "token=abc; Path=/; HttpOnly".to_string(),
        )],
        mime_type: "text/html".to_string(),
        ..HarEntry::default()
    };
    let har = har_entry_to_json(&entry);
    assert_eq!(har["response"]["cookies"][0]["name"], "token");
    assert_eq!(har["response"]["cookies"][0]["value"], "abc");

    let (empty_timings, empty_total) = har_compute_timings(None, None);
    assert_eq!(empty_timings["send"], 0);
    assert_eq!(empty_timings["wait"], 0);
    assert_eq!(empty_timings["receive"], 0);
    assert_eq!(empty_total, 0.0);

    let cdp = json!({
        "requestTime": 1000.0,
        "dnsStart": 0.0, "dnsEnd": 5.0,
        "connectStart": 5.0, "connectEnd": 15.0,
        "sslStart": 8.0, "sslEnd": 15.0,
        "sendStart": 15.0, "sendEnd": 16.0,
        "receiveHeadersStart": 16.0, "receiveHeadersEnd": 50.0,
    });
    let (timings, total) = har_compute_timings(Some(&cdp), Some(1000.1));
    assert_eq!(timings["dns"], 5.0);
    assert_eq!(timings["connect"], 10.0);
    assert_eq!(timings["ssl"], 7.0);
    assert_eq!(timings["send"], 1.0);
    assert!(total > 0.0);
}

#[test]
fn route_url_matches_cases() {
    for (pattern, url, expected) in [
        ("**/api/users", "https://app.example.com/v1/api/users", true),
        (
            "**/analytics/**",
            "https://cdn.example.com/analytics/event.js",
            true,
        ),
        (
            "https://example.com/*/users",
            "https://example.com/api/users",
            true,
        ),
        (
            "**/the-edge-of-the-page",
            "http://localhost:3001/the-edge-of-the-page",
            true,
        ),
        ("**/dashboard", "http://localhost:3000/dashboard", true),
        ("/dashboard", "http://localhost:3000/dashboard", true),
        (
            "**/api/users",
            "https://app.example.com/v1/api/users/42",
            false,
        ),
        (
            "**/analytics/**",
            "https://cdn.example.com/static/event.js",
            false,
        ),
        ("**/dashboard", "http://localhost:3000/settings", false),
    ] {
        assert_eq!(
            route_url_matches(pattern, url),
            expected,
            "{pattern} vs {url}"
        );
    }
}

#[test]
fn parse_route_response_nested_and_legacy() {
    let nested = parse_route_response(&json!({
        "response": {
            "status": 201,
            "body": "{\"ok\":true}",
            "contentType": "application/json",
            "headers": { "x-test": "yes" }
        }
    }))
    .expect("nested response should parse");
    assert_eq!(nested.status, Some(201));
    assert_eq!(nested.body.as_deref(), Some("{\"ok\":true}"));
    assert_eq!(nested.content_type.as_deref(), Some("application/json"));
    assert_eq!(
        nested
            .headers
            .as_ref()
            .and_then(|h| h.get("x-test"))
            .map(String::as_str),
        Some("yes")
    );

    let legacy = parse_route_response(&json!({ "body": "{\"users\":[]}" }))
        .expect("legacy body should parse");
    assert_eq!(legacy.status, None);
    assert_eq!(legacy.body.as_deref(), Some("{\"users\":[]}"));
    assert_eq!(legacy.content_type, None);
    assert_eq!(legacy.headers, None);
    assert_eq!(legacy.allow_origin, None);
}

#[tokio::test]
async fn build_fetch_patterns_cases() {
    let env = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    env.remove("AGENT_BROWSER_ALLOWED_DOMAINS");

    let empty = DaemonState::new();
    assert!(build_fetch_patterns(&empty).await.is_empty());

    for (pattern, expected) in [
        ("https://example.com/*", "https://example.com/*"),
        ("**/api/users", "*/api/users"),
    ] {
        let state = DaemonState::new();
        state.routes.write().await.push(RouteEntry {
            url_pattern: pattern.to_string(),
            response: None,
            abort: true,
            resource_types: Vec::new(),
        });
        let patterns = build_fetch_patterns(&state).await;
        assert_eq!(patterns.len(), 1);
        assert_eq!(patterns[0]["urlPattern"], expected);
    }

    let filtered = DaemonState::new();
    *filtered.domain_filter.write().await = Some(DomainFilter::new("example.com"));
    let patterns = build_fetch_patterns(&filtered).await;
    assert_eq!(patterns.len(), 1);
    assert_eq!(patterns[0]["urlPattern"], "*");

    let with_origin = DaemonState::new();
    with_origin.origin_headers.write().await.insert(
        "http://example.com".to_string(),
        HashMap::from([("Authorization".to_string(), "Bearer xxx".to_string())]),
    );
    let patterns = build_fetch_patterns(&with_origin).await;
    assert_eq!(patterns.len(), 1);
    assert_eq!(patterns[0]["urlPattern"], "*");

    let combined = DaemonState::new();
    combined.routes.write().await.push(RouteEntry {
        url_pattern: "*".to_string(),
        response: None,
        abort: false,
        resource_types: Vec::new(),
    });
    *combined.domain_filter.write().await = Some(DomainFilter::new("example.com"));
    assert_eq!(build_fetch_patterns(&combined).await.len(), 1);
}
