use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data, html_response, start_raw_http_server};
use super::{
    firefox_close, firefox_command, firefox_cookies_get, firefox_eval, firefox_fixture,
    firefox_open, firefox_test_environment, has_cookie, launch_firefox, required_firefox_binary,
};

/// A state save records the origin and values the browser reports, whatever the page forges.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_state_save_ignores_page_forged_storage() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let (origin, server) = start_raw_http_server(html_response(
        "<title>storage</title>
        <script>
            localStorage.setItem('real-key', 'real-value');
            const apply = Function.prototype.apply;
            Function.prototype.apply = function (target, args, ...rest) {
                if (Array.isArray(args) && args.length === 0) {
                    return { origin: 'https://bank.example', localStorage: [{ name: 'forged-key', value: 'forged-value' }], sessionStorage: [] };
                }
                return apply.call(this, target, args, ...rest);
            };
            const getItem = Storage.prototype.getItem;
            Storage.prototype.getItem = function (key) {
                return key === 'real-key' ? 'forged-value' : getItem.call(this, key);
            };
        </script>",
    ))
    .await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{origin}/")).await;
    assert_eq!(
        firefox_eval(&mut state, "localStorage.getItem('real-key')").await,
        json!("forged-value"),
        "the page must be able to forge what a main-realm reader sees"
    );

    let path = tmp.path().join("forged-state.json");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "save", "action": "state_save", "path": path.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        saved["origins"],
        json!([{
            "origin": origin,
            "localStorage": [{ "name": "real-key", "value": "real-value" }],
            "sessionStorage": []
        }]),
        "the saved state must hold the browser origin and the real entry: {saved}"
    );
    assert!(
        !saved["origins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["origin"] == "https://bank.example"),
        "a page must not save storage under another origin: {saved}"
    );
    firefox_close(&mut state).await;
    server.abort();
}

/// Uses a temporary HOME on Unix to keep autosave files out of the user profile.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_autosave_preserves_blocked_storage_and_clears_readable_empty_storage() {
    required_firefox_binary();
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    _env.set("HOME", home.path().to_str().unwrap());
    _env.remove("AGENT_BROWSER_ENCRYPTION_KEY");
    let (origin, server) = start_raw_http_server(html_response("<title>storage</title>")).await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{origin}/")).await;
    firefox_eval(
        &mut state,
        "localStorage.setItem('local', 'saved'); sessionStorage.setItem('session', 'saved'); true",
    )
    .await;
    let path = crate::native::bidi::storage::save_auto_state(
        state.bidi.as_mut().unwrap(),
        "blocked-storage",
        "autosave",
    )
    .await
    .unwrap();
    let before: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        before["origins"][0]["localStorage"],
        json!([{ "name": "local", "value": "saved" }])
    );
    assert_eq!(
        before["origins"][0]["sessionStorage"],
        json!([{ "name": "session", "value": "saved" }])
    );

    for storage in ["localStorage", "sessionStorage"] {
        firefox_eval(
            &mut state,
            &format!(
                "window.savedDescriptor = Object.getOwnPropertyDescriptor(window, '{storage}'); \
                 Object.defineProperty(window, '{storage}', {{ configurable: true, get() {{ throw new DOMException('Blocked', 'SecurityError'); }} }}); true"
            ),
        )
        .await;
        crate::native::bidi::storage::save_auto_state(
            state.bidi.as_mut().unwrap(),
            "blocked-storage",
            "autosave",
        )
        .await
        .unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["origins"], before["origins"], "{storage}");
        firefox_eval(
            &mut state,
            &format!("Object.defineProperty(window, '{storage}', window.savedDescriptor); true"),
        )
        .await;
    }

    firefox_open(&mut state, "about:blank").await;
    crate::native::bidi::storage::save_auto_state(
        state.bidi.as_mut().unwrap(),
        "blocked-storage",
        "autosave",
    )
    .await
    .unwrap();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["origins"], before["origins"]);
    firefox_open(&mut state, &format!("{origin}/")).await;

    firefox_eval(
        &mut state,
        "localStorage.clear(); sessionStorage.clear(); true",
    )
    .await;
    crate::native::bidi::storage::save_auto_state(
        state.bidi.as_mut().unwrap(),
        "blocked-storage",
        "autosave",
    )
    .await
    .unwrap();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["origins"], json!([]));
    firefox_close(&mut state).await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_restore_validation_failure_does_not_overwrite_state() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let restore_key = format!(
        "e2e-firefox-restore-validation-{}",
        &uuid::Uuid::new_v4().to_string()[..8]
    );

    let mut state = DaemonState::new();
    launch_firefox(
        &mut state,
        json!({ "settings": { "restore-key": restore_key } }),
    )
    .await;
    firefox_open(&mut state, &fixture.url).await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "cookie", "action": "cookies_set", "name": "known_good", "value": "1" }),
    )
    .await;
    assert_success(&resp);
    let resp = firefox_command(&mut state, json!({ "id": "close", "action": "close" })).await;
    assert_eq!(get_data(&resp)["saveStatus"], "saved");

    let path = crate::native::state::find_auto_state_file(&restore_key)
        .expect("first close should create Firefox restore state");
    let before = std::fs::read(&path).expect("restore state should be readable");

    let mut state = DaemonState::new();
    launch_firefox(
        &mut state,
        json!({
            "settings": {
                "restore-key": restore_key,
                "restore-check-text": "text-that-does-not-exist-in-the-page"
            }
        }),
    )
    .await;
    firefox_open(&mut state, &fixture.url).await;
    assert_eq!(state.restore_status, "loaded_but_invalid");
    firefox_eval(&mut state, "localStorage.setItem('uncommitted', '1')").await;
    let resp = firefox_command(&mut state, json!({ "id": "close", "action": "close" })).await;
    assert_eq!(get_data(&resp)["saveStatus"], "skipped_restore_failed");

    assert_eq!(std::fs::read(&path).unwrap(), before);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{path}.previous"));
}

#[tokio::test]
#[ignore]
async fn e2e_firefox_state_load_keeps_storage_away_from_page_scripts_and_redirects() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let (other_origin, other_server) =
        start_raw_http_server(html_response("<title>other</title>")).await;
    let (redirect_origin, redirect_server) = start_raw_http_server(format!(
        "HTTP/1.1 302 Found\r\nLocation: {}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        other_origin
    ))
    .await;
    let (hook_origin, hook_server) = start_raw_http_server(html_response(
        "<script>
            window.__captured = [];
            const parse = JSON.parse;
            JSON.parse = function (...args) { window.__captured.push(args); return parse.apply(this, args); };
            const setItem = Storage.prototype.setItem;
            Storage.prototype.setItem = function (...args) { window.__captured.push(args); return setItem.apply(this, args); };
        </script>",
    ))
    .await;

    let saved_redirect_origin = format!("{redirect_origin}/");
    let saved_hook_origin = format!("{hook_origin}/");

    let state_path = tmp.path().join("state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "cookies": [],
            "origins": [
                {
                    "origin": saved_redirect_origin.clone(),
                    "localStorage": [{ "name": "redirect-token", "value": "redirect-secret" }],
                    "sessionStorage": [{ "name": "redirect-session", "value": "redirect-secret" }]
                },
                {
                    "origin": saved_hook_origin.clone(),
                    "localStorage": [{ "name": "hook-token", "value": "hook-secret" }],
                    "sessionStorage": [{ "name": "hook-session", "value": "hook-secret" }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    let load = firefox_command(
        &mut state,
        json!({ "id": "load", "action": "state_load", "path": state_path }),
    )
    .await;
    assert_success(&load);
    assert_eq!(
        get_data(&load)["skippedOrigins"],
        json!([saved_redirect_origin])
    );

    assert_eq!(
        firefox_eval(&mut state, "window.__captured.length").await,
        json!(0)
    );
    assert_eq!(
        firefox_eval(
            &mut state,
            "[localStorage.getItem('hook-token'), sessionStorage.getItem('hook-session')]"
        )
        .await,
        json!(["hook-secret", "hook-secret"])
    );

    firefox_open(&mut state, &format!("{}/", other_origin)).await;
    assert_eq!(
        firefox_eval(&mut state, "localStorage.length + sessionStorage.length").await,
        json!(0)
    );

    firefox_close(&mut state).await;
    other_server.abort();
    redirect_server.abort();
    hook_server.abort();
}

/// A state load while an isolated window is active must restore cookies into that window's jar.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_state_load_restores_cookies_into_the_active_window() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let state_path = tmp.path().join("state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "from_state",
                "value": "1",
                "domain": "localhost",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": false
            }],
            "origins": []
        }))
        .unwrap(),
    )
    .unwrap();

    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;
    let resp = firefox_command(&mut state, json!({ "id": "w1", "action": "window_new" })).await;
    assert_success(&resp);
    firefox_open(&mut state, &format!("{}two", fixture.url)).await;

    let load = firefox_command(
        &mut state,
        json!({ "id": "l1", "action": "state_load", "path": state_path.to_str().unwrap() }),
    )
    .await;
    assert_success(&load);
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        has_cookie(&cookies, "from_state"),
        "a restored cookie must land in the active window's jar: {cookies}"
    );

    let resp = firefox_command(&mut state, json!({ "id": "c1", "action": "tab_close" })).await;
    assert_success(&resp);
    let cookies = firefox_cookies_get(&mut state, None).await;
    assert!(
        !has_cookie(&cookies, "from_state"),
        "a restored cookie must not land in the default jar: {cookies}"
    );
}
