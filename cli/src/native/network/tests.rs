use super::*;

#[test]
fn offline_fails_downloads_the_page_network_stack_never_sees() {
    for (resource_type, network_id, url, expected) in [
        // `<a download>` pauses as an HTTP Document with no networkId.
        ("Document", None, "http://127.0.0.1/file.txt", true),
        ("document", Some(""), "https://example.test/pic.png", true),
        // Navigations and fetches carry a networkId and emulation fails them.
        (
            "Document",
            Some("151789.10"),
            "http://127.0.0.1/other.html",
            false,
        ),
        ("XHR", None, "http://127.0.0.1/ping", false),
        // A local download needs no network, so offline mode must not stop it.
        ("Document", None, "data:text/plain,hello", false),
        ("Document", None, "blob:https://example.test/8f3c", false),
        ("Document", None, "about:blank", false),
        // A pause with no URL is not a request this rule can judge.
        ("Document", None, "", false),
    ] {
        assert_eq!(
            offline_download_pause(resource_type, network_id, url),
            expected,
            "{resource_type} {network_id:?} {url}"
        );
    }
}

async fn install_script_recording_methods(
    message: &'static str,
    paused_before_document: bool,
) -> (Result<(), String>, Vec<String>) {
    let server = crate::native::test_wire::spawn_ws(move |request| {
        let mut response = json!({ "id": request["id"] });
        if request["method"].as_str() == Some("Runtime.evaluate") {
            response["error"] = json!({ "code": -32000, "message": message });
        } else {
            response["result"] = json!({ "identifier": "1" });
        }
        Some(response)
    })
    .await;

    let url = format!("ws://127.0.0.1:{}", server.port);
    let client = CdpClient::connect(&url).await.unwrap();
    let result = install_domain_filter_script(
        &client,
        "session",
        &["example.com".to_string()],
        paused_before_document,
    )
    .await;
    drop(client);
    let methods = server
        .messages()
        .into_iter()
        .filter_map(|msg| msg["method"].as_str().map(str::to_string))
        .collect();
    (result, methods)
}

#[tokio::test]
async fn domain_filter_script_skips_paused_targets_and_fails_closed_on_live_errors() {
    let (result, methods) =
        install_script_recording_methods("Execution context was destroyed.", true).await;
    assert_eq!(result, Ok(()));
    assert_eq!(methods, ["Page.addScriptToEvaluateOnNewDocument"]);

    for message in [
        "Cannot find default execution context",
        "Execution context was destroyed.",
    ] {
        let (result, methods) = install_script_recording_methods(message, false).await;
        let error = result.unwrap_err();
        assert!(error.contains(message), "{error}");
        assert_eq!(
            methods,
            ["Page.addScriptToEvaluateOnNewDocument", "Runtime.evaluate"]
        );
    }
}

#[test]
fn domain_filter_matches_exact_wildcards_multiple_and_rejects_empty() {
    assert_eq!(
        parse_domain_list("A.com, B.com , *.C.com"),
        vec!["a.com", "b.com", "*.c.com"]
    );

    let filter = DomainFilter::new("example.com, *.api.io");
    for allowed in ["example.com", "api.io", "v1.api.io", "sub.v1.api.io"] {
        assert!(filter.is_allowed(allowed), "{allowed}");
    }
    assert!(!filter.is_allowed("other.com"));

    for list in ["", ",", " , "] {
        let empty = DomainFilter::new(list);
        assert!(!empty.is_allowed("anything.com"), "{list:?}");
        assert_eq!(
            empty.check_url("http://anything.com/").unwrap_err(),
            EMPTY_ALLOWED_DOMAINS_ERROR
        );
    }

    let invalid: [&[&str]; 4] = [&[], &["", "  "], &[","], &[" , "]];
    for list in invalid {
        assert!(ensure_allowed_domains_not_empty(list).is_err());
    }
    let valid: [&[&str]; 2] = [&["a.example,"], &["", "example.com"]];
    for list in valid {
        assert!(ensure_allowed_domains_not_empty(list).is_ok());
    }
}

#[test]
fn navigation_allows_about_blank_and_blocks_every_other_unlisted_url() {
    let filter = DomainFilter::new("example.com");
    assert!(filter.check_url("about:blank").is_ok());
    assert!(filter.check_url("https://example.com/page").is_ok());
    assert_eq!(
        filter.check_url("https://evil.example/").unwrap_err(),
        "Domain 'evil.example' is not in the allowed domains list"
    );
    assert!(filter.check_url("data:text/html,hi").is_err());
    assert!(check_navigation_allowed(None, "https://evil.example/").is_ok());
}

#[test]
fn event_tracker_records_and_serializes_console_and_errors() {
    let mut tracker = EventTracker::new();
    let raw_args = vec![
        json!({"type": "string", "value": "hello"}),
        json!({"type": "number", "value": 42}),
    ];
    tracker.add_console("log", "hello 42", &raw_args);
    tracker.add_console("log", "text only", &[]);
    tracker.add_error("oops", Some("test.js"), Some(1), Some(5));

    assert_eq!(tracker.console_entries().len(), 2);
    assert_eq!(tracker.error_entries().len(), 1);

    let result = tracker.get_console_json();
    let messages = result.get("messages").unwrap().as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].get("text").unwrap(), "hello 42");
    assert_eq!(
        messages[0].get("args").unwrap().as_array().unwrap(),
        &raw_args
    );
    assert!(messages[1].get("args").is_none());
}

#[test]
fn test_a_long_console_text_is_cut_on_a_character_boundary_and_marked() {
    let mut tracker = EventTracker::new();
    let text = "\u{20ac}".repeat(MAX_ENTRY_TEXT_BYTES);
    tracker.add_console("log", &text, &[]);

    let kept = &tracker.console_entries()[0].text;
    let (head, marker) = kept.split_once("...[truncated ").unwrap();
    assert!(head.len() <= MAX_ENTRY_TEXT_BYTES);
    assert!(text.starts_with(head));
    assert_eq!(
        marker,
        format!("{} bytes]", text.len() - head.len()),
        "the marker reports exactly what was cut"
    );
}

#[test]
fn test_console_args_over_the_limit_are_replaced_by_a_note() {
    let mut tracker = EventTracker::new();
    let huge = vec![json!({ "type": "string", "value": "A".repeat(MAX_ENTRY_ARGS_BYTES) })];
    tracker.add_console("log", "short", &huge);
    let small = vec![json!({ "type": "string", "value": "ok" })];
    tracker.add_console("log", "short", &small);

    let entries = tracker.console_entries();
    assert_eq!(entries[0].text, "short");
    assert_eq!(
        entries[0].args,
        vec![json!({ "type": "string", "value": ARGS_OMITTED })]
    );
    assert_eq!(entries[1].args, small);
}

#[test]
fn test_retained_console_memory_stays_bounded_and_drops_the_oldest_first() {
    let mut tracker = EventTracker::new();
    let big = "x".repeat(MAX_ENTRY_TEXT_BYTES);
    let fill = |tracker: &mut EventTracker| {
        for n in 0..400 {
            tracker.add_console("log", &format!("{n}:{big}"), &[]);
            assert!(tracker.console.total <= MAX_RETAINED_BYTES);
        }
    };
    fill(&mut tracker);

    let kept = tracker.console_entries().len();
    assert!(kept < 400, "the byte limit evicts before the count limit");
    assert!(tracker.console_entries()[kept - 1].text.starts_with("399:"));
    assert!(tracker.console_entries()[0]
        .text
        .starts_with(&format!("{}:", 400 - kept)));

    tracker.clear_console();
    assert_eq!(tracker.console.total, 0);
    fill(&mut tracker);
    assert_eq!(tracker.console_entries().len(), kept);
}

#[test]
fn test_page_errors_are_bounded_in_text_url_and_total() {
    let mut tracker = EventTracker::new();
    let big = "e".repeat(MAX_ENTRY_TEXT_BYTES * 2);
    let url = format!(
        "https://example.test/{}",
        "u".repeat(MAX_ENTRY_URL_BYTES * 4)
    );
    for _ in 0..400 {
        tracker.add_error(&big, Some(&url), Some(1), Some(1));
        assert!(tracker.errors.total <= MAX_RETAINED_BYTES);
    }

    let entry = &tracker.error_entries()[0];
    assert!(entry.text.len() < MAX_ENTRY_TEXT_BYTES + 64);
    assert!(entry.url.as_ref().unwrap().len() < MAX_ENTRY_URL_BYTES + 64);
    assert!(tracker.error_entries().len() < 400);
    assert_eq!((entry.line, entry.column), (Some(1), Some(1)));
}

#[test]
fn a_failed_request_records_a_bounded_error_without_a_status() {
    let mut tracker = RequestTracker::new();
    tracker.record_request(
        "r1",
        "https://example.test/api",
        "GET",
        json!({}),
        1,
        "Fetch",
        None,
    );
    let before = tracker.retained_bytes();
    tracker.attach_failure("r1", "net::ERR_BLOCKED_BY_CLIENT");
    let with_error = tracker.retained_bytes();
    assert!(with_error > before);

    let entry = &tracker.entries()[0];
    assert_eq!(entry.error.as_deref(), Some("net::ERR_BLOCKED_BY_CLIENT"));
    assert_eq!(entry.status, None);
    let serialized = serde_json::to_value(entry).unwrap();
    assert_eq!(serialized["error"], "net::ERR_BLOCKED_BY_CLIENT");

    tracker.attach_failure("r1", "late duplicate failure");
    assert_eq!(
        tracker.entries()[0].error.as_deref(),
        Some("net::ERR_BLOCKED_BY_CLIENT")
    );

    tracker.record_request(
        "r2",
        "https://example.test/long-error",
        "GET",
        json!({}),
        2,
        "Fetch",
        None,
    );
    let before_r2 = tracker.retained_bytes();
    tracker.attach_failure("r2", &"e".repeat(MAX_REQUEST_LABEL_BYTES * 2));
    assert_eq!(
        tracker.entries()[1].error.as_ref().unwrap().len(),
        MAX_REQUEST_LABEL_BYTES
    );
    assert!(tracker.retained_bytes() > before_r2);
}

#[test]
fn request_tracker_clips_fields_and_evicts_oldest_under_count_and_byte_caps() {
    let mut tracker = RequestTracker::new();
    let huge_url = format!(
        "https://example.test/{}",
        "a".repeat(MAX_REQUEST_URL_BYTES * 3)
    );
    let huge_headers = json!({
        "X-Big": "h".repeat(MAX_REQUEST_HEADERS_BYTES * 3),
        "X-After": "ignored"
    });
    let huge_body = "b".repeat(MAX_REQUEST_BODY_BYTES * 3);

    tracker.record_request(
        "r0",
        &huge_url,
        "POST",
        huge_headers,
        1,
        "Fetch",
        Some(&huge_body),
    );
    let first = &tracker.entries()[0];
    assert!(first.url.contains("...[truncated "), "{}", first.url);
    assert!(first.url.len() <= MAX_REQUEST_URL_BYTES + 64);
    assert!(
        header_value_bytes(&first.headers) <= MAX_REQUEST_HEADERS_BYTES + 256,
        "{}",
        header_value_bytes(&first.headers)
    );
    let body = first.post_data.as_deref().unwrap();
    assert!(body.contains("...[truncated "));
    assert!(body.len() <= MAX_REQUEST_BODY_BYTES + 64);

    for i in 1..=200 {
        let id = format!("big-{i}");
        tracker.record_request(
            &id,
            "https://example.test/",
            "POST",
            json!({}),
            i as u64,
            "Fetch",
            None,
        );
        tracker.attach_post_data(&id, &huge_body);
        assert!(
            tracker.retained_bytes() <= MAX_TRACKED_REQUEST_BYTES,
            "retained {} > {}",
            tracker.retained_bytes(),
            MAX_TRACKED_REQUEST_BYTES
        );
    }
    assert!(tracker.len() < 200);
    assert_eq!(tracker.entries().last().unwrap().request_id, "big-200");

    tracker.clear();
    for i in 0..(MAX_TRACKED_REQUESTS + 25) {
        tracker.record_request(
            &format!("c-{i}"),
            "https://example.test/small",
            "GET",
            json!({}),
            i as u64,
            "XHR",
            None,
        );
    }
    assert_eq!(tracker.len(), MAX_TRACKED_REQUESTS);
    assert_eq!(tracker.entries()[0].request_id, "c-25");
    assert_eq!(
        tracker.entries().last().unwrap().request_id,
        format!("c-{}", MAX_TRACKED_REQUESTS + 24)
    );
}

#[test]
fn decode_bidi_body_bounded_handles_plain_and_base64_limits() {
    use base64::Engine;
    let plain = "x".repeat(200);
    assert_eq!(decode_bidi_body_bounded(&plain, false, 64, false), None);
    let clipped = decode_bidi_body_bounded(&plain, false, 64, true).unwrap();
    assert!(clipped.starts_with(&"x".repeat(64)));
    assert!(clipped.contains("...[truncated 136 bytes]"));

    let encoded = base64::engine::general_purpose::STANDARD.encode("y".repeat(300));
    assert_eq!(decode_bidi_body_bounded(&encoded, true, 64, false), None);
    let clipped_b64 = decode_bidi_body_bounded(&encoded, true, 64, true).unwrap();
    assert!(clipped_b64.starts_with(&"y".repeat(64)));
    assert!(clipped_b64.contains("...[truncated "));

    let binary = base64::engine::general_purpose::STANDARD.encode([0xff_u8, 0xfe, 0x00, 0x80]);
    assert_eq!(decode_bidi_body_bounded(&binary, true, 64, true), None);
}

#[test]
fn format_console_arg_handles_primitives_previews_and_fallbacks() {
    for (arg, expected) in [
        (json!({"type": "string", "value": "hello"}), Some("hello")),
        (json!({"type": "number", "value": 42}), Some("42")),
        (
            json!({"type": "object", "subtype": "null", "value": null}),
            Some("null"),
        ),
        (json!({"type": "undefined"}), Some("undefined")),
        (
            json!({
                "type": "object",
                "preview": {
                    "properties": [
                        {"name": "userId", "type": "string", "value": "abc123"},
                        {"name": "count", "type": "number", "value": "42"}
                    ],
                    "overflow": false
                }
            }),
            Some("{userId: \"abc123\", count: 42}"),
        ),
        (
            json!({
                "type": "object",
                "preview": {
                    "properties": [{"name": "a", "type": "number", "value": "1"}],
                    "overflow": true
                }
            }),
            Some("{a: 1, ...}"),
        ),
        (
            json!({
                "type": "object",
                "subtype": "array",
                "preview": {
                    "subtype": "array",
                    "properties": [
                        {"name": "0", "type": "number", "value": "1"},
                        {"name": "1", "type": "number", "value": "2"},
                        {"name": "2", "type": "number", "value": "3"}
                    ],
                    "overflow": false
                }
            }),
            Some("[1, 2, 3]"),
        ),
        (
            json!({
                "type": "object",
                "subtype": "map",
                "description": "Map(1)",
                "preview": {
                    "subtype": "map",
                    "properties": [{"name": "size", "type": "number", "value": "1"}]
                }
            }),
            Some("Map(1)"),
        ),
        (
            json!({"type": "object", "description": "RegExp"}),
            Some("RegExp"),
        ),
        (json!({"type": "object"}), None),
    ] {
        assert_eq!(format_console_arg(&arg).as_deref(), expected, "{arg}");
    }
}

#[test]
fn format_console_args_joins_and_filters_none() {
    let joined = [
        json!({"type": "string", "value": "user"}),
        json!({
            "type": "object",
            "preview": {
                "properties": [{"name": "id", "type": "number", "value": "1"}],
                "overflow": false
            }
        }),
    ];
    assert_eq!(format_console_args(&joined), "user {id: 1}");

    let filtered = [
        json!({"type": "string", "value": "before"}),
        json!({"type": "object"}),
        json!({"type": "string", "value": "after"}),
    ];
    assert_eq!(format_console_args(&filtered), "before after");
}
