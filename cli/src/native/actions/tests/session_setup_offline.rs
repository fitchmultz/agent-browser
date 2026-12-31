use super::super::*;
use super::support::{isolated_state, setup_test_target, spawn_recording_cdp_server, IsolatedEnv};

type Recorded = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

/// A daemon state over the recording server with one page per session id;
/// the last one is active.
async fn recording_state(
    reject: &'static [&'static str],
    sessions: &[&str],
) -> (DaemonState, Recorded) {
    let (url, seen) = spawn_recording_cdp_server(reject).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut browser = BrowserManager::for_test(client, url);
    for (index, session) in sessions.iter().enumerate() {
        browser.add_page(crate::native::browser::PageInfo {
            tab_id: index as u32 + 1,
            label: None,
            target_id: format!("T-{session}"),
            session_id: session.to_string(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
    }
    let mut state = DaemonState::new();
    state.browser = Some(browser);
    (state, seen)
}

fn sent(seen: &Recorded, method: &str) -> Vec<(String, Value)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|(entry, params)| {
            let (name, session) = entry.split_once('@')?;
            (name == method).then(|| (session.to_string(), params.clone()))
        })
        .collect()
}

fn viewport(width: i32, height: i32, mobile: bool) -> ViewportSetup {
    ViewportSetup {
        width,
        height,
        device_scale_factor: 2.0,
        mobile,
    }
}

const TOUCH: &str = "Emulation.setTouchEmulationEnabled";

const METRICS: &str = "Emulation.setDeviceMetricsOverride";

/// The viewport and touch state in the session setup reaches a new
/// target session, so new tabs and replacement tabs keep it.
#[tokio::test]
async fn session_setup_replays_viewport_and_touch_onto_a_new_session() {
    for (mobile, expect_touch) in [(true, true), (false, false)] {
        let (mut state, seen) = recording_state(&[], &[]).await;
        state.session_setup.viewport = Some(ViewportSetup {
            width: 390,
            height: 844,
            device_scale_factor: 3.0,
            mobile,
        });

        apply_session_setup(&mut state, "S-NEW").await.unwrap();

        let seen = seen.lock().unwrap();
        let metrics = seen
            .iter()
            .find(|(method, _)| method == "Emulation.setDeviceMetricsOverride@S-NEW")
            .map(|(_, params)| params.clone())
            .expect("metrics override replayed");
        assert_eq!(
            metrics,
            json!({ "width": 390, "height": 844, "deviceScaleFactor": 3.0, "mobile": mobile })
        );
        let touch = seen
            .iter()
            .any(|(method, _)| method == "Emulation.setTouchEmulationEnabled@S-NEW");
        assert_eq!(touch, expect_touch);
    }
}

#[tokio::test]
async fn apply_viewport_installs_records_and_enables_touch_for_mobile() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;

    let warning = apply_viewport(&mut state, viewport(390, 844, true), true)
        .await
        .unwrap();

    assert_eq!(warning, None);
    assert_eq!(state.session_setup.viewport, Some(viewport(390, 844, true)));
    assert_eq!(
        sent(&seen, METRICS),
        vec![(
            "S-A".to_string(),
            json!({ "width": 390, "height": 844, "deviceScaleFactor": 2.0, "mobile": true })
        )]
    );
    assert_eq!(
        sent(&seen, TOUCH),
        vec![(
            "S-A".to_string(),
            json!({ "enabled": true, "maxTouchPoints": 5 })
        )]
    );
}

#[tokio::test]
async fn apply_viewport_without_record_leaves_the_session_setup_alone() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;

    apply_viewport(&mut state, viewport(1000, 700, false), false)
        .await
        .unwrap();

    assert_eq!(state.session_setup.viewport, None);
    assert_eq!(sent(&seen, METRICS).len(), 1);
}

#[tokio::test]
async fn a_desktop_viewport_never_sends_touch_to_a_target_that_never_had_it() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;

    apply_viewport(&mut state, viewport(1280, 720, false), true)
        .await
        .unwrap();

    assert!(sent(&seen, TOUCH).is_empty());
}

/// Touch state is per target: a desktop viewport on one tab neither
/// clears touch on another nor is skipped for the tab that has it.
#[tokio::test]
async fn touch_is_cleared_on_the_targets_that_have_it() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    apply_viewport(&mut state, viewport(390, 844, true), true)
        .await
        .unwrap();

    // A second tab gets the mobile setup replayed, then goes desktop.
    state
        .browser
        .as_mut()
        .unwrap()
        .add_page(crate::native::browser::PageInfo {
            tab_id: 2,
            label: None,
            target_id: "T-S-B".to_string(),
            session_id: "S-B".to_string(),
            url: "about:blank".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
    apply_session_setup(&mut state, "S-B").await.unwrap();
    apply_viewport(&mut state, viewport(1280, 720, false), true)
        .await
        .unwrap();

    let disables: Vec<String> = sent(&seen, TOUCH)
        .into_iter()
        .filter(|(_, params)| params["enabled"] == false)
        .map(|(session, _)| session)
        .collect();
    assert_eq!(disables, vec!["S-B".to_string()]);

    set_touch_emulation(&mut state, "S-A", false).await.unwrap();
    let disables: Vec<String> = sent(&seen, TOUCH)
        .into_iter()
        .filter(|(_, params)| params["enabled"] == false)
        .map(|(session, _)| session)
        .collect();
    assert_eq!(disables, vec!["S-B".to_string(), "S-A".to_string()]);
}

#[tokio::test]
async fn an_engine_that_rejects_touch_keeps_the_viewport_and_warns() {
    let (mut state, _seen) = recording_state(&[TOUCH], &["S-A"]).await;

    let warning = apply_viewport(&mut state, viewport(390, 844, true), true)
        .await
        .unwrap();

    assert!(warning.is_some_and(|w| w.contains("Touch emulation")));
    assert_eq!(state.session_setup.viewport, Some(viewport(390, 844, true)));
}

#[tokio::test]
async fn the_viewport_command_records_the_viewport_and_its_mobile_flag() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;

    let data = handle_viewport(
        &json!({ "width": 500, "height": 600, "deviceScaleFactor": 2.0, "mobile": true }),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(data["mobile"], true);
    assert_eq!(state.session_setup.viewport, Some(viewport(500, 600, true)));
    assert_eq!(sent(&seen, TOUCH).len(), 1);

    handle_viewport(&json!({ "width": 900, "height": 600 }), &mut state)
        .await
        .unwrap();
    assert_eq!(
        state.session_setup.viewport,
        Some(ViewportSetup {
            width: 900,
            height: 600,
            device_scale_factor: 1.0,
            mobile: false
        })
    );
    let last = sent(&seen, TOUCH).pop().unwrap();
    assert_eq!(last.1, json!({ "enabled": false }));
}

#[tokio::test]
async fn a_device_preset_records_viewport_user_agent_and_touch() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;

    handle_device(&json!({ "name": "iPhone 14" }), &mut state)
        .await
        .unwrap();

    assert_eq!(
        state.session_setup.viewport,
        Some(ViewportSetup {
            width: 390,
            height: 844,
            device_scale_factor: 3.0,
            mobile: true
        })
    );
    assert!(state
        .session_setup
        .user_agent
        .as_deref()
        .is_some_and(|ua| ua.contains("iPhone")));
    assert_eq!(sent(&seen, TOUCH).len(), 1);
}

#[tokio::test]
async fn a_rejected_device_viewport_leaves_the_session_setup_unchanged() {
    let (mut state, _seen) = recording_state(&[METRICS], &["S-A"]).await;

    assert!(handle_device(&json!({ "name": "iPhone 14" }), &mut state)
        .await
        .is_err());

    assert_eq!(state.session_setup.viewport, None);
    assert_eq!(state.session_setup.user_agent, None);
}

fn setup_with(user_agent: &str, color_scheme: Option<&str>) -> SessionSetup {
    SessionSetup::from_launch_options(&LaunchOptions {
        user_agent: Some(user_agent.to_string()),
        color_scheme: color_scheme.map(str::to_string),
        ..Default::default()
    })
}

#[test]
fn a_relaunch_carries_runtime_settings_and_drops_launch_owned_scripts() {
    let mut previous = setup_with("launch-ua", None);
    previous.user_agent = Some("device-ua".to_string());
    previous.timezone = Some("Asia/Tokyo".to_string());
    previous.offline = Some(true);
    previous.viewport = Some(viewport(390, 844, true));
    previous.register_init_script(
        "runtime()".to_string(),
        "S-OLD".to_string(),
        "1".to_string(),
    );
    previous.register_init_script("launch()".to_string(), "S-OLD".to_string(), "2".to_string());
    previous.init_scripts[1].launch_owned = true;

    let next = previous.carried_into_relaunch(setup_with("launch-ua", None));

    assert_eq!(next.user_agent.as_deref(), Some("device-ua"));
    assert_eq!(next.timezone.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(next.offline, Some(true));
    assert_eq!(next.viewport, Some(viewport(390, 844, true)));
    assert_eq!(next.init_scripts.len(), 1);
    assert_eq!(next.init_scripts[0].source, "runtime()");
    assert!(next.init_scripts[0].session_identifiers.is_empty());
}

#[test]
fn a_relaunch_that_changes_only_the_user_agent_keeps_the_runtime_media() {
    let mut previous = setup_with("old-ua", Some("dark"));
    previous.emulated_media = Some(EmulatedMedia {
        media: None,
        features: vec![("prefers-color-scheme".to_string(), "light".to_string())],
    });

    let next = previous.carried_into_relaunch(setup_with("new-ua", Some("dark")));

    assert_eq!(next.user_agent.as_deref(), Some("new-ua"));
    assert_eq!(
        next.emulated_media.unwrap().features,
        vec![("prefers-color-scheme".to_string(), "light".to_string())]
    );
}

#[test]
fn a_relaunch_that_changes_only_the_color_scheme_keeps_the_runtime_user_agent() {
    let mut previous = setup_with("launch-ua", Some("dark"));
    previous.user_agent = Some("device-ua".to_string());

    let next = previous.carried_into_relaunch(setup_with("launch-ua", Some("light")));

    assert_eq!(next.user_agent.as_deref(), Some("device-ua"));
    assert_eq!(
        next.emulated_media.unwrap().features,
        vec![("prefers-color-scheme".to_string(), "light".to_string())]
    );
}

fn setup_sized(args: &[&str]) -> SessionSetup {
    SessionSetup::from_launch_options(&LaunchOptions {
        args: args.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    })
}

#[test]
fn only_window_sizing_that_changed_in_the_relaunch_drops_the_viewport() {
    let remembered = viewport(800, 600, false);

    // Sizing inherited from an earlier launch, config or env.
    let mut previous = setup_sized(&["--window-size=1400,900"]);
    previous.viewport = Some(remembered);
    let next = previous.carried_into_relaunch(setup_sized(&["--window-size=1400,900"]));
    assert_eq!(next.viewport, Some(remembered));

    // Sizing given to this relaunch.
    let mut previous = setup_sized(&["--window-size=1400,900"]);
    previous.viewport = Some(remembered);
    let next = previous.carried_into_relaunch(setup_sized(&["--start-maximized"]));
    assert_eq!(next.viewport, None);

    let mut previous = setup_sized(&[]);
    previous.viewport = Some(remembered);
    let next = previous.carried_into_relaunch(setup_sized(&["--start-fullscreen"]));
    assert_eq!(next.viewport, None);

    // Sizing removed: the remembered viewport stays.
    let mut previous = setup_sized(&["--window-size=1400,900"]);
    previous.viewport = Some(remembered);
    let next = previous.carried_into_relaunch(setup_sized(&[]));
    assert_eq!(next.viewport, Some(remembered));
}

#[test]
fn launch_sizing_arguments_are_recognized() {
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    assert_eq!(
        window_sizing_args(&args(&["--lang=en", "--window-size=1400,900"])),
        args(&["--window-size=1400,900"])
    );
    assert_eq!(
        window_sizing_args(&args(&["--start-maximized", "--start-fullscreen"])),
        args(&["--start-maximized", "--start-fullscreen"])
    );
    assert!(window_sizing_args(&args(&["--lang=en"])).is_empty());
    assert!(window_sizing_args(&[]).is_empty());
}

fn seeded_state() -> (IsolatedEnv, DaemonState) {
    let (env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.session_setup = setup_with("device-ua", None);
    state.session_setup.viewport = Some(viewport(390, 844, true));
    state.session_setup.timezone = Some("Asia/Tokyo".to_string());
    state.touch_sessions.insert("S-OLD".to_string());
    (env, state)
}

#[tokio::test]
async fn firefox_relaunch_preserves_runtime_setup_unless_launch_defaults_change() {
    let (_env, mut state) = seeded_state();
    let previous = LaunchOptions {
        user_agent: Some("launch agent".into()),
        color_scheme: Some("light".into()),
        ..LaunchOptions::default()
    };
    state.session_setup = SessionSetup::default().for_owned_firefox_launch(&previous);
    state.session_setup.user_agent = Some("runtime agent".into());
    state.session_setup.emulated_media = Some(EmulatedMedia {
        media: Some("print".into()),
        features: vec![],
    });
    state.session_setup.timezone = Some("Asia/Tokyo".into());
    state.session_setup.viewport = Some(viewport(800, 600, false));
    let unchanged = state.session_setup.for_owned_firefox_launch(&previous);
    assert_eq!(unchanged.user_agent.as_deref(), Some("runtime agent"));
    assert_eq!(
        unchanged.emulated_media.unwrap().media.as_deref(),
        Some("print")
    );

    let changed = LaunchOptions {
        user_agent: Some("new launch agent".into()),
        color_scheme: Some("dark".into()),
        executable_path: Some("/nonexistent/agent-browser-firefox".into()),
        ..previous
    };
    let staged = state.session_setup.for_owned_firefox_launch(&changed);
    assert_eq!(staged.user_agent.as_deref(), Some("new launch agent"));
    assert_eq!(
        staged.emulated_media.unwrap().features,
        vec![("prefers-color-scheme".into(), "dark".into())]
    );
    assert_eq!(staged.timezone.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(staged.viewport, Some(viewport(800, 600, false)));

    let before = format!("{:?}", state.session_setup);
    let error = launch_firefox(
        &mut state,
        changed,
        Vec::new(),
        Connection::Local,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("Firefox executable not found"), "{error}");
    assert_eq!(format!("{:?}", state.session_setup), before);
}

#[tokio::test]
async fn a_failed_local_launch_keeps_the_session_setup() {
    let (_env, mut state) = seeded_state();
    let before = format!("{:?}", state.session_setup);

    let cmd = json!({
        "action": "launch",
        "userAgent": "other-ua",
        "executablePath": "/nonexistent/chrome"
    });
    assert!(handle_launch(&cmd, &mut state).await.is_err());

    assert_eq!(format!("{:?}", state.session_setup), before);
    assert!(state.touch_sessions.contains("S-OLD"));
}

#[tokio::test]
async fn a_failed_attach_keeps_the_session_setup() {
    let (_env, mut state) = seeded_state();
    let before = format!("{:?}", state.session_setup);

    let cmd = json!({ "action": "launch", "cdpUrl": "ws://127.0.0.1:1/devtools/browser/x" });
    assert!(handle_launch(&cmd, &mut state).await.is_err());

    assert_eq!(format!("{:?}", state.session_setup), before);
    assert!(state.touch_sessions.contains("S-OLD"));
}

#[test]
fn a_relaunch_step_that_fails_after_launch_restores_the_previous_setup() {
    let rollback = SessionSetup {
        viewport: Some(viewport(800, 600, false)),
        ..SessionSetup::default()
    };
    for (result, restored) in [(Err("failed".to_string()), true), (Ok(()), false)] {
        let mut state = DaemonState::new();
        state.session_setup = SessionSetup::default();

        restore_setup_unless_launched(&mut state, rollback.clone(), &result);

        assert_eq!(state.session_setup.viewport.is_some(), restored);
    }
}

#[tokio::test]
async fn passive_close_without_interactions_skips_the_login_probe() {
    let (_env, _) = isolated_state();
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    enable_passive_flow(&mut state);
    close_session(&mut state, false).await.unwrap();
    assert!(sent(&seen, "Runtime.evaluate").is_empty());
    assert!(!state.flow_passive);
}

#[tokio::test]
async fn close_clears_the_session_setup() {
    let (_env, mut state) = seeded_state();
    let (url, _seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    state.browser = Some(BrowserManager::for_test(client, url));

    close_session(&mut state, false).await.unwrap();

    assert!(state.session_setup.is_empty());
    assert!(state.touch_sessions.is_empty());
}

#[tokio::test]
async fn launch_scripts_are_tracked_as_launch_owned() {
    let (mut state, _seen) = recording_state(&[], &["S-A"]).await;
    state.session_setup.register_init_script(
        "runtime()".to_string(),
        "S-A".to_string(),
        "1".to_string(),
    );

    apply_launch_init_scripts(&mut state, &["react-devtools".to_string()], &[]).await;

    let owned: Vec<bool> = state
        .session_setup
        .init_scripts
        .iter()
        .map(|script| script.launch_owned)
        .collect();
    assert_eq!(owned, vec![false, true]);
    let carried =
        std::mem::take(&mut state.session_setup).carried_into_relaunch(SessionSetup::default());
    assert_eq!(carried.init_scripts.len(), 1);
    assert_eq!(carried.init_scripts[0].source, "runtime()");
}

#[tokio::test]
async fn window_new_replays_the_setup_and_a_given_viewport_stays_with_the_window() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    state.session_setup.user_agent = Some("device-ua".to_string());
    state.session_setup.viewport = Some(viewport(390, 844, true));

    handle_window_new(
        &json!({ "viewport": { "width": 1000, "height": 700 } }),
        &mut state,
    )
    .await
    .unwrap();

    let ua = sent(&seen, "Emulation.setUserAgentOverride");
    assert_eq!(ua.len(), 1);
    assert_eq!(ua[0].0, "S-W");
    let metrics: Vec<(String, i64)> = sent(&seen, METRICS)
        .into_iter()
        .map(|(session, params)| (session, params["width"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        metrics,
        vec![("S-W".to_string(), 390), ("S-W".to_string(), 1000)]
    );
    assert_eq!(state.session_setup.viewport, Some(viewport(390, 844, true)));
}

#[tokio::test]
async fn touch_sessions_are_pruned_when_a_target_is_destroyed_or_detached() {
    let (mut state, _seen) = recording_state(&[], &["S-A", "S-B"]).await;
    state.subscribe_to_browser_events();
    state.touch_sessions.insert("S-A".to_string());
    state.touch_sessions.insert("S-B".to_string());
    let client = state.browser.as_ref().unwrap().client.clone();

    for (event, gone) in [
        (
            json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": "S-A" } }),
            "S-A",
        ),
        (
            json!({ "method": "Target.targetDestroyed", "params": { "targetId": "T-S-B" } }),
            "S-B",
        ),
    ] {
        client
            .send_command("Test.emit", Some(json!({ "event": event })), None)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        state.drain_cdp_events_background().await.unwrap();
        assert!(!state.touch_sessions.contains(gone), "{gone} pruned");
    }
    assert!(state.touch_sessions.is_empty());
}

#[tokio::test]
async fn the_replay_after_launch_reports_what_the_browser_rejected() {
    let (mut state, seen) = recording_state(&["Emulation.setTimezoneOverride"], &["S-A"]).await;
    assert_eq!(replay_session_setup_after_launch(&mut state).await, None);

    state.session_setup.timezone = Some("Asia/Tokyo".to_string());
    state.session_setup.locale = Some("ja-JP".to_string());
    state.session_setup.viewport = Some(viewport(390, 844, true));

    let warning = replay_session_setup_after_launch(&mut state).await.unwrap();

    assert!(warning.contains("Emulation.setTimezoneOverride"));
    assert_eq!(sent(&seen, "Emulation.setLocaleOverride").len(), 1);
    assert_eq!(sent(&seen, METRICS).len(), 1);
    assert_eq!(sent(&seen, TOUCH).len(), 1);
}

/// Polls the recording server for a command aimed at one request.
async fn wait_for_request_command(seen: &Recorded, method: &str, request_id: &str) -> Value {
    for _ in 0..200 {
        if let Some((_, params)) = sent(seen, method)
            .into_iter()
            .find(|(_, params)| params["requestId"] == request_id)
        {
            return params;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no {method} for {request_id}");
}

/// `set offline on` intercepts every tab this session controls, because a
/// browser-process download never consults the page network condition that
/// emulation sets on the active tab (#2882).
#[tokio::test]
async fn offline_intercepts_downloads_on_every_controlled_page() {
    let (mut state, seen) = recording_state(&[], &["S-A", "S-B"]).await;

    handle_offline(&json!({ "offline": true }), &mut state)
        .await
        .unwrap();

    let mut intercepted: Vec<String> = sent(&seen, "Fetch.enable")
        .into_iter()
        .map(|(session, params)| {
            assert_eq!(params["patterns"], json!([{ "urlPattern": "*" }]));
            session
        })
        .collect();
    intercepted.sort();
    assert_eq!(intercepted, vec!["S-A".to_string(), "S-B".to_string()]);

    let mut emulated: Vec<String> = sent(&seen, "Network.emulateNetworkConditions")
        .into_iter()
        .map(|(session, params)| {
            assert_eq!(params["offline"], true);
            session
        })
        .collect();
    emulated.sort();
    assert_eq!(
        emulated,
        vec!["S-A".to_string(), "S-B".to_string()],
        "every controlled tab goes offline, not just the active one"
    );
    assert!(state.offline.load(Ordering::SeqCst));
    assert_eq!(state.session_setup.offline, Some(true));

    handle_offline(&json!({ "offline": false }), &mut state)
        .await
        .unwrap();

    assert!(!state.offline.load(Ordering::SeqCst));
    assert_eq!(state.session_setup.offline, None);
    let mut restored: Vec<String> = sent(&seen, "Network.emulateNetworkConditions")
        .into_iter()
        .filter(|(_, params)| params["offline"] == false)
        .map(|(session, _)| session)
        .collect();
    restored.sort();
    assert_eq!(
        restored,
        vec!["S-A".to_string(), "S-B".to_string()],
        "every controlled tab comes back online"
    );
    let mut released: Vec<String> = sent(&seen, "Fetch.disable")
        .into_iter()
        .map(|(session, _)| session)
        .collect();
    released.sort();
    assert_eq!(released, vec!["S-A".to_string(), "S-B".to_string()]);
}

/// A cross-origin iframe keeps its own CDP session and therefore its own
/// copy of both controls, so `set offline` has to reach that session too:
/// otherwise the iframe keeps loading its downloads while the page is
/// offline and stays offline after `set offline off` restores the page.
#[tokio::test]
async fn offline_reaches_attached_cross_origin_iframe_sessions() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    // Two frame ids can point at one retained session; it is applied once.
    state
        .iframe_sessions
        .insert("F-ONE".to_string(), "S-IFRAME".to_string());
    state
        .iframe_sessions
        .insert("F-TWO".to_string(), "S-IFRAME".to_string());

    let emulated = |session: &str| -> Vec<bool> {
        sent(&seen, "Network.emulateNetworkConditions")
            .into_iter()
            .filter(|(target, _)| target == session)
            .map(|(_, params)| params["offline"].as_bool().unwrap())
            .collect()
    };

    handle_offline(&json!({ "offline": true }), &mut state)
        .await
        .unwrap();

    assert_eq!(emulated("S-A"), vec![true]);
    assert_eq!(
        emulated("S-IFRAME"),
        vec![true],
        "the iframe goes offline with the page that attached it"
    );
    let iframe_interception = sent(&seen, "Fetch.enable")
        .into_iter()
        .filter(|(target, _)| target == "S-IFRAME")
        .collect::<Vec<_>>();
    assert_eq!(iframe_interception.len(), 1, "applied once per session");
    assert_eq!(
        iframe_interception[0].1["patterns"],
        json!([{ "urlPattern": "*" }]),
        "the iframe's downloads are failed while offline"
    );

    handle_offline(&json!({ "offline": false }), &mut state)
        .await
        .unwrap();

    assert_eq!(emulated("S-A"), vec![true, false]);
    assert_eq!(
        emulated("S-IFRAME"),
        vec![true, false],
        "the iframe comes back online with the page"
    );
    let mut released: Vec<String> = sent(&seen, "Fetch.disable")
        .into_iter()
        .map(|(target, _)| target)
        .collect();
    released.sort();
    assert_eq!(released, vec!["S-A".to_string(), "S-IFRAME".to_string()]);
}

/// While offline, a paused browser download is failed once it would reach
/// the network, and page requests are left to emulation. Going back online
/// continues the same download request instead.
#[tokio::test]
async fn offline_fails_a_paused_browser_download_only() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    state.start_fetch_handler();
    let client = state.browser.as_ref().unwrap().client.clone();
    handle_offline(&json!({ "offline": true }), &mut state)
        .await
        .unwrap();

    let pause = |request_id: &str, resource_type: &str, url: &str, network_id: Option<&str>| {
        let mut params = json!({
            "requestId": request_id,
            "resourceType": resource_type,
            "frameId": "frame",
            "request": { "url": url, "headers": {} },
        });
        if let Some(network_id) = network_id {
            params["networkId"] = json!(network_id);
        }
        json!({
            "method": "Fetch.requestPaused",
            "sessionId": "S-A",
            "params": params,
        })
    };
    for event in [
        pause(
            "req-download",
            "Document",
            "http://127.0.0.1/file.txt",
            None,
        ),
        pause(
            "req-nav",
            "Document",
            "http://127.0.0.1/other.html",
            Some("151789.10"),
        ),
        pause("req-xhr", "XHR", "http://127.0.0.1/ping", Some("151789.11")),
        pause("req-data", "Document", "data:text/plain,hello", None),
    ] {
        client
            .send_command("Test.emit", Some(json!({ "event": event })), None)
            .await
            .unwrap();
    }

    let download = wait_for_request_command(&seen, "Fetch.failRequest", "req-download").await;
    assert_eq!(download["errorReason"], "InternetDisconnected");
    for request_id in ["req-nav", "req-xhr", "req-data"] {
        wait_for_request_command(&seen, "Fetch.continueRequest", request_id).await;
    }
    assert_eq!(sent(&seen, "Fetch.failRequest").len(), 1);

    handle_offline(&json!({ "offline": false }), &mut state)
        .await
        .unwrap();
    client
        .send_command(
            "Test.emit",
            Some(json!({
                "event": pause("req-after", "Document", "http://127.0.0.1/file.txt", None)
            })),
            None,
        )
        .await
        .unwrap();
    wait_for_request_command(&seen, "Fetch.continueRequest", "req-after").await;
    assert_eq!(sent(&seen, "Fetch.failRequest").len(), 1);
}

/// A custom route answers a download before offline mode can fail it, so a
/// mocked download still saves while offline with no server hit, while the
/// unmocked download on the same tab fails (#2882).
#[tokio::test]
async fn a_mocked_route_answers_a_download_while_offline() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    state.start_fetch_handler();
    let client = state.browser.as_ref().unwrap().client.clone();
    add_route(
        &json!({ "url": "**/file.txt", "body": "mocked-file" }),
        &state,
    )
    .await
    .unwrap();
    handle_offline(&json!({ "offline": true }), &mut state)
        .await
        .unwrap();

    let pause = |request_id: &str, url: &str| {
        json!({
            "method": "Fetch.requestPaused",
            "sessionId": "S-A",
            "params": {
                "requestId": request_id,
                "resourceType": "Document",
                "frameId": "frame",
                "request": { "url": url, "headers": {} },
            },
        })
    };
    for event in [
        pause("req-mocked", "http://127.0.0.1/file.txt"),
        pause("req-live", "http://127.0.0.1/other.txt"),
    ] {
        client
            .send_command("Test.emit", Some(json!({ "event": event })), None)
            .await
            .unwrap();
    }

    let mocked = wait_for_request_command(&seen, "Fetch.fulfillRequest", "req-mocked").await;
    assert_eq!(
        mocked["responseCode"], 200,
        "the route answers the download"
    );
    assert_eq!(
        mocked["body"],
        json!(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"mocked-file"
        )),
        "the mocked body is what the download saves"
    );
    let unmocked = wait_for_request_command(&seen, "Fetch.failRequest", "req-live").await;
    assert_eq!(unmocked["errorReason"], "InternetDisconnected");
    assert_eq!(sent(&seen, "Fetch.continueRequest").len(), 0);
}

/// A tab created while offline intercepts its downloads before its first
/// navigation.
#[tokio::test]
async fn a_new_tab_inherits_offline_download_interception() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    handle_offline(&json!({ "offline": true }), &mut state)
        .await
        .unwrap();

    apply_session_setup(&mut state, "S-NEW").await.unwrap();

    assert!(sent(&seen, "Network.emulateNetworkConditions")
        .iter()
        .any(|(session, params)| session == "S-NEW" && params["offline"] == true));
    assert!(sent(&seen, "Fetch.enable").iter().any(|(session, params)| {
        session == "S-NEW" && params["patterns"] == json!([{ "urlPattern": "*" }])
    }));
    assert!(state.offline.load(Ordering::SeqCst));
}

/// A tab the browser reports while offline is emulated offline and
/// intercepted before it is resumed, even when offline is the only control
/// this session needs (#2882).
#[tokio::test]
async fn a_page_reported_while_offline_is_offline_before_it_resumes() {
    let (mut state, seen) = recording_state(&[], &["S-A"]).await;
    handle_offline(&json!({ "offline": true }), &mut state)
        .await
        .unwrap();

    let mut drained = DrainedEvents::default();
    drained
        .attached_page_sessions
        .push((setup_test_target("T-POPUP", "page"), "S-POPUP".to_string()));
    state.apply_drained_events(drained).await.unwrap();

    assert!(
        sent(&seen, "Network.emulateNetworkConditions")
            .iter()
            .any(|(session, params)| session == "S-POPUP" && params["offline"] == true),
        "the popup goes offline with the tab that opened it"
    );
    assert!(
        sent(&seen, "Fetch.enable").iter().any(|(session, params)| {
            session == "S-POPUP" && params["patterns"] == json!([{ "urlPattern": "*" }])
        }),
        "the popup's downloads are intercepted"
    );
}

#[test]
fn a_configured_viewport_counts_as_pending_session_setup() {
    let mut setup = SessionSetup::default();
    assert!(setup.is_empty());
    setup.viewport = Some(ViewportSetup {
        width: 800,
        height: 600,
        device_scale_factor: 1.0,
        mobile: false,
    });
    assert!(!setup.is_empty());
}

#[test]
fn test_session_setup_treats_cleared_values_as_empty() {
    let mut setup = SessionSetup {
        extra_headers: Some(HashMap::new()),
        offline: Some(false),
        ..SessionSetup::default()
    };
    assert!(setup.is_empty());

    setup.offline = Some(true);
    assert!(!setup.is_empty());

    setup.offline = None;
    setup
        .extra_headers
        .as_mut()
        .unwrap()
        .insert("X-Test".to_string(), "set".to_string());
    assert!(!setup.is_empty());
}

#[test]
fn test_init_script_handles_are_independent_from_session_identifiers() {
    let mut setup = SessionSetup::default();
    let first = setup.register_init_script(
        "window.first = true".to_string(),
        "session-a".to_string(),
        "1".to_string(),
    );
    let second = setup.register_init_script(
        "window.second = true".to_string(),
        "session-b".to_string(),
        "1".to_string(),
    );

    assert_eq!(first, "init-script-1");
    assert_eq!(second, "init-script-2");
    assert_eq!(setup.init_scripts.len(), 2);
    assert_eq!(setup.init_scripts[0].session_identifiers["session-a"], "1");
    assert_eq!(setup.init_scripts[1].session_identifiers["session-b"], "1");
}
