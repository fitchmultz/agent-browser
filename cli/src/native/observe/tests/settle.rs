use super::*;

#[tokio::test]
async fn settle_returns_at_once_without_counted_requests() {
    tokio::time::pause();
    let settle = settle_script(
        vec![
            request_started("GET", "Image", "https://app.example/logo.png", "1"),
            response_received("1", 200),
            loading_finished("1"),
            request_started("GET", "Stylesheet", "https://app.example/app.css", "2"),
            loading_finished("2"),
        ],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(settle.waited_ms, 0);
    assert!(settle.settled);
    assert_eq!(settle.requests, 0);
    assert!(settle.pending.is_empty());

    let silent = settle_script(Vec::new(), Vec::new(), &sessions(&["top"]), None).await;
    assert_eq!(silent.waited_ms, 0);
    assert!(silent.settled);
}

#[tokio::test]
async fn settle_waits_out_slow_and_chained_requests() {
    tokio::time::pause();
    let slow = settle_script(
        vec![request_started(
            "POST",
            "Fetch",
            "https://app.example/api/comment",
            "1",
        )],
        vec![(Duration::from_millis(300), loading_finished("1"))],
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(slow.requests, 1);
    assert!(slow.settled);
    assert!(slow.pending.is_empty());
    assert!((375..=425).contains(&slow.waited_ms), "{}", slow.waited_ms);

    let chained = settle_script(
        vec![request_started(
            "GET",
            "XHR",
            "https://app.example/api/a",
            "a",
        )],
        vec![
            (Duration::from_millis(100), loading_finished("a")),
            (
                Duration::from_millis(50),
                request_started("GET", "XHR", "https://app.example/api/b", "b"),
            ),
            (Duration::from_millis(100), loading_finished("b")),
        ],
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(chained.requests, 2);
    assert!(chained.settled);
    assert!(
        (325..=375).contains(&chained.waited_ms),
        "{}",
        chained.waited_ms
    );
}

#[tokio::test]
async fn settle_reports_hanging_request_at_cap() {
    tokio::time::pause();
    let settle = settle_script(
        vec![request_started(
            "GET",
            "Fetch",
            "https://app.example/api/slow",
            "1",
        )],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert!(!settle.settled);
    assert_eq!(settle.waited_ms, 1500);
    assert_eq!(
        settle.pending,
        vec![json!({ "method": "GET", "url": "/api/slow" })]
    );
}

#[tokio::test]
async fn settle_ignores_requests_started_before_tap() {
    tokio::time::pause();
    let settle = settle_script(
        vec![
            response_received("long-poll", 200),
            response_received("long-poll", 500),
            loading_failed("long-poll", "net::ERR_FAILED", false),
            loading_finished("long-poll"),
        ],
        Vec::new(),
        &sessions(&["top"]),
        None,
    )
    .await;
    assert_eq!(settle.requests, 0);
    assert!(settle.failed.is_empty());
    assert!(settle.pending.is_empty());
    assert_eq!(settle.waited_ms, 0);
}

#[tokio::test]
async fn session_filtering_fails_closed_and_skips_background_frames() {
    tokio::time::pause();

    let mut state = DaemonState::new();
    state
        .iframe_sessions
        .insert("frame-bg".to_string(), "session-bg".to_string());
    state
        .active_iframe_sessions
        .insert("session-active".to_string());
    assert_eq!(
        state.active_observation_sessions(),
        sessions(&["session-active"])
    );

    let empty = HashSet::new();
    assert!(!session_allowed(Some("tab-1"), &empty));
    assert!(!session_allowed(None, &empty));
    assert!(!session_allowed(Some(""), &empty));

    let top_only = sessions(&["top"]);
    assert!(session_allowed(Some("top"), &top_only));
    assert!(!session_allowed(None, &top_only));
    assert!(!session_allowed(Some("background-tab"), &top_only));

    // A direct page connection names its target with the empty id.
    let direct = sessions(&[""]);
    assert!(session_allowed(None, &direct));

    let settle = settle_script(
        vec![
            in_session(
                request_started("GET", "Fetch", "https://app.example/api/x", "1"),
                "tab-1",
            ),
            net_event(
                "Runtime.exceptionThrown",
                json!({ "exceptionDetails": { "text": "boom" } }),
            ),
        ],
        Vec::new(),
        &empty,
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(settle.requests, 0);
    assert!(settle.page_errors.is_empty());
    assert!(!settle.dialog);
}

#[tokio::test]
async fn settle_ignores_background_and_unattributed_events() {
    tokio::time::pause();
    let ignored = settle_script(
        vec![
            in_session(
                request_started("GET", "Fetch", "https://app.example/api/bg", "bg"),
                "background-tab",
            ),
            in_session(exception_thrown("Error: background"), "background-tab"),
            in_session(dialog_opening(), "background-tab"),
            net_event(
                "Network.requestWillBeSent",
                json!({
                    "requestId": "1",
                    "type": "Fetch",
                    "request": { "method": "GET", "url": "https://app.example/api/x" },
                }),
            ),
            net_event(
                "Runtime.exceptionThrown",
                json!({ "exceptionDetails": { "text": "boom" } }),
            ),
            net_event(
                "Page.javascriptDialogOpening",
                json!({ "message": "hi", "type": "alert" }),
            ),
        ],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(ignored.requests, 0);
    assert!(ignored.page_errors.is_empty());
    assert!(!ignored.dialog);

    let accepted = settle_script(
        vec![
            request_started("GET", "Fetch", "https://app.example/api/x", "1"),
            loading_finished("1"),
        ],
        Vec::new(),
        &sessions(&["top"]),
        None,
    )
    .await;
    assert_eq!(accepted.requests, 1);
    assert!(accepted.settled);
}

#[tokio::test]
async fn settle_tracks_same_request_id_across_sessions() {
    tokio::time::pause();
    let settle = settle_script(
        vec![
            in_session(
                request_started("GET", "XHR", "https://app.example/api/top", "7"),
                "top",
            ),
            in_session(
                request_started("GET", "XHR", "https://frame.example/api/frame", "7"),
                "frame-a",
            ),
        ],
        Vec::new(),
        &sessions(&["top", "frame-a"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(settle.requests, 2);
    assert_eq!(settle.pending.len(), 2, "{:?}", settle.pending);
}

#[tokio::test]
async fn settle_reports_server_errors_and_ignores_benign_failures() {
    tokio::time::pause();
    let statuses = settle_script(
        vec![
            request_started("GET", "Fetch", "https://app.example/api/fail", "f"),
            response_received("f", 500),
            loading_finished("f"),
            request_started("POST", "XHR", "https://app.example/api/edit", "u"),
            response_received("u", 422),
            loading_finished("u"),
            request_started("GET", "Fetch", "https://app.example/api/cached", "c"),
            response_received("c", 304),
            loading_finished("c"),
            request_started("GET", "Fetch", "https://app.example/api/zero", "z"),
            response_received("z", 0),
            loading_finished("z"),
            request_started("GET", "Fetch", "https://app.example/api/odd", "o"),
            response_received("o", 399),
            loading_finished("o"),
        ],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(statuses.failed.len(), 2, "{:?}", statuses.failed);
    assert_eq!(statuses.failed[0]["status"], 500);
    assert_eq!(statuses.failed[0]["url"], "/api/fail");
    assert_eq!(statuses.failed[1]["status"], 422);
    assert_eq!(statuses.failed[1]["method"], "POST");

    let transport = settle_script(
        vec![
            request_started("GET", "XHR", "https://app.example/api/a", "a"),
            loading_failed("a", "net::ERR_FAILED", true),
            request_started("GET", "XHR", "https://app.example/api/b", "b"),
            loading_failed("b", "net::ERR_ABORTED", false),
            request_started("GET", "XHR", "https://app.example/api/c", "c"),
            loading_failed("c", "net::ERR_CONNECTION_REFUSED", false),
        ],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(transport.failed.len(), 1, "{:?}", transport.failed);
    assert_eq!(transport.failed[0]["error"], "net::ERR_CONNECTION_REFUSED");
    assert_eq!(transport.failed[0]["url"], "/api/c");
    assert!(transport.pending.is_empty());
    assert!(transport.settled);
}

#[tokio::test]
async fn settle_follows_redirect_reusing_request_id() {
    tokio::time::pause();
    let redirect = top(net_event(
        "Network.requestWillBeSent",
        json!({
            "requestId": "r",
            "type": "Document",
            "redirectResponse": { "status": 302 },
            "request": { "method": "GET", "url": "https://app.example/next" },
        }),
    ));
    let settle = settle_script(
        vec![request_started(
            "GET",
            "Document",
            "https://app.example/start",
            "r",
        )],
        vec![
            (Duration::from_millis(10), redirect),
            (Duration::from_millis(200), response_received("r", 500)),
            (Duration::from_millis(50), loading_finished("r")),
        ],
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(settle.requests, 1);
    assert!(settle.settled);
    assert_eq!(settle.failed.len(), 1);
    assert_eq!(settle.failed[0]["url"], "/next");
    assert!(
        (335..=385).contains(&settle.waited_ms),
        "{}",
        settle.waited_ms
    );
}

#[tokio::test]
async fn settle_caps_pending_failed_and_page_errors() {
    tokio::time::pause();
    let queued = (0..7)
        .map(|index| {
            request_started(
                "GET",
                "XHR",
                &format!("https://app.example/api/{index}"),
                &format!("r{index}"),
            )
        })
        .collect();
    let pending = settle_script(
        queued,
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(pending.pending.len(), MAX_SETTLE_PENDING);
    assert_eq!(pending.pending_more, 2);
    assert!(!pending.settled);

    let failing: Vec<CdpEvent> = (0..7)
        .flat_map(|index| {
            [
                request_started(
                    "GET",
                    "Fetch",
                    &format!("https://app.example/api/{index}"),
                    &format!("f{index}"),
                ),
                response_received(&format!("f{index}"), 500),
                loading_finished(&format!("f{index}")),
            ]
        })
        .collect();
    let failed = settle_script(
        failing,
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert_eq!(failed.failed.len(), MAX_SETTLE_FAILED);
    assert_eq!(failed.failed_more, 2);
    assert!(failed.settled);

    let long = format!("Error: {}\n    at handler (app.js:1:1)", "x".repeat(500));
    let errors = settle_script(
        vec![
            exception_thrown(&long),
            exception_thrown("Error: second\n    at other (app.js:2:2)"),
            exception_thrown("Uncaught\n    at third (app.js:3:3)"),
            exception_thrown("Error: fourth"),
        ],
        Vec::new(),
        &sessions(&["top"]),
        None,
    )
    .await;
    assert_eq!(errors.page_errors.len(), MAX_SETTLE_PAGE_ERRORS);
    assert_eq!(errors.page_errors[0].chars().count(), MAX_PAGE_ERROR_CHARS);
    assert!(errors.page_errors[0].starts_with("Error: xxx"));
    assert_eq!(errors.page_errors[1], "Error: second");
    assert_eq!(errors.page_errors[2], "Uncaught");
    assert_eq!(errors.waited_ms, 0);
}

#[tokio::test]
async fn settle_bounds_methods_and_failure_text() {
    tokio::time::pause();
    let settle = settle_script(
        vec![
            request_started(&"X".repeat(40), "Fetch", "https://app.example/api/a", "1"),
            loading_failed("1", &format!("failed {}", "y".repeat(500)), false),
        ],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    let failed = &settle.failed[0];
    assert_eq!(failed["method"], "X".repeat(MAX_SETTLE_METHOD_CHARS));
    assert_eq!(
        failed["error"].as_str().unwrap().chars().count(),
        MAX_SETTLE_ERROR_CHARS
    );
}

#[tokio::test]
async fn observation_carries_settle_report_even_on_snapshot_error() {
    tokio::time::pause();
    let resp = attach_with_tap(vec![
        request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
        loading_finished("1"),
    ])
    .await;
    let network = &resp["data"]["observation"]["network"];
    assert_eq!(network["requests"], 1, "{resp}");
    assert_eq!(network["settled"], true, "{resp}");
    assert!(network["pending"].as_array().unwrap().is_empty());
    assert!(resp["data"]["observation"]["error"].is_string(), "{resp}");
}

#[tokio::test]
async fn dialog_during_settle_stops_waiting_and_skips_snapshot() {
    tokio::time::pause();
    let settle = settle_script(
        vec![request_started(
            "GET",
            "Fetch",
            "https://app.example/api/a",
            "1",
        )],
        vec![(Duration::from_millis(50), dialog_opening())],
        &sessions(&["top"]),
        Some("https://app.example/"),
    )
    .await;
    assert!(settle.dialog);
    assert_eq!(settle.waited_ms, 0);

    let confirm = attach_with_tap(vec![dialog_opening()]).await;
    assert_eq!(
        confirm["data"]["observation"],
        json!({ "skipped": "dialog" })
    );

    let mut manual_dialog = DaemonState::new();
    manual_dialog.auto_dialog = false;
    let alert = attach_with_tap_state(&mut manual_dialog, vec![dialog_opening_kind("alert")]).await;
    assert_eq!(alert["data"]["observation"], json!({ "skipped": "dialog" }));
}

#[tokio::test]
async fn auto_dismissed_dialogs_during_settle_still_snapshot() {
    tokio::time::pause();
    for kind in ["alert", "beforeunload"] {
        let mut state = DaemonState::new();
        state.active_iframe_sessions.insert("top".to_string());
        assert!(state.auto_dialog);
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        for event in [
            request_started("GET", "Fetch", "https://app.example/api/ping", "1"),
            loading_finished("1"),
            dialog_opening_kind(kind),
        ] {
            tx.try_send(event).expect("queued event");
        }
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            Some(ObserveNetworkTap {
                rx,
                dropped: Arc::new(AtomicBool::new(false)),
            }),
            OBSERVE_TIMEOUT,
            |_cmd, _state| Box::pin(async { Ok(json!({ "tree": "- button \"ok\"" })) }),
        )
        .await;
        drop(tx);
        assert!(
            resp["data"]["observation"].get("skipped").is_none(),
            "{kind} should not skip with auto_dialog on: {resp}"
        );
        assert_eq!(
            resp["data"]["observation"]["network"]["settled"],
            json!(true),
            "{kind} should still finish settling: {resp}"
        );
        assert_eq!(
            resp["data"]["observation"]["tree"],
            json!("- button \"ok\""),
            "{kind} should keep its snapshot: {resp}"
        );
    }
}

#[tokio::test]
async fn settle_reports_saturated_drain_as_unsettled() {
    tokio::time::pause();
    // Images are never counted, so only the drain bound can stop this one.
    let queued: Vec<CdpEvent> = (0..(MAX_DRAIN_EVENTS + 8))
        .map(|index| {
            request_started(
                "GET",
                "Image",
                &format!("https://app.example/{index}.png"),
                &format!("i{index}"),
            )
        })
        .collect();
    let settle = settle_script_events(
        queued,
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
        settle_rules(true, true),
        MAX_DRAIN_EVENTS + 16,
    )
    .await;
    assert!(!settle.settled);
    assert_eq!(settle.requests, 0);
    assert_eq!(settle.waited_ms, 0);
}

#[tokio::test]
async fn settle_bounds_tracked_requests_and_still_waits_for_tracked_set() {
    tokio::time::pause();
    let hanging_total = MAX_TRACKED_REQUESTS + 40;
    let hanging_events: Vec<CdpEvent> = (0..hanging_total)
        .map(|index| {
            request_started(
                "GET",
                "XHR",
                &format!("https://app.example/api/{index}"),
                &format!("r{index}"),
            )
        })
        .collect();
    let hanging = settle_script_events(
        hanging_events,
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/"),
        settle_rules(true, true),
        hanging_total + 1,
    )
    .await;
    assert_eq!(hanging.requests, hanging_total);
    assert_eq!(hanging.pending.len(), MAX_SETTLE_PENDING);
    assert_eq!(
        hanging.pending_more,
        hanging_total - MAX_SETTLE_PENDING,
        "the reply must count what it could not store"
    );
    assert!(!hanging.settled);

    // Every request arrives before any finish, so the tracked set fills before
    // the drain ends. The reply must still wait them out, not return at once.
    let finishing_total = MAX_TRACKED_REQUESTS + 1;
    let queued: Vec<CdpEvent> = (0..finishing_total)
        .map(|index| {
            request_started(
                "GET",
                "XHR",
                &format!("https://app.example/api/{index}"),
                &format!("r{index}"),
            )
        })
        .collect();
    let timed: Vec<(Duration, CdpEvent)> = (0..finishing_total)
        .map(|index| {
            (
                Duration::from_millis(1),
                loading_finished(&format!("r{index}")),
            )
        })
        .collect();
    let finishing = settle_script_events(
        queued,
        timed,
        &sessions(&["top"]),
        Some("https://app.example/"),
        settle_rules(true, true),
        finishing_total * 2 + 1,
    )
    .await;
    assert_eq!(finishing.requests, finishing_total);
    assert!(
        finishing.waited_ms > 0,
        "a capped drain must still settle what it tracks"
    );
    assert!(finishing.pending.is_empty(), "{:?}", finishing.pending);
    assert_eq!(
        finishing.pending_more, 1,
        "the reply must count the request it could not store"
    );
    assert!(!finishing.settled);
}

#[tokio::test]
async fn settle_reports_disconnected_tap_as_unsettled() {
    tokio::time::pause();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.try_send(request_started(
        "GET",
        "Fetch",
        "https://app.example/api/a",
        "1",
    ))
    .unwrap();
    drop(tx);
    let mut tap = ObserveNetworkTap {
        rx,
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let settle = settle_network_events(
        &mut tap,
        &sessions(&["top"]),
        Some("https://app.example/"),
        settle_rules(true, true),
    )
    .await;
    assert!(!settle.settled);
    assert_eq!(settle.pending.len(), 1);
}

#[tokio::test]
async fn settle_with_prior_loss_still_reports_delivered_failure() {
    tokio::time::pause();
    // The client already recorded a dropped event before settle started, while
    // a 500 for a delivered request is still buffered and the channel stays open.
    let dropped = Arc::new(AtomicBool::new(true));
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    for event in [
        request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
        response_received("1", 500),
        loading_finished("1"),
    ] {
        tx.try_send(event).expect("tap event");
    }
    let mut tap = ObserveNetworkTap { rx, dropped };
    let settle = settle_network_events(
        &mut tap,
        &sessions(&["top"]),
        Some("https://app.example/"),
        settle_rules(true, true),
    )
    .await;
    drop(tx);
    assert_eq!(settle.requests, 1);
    assert_eq!(settle.failed.len(), 1, "{:?}", settle.failed);
    assert_eq!(settle.failed[0]["status"], 500);
    assert_eq!(settle.failed[0]["url"], "/api/comment");
    assert!(settle.pending.is_empty(), "{:?}", settle.pending);
    assert!(!settle.settled);
}

#[tokio::test]
async fn settle_with_mid_wait_loss_still_records_later_failure() {
    tokio::time::pause();
    let dropped = Arc::new(AtomicBool::new(false));
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.try_send(request_started(
        "POST",
        "Fetch",
        "https://app.example/api/comment",
        "1",
    ))
    .expect("tap event");
    // The client reports a drop while the settle step is waiting, then the
    // request answers 500. The wait must not end at the drop.
    let sender = tokio::spawn({
        let tx = tx.clone();
        let dropped = dropped.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            dropped.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_millis(20)).await;
            if tx.send(response_received("1", 500)).await.is_err() {
                return;
            }
            let _ = tx.send(loading_finished("1")).await;
        }
    });
    let mut tap = ObserveNetworkTap { rx, dropped };
    let settle = settle_network_events(
        &mut tap,
        &sessions(&["top"]),
        Some("https://app.example/"),
        settle_rules(true, true),
    )
    .await;
    sender.abort();
    drop(tx);
    assert_eq!(settle.requests, 1);
    assert_eq!(settle.failed.len(), 1, "{:?}", settle.failed);
    assert_eq!(settle.failed[0]["status"], 500);
    assert_eq!(settle.failed[0]["url"], "/api/comment");
    assert!(settle.pending.is_empty(), "{:?}", settle.pending);
    assert!(!settle.settled);
}
