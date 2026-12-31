use super::super::*;
use crate::native::bidi::session::tests::{fake_session, fake_session_with};

#[tokio::test]
async fn har_captures_request_body_and_bidi_timestamps() {
    let (ff, _, _) = fake_session_with(|v| {
        if v["params"]["dataType"] == "request" {
            if v["params"]["request"] == "r2" {
                json!({"bytes": {"type": "string", "value": ""}})
            } else {
                json!({"bytes": {"type": "base64", "value": "cGF5bG9hZD1oYXItcHJvYmU="}})
            }
        } else {
            json!({"bytes": {"type": "string", "value": "har-response"}})
        }
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state.har_recording = true;
    state.request_tracking = true;
    state.har_content_mode = HarContentMode::All;
    let request = json!({
        "request": "r1",
        "url": "http://example.com/har-probe",
        "method": "POST",
        "headers": [{
            "name": "Content-Type",
            "value": {"value": "application/x-www-form-urlencoded"}
        }],
        "bodySize": 17,
        "initiatorType": "fetch",
    });
    let response = json!({
        "status": 200,
        "statusText": "OK",
        "protocol": "http/1.1",
        "mimeType": "text/plain",
        "headers": [],
        "bodySize": 13,
    });

    apply_events(
        &mut state,
        vec![
            json!({
                "method": "network.beforeRequestSent",
                "params": {"timestamp": 1_800_000_000_000.25, "request": request},
            }),
            json!({
                "method": "network.responseStarted",
                "params": {"timestamp": 1_800_000_000_400.25, "request": request, "response": response},
            }),
            json!({
                "method": "network.responseCompleted",
                "params": {"timestamp": 1_800_000_000_420.25, "request": request, "response": response},
            }),
        ],
    )
    .await;

    let entry = &state.har_entries[0];
    assert_eq!(entry.post_data.as_deref(), Some("payload=har-probe"));
    assert_eq!(entry.request_body_size, 17);
    assert!((entry.wall_time - 1_800_000_000.000_25).abs() < 0.00001);
    assert!((entry.response_started_timestamp.unwrap() - 1_800_000_000.400_25).abs() < 0.00001);
    assert!((entry.response_completed_timestamp.unwrap() - 1_800_000_000.420_25).abs() < 0.00001);
    assert_eq!(entry.response_body.as_deref(), Some("har-response"));
    assert_eq!(
        state.tracked_requests.entries()[0].post_data.as_deref(),
        Some("payload=har-probe")
    );
    assert_eq!(
        serde_json::to_value(&state.tracked_requests.entries()[0]).unwrap()["postData"],
        json!("payload=har-probe")
    );

    let empty = json!({
        "request": "r2",
        "url": "http://example.com/empty",
        "method": "POST",
        "headers": [],
        "bodySize": 0,
        "initiatorType": "fetch",
    });
    let empty_response = json!({"status": 200, "headers": [], "bodySize": 0});
    apply_events(
        &mut state,
        vec![
            json!({
                "method": "network.beforeRequestSent",
                "params": {"timestamp": 1_800_000_001_000.25, "request": empty},
            }),
            json!({
                "method": "network.responseCompleted",
                "params": {"timestamp": 1_800_000_001_100.25, "request": empty, "response": empty_response},
            }),
        ],
    )
    .await;
    assert_eq!(state.har_entries[1].post_data, None);
}

#[tokio::test]
async fn request_recording_excludes_background_tabs() {
    let (mut ff, _, _) =
        fake_session_with(|_| json!({"bytes": {"type": "string", "value": "body"}})).await;
    ff.contexts = crate::native::bidi::contexts::Contexts::from_tree(
        &json!({"contexts": [{"context": "active", "children": [{"context": "frame"}]}]}),
    )
    .unwrap();
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state.request_tracking = true;
    state.har_recording = true;

    for (id, context) in [("active", "active"), ("frame", "frame"), ("other", "other")] {
        apply_events(
            &mut state,
            vec![json!({
                "method": "network.beforeRequestSent",
                "params": {
                    "context": context,
                    "timestamp": 1000,
                    "request": {"request": id, "url": format!("https://{context}.test/"), "method": "GET", "headers": []},
                },
            })],
        )
        .await;
    }

    assert_eq!(state.tracked_requests.len(), 2);
    assert_eq!(state.tracked_requests.entries()[0].request_id, "active");
    assert_eq!(state.tracked_requests.entries()[1].request_id, "frame");
    assert_eq!(state.har_entries.len(), 2);
    assert_eq!(state.har_entries[0].request_id, "active");
    assert_eq!(state.har_entries[1].request_id, "frame");
}

#[tokio::test]
async fn fetch_errors_mark_tracked_requests_and_har_entries_finished() {
    let mut state = DaemonState::new();
    state.request_tracking = true;
    state.har_recording = true;

    apply_events(
        &mut state,
        vec![
            json!({
                "method": "network.beforeRequestSent",
                "params": {
                    "timestamp": 1_800_000_000_000.0,
                    "request": {
                        "request": "r1",
                        "url": "https://example.test/dead",
                        "method": "GET",
                        "headers": [],
                        "bodySize": 0,
                        "initiatorType": "fetch",
                    },
                },
            }),
            json!({
                "method": "network.fetchError",
                "params": {
                    "timestamp": 1_800_000_000_500.0,
                    "request": {"request": "r1"},
                    "errorText": "NS_ERROR_CONNECTION_REFUSED",
                },
            }),
        ],
    )
    .await;

    let tracked = &state.tracked_requests.entries()[0];
    assert_eq!(
        tracked.error.as_deref(),
        Some("NS_ERROR_CONNECTION_REFUSED")
    );
    assert_eq!(tracked.status, None);

    let entry = &state.har_entries[0];
    assert_eq!(entry.status, Some(0));
    assert_eq!(entry.status_text, "NS_ERROR_CONNECTION_REFUSED");
    assert_eq!(entry.error.as_deref(), Some("NS_ERROR_CONNECTION_REFUSED"));
    assert_eq!(entry.loading_finished_timestamp, Some(1_800_000_000.5));
    assert_eq!(entry.response_started_timestamp, Some(1_800_000_000.0));
    assert_eq!(entry.response_completed_timestamp, Some(1_800_000_000.5));
}

#[tokio::test]
async fn a_fetch_error_does_not_overwrite_a_finished_redirect_hop() {
    let mut state = DaemonState::new();
    state.request_tracking = true;
    state.har_recording = true;
    let request = json!({
        "request": "r1",
        "url": "https://example.test/old",
        "method": "GET",
        "headers": [],
        "bodySize": 0,
        "initiatorType": "fetch",
    });

    apply_events(
        &mut state,
        vec![
            json!({
                "method": "network.beforeRequestSent",
                "params": {"timestamp": 1_800_000_000_000.0, "request": request},
            }),
            json!({
                "method": "network.responseCompleted",
                "params": {
                    "timestamp": 1_800_000_000_100.0,
                    "request": {"request": "r1"},
                    "response": {
                        "status": 302,
                        "statusText": "Found",
                        "mimeType": "text/html",
                        "headers": [{"name": "Location", "value": {"type": "string", "value": "https://example.test/new"}}],
                        "bodySize": 0,
                    },
                },
            }),
        ],
    )
    .await;
    apply_events(
        &mut state,
        vec![json!({
            "method": "network.fetchError",
            "params": {
                "timestamp": 1_800_000_000_200.0,
                "request": {"request": "r1"},
                "errorText": "NS_ERROR_CONNECTION_REFUSED",
            },
        })],
    )
    .await;

    let entry = &state.har_entries[0];
    assert_eq!(entry.status, Some(302));
    assert_eq!(entry.status_text, "Found");
    assert!(entry.error.is_none());
    assert!(state.tracked_requests.entries()[0].error.is_none());

    apply_events(
        &mut state,
        vec![
            json!({
                "method": "network.beforeRequestSent",
                "params": {
                    "timestamp": 1_800_000_000_300.0,
                    "request": {
                        "request": "r2",
                        "url": "https://example.test/stream",
                        "method": "GET",
                        "headers": [],
                        "bodySize": 0,
                        "initiatorType": "fetch",
                    },
                },
            }),
            json!({
                "method": "network.responseStarted",
                "params": {
                    "timestamp": 1_800_000_000_400.0,
                    "request": {"request": "r2"},
                    "response": {
                        "status": 200,
                        "statusText": "OK",
                        "mimeType": "text/plain",
                        "headers": [],
                        "bodySize": 0,
                    },
                },
            }),
            json!({
                "method": "network.fetchError",
                "params": {
                    "timestamp": 1_800_000_000_500.0,
                    "request": {"request": "r2"},
                    "errorText": "NS_ERROR_NET_PARTIAL_TRANSFER",
                },
            }),
        ],
    )
    .await;

    let stream_har = &state.har_entries[1];
    assert_eq!(stream_har.status, Some(200));
    assert_eq!(
        stream_har.error.as_deref(),
        Some("NS_ERROR_NET_PARTIAL_TRANSFER")
    );
    assert_eq!(stream_har.loading_finished_timestamp, Some(1_800_000_000.5));
    let stream_tracked = &state.tracked_requests.entries()[1];
    assert_eq!(stream_tracked.status, Some(200));
    assert_eq!(
        stream_tracked.error.as_deref(),
        Some("NS_ERROR_NET_PARTIAL_TRANSFER")
    );
}

#[tokio::test]
async fn log_entries_exclude_background_tabs() {
    let (mut ff, _, _) = fake_session_with(|_| json!({})).await;
    ff.contexts = crate::native::bidi::contexts::Contexts::from_tree(
        &json!({"contexts": [{"context": "active", "children": [{"context": "frame"}]}]}),
    )
    .unwrap();
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    for (context, text) in [
        (json!("active"), "from-active"),
        (json!("frame"), "from-frame"),
        (json!("other"), "from-other"),
        (Value::Null, "from-worker"),
    ] {
        apply_events(
            &mut state,
            vec![json!({
                "method": "log.entryAdded",
                "params": {
                    "type": "console",
                    "method": "log",
                    "text": text,
                    "args": [],
                    "source": {"context": context},
                },
            })],
        )
        .await;
    }

    let console = state.event_tracker.get_console_json();
    let texts: Vec<&str> = console["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, vec!["from-active", "from-frame", "from-worker"]);
}

#[test]
fn log_entries_fill_console_and_errors() {
    let mut state = DaemonState::new();
    log_entry(
        &mut state,
        &json!({"type": "console", "method": "warn", "text": "careful", "args": [{"type": "string", "value": "careful"}]}),
    );
    log_entry(
        &mut state,
        &json!({"type": "javascript", "text": "Error: boom", "stackTrace": {"callFrames": [{"url": "http://x/", "lineNumber": 3, "columnNumber": 7}]}}),
    );
    let console = state.event_tracker.get_console_json();
    assert_eq!(console["messages"][0]["type"], "warning");
    assert_eq!(console["messages"][0]["args"][0]["value"], "careful");
    let errors = state.event_tracker.get_errors_json();
    assert_eq!(errors["errors"][0]["text"], "Error: boom");
    assert_eq!(errors["errors"][0]["line"], 3);
}

#[tokio::test]
async fn gecko_log_classification_separates_engine_diagnostics_from_page_errors() {
    let (ff, _, _) = fake_session().await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    for (level, text) in [
        (
            "error",
            "Cross-Origin Request Blocked: The Same Origin Policy disallows reading the remote resource at http://x/.",
        ),
        ("error", "Cookie “probe” has been rejected for invalid domain."),
        ("error", "Content-Security-Policy: The page’s settings blocked an inline script"),
        ("error", "downloadable font: rejected by sanitizer (font-family: \"Probe\")"),
        ("warn", "Cookie “probe2” will be rejected soon."),
    ] {
        log_entry(
            &mut state,
            &json!({"type": "javascript", "level": level, "text": text}),
        );
    }
    assert!(state.event_tracker.get_errors_json()["errors"]
        .as_array()
        .unwrap()
        .is_empty());
    let console = state.event_tracker.get_console_json();
    let levels: Vec<&str> = console["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["type"].as_str().unwrap())
        .collect();
    assert_eq!(levels, ["error", "error", "error", "error", "warning"]);

    let ff = state.bidi.take().unwrap();
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    let exceptions = [
        "Error: rejection",
        "uncaught exception: thrown string",
        "SyntaxError: expected expression, got ';'",
        "Abort: boom",
    ];
    for text in exceptions {
        log_entry(
            &mut state,
            &json!({"type": "javascript", "level": "error", "text": text}),
        );
    }
    let errors = state.event_tracker.get_errors_json();
    let texts: Vec<&str> = errors["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, exceptions);
    assert!(state.event_tracker.get_console_json()["messages"]
        .as_array()
        .unwrap()
        .is_empty());

    let mut ff = state.bidi.take().unwrap();
    ff.browser_name = "chrome".to_string();
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    log_entry(
        &mut state,
        &json!({"type": "javascript", "level": "error", "text": "Abort: boom"}),
    );
    assert_eq!(
        state.event_tracker.get_errors_json()["errors"][0]["text"],
        "Abort: boom"
    );
    assert!(state.event_tracker.get_console_json()["messages"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn tracked_requests_and_har_enforce_memory_and_body_budgets() {
    let oversized_body = "p".repeat(chrome::HAR_MAX_BODY_BYTES + 1024);
    let body_reply = oversized_body.clone();
    let (ff, _, _) = fake_session_with(move |v| {
        if v["method"] == "network.getData" {
            json!({"bytes": {"type": "string", "value": body_reply}})
        } else {
            json!({})
        }
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state.request_tracking = true;
    state.har_recording = true;
    state.har_content_mode = HarContentMode::All;

    let huge_url = format!(
        "https://example.test/{}",
        "u".repeat(MAX_REQUEST_URL_BYTES * 2)
    );
    let huge_headers = json!([
        {"name": "X-Huge", "value": {"type": "string", "value": "h".repeat(64 * 1024)}}
    ]);
    apply_events(
        &mut state,
        vec![
            json!({
                "method": "network.beforeRequestSent",
                "params": {
                    "timestamp": 1_800_000_000_000.0,
                    "request": {
                        "request": "r-big",
                        "url": huge_url,
                        "method": "POST",
                        "headers": huge_headers,
                        "bodySize": oversized_body.len() as i64,
                        "initiatorType": "fetch",
                    },
                },
            }),
            json!({
                "method": "network.responseCompleted",
                "params": {
                    "timestamp": 1_800_000_000_500.0,
                    "request": {"request": "r-big"},
                    "response": {
                        "status": 200,
                        "mimeType": "text/plain",
                        "headers": huge_headers,
                        "bodySize": oversized_body.len() as i64,
                    },
                },
            }),
        ],
    )
    .await;

    assert_eq!(state.har_entries.len(), 1);
    assert_eq!(state.har_entries[0].post_data, None);
    assert_eq!(state.har_entries[0].response_body, None);
    assert_eq!(
        state.har_entries[0].request_body_size,
        oversized_body.len() as i64
    );
    assert_eq!(state.har_body_total_bytes, 0);

    let tracked = &state.tracked_requests.entries()[0];
    assert!(tracked.url.contains("...[truncated "));
    assert!(tracked
        .post_data
        .as_deref()
        .unwrap()
        .contains("...[truncated "));
    assert!(
        state.tracked_requests.retained_bytes()
            <= crate::native::network::MAX_TRACKED_REQUEST_BYTES
    );
}

#[tokio::test]
async fn data_collector_tracks_recording_modes_and_responsebody_lifetime() {
    let payloads = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    let recorded = payloads.clone();
    let (ff, _, _) = fake_session_with(move |v| {
        let method = v["method"].as_str().unwrap_or("").to_string();
        if method.contains("DataCollector") {
            recorded
                .lock()
                .unwrap()
                .push((method.clone(), v["params"].clone()));
        }
        if method == "network.addDataCollector" {
            json!({"collector": "c-1"})
        } else {
            json!({})
        }
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    state.request_tracking = true;
    drain(&mut state).await;
    state.har_recording = true;
    drain(&mut state).await;
    state.har_recording = false;
    state.request_tracking = false;
    drain(&mut state).await;

    let waited = responsebody(&json!({"url": "nothing", "timeout": 1}), &mut state).await;
    assert!(waited.is_err());

    let calls = payloads.lock().unwrap();
    assert_eq!(calls.len(), 5, "{calls:?}");
    assert_eq!(calls[0].0, "network.addDataCollector");
    assert_eq!(calls[0].1["dataTypes"], json!(["request", "response"]));
    assert_eq!(
        calls[0].1["maxEncodedDataSize"],
        json!(chrome::HAR_MAX_BODY_BYTES)
    );
    assert_eq!(calls[1].0, "network.removeDataCollector");
    assert_eq!(calls[2].0, "network.addDataCollector");
    assert_eq!(calls[2].1["dataTypes"], json!(["request", "response"]));
    assert_eq!(calls[2].1["maxEncodedDataSize"], json!(10_000_000));
    assert_eq!(calls[3].0, "network.removeDataCollector");
    assert_eq!(calls[4].0, "network.addDataCollector");
    assert_eq!(calls[4].1["maxEncodedDataSize"], json!(10_000_000));
}
