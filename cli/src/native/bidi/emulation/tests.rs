use super::*;
use std::sync::Arc;

use crate::native::bidi::network::{self, spawn_dispatcher, subscribe_dispatcher, NetContext};
use crate::native::bidi::session::tests::{
    fake_session, fake_session_with, fake_session_with_replies, Calls, FakeReply, Messages,
};
use crate::native::bidi::tabs;
use crate::native::stream::{IdleActivity, StreamServer};
use futures_util::StreamExt;

fn daemon_with(ff: BidiSession) -> DaemonState {
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state
}

async fn message_session() -> (BidiSession, Messages) {
    let messages = Messages::default();
    let seen = messages.clone();
    let (ff, _, _) = fake_session_with_replies(move |request| {
        seen.lock().unwrap().push(request.clone());
        if request["method"] == "browsingContext.create" {
            FakeReply::Result(json!({"context": "ctx-new"}))
        } else if request["method"] == "browsingContext.getTree" {
            FakeReply::Result(json!({"contexts": [{"context": "ctx-active"}]}))
        } else {
            FakeReply::Result(json!({}))
        }
    })
    .await;
    (ff, messages)
}

async fn session_state() -> (DaemonState, Calls) {
    let (ff, _, calls) = fake_session().await;
    (daemon_with(ff), calls)
}

#[test]
fn media_features_builds_and_resets_override_payload() {
    let cases = [
        (
            vec![
                ("prefers-color-scheme", "dark"),
                ("prefers-reduced-motion", "reduce"),
            ],
            json!({
                "prefers-color-scheme": "dark",
                "prefers-reduced-motion": "reduce",
            }),
        ),
        (
            vec![
                ("prefers-color-scheme", "dark"),
                ("prefers-reduced-motion", "no-preference"),
            ],
            json!({ "prefers-color-scheme": "dark" }),
        ),
        (
            vec![
                ("prefers-color-scheme", "no-preference"),
                ("prefers-reduced-motion", "no-preference"),
            ],
            Value::Null,
        ),
    ];
    for (features, expected) in cases {
        let config = media_features(&EmulatedMedia {
            media: None,
            features: features
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        })
        .unwrap();
        assert_eq!(config, expected);
    }
}

#[test]
fn media_command_error_classifies_firefox_and_other_browsers() {
    let firefox_missing = media_command_error(
        "unknown command: emulation.setMediaFeaturesOverride",
        "firefox",
    )
    .unwrap();
    assert!(firefox_missing.contains("Firefox 159"), "{firefox_missing}");

    let firefox_feature = media_command_error(
        "unsupported operation: Overriding the \"prefers-reduced-motion\" media feature is not supported",
        "firefox",
    )
    .unwrap();
    assert!(
        firefox_feature.contains("not supported by this browser")
            && !firefox_feature.contains("Firefox 159"),
        "{firefox_feature}"
    );

    let other_browser = media_command_error(
        "unsupported operation: emulation.setMediaFeaturesOverride",
        "ladybird",
    )
    .unwrap();
    assert!(
        other_browser.contains("not supported by this browser")
            && !other_browser.contains("Firefox"),
        "{other_browser}"
    );

    assert!(media_command_error("boom", "firefox").is_none());
}

#[test]
fn resets_clear_overrides_and_scope_media_to_overridden_contexts() {
    let dark_media = Some(EmulatedMedia {
        media: None,
        features: vec![("prefers-color-scheme".to_string(), "dark".to_string())],
    });
    let settings = Settings {
        user_agent: Some("Agent/1.0".to_string()),
        offline: Some(true),
        media: dark_media.clone(),
        media_overridden_contexts: HashSet::from(["ctx-b".to_string(), "ctx-a".to_string()]),
        ..Settings::default()
    };
    assert_eq!(
        resets(&settings),
        vec![
            (
                (
                    "emulation.setUserAgentOverride",
                    json!({ "userAgent": null })
                ),
                None
            ),
            (
                (
                    "emulation.setNetworkConditions",
                    json!({ "networkConditions": null })
                ),
                None
            ),
            (
                (
                    "emulation.setMediaFeaturesOverride",
                    json!({ "features": null })
                ),
                Some(vec!["ctx-a".to_string(), "ctx-b".to_string()])
            ),
        ]
    );

    let viewport_only = Settings {
        viewport: Some((800, 600, 2.0)),
        ..Settings::default()
    };
    assert_eq!(
        resets(&viewport_only),
        vec![(
            (
                "browsingContext.setViewport",
                json!({ "viewport": null, "devicePixelRatio": null })
            ),
            None
        )]
    );

    let untouched_media = Settings {
        media: dark_media,
        ..Settings::default()
    };
    assert!(resets(&untouched_media).is_empty());
}

#[tokio::test]
async fn window_viewport_resets_name_only_their_recorded_contexts() {
    let (ff, bidi) = message_session().await;
    let mut settings = Settings::default();
    settings
        .window_viewports
        .insert("ctx-window".to_string(), (400, 500, 1.0));
    settings
        .window_viewports
        .insert("ctx-other".to_string(), (300, 200, 2.0));

    reset_window_viewports(&ff.bidi, &settings, Duration::from_secs(1)).await;

    let messages = bidi.lock().unwrap().clone();
    let viewports: Vec<&Value> = messages
        .iter()
        .filter(|m| m["method"] == "browsingContext.setViewport")
        .collect();
    let mut contexts: Vec<&str> = viewports
        .iter()
        .map(|m| m["params"]["context"].as_str().unwrap())
        .collect();
    contexts.sort();
    assert_eq!(contexts, vec!["ctx-other", "ctx-window"]);
    for message in viewports {
        assert!(message["params"]["viewport"].is_null());
        assert!(message["params"]["devicePixelRatio"].is_null());
        assert!(message["params"].get("contexts").is_none());
        assert!(message["params"].get("userContexts").is_none());
    }
    assert!(resets(&settings).is_empty());
}

#[tokio::test]
async fn viewport_routes_to_bidi_and_returns_the_chrome_shape() {
    let (mut state, calls) = session_state().await;
    let (server, _) = StreamServer::start_without_client(
        0,
        "viewport-test".to_string(),
        true,
        Arc::new(IdleActivity::new()),
    )
    .await
    .unwrap();
    let server = Arc::new(server);
    let (mut client, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/", server.port()))
            .await
            .unwrap();
    let initial = client.next().await.unwrap().unwrap().into_text().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&initial).unwrap()["type"],
        "status"
    );
    state.stream_server = Some(Arc::clone(&server));

    let result = set_viewport(
        &json!({"width": 800, "height": 600, "deviceScaleFactor": 2.0}),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(
        result,
        json!({"width": 800, "height": 600, "deviceScaleFactor": 2.0, "mobile": false})
    );
    assert_eq!(
        calls.lock().unwrap().clone(),
        vec!["browsingContext.setViewport"]
    );
    assert_eq!(
        state
            .bidi
            .as_ref()
            .unwrap()
            .emulation
            .settings
            .read()
            .unwrap()
            .viewport,
        Some((800, 600, 2.0))
    );
    let status = tokio::time::timeout(Duration::from_secs(1), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["viewportWidth"], 800);
    assert_eq!(status["viewportHeight"], 600);
    server.shutdown().await;
}

#[tokio::test]
async fn firefox_window_viewport_survives_late_context_events_and_tab_switches() {
    let messages = Messages::default();
    let seen = messages.clone();
    let (ff, tx, _) = fake_session_with(move |request| {
        seen.lock().unwrap().push(request.clone());
        match request["method"].as_str() {
            Some("browser.createUserContext") => json!({"userContext": "jar-window"}),
            Some("browsingContext.create") => json!({"context": "ctx-window"}),
            Some("browsingContext.getTree") => json!({"contexts": [
                {"context": "ctx-active", "userContext": "default"},
                {"context": "ctx-window", "userContext": "jar-window"},
            ]}),
            _ => json!({}),
        }
    })
    .await;
    let _dispatcher = spawn_dispatcher(
        ff.bidi.clone(),
        ff.net.clone(),
        subscribe_dispatcher(&ff.bidi),
        ff.emulation.clone(),
        ff.permissions.clone(),
    );
    let mut state = daemon_with(ff);
    set_viewport(&json!({"width": 800, "height": 600}), &mut state)
        .await
        .unwrap();
    tabs::window_new(
        &json!({"viewport": {"width": 1000, "height": 700}}),
        &mut state,
    )
    .await
    .unwrap();
    let widths = || {
        messages
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message["method"] == "browsingContext.setViewport")
            .map(|message| {
                (
                    message["params"]["context"].as_str().unwrap().to_owned(),
                    message["params"]["viewport"]["width"].as_i64().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = widths().len();
    tx.send(
        json!({"type":"event", "method":"browsingContext.contextCreated",
            "params":{"context":"ctx-window", "parent":null, "userContext":"jar-window"}}),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while widths().len() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for tab in ["t1", "t2"] {
        tabs::tab_switch(&json!({"tabId": tab}), &mut state)
            .await
            .unwrap();
    }
    assert_eq!(
        &widths()[before..],
        &[
            ("ctx-window".into(), 1000),
            ("ctx-active".into(), 800),
            ("ctx-window".into(), 1000)
        ],
    );
    assert_eq!(state.session_setup.viewport.unwrap().width, 800);

    set_viewport(&json!({"width": 900, "height": 600}), &mut state)
        .await
        .unwrap();
    assert!(state
        .bidi
        .as_ref()
        .unwrap()
        .emulation
        .settings
        .read()
        .unwrap()
        .window_viewports
        .is_empty());
    assert_eq!(state.session_setup.viewport.unwrap().width, 900);
}

#[tokio::test]
async fn mobile_emulation_is_rejected_without_commands_or_state_changes() {
    let (mut state, calls) = session_state().await;
    let expected_viewport = Some(ViewportSetup {
        width: 800,
        height: 600,
        device_scale_factor: 1.5,
        mobile: false,
    });
    state.session_setup.viewport = expected_viewport;
    {
        let mut settings = state
            .bidi
            .as_ref()
            .unwrap()
            .emulation
            .settings
            .write()
            .unwrap();
        settings.viewport = Some((800, 600, 1.5));
        settings.user_agent = Some("Desktop Agent".to_string());
    }

    let error = set_viewport(
        &json!({"width": 375, "height": 812, "deviceScaleFactor": 3.0, "mobile": true}),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(error.contains("mobile viewport emulation"));

    let error =
        super::super::actions::execute("device", &json!({"device": "iPhone 15"}), &mut state)
            .await
            .unwrap_err();
    assert!(error.contains("set device"));
    assert!(error.contains("set viewport"));
    assert!(error.contains("--user-agent") && error.contains("AGENT_BROWSER_USER_AGENT"));

    assert_eq!(state.session_setup.viewport, expected_viewport);
    let settings = state
        .bidi
        .as_ref()
        .unwrap()
        .emulation
        .settings
        .read()
        .unwrap();
    assert_eq!(settings.viewport, Some((800, 600, 1.5)));
    assert_eq!(settings.user_agent.as_deref(), Some("Desktop Agent"));
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn timezone_locale_and_offline_are_scoped_to_the_cookie_jar_of_the_active_tab() {
    let (ff, bidi) = message_session().await;
    let mut state = daemon_with(ff);

    set_timezone(&json!({"timezoneId": "Asia/Tokyo"}), &mut state)
        .await
        .unwrap();
    set_locale(&json!({"locale": "fr-FR"}), &mut state)
        .await
        .unwrap();
    set_offline(&json!({"offline": true}), &mut state)
        .await
        .unwrap();

    let messages = bidi.lock().unwrap().clone();
    let find = |method: &str| {
        messages
            .iter()
            .find(|m| m["method"] == method)
            .unwrap_or_else(|| panic!("no {method} message"))
    };
    assert_eq!(
        find("emulation.setTimezoneOverride")["params"]["timezone"],
        "Asia/Tokyo"
    );
    assert_eq!(
        find("emulation.setTimezoneOverride")["params"]["userContexts"],
        json!(["default"])
    );
    assert_eq!(
        find("emulation.setLocaleOverride")["params"]["locale"],
        "fr-FR"
    );
    assert_eq!(
        find("emulation.setNetworkConditions")["params"]["networkConditions"]["type"],
        "offline"
    );

    set_offline(&json!({"offline": false}), &mut state)
        .await
        .unwrap();
    let updated = bidi.lock().unwrap().clone();
    let last = updated
        .iter()
        .rev()
        .find(|m| m["method"] == "emulation.setNetworkConditions")
        .unwrap();
    assert!(last["params"]["networkConditions"].is_null());
}

#[tokio::test]
async fn set_media_enforces_scope_and_rejects_print() {
    let (ff, bidi) = message_session().await;
    let mut state = daemon_with(ff);

    let error = set_media(&json!({"media": "print"}), &mut state)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Print media emulation is not supported over WebDriver BiDi"
    );
    assert!(bidi.lock().unwrap().is_empty());

    let result = set_media(
        &json!({
            "colorScheme": "dark",
            "reducedMotion": "reduce"
        }),
        &mut state,
    )
    .await
    .unwrap();
    assert_eq!(result, json!({"set": true}));
    assert_eq!(
        state
            .bidi
            .as_ref()
            .unwrap()
            .emulation
            .settings
            .read()
            .unwrap()
            .media
            .as_ref()
            .unwrap()
            .features,
        vec![
            ("prefers-color-scheme".to_string(), "dark".to_string()),
            ("prefers-reduced-motion".to_string(), "reduce".to_string()),
        ]
    );

    state
        .bidi
        .as_ref()
        .unwrap()
        .emulation
        .settings
        .write()
        .unwrap()
        .tab_scoped = true;
    set_media(
        &json!({
            "colorScheme": "no-preference",
            "reducedMotion": "no-preference"
        }),
        &mut state,
    )
    .await
    .unwrap();

    let messages = bidi.lock().unwrap().clone();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["method"], "emulation.setMediaFeaturesOverride");
    assert_eq!(messages[0]["params"]["userContexts"], json!(["default"]));
    assert_eq!(
        messages[0]["params"]["features"],
        json!({
            "prefers-color-scheme": "dark",
            "prefers-reduced-motion": "reduce"
        })
    );
    assert_eq!(messages[1]["method"], "emulation.setMediaFeaturesOverride");
    assert_eq!(messages[1]["params"]["contexts"], json!(["ctx-active"]));
    assert!(messages[1]["params"]["features"].is_null());
}

#[tokio::test]
async fn firefox_runtime_setup_replays_controls_on_a_fresh_session() {
    let (ff, _, _) = fake_session().await;
    let mut state = daemon_with(ff);
    set_viewport(
        &json!({"width": 800, "height": 600, "deviceScaleFactor": 1.5}),
        &mut state,
    )
    .await
    .unwrap();
    set_user_agent(&json!({"userAgent": "Runtime agent"}), &mut state)
        .await
        .unwrap();
    set_locale(&json!({"locale": "fr-FR"}), &mut state)
        .await
        .unwrap();
    set_timezone(&json!({"timezoneId": "Asia/Tokyo"}), &mut state)
        .await
        .unwrap();
    set_geolocation(
        &json!({"latitude": 12.0, "longitude": 34.0, "accuracy": 2.0}),
        &mut state,
    )
    .await
    .unwrap();
    set_offline(&json!({"offline": true}), &mut state)
        .await
        .unwrap();
    set_media(
        &json!({"colorScheme": "dark", "reducedMotion": "reduce"}),
        &mut state,
    )
    .await
    .unwrap();
    network::headers(&json!({"headers": {"x-example": "sample"}}), &mut state)
        .await
        .unwrap();
    let replay_net = |state: &DaemonState| {
        NetContext::from_state(
            state,
            state
                .session_setup
                .extra_headers
                .clone()
                .unwrap_or_default(),
        )
    };
    let header_net = replay_net(&state);
    assert!(header_net.needs_request_intercept().await);
    assert_eq!(
        header_net.headers.read().await.get("x-example").unwrap(),
        "sample"
    );

    network::credentials(
        &json!({"username": "user", "password": "secret"}),
        &mut state,
    )
    .await
    .unwrap();
    let credential_net = replay_net(&state);
    assert_eq!(
        *credential_net.headers.read().await,
        HashMap::from([("Authorization".into(), "Basic dXNlcjpzZWNyZXQ=".into())])
    );
    network::headers(&json!({"headers": {}}), &mut state)
        .await
        .unwrap();
    assert!(!replay_net(&state).needs_request_intercept().await);

    let (mut next, bidi) = message_session().await;
    next.emulation = Arc::new(Emulation::new((&state.session_setup).into()));
    apply_to_context(&next, "ctx-active").await.unwrap();
    let bidi = bidi.lock().unwrap();
    for (method, key, value) in [
        (
            "browsingContext.setViewport",
            "devicePixelRatio",
            json!(1.5),
        ),
        (
            "emulation.setUserAgentOverride",
            "userAgent",
            json!("Runtime agent"),
        ),
        ("emulation.setLocaleOverride", "locale", json!("fr-FR")),
        (
            "emulation.setTimezoneOverride",
            "timezone",
            json!("Asia/Tokyo"),
        ),
        (
            "emulation.setGeolocationOverride",
            "coordinates",
            json!({"latitude": 12.0, "longitude": 34.0, "accuracy": 2.0}),
        ),
        (
            "emulation.setNetworkConditions",
            "networkConditions",
            json!({"type": "offline"}),
        ),
        (
            "emulation.setMediaFeaturesOverride",
            "features",
            json!({
                "prefers-color-scheme": "dark",
                "prefers-reduced-motion": "reduce"
            }),
        ),
    ] {
        assert!(
            bidi.iter()
                .any(|request| request["method"] == method && request["params"][key] == value),
            "{method}: {bidi:?}"
        );
    }
    assert!(bidi.iter().any(|request| {
        request["method"] == "emulation.setMediaFeaturesOverride"
            && request["params"]["userContexts"] == json!(["default"])
    }));
}

#[tokio::test]
async fn a_new_tab_replays_the_session_emulation() {
    let (ff, bidi) = message_session().await;
    let mut state = daemon_with(ff);

    set_timezone(&json!({"timezoneId": "Asia/Tokyo"}), &mut state)
        .await
        .unwrap();
    set_media(
        &json!({"colorScheme": "dark", "reducedMotion": "reduce"}),
        &mut state,
    )
    .await
    .unwrap();
    tabs::tab_new(&json!({}), &mut state).await.unwrap();

    let messages = bidi.lock().unwrap().clone();
    let timezones: Vec<&Value> = messages
        .iter()
        .filter(|m| m["method"] == "emulation.setTimezoneOverride")
        .collect();
    assert_eq!(timezones.len(), 2);
    assert_eq!(timezones[0]["params"]["userContexts"], json!(["default"]));
    assert_eq!(timezones[1]["params"]["userContexts"], json!(["default"]));
    let media: Vec<&Value> = messages
        .iter()
        .filter(|m| m["method"] == "emulation.setMediaFeaturesOverride")
        .collect();
    assert_eq!(media.len(), 2);
    assert_eq!(media[0]["params"]["userContexts"], json!(["default"]));
    assert_eq!(media[1]["params"]["userContexts"], json!(["default"]));
    assert_eq!(
        media[1]["params"]["features"],
        json!({
            "prefers-color-scheme": "dark",
            "prefers-reduced-motion": "reduce"
        })
    );
}
