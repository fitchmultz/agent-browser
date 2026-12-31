use serde_json::{json, Value};
use std::sync::Arc;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data, start_echo_server};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_test_environment, launch_firefox, required_firefox_binary,
};

/// PR3: timezone and color-scheme emulation are visible to page scripts.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_emulation() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let resp = firefox_command(
        &mut state,
        json!({ "id": "tz", "action": "timezone", "timezoneId": "Asia/Tokyo" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        firefox_eval(
            &mut state,
            "Intl.DateTimeFormat().resolvedOptions().timeZone"
        )
        .await,
        json!("Asia/Tokyo")
    );
    let resp = firefox_command(
        &mut state,
        json!({ "id": "m", "action": "set_media", "colorScheme": "dark" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        firefox_eval(
            &mut state,
            "matchMedia('(prefers-color-scheme: dark)').matches"
        )
        .await,
        json!(true)
    );

    let original = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();
    let created = state
        .bidi
        .as_ref()
        .unwrap()
        .bidi
        .send(
            "browsingContext.create",
            json!({"type": "tab", "background": true}),
        )
        .await
        .unwrap();
    let background = created["context"].as_str().unwrap().to_string();
    tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
    assert_eq!(state.bidi.as_ref().unwrap().contexts.active_tab(), original);
    assert_eq!(
        firefox_eval(&mut state, "document.visibilityState").await,
        json!("visible")
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "background", "action": "tab_switch", "tabId": background}),
        )
        .await,
    );
    firefox_open(&mut state, &fixture.other).await;
    assert_eq!(
        firefox_eval(
            &mut state,
            "matchMedia('(prefers-color-scheme: dark)').matches"
        )
        .await,
        json!(true)
    );
    firefox_close(&mut state).await;
}

/// Runtime user agent, locale, geolocation and permission grants reach page scripts and the wire.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_user_agent_locale_geolocation_and_permissions() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let (echo, _echo_server) = start_echo_server().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    assert_ne!(
        firefox_eval(&mut state, "navigator.userAgent").await,
        json!("FirefoxCoverage/1.0")
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "ua", "action": "useragent", "userAgent": "FirefoxCoverage/1.0" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "navigator.userAgent").await,
        json!("FirefoxCoverage/1.0")
    );
    let echoed = firefox_eval(
        &mut state,
        &format!("fetch('{echo}/probe').then(r => r.json())"),
    )
    .await;
    assert_eq!(
        echoed["headers"]["User-Agent"],
        json!("FirefoxCoverage/1.0"),
        "{echoed}"
    );

    assert_ne!(
        firefox_eval(&mut state, "navigator.language").await,
        json!("fr-FR")
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "locale", "action": "locale", "locale": "fr-FR" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "navigator.language").await,
        json!("fr-FR")
    );

    let permission_state = "navigator.permissions.query({name:'geolocation'}).then(p => p.state)";
    assert_ne!(
        firefox_eval(&mut state, permission_state).await,
        json!("granted")
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "permissions", "action": "permissions", "permissions": ["geolocation"] }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, permission_state).await,
        json!("granted")
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({
                "id": "geo", "action": "geolocation",
                "latitude": 35.5, "longitude": 139.75, "accuracy": 12.0
            }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(
            &mut state,
            "new Promise((resolve, reject) => navigator.geolocation.getCurrentPosition(\
             p => resolve([p.coords.latitude, p.coords.longitude, p.coords.accuracy]), reject))",
        )
        .await,
        json!([35.5, 139.75, 12])
    );
    firefox_close(&mut state).await;
}

/// A page asking for geolocation after `geolocation` is set gets a prompt-free denial instead of hanging.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_geolocation_request_does_not_hang() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "g", "action": "geolocation", "latitude": 37.7, "longitude": -122.4 }),
    )
    .await;
    assert_success(&resp);
    let result = firefox_eval(
        &mut state,
        "new Promise(r => navigator.geolocation.getCurrentPosition(() => r('ok'), e => r('err')))",
    )
    .await;
    assert_eq!(result, json!("err"));
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_relaunch_keeps_engine_when_options_change() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let relaunch = execute_command(
        &json!({ "id": "relaunch", "action": "launch", "colorScheme": "dark" }),
        &mut state,
    )
    .await;
    assert_eq!(relaunch["success"], json!(true), "{relaunch}");
    assert_eq!(state.engine, "firefox");
    firefox_open(&mut state, &fixture.url).await;
    assert_eq!(
        firefox_eval(&mut state, "navigator.userAgent.includes('Firefox')").await,
        json!(true)
    );
    firefox_close(&mut state).await;
}

/// A tab the page opens itself sends the session's user agent on its first request and reports
/// the emulated color scheme while it loads, before the daemon ever switches to it.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_popup_has_the_session_emulation_before_it_loads() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "ua", "action": "useragent", "userAgent": "PopupCoverage/1.0" }),
        )
        .await,
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "m", "action": "set_media", "colorScheme": "dark" }),
        )
        .await,
    );
    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<button id=pop onclick="window.open(\'/whoami\')">Open</button>'; true"#,
    )
    .await;
    assert_success(&firefox_act(&mut state, "click", "#pop", json!({})).await);

    let bidi = state.bidi.as_ref().unwrap().bidi.clone();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let probe = loop {
        let tree = bidi
            .send("browsingContext.getTree", json!({ "maxDepth": 0 }))
            .await
            .unwrap();
        let popup = tree["contexts"].as_array().unwrap().iter().find_map(|c| {
            let loaded = c["url"].as_str().is_some_and(|u| u.ends_with("/whoami"));
            loaded.then(|| c["context"].as_str().unwrap().to_string())
        });
        if let Some(popup) = popup {
            let probe = bidi
                .call_function(
                    &popup,
                    "() => [document.title, document.querySelector('pre')?.textContent ?? null]",
                    None,
                    vec![],
                )
                .await
                .unwrap();
            if !probe[1].is_null() {
                break probe;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the popup never loaded"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(probe, json!(["dark", "PopupCoverage/1.0"]));
    firefox_close(&mut state).await;
}

/// An origin that rejects the credentials the session sends answers at once instead of leaving
/// Firefox's auth prompt open until the navigation times out.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_rejected_credentials_do_not_wait_on_an_auth_prompt() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "c", "action": "credentials", "username": "user", "password": "wrong" }),
        )
        .await,
    );

    let started = std::time::Instant::now();
    let resp = firefox_command(
        &mut state,
        json!({ "id": "nav", "action": "navigate", "url": format!("{}auth", fixture.url) }),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "navigation took {elapsed:?}: {resp}"
    );
    assert!(fixture.hit_count("/auth#authorization") > 0);
    assert_eq!(
        firefox_eval(&mut state, "document.body.innerText").await,
        json!("denied")
    );
    firefox_close(&mut state).await;
}

/// A frame of another origin holds the granted permissions, like the page that embeds it.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_permissions_cover_a_cross_origin_frame() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "permissions", "action": "permissions", "permissions": ["geolocation"] }),
        )
        .await,
    );
    firefox_open(&mut state, &fixture.url).await;
    let frame_url = format!("{}/frame.html", fixture.other);
    firefox_eval(
        &mut state,
        &format!(
            "new Promise(resolve => {{ document.body.innerHTML = '<iframe id=other allow=geolocation src=\"{frame_url}\"></iframe>'; document.querySelector('#other').addEventListener('load', () => resolve(true)); }})"
        ),
    )
    .await;

    assert_success(&firefox_act(&mut state, "frame", "#other", json!({})).await);
    assert_eq!(
        firefox_eval(&mut state, "location.origin").await,
        json!(fixture.other)
    );
    assert_eq!(
        firefox_eval(
            &mut state,
            "navigator.permissions.query({name:'geolocation'}).then(p => p.state)"
        )
        .await,
        json!("granted")
    );
    firefox_close(&mut state).await;
}

/// A grant made before the first page loads reaches that origin and every origin navigated to later.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_permissions_follow_navigation() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "permissions", "action": "permissions", "permissions": ["geolocation"] }),
        )
        .await,
    );

    let permission_state = "navigator.permissions.query({name:'geolocation'}).then(p => p.state)";
    firefox_open(&mut state, &fixture.url).await;
    assert_eq!(
        firefox_eval(&mut state, permission_state).await,
        json!("granted")
    );

    firefox_open(&mut state, &fixture.other).await;
    assert_eq!(
        firefox_eval(&mut state, permission_state).await,
        json!("granted")
    );

    let unsupported = firefox_command(
        &mut state,
        json!({ "id": "permissions", "action": "permissions", "permissions": ["clipboard-read"] }),
    )
    .await;
    assert_eq!(
        unsupported.get("success").and_then(Value::as_bool),
        Some(false),
        "{unsupported}"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_permissions_cover_a_loaded_cross_origin_frame() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let frame_url = format!("{}/frame.html", fixture.other);
    let load_frame = format!(
        r#"new Promise(resolve => {{
        const iframe = document.createElement('iframe');
        iframe.id = 'permission-frame';
        iframe.allow = 'geolocation';
        iframe.src = {frame_url:?};
        iframe.addEventListener('load', () => resolve(true), {{ once: true }});
        document.body.append(iframe);
    }})"#
    );
    assert_eq!(firefox_eval(&mut state, &load_frame).await, json!(true));
    assert_success(&firefox_act(&mut state, "frame", "#permission-frame", json!({})).await);
    assert_eq!(
        firefox_eval(&mut state, "location.origin").await,
        json!(fixture.other)
    );
    let query = "navigator.permissions.query({name:'geolocation'}).then(p => p.state)";
    assert_ne!(firefox_eval(&mut state, query).await, json!("granted"));
    assert_success(
        &firefox_command(
            &mut state,
            json!({
                "id": "grant", "action": "permissions", "permissions": ["geolocation"],
            }),
        )
        .await,
    );
    assert_eq!(firefox_eval(&mut state, query).await, json!("granted"));
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_relaunch_keeps_session_setup() {
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({"userAgent":"initial agent"})).await;
    for command in [
        json!({"id":"viewport", "action":"viewport", "width":800, "height":600, "deviceScaleFactor":1.5}),
        json!({"id":"ua", "action":"useragent", "userAgent":"runtime agent"}),
        json!({"id":"timezone", "action":"timezone", "timezoneId":"Asia/Tokyo"}),
        json!({"id":"locale", "action":"locale", "locale":"fr-FR"}),
        json!({"id":"media", "action":"set_media", "colorScheme":"dark"}),
        json!({"id":"offline", "action":"offline", "offline":true}),
        json!({"id":"headers", "action":"headers", "headers":{"X-Global":"example"}}),
    ] {
        assert_success(&firefox_command(&mut state, command).await);
    }

    let forced = json!({"id":"relaunch", "action":"evaluate", "script":"true", "settings":{"relaunch":true}});
    let previous = state.bidi.as_ref().unwrap().bidi.clone();
    assert_success(&firefox_command(&mut state, forced.clone()).await);
    assert!(!Arc::ptr_eq(&previous, &state.bidi.as_ref().unwrap().bidi));
    assert_eq!(firefox_eval(&mut state, "[innerWidth, innerHeight, devicePixelRatio, navigator.userAgent, Intl.DateTimeFormat().resolvedOptions().timeZone, Intl.NumberFormat().resolvedOptions().locale, matchMedia('(prefers-color-scheme: dark)').matches, navigator.onLine]").await,
        json!([800, 600, 1.5, "runtime agent", "Asia/Tokyo", "fr-FR", true, false]));

    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"online", "action":"offline", "offline":false}),
        )
        .await,
    );
    firefox_open(&mut state, &fixture.url).await;
    let headers = "fetch('/echo', {cache:'no-store'}).then(r => r.json()).then(({headers}) => {const values = Object.fromEntries(Object.entries(headers).map(([k,v]) => [k.toLowerCase(),v])); return [values['x-global'] ?? null, values.authorization ?? null]})";
    assert_eq!(
        firefox_eval(&mut state, headers).await,
        json!(["example", null])
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"creds", "action":"credentials", "username":"user", "password":"secret"}),
        )
        .await,
    );
    let previous = state.bidi.as_ref().unwrap().bidi.clone();
    let implicit = firefox_command(&mut state, json!({"id":"new-flags", "action":"launch", "userAgent":"new launch agent", "colorScheme":"light"})).await;
    assert_success(&implicit);
    assert!(!Arc::ptr_eq(&previous, &state.bidi.as_ref().unwrap().bidi));
    firefox_open(&mut state, &fixture.url).await;
    assert_eq!(
        firefox_eval(&mut state, headers).await,
        json!([null, "Basic dXNlcjpzZWNyZXQ="])
    );
    assert_eq!(firefox_eval(&mut state, "[innerWidth, navigator.userAgent, matchMedia('(prefers-color-scheme: light)').matches, navigator.onLine]").await, json!([800, "new launch agent", true, true]));

    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"clear", "action":"headers", "headers":{}}),
        )
        .await,
    );
    let previous = state.bidi.as_ref().unwrap().bidi.clone();
    assert_success(&firefox_command(&mut state, forced).await);
    assert!(!Arc::ptr_eq(&previous, &state.bidi.as_ref().unwrap().bidi));
    firefox_open(&mut state, &fixture.url).await;
    assert_eq!(firefox_eval(&mut state, headers).await, json!([null, null]));
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_window_viewport_stays_local() {
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({
                "id":"baseline", "action":"viewport", "width":800, "height":600,
            }),
        )
        .await,
    );
    let window = firefox_command(
        &mut state,
        json!({
            "id":"window", "action":"window_new", "viewport":{"width":1000, "height":700},
        }),
    )
    .await;
    assert_success(&window);
    let window_id = get_data(&window)["tabId"].as_str().unwrap();
    let viewport = "[innerWidth, innerHeight]";
    assert_eq!(firefox_eval(&mut state, viewport).await, json!([1000, 700]));
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"original", "action":"tab_switch", "tabId":"t1"}),
        )
        .await,
    );
    assert_eq!(firefox_eval(&mut state, viewport).await, json!([800, 600]));
    assert_success(&firefox_command(&mut state, json!({"id":"new-tab", "action":"tab_new"})).await);
    assert_eq!(firefox_eval(&mut state, viewport).await, json!([800, 600]));
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"back-to-window", "action":"tab_switch", "tabId":window_id}),
        )
        .await,
    );
    assert_eq!(firefox_eval(&mut state, viewport).await, json!([1000, 700]));
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_full_page_screenshot_larger_than_64mb() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "const c = document.createElement('canvas'); c.width = 1280; c.height = 16000; \
         const x = c.getContext('2d'); const d = x.createImageData(1280, 16000); \
         for (let i = 0; i < d.data.length; i += 65536) crypto.getRandomValues(d.data.subarray(i, i + 65536)); \
         for (let i = 3; i < d.data.length; i += 4) d.data[i] = 255; \
         x.putImageData(d, 0, 0); document.body.append(c); true",
    )
    .await;
    let path = tmp.path().join("full.png");
    let shot = execute_command(
        &json!({ "id": "full", "action": "screenshot", "fullPage": true, "path": path }),
        &mut state,
    )
    .await;
    assert_eq!(shot["success"], json!(true), "{shot}");
    assert!(std::fs::metadata(&path).unwrap().len() > 48 * 1024 * 1024);
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));
    firefox_close(&mut state).await;
}
