mod input;
mod storage;
mod tabs;

use super::{element_is_gone, execute, DaemonState, WebDriverSession};
use crate::native::test_wire::{spawn_http, spawn_scripted_http, HttpReply};
use crate::native::webdriver::client::WebDriverClient;
use crate::session_settings::{Key, MemStore, Running};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// A Classic session whose driver answers from `port` and already has a session id.
fn classic_state(port: u16) -> DaemonState {
    state_with_classic_session(classic_session(port))
}

fn state_with_classic_session(session: WebDriverSession) -> DaemonState {
    let mut state = DaemonState::with_store(Running::defaults(), Arc::new(MemStore::default()));
    // A persisted binding for the ambient session is unrelated to this mock driver.
    state.pin_tab = false;
    state.settings.put_back(Key::PinTab, None);
    state.webdriver = Some(session);
    state
}

fn classic_session(port: u16) -> WebDriverSession {
    WebDriverSession::new(WebDriverClient::new_stub_with_session(
        port,
        "classic".to_string(),
    ))
}

/// A page that loses an element or its frame reports that as a gone element.
#[test]
fn a_gone_probe_is_recognized() {
    for code in [
        "stale element reference: gone",
        "no such element: gone",
        "no such frame: gone",
    ] {
        assert!(element_is_gone(code));
    }
    assert!(!element_is_gone("javascript error: boom"));
}

/// Classic has no network-idle signal, and both spellings of the wait say so.
#[tokio::test]
async fn classic_load_state_networkidle_stays_unsupported() {
    let server = spawn_scripted_http([]).await;
    let mut state = classic_state(server.port);
    for (action, cmd) in [
        ("waitforloadstate", json!({ "state": "networkidle" })),
        ("wait", json!({ "loadState": "networkidle" })),
    ] {
        let error = execute(action, &cmd, &mut state).await.unwrap_err();
        assert_eq!(
            error, "wait --load networkidle is not supported over WebDriver Classic",
            "{action}"
        );
    }
    assert!(server.requests().is_empty());
}

/// A load-state wait that never sees the document finish names the state it waited for.
#[tokio::test]
async fn classic_load_state_timeout_names_the_state() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":{"matched":false}}"#)).await;
    let mut state = classic_state(server.port);
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        execute(
            "waitforloadstate",
            &json!({ "state": "load", "timeout": 150 }),
            &mut state,
        ),
    )
    .await
    .expect("wait must honor its deadline")
    .expect_err("the document never finishes loading");
    assert_eq!(error, "Timed out after 150ms waiting for load state 'load'");
    assert!(server.requests().iter().any(|request| {
        request.method == "POST" && request.path == "/session/classic/execute/sync"
    }));
}

/// URL assets wait for the async script result; inline content runs synchronously.
#[tokio::test]
async fn add_asset_uses_the_driver_result_for_url_loads() {
    let script = "https://cdn.example.test/a.js";
    let stylesheet = "https://cdn.example.test/a.css";
    let inline = "window.x = 1;";
    let server = spawn_scripted_http([
        HttpReply::json(r#"{"value":{"ok":true}}"#),
        HttpReply::json(r#"{"value":{"ok":false,"error":"network down"}}"#),
        HttpReply::json(r#"{"value":null}"#),
    ])
    .await;
    let mut state = classic_state(server.port);
    let added = json!({ "added": true });
    assert_eq!(
        execute("addscript", &json!({ "url": script }), &mut state)
            .await
            .unwrap(),
        added
    );
    assert_eq!(
        execute("addstyle", &json!({ "url": stylesheet }), &mut state)
            .await
            .unwrap_err(),
        format!("Failed to load {stylesheet}: network down")
    );
    assert_eq!(
        execute("addscript", &json!({ "content": inline }), &mut state)
            .await
            .unwrap(),
        added
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for (request, (mode, input)) in
        requests
            .iter()
            .zip([("async", script), ("async", stylesheet), ("sync", inline)])
    {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, format!("/session/classic/execute/{mode}"));
        assert_eq!(request.body["args"], json!([input]));
    }
}

#[tokio::test]
#[ignore = "launches a real Chrome browser"]
async fn e2e_classic_asset_callbacks_and_element_scroll() {
    use crate::native::browser::{BrowserManager, WaitUntil};
    use crate::native::cdp::chrome::LaunchOptions;
    use base64::{engine::general_purpose::STANDARD, Engine};

    let (_, scroll) = input::selector_scroll_fixture().await;
    let pending = Default::default();
    let mut browser =
        BrowserManager::launch(LaunchOptions::default(), Some("chrome"), false, &pending)
            .await
            .expect("launch an owned headless Chrome");
    let data_url = |mime: &str, body: &str| format!("data:{mime};base64,{}", STANDARD.encode(body));
    let page = data_url(
        "text/html",
        r#"<!doctype html><div id="panel" style="height:50px;overflow:auto">
            <div style="height:85px"></div></div><div style="height:200vh"></div>"#,
    );
    browser
        .navigate(&page, WaitUntil::Load, 5_000)
        .await
        .unwrap();

    for (kind, url, reason, read_effect, effect) in [
        (
            "script",
            data_url("text/javascript", "window.classicAsset = 42"),
            "the script did not load",
            "window.classicAsset",
            json!(42),
        ),
        (
            "style",
            data_url("text/css", "#panel { color: rgb(1, 2, 3); }"),
            "the stylesheet did not load",
            "getComputedStyle(document.getElementById('panel')).color",
            json!("rgb(1, 2, 3)"),
        ),
    ] {
        let script = super::asset_script(kind, true);
        for (url, expected) in [
            (url.as_str(), json!({ "ok": true })),
            ("data:;base64,!", json!({ "ok": false, "error": reason })),
        ] {
            let url = json!(url);
            let expr = format!(
                "new Promise(resolve => {{
                    (function () {{ {script} }})({url}, callback => {{
                        resolve({{ callback, effect: callback.ok ? ({read_effect}) : null }});
                    }});
                }})"
            );
            let result =
                tokio::time::timeout(Duration::from_secs(5), browser.evaluate(&expr, None))
                    .await
                    .unwrap_or_else(|_| panic!("{kind} callback timed out for {url}"))
                    .unwrap();
            assert_eq!(result["callback"], expected, "{kind} callback for {url}");
            if expected["ok"] == true {
                assert_eq!(
                    result["effect"], effect,
                    "{kind} effect at the load callback"
                );
            }
        }
    }

    // Replace the wire element reference with its DOM node, leaving the emitted script and other arguments untouched.
    let script = scroll.body["script"].as_str().unwrap();
    let args = json!(&scroll.body["args"].as_array().unwrap()[1..]);
    let expr = format!(
        "(() => {{
            const panel = document.getElementById('panel');
            const outcome = (function () {{ {script} }})(panel, ...{args});
            return {{ outcome, panelY: panel.scrollTop, pageY: window.scrollY }};
        }})()"
    );
    assert_eq!(
        browser.evaluate(&expr, None).await.unwrap(),
        json!({ "outcome": { "scrolled": true, "x": 0, "y": 35 }, "panelY": 35, "pageY": 0 })
    );
    browser.close().await.unwrap();
}
