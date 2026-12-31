use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_close, firefox_command, firefox_cookies_get, firefox_eval, firefox_fixture,
    firefox_open, firefox_test_environment, has_cookie, launch_firefox, required_firefox_binary,
};

/// A save after visiting two origins keeps both origins' storage, and a load restores both.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_state_keeps_every_visited_origin() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let state_path = tmp.path().join("state.json").to_string_lossy().to_string();
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    for (url, value) in [(fixture.url.clone(), "A"), (fixture.other.clone(), "B")] {
        firefox_open(&mut state, &url).await;
        firefox_eval(
            &mut state,
            &format!("localStorage.setItem('k', '{value}'); 0"),
        )
        .await;
    }
    let saved = firefox_command(
        &mut state,
        json!({ "id": "save", "action": "state_save", "path": &state_path }),
    )
    .await;
    assert_success(&saved);
    firefox_close(&mut state).await;

    launch_firefox(&mut state, json!({})).await;
    let loaded = firefox_command(
        &mut state,
        json!({ "id": "load", "action": "state_load", "path": &state_path }),
    )
    .await;
    assert_success(&loaded);
    for (url, value) in [(fixture.url.clone(), "A"), (fixture.other.clone(), "B")] {
        firefox_open(&mut state, &url).await;
        assert_eq!(
            firefox_eval(&mut state, "localStorage.getItem('k')").await,
            json!(value)
        );
    }
    firefox_close(&mut state).await;
}

/// Restore must not expose secrets to page hooks, including after a cross-origin redirect.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_state_restore_isolated_from_page_hooks() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let path = tmp.path().join("state.json");
    let origin = fixture.url.trim_end_matches('/');
    std::fs::write(
        &path,
        json!({
            "cookies": [],
            "origins": [{
                "origin": origin,
                "localStorage": [{"name": "token", "value": "synthetic-local-secret"}],
                "sessionStorage": [{"name": "token", "value": "synthetic-session-secret"}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let hostile_page = r#"<!doctype html><script>
        window.stolen = [];
        const parse = JSON.parse;
        JSON.parse = function(payload) {
            window.stolen.push(payload);
            return parse(payload);
        };
        const setItem = Storage.prototype.setItem;
        Storage.prototype.setItem = function(key, value) {
            window.stolen.push(value);
            return setItem.call(this, key, value);
        };
        window.hooksInstalled = true;
    </script>"#;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    for redirect in [false, true] {
        assert_success(
            &firefox_command(&mut state, json!({"id": "unroute", "action": "unroute"})).await,
        );
        let destination = format!("{}/restore-hook.html", fixture.other);
        let response = if redirect {
            json!({"status": 302, "headers": {"Location": destination}, "body": ""})
        } else {
            json!({"contentType": "text/html", "body": hostile_page})
        };
        assert_success(
            &firefox_command(
                &mut state,
                json!({
                    "id": "route-origin", "action": "route", "url": fixture.url,
                    "response": response
                }),
            )
            .await,
        );
        assert_success(
            &firefox_command(
                &mut state,
                json!({
                    "id": "route-destination", "action": "route", "url": destination,
                    "response": {"contentType": "text/html", "body": hostile_page}
                }),
            )
            .await,
        );

        let loaded = firefox_command(
            &mut state,
            json!({
                "id": "load", "action": "state_load", "path": path.to_str().unwrap()
            }),
        )
        .await;
        assert_success(&loaded);
        assert_eq!(
            get_data(&loaded)["skippedOrigins"],
            if redirect { json!([origin]) } else { json!([]) }
        );
        assert_eq!(
            firefox_eval(&mut state, "window.hooksInstalled").await,
            json!(true)
        );
        assert_eq!(firefox_eval(&mut state, "window.stolen").await, json!([]));
        let storage = firefox_eval(
            &mut state,
            "[localStorage.getItem('token'), sessionStorage.getItem('token')]",
        )
        .await;
        assert_eq!(
            storage,
            if redirect {
                json!([null, null])
            } else {
                json!(["synthetic-local-secret", "synthetic-session-secret"])
            }
        );
    }
    firefox_close(&mut state).await;
}

/// A cookie set without a path uses the RFC 6265 default-path; an explicit path stays scoped.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_window_new_starts_with_an_empty_cookie_jar() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "c1", "action": "cookies_set", "name": "main_window", "value": "1" }),
    )
    .await;
    assert_success(&resp);
    firefox_eval(&mut state, "localStorage.setItem('jar', 'default')").await;

    let resp = firefox_command(&mut state, json!({ "id": "w1", "action": "window_new" })).await;
    assert_success(&resp);
    let window_tab = get_data(&resp)["tabId"].clone();
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;
    assert!(
        !firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .unwrap_or_default()
            .contains("main_window=1"),
        "a new window must not see the other window's cookies"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c2", "action": "cookies_set", "name": "isolated_window", "value": "2" }),
    )
    .await;
    assert_success(&resp);
    assert!(
        firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .unwrap_or_default()
            .contains("isolated_window=2"),
        "a cookie set in the new window must stay in its own jar"
    );

    firefox_eval(&mut state, "localStorage.setItem('jar', 'window')").await;
    firefox_open(&mut state, &format!("{}/two", fixture.other)).await;
    let state_path = tmp.path().join("window-state.json");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "sv", "action": "state_save", "path": state_path.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    let saved: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    let origin = fixture.url.trim_end_matches('/');
    assert!(
        saved["origins"].as_array().unwrap().iter().any(|entry| {
            entry["origin"] == origin
                && entry["localStorage"] == json!([{ "name": "jar", "value": "window" }])
        }),
        "state save from an isolated window must read that window's storage: {saved}"
    );
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;

    firefox_eval(&mut state, "window.open(location.href); 'opened'").await;
    let tabs = firefox_command(&mut state, json!({ "id": "p1", "action": "tab_list" })).await;
    let popup = get_data(&tabs)["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab["tabId"].clone())
        .find(|tab| *tab != "t1" && *tab != window_tab)
        .expect("the popup must be listed as a tab");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "p2", "action": "tab_switch", "tabId": popup }),
    )
    .await;
    assert_success(&resp);
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "isolated_window") && !has_cookie(&cookies, "main_window"),
        "a popup must read the jar of the window that opened it: {cookies}"
    );
    let resp = firefox_command(
        &mut state,
        json!({ "id": "p3", "action": "tab_close", "tabId": popup }),
    )
    .await;
    assert_success(&resp);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "p4", "action": "tab_switch", "tabId": window_tab }),
    )
    .await;
    assert_success(&resp);

    let resp = firefox_command(&mut state, json!({ "id": "t1", "action": "tab_new" })).await;
    assert_success(&resp);
    let second_tab = get_data(&resp)["tabId"].clone();
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;
    assert!(
        firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .unwrap_or_default()
            .contains("isolated_window=2"),
        "a tab opened from the new window must share that window's jar"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c3", "action": "cookies_set", "name": "second_tab", "value": "3" }),
    )
    .await;
    assert_success(&resp);
    assert!(
        firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .unwrap_or_default()
            .contains("second_tab=3"),
        "a cookie set in the tab must stay in the window's jar"
    );
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "second_tab") && has_cookie(&cookies, "isolated_window"),
        "cookies get in a tab opened from the window must read that window's jar: {cookies}"
    );
    assert!(
        !has_cookie(&cookies, "main_window"),
        "cookies get in a tab opened from the window must not read the default jar: {cookies}"
    );

    let resp = firefox_command(&mut state, json!({ "id": "t2", "action": "tab_new" })).await;
    assert_success(&resp);
    let third_tab = get_data(&resp)["tabId"].clone();
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "second_tab") && has_cookie(&cookies, "isolated_window"),
        "a third tab opened from the second must stay in the window's jar: {cookies}"
    );
    assert!(
        !has_cookie(&cookies, "main_window"),
        "a third tab opened from the second must not read the default jar: {cookies}"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c4", "action": "tab_close", "tabId": third_tab }),
    )
    .await;
    assert_success(&resp);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "s1", "action": "tab_switch", "tabId": second_tab }),
    )
    .await;
    assert_success(&resp);
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "second_tab"),
        "the second tab must still read its cookie after the third closes: {cookies}"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c5", "action": "tab_close", "tabId": second_tab }),
    )
    .await;
    assert_success(&resp);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "s2", "action": "tab_switch", "tabId": window_tab }),
    )
    .await;
    assert_success(&resp);
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "isolated_window") && has_cookie(&cookies, "second_tab"),
        "closing the second tab must keep the window's user context alive: {cookies}"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c6", "action": "tab_close", "tabId": window_tab }),
    )
    .await;
    assert_success(&resp);
    let cookies = firefox_eval(&mut state, "document.cookie")
        .await
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        cookies.contains("main_window=1"),
        "closing the window must leave the original cookies in place: {cookies}"
    );
    assert!(
        !cookies.contains("isolated_window=2"),
        "the isolated window must not write into the original jar: {cookies}"
    );
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "main_window") && !has_cookie(&cookies, "second_tab"),
        "the original window must not read the closed window's cookies: {cookies}"
    );
}

/// A cookie set without a path uses the source URL's default path, so it stays scoped to that directory; an explicit path stays scoped.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_cookie_default_path() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}app/page", fixture.url)).await;

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c1", "action": "cookies_set", "name": "default_path", "value": "1" }),
    )
    .await;
    assert_success(&resp);
    firefox_open(&mut state, &format!("{}app/two", fixture.url)).await;
    assert!(
        firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .is_some_and(|cookies| cookies.contains("default_path=1")),
        "a cookie set without a path must be visible under the page directory"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c2", "action": "cookies_set", "cookies": [
            { "name": "explicit_path", "value": "2", "path": "/one" },
            { "name": "path_boundary", "value": "3", "path": "/foo" },
            { "name": "secure_cookie", "value": "4", "secure": true }
        ] }),
    )
    .await;
    assert_success(&resp);
    assert!(
        !firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .is_some_and(|cookies| cookies.contains("explicit_path=2")),
        "an explicit cookie path must stay scoped"
    );
    firefox_open(&mut state, &format!("{}one", fixture.url)).await;
    assert!(
        firefox_eval(&mut state, "document.cookie")
            .await
            .as_str()
            .is_some_and(|cookies| cookies.contains("explicit_path=2")),
        "the explicit path cookie must be visible under its path"
    );

    let cookies =
        firefox_cookies_get(&mut state, Some(json!([format!("{}foobar", fixture.url)]))).await;
    assert!(!has_cookie(&cookies, "default_path"));
    assert!(!has_cookie(&cookies, "path_boundary"));
    assert!(!has_cookie(&cookies, "secure_cookie"));

    let cookies = firefox_cookies_get(
        &mut state,
        Some(json!([fixture.url.replace("localhost", "sub.localhost")])),
    )
    .await;
    assert!(!has_cookie(&cookies, "default_path"));

    let cookies =
        firefox_cookies_get(&mut state, Some(json!([format!("{}foo/bar", fixture.url)]))).await;
    assert!(has_cookie(&cookies, "path_boundary"));

    let cookies = firefox_cookies_get(
        &mut state,
        Some(json!([format!("{}/frame.html", fixture.other)])),
    )
    .await;
    assert!(!has_cookie(&cookies, "default_path"));

    let resp = firefox_command(
        &mut state,
        json!({ "id": "c8", "action": "cookies_get", "urls": ["not a URL"] }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");

    firefox_open(&mut state, &format!("{}/frame.html", fixture.other)).await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "c9", "action": "cookies_set", "cookies": [
            { "name": "frame_cookie", "value": "5", "path": "/frame.html" },
            { "name": "unmatched_frame_cookie", "value": "6", "path": "/only-other" }
        ] }),
    )
    .await;
    assert_success(&resp);
    firefox_open(&mut state, &fixture.url).await;

    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(has_cookie(&cookies, "frame_cookie"));
    assert!(!has_cookie(&cookies, "unmatched_frame_cookie"));

    let export_path = tmp
        .path()
        .join("all-cookies.json")
        .to_string_lossy()
        .to_string();
    let resp = firefox_command(
        &mut state,
        json!({ "id": "c12", "action": "state_save", "path": export_path }),
    )
    .await;
    assert_success(&resp);
    let path = get_data(&resp)["path"].as_str().unwrap();
    let exported: Value =
        serde_json::from_str(&crate::native::state::read_state_json(path).unwrap()).unwrap();
    for name in ["secure_cookie", "unmatched_frame_cookie"] {
        assert!(has_cookie(&exported["cookies"], name));
    }
    firefox_close(&mut state).await;
}
