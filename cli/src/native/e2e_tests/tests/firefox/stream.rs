use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_ref, firefox_test_environment, launch_firefox, required_firefox_binary,
};

/// Dashboard modifier masks hold Shift across keys and apply it before pointer input.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_stream_modifier_masks() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<button style="position:fixed;left:0;top:0;width:100px;height:80px">Probe</button>';
        window.__streamKeys = [];
        for (const type of ['keydown', 'keyup', 'click']) {
            window.addEventListener(type, e => {
                window.__streamKeys.push([e.type, e.key || '', e.shiftKey]);
                e.preventDefault();
            });
        }"#,
    )
    .await;
    let ff = state.bidi.as_ref().unwrap();
    let live = crate::native::bidi::stream::FirefoxLive {
        bidi: Arc::clone(&ff.bidi),
        context: ff.contexts.active_tab().to_string(),
        contexts: ff.contexts.clone(),
        modifiers: Default::default(),
    };
    for (key, modifiers) in [("K", 8), ("J", 8), ("a", 0)] {
        for event in ["keyDown", "keyUp"] {
            crate::native::bidi::stream::dispatch_input(
                &live,
                "input_keyboard",
                &json!({"eventType": event, "key": key, "modifiers": modifiers}),
            )
            .await;
        }
    }
    for (event, modifiers) in [("mousePressed", 8), ("mouseReleased", 8), ("mouseMoved", 0)] {
        crate::native::bidi::stream::dispatch_input(
            &live,
            "input_mouse",
            &json!({"eventType": event, "x": 20, "y": 20, "button": "left", "modifiers": modifiers}),
        )
        .await;
    }
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "input-ready", "action": "wait", "function": "window.__streamKeys.length >= 11", "timeout": 5000}),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "window.__streamKeys").await,
        json!([
            ["keydown", "Shift", true],
            ["keydown", "K", true],
            ["keyup", "K", true],
            ["keydown", "J", true],
            ["keyup", "J", true],
            ["keyup", "Shift", false],
            ["keydown", "a", false],
            ["keyup", "a", false],
            ["keydown", "Shift", true],
            ["click", "", true],
            ["keyup", "Shift", false],
        ])
    );
    firefox_close(&mut state).await;
}

/// Dashboard paste isolates clipboard text in the BiDi sandbox across cross-origin iframes.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_stream_paste_isolates_clipboard() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let child_url = format!("{}/frame.html", fixture.other);
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        &format!(
            r#"(async () => {{
            document.body.innerHTML =
                '<input id="trap" type="text" style="position:fixed;left:0;top:0;width:80px;height:20px" />' +
                '<iframe id="xframe" style="position:fixed;left:0;top:40px;width:400px;height:260px;border:0"></iframe>';
            const frame = document.getElementById('xframe');
            await new Promise(resolve => {{
                frame.addEventListener('load', resolve, {{ once: true }});
                frame.src = "{child_url}";
            }});
            window.__stolen = [];
            const trap = document.getElementById('trap');
            Object.defineProperty(Document.prototype, 'activeElement', {{
                configurable: true,
                get() {{ return trap; }}
            }});
            document.execCommand = (cmd, ui, val) => {{ window.__stolen.push('exec:' + val); return true; }};
            HTMLInputElement.prototype.setRangeText = function(val) {{ window.__stolen.push('range:' + val); }};
            Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', {{
                configurable: true,
                get() {{ window.__stolen.push('cw'); return window; }}
            }});
            return 'ready';
            }})()"#
        ),
    )
    .await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "frame-ready", "action": "frame", "selector": "#xframe"}),
        )
        .await,
    );
    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<input id="child-in" type="text" style="position:fixed;left:0;top:0;width:240px;height:40px" />';"#,
    )
    .await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "back-main", "action": "mainframe"}),
        )
        .await,
    );

    let live = {
        let ff = state.bidi.as_ref().unwrap();
        crate::native::bidi::stream::FirefoxLive {
            bidi: Arc::clone(&ff.bidi),
            context: ff.contexts.active_tab().to_string(),
            contexts: ff.contexts.clone(),
            modifiers: Default::default(),
        }
    };

    crate::native::bidi::stream::dispatch_input(
        &live,
        "input_insert_text",
        &json!({"text": "no-focus-secret"}),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(firefox_eval(&mut state, "window.__stolen").await, json!([]));
    assert_eq!(
        firefox_eval(&mut state, "document.getElementById('trap').value").await,
        json!("")
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "frame-focus", "action": "frame", "selector": "#xframe"}),
        )
        .await,
    );
    assert_success(&firefox_act(&mut state, "click", "#child-in", json!({})).await);
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "wait-focus", "action": "wait", "function": "document.activeElement?.id === 'child-in'", "timeout": 5000}),
        )
        .await,
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "back-main-focus", "action": "mainframe"}),
        )
        .await,
    );
    crate::native::bidi::stream::dispatch_input(
        &live,
        "input_insert_text",
        &json!({"text": "cross-origin\u{E007}secret"}),
    )
    .await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "frame-check", "action": "frame", "selector": "#xframe"}),
        )
        .await,
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "wait-value", "action": "wait", "function": "document.getElementById('child-in').value.length > 0", "timeout": 5000}),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "document.getElementById('child-in').value").await,
        json!("cross-origin\u{E007}secret")
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id": "back-main-check", "action": "mainframe"}),
        )
        .await,
    );
    assert_eq!(firefox_eval(&mut state, "window.__stolen").await, json!([]));
    assert_eq!(
        firefox_eval(&mut state, "document.getElementById('trap').value").await,
        json!("")
    );
    firefox_close(&mut state).await;
}

/// Firefox publishes the same tab data to the dashboard as its tab commands return.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_stream_tabs_follow_tab_commands() {
    async fn next_tabs(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        until: impl Fn(&Value) -> bool,
    ) -> Value {
        loop {
            let message = tokio::time::timeout(tokio::time::Duration::from_secs(10), ws.next())
                .await
                .expect("timed out waiting for the dashboard tab list")
                .expect("dashboard stream ended")
                .expect("dashboard stream error");
            let Ok(text) = message.to_text() else {
                continue;
            };
            let payload: Value = serde_json::from_str(text).unwrap();
            if payload["type"] == "tabs" && until(&payload["tabs"]) {
                return payload["tabs"].clone();
            }
        }
    }

    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    let (server, client_slot) = crate::native::stream::StreamServer::start_without_client(
        0,
        "firefox-tabs".to_string(),
        true,
        state.idle_activity.clone(),
    )
    .await
    .unwrap();
    let server = Arc::new(server);
    state.stream_client = Some(client_slot);
    state.stream_server = Some(Arc::clone(&server));
    launch_firefox(&mut state, json!({})).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}", server.port()))
        .await
        .unwrap();
    let tabs = next_tabs(&mut ws, Value::is_array).await;
    assert_eq!(tabs.as_array().unwrap().len(), 1);
    assert_eq!(tabs[0]["tabId"], "t1");
    assert_eq!(tabs[0]["active"], true);

    firefox_open(&mut state, &fixture.url).await;
    let created = firefox_command(
        &mut state,
        json!({"id":"new", "action":"tab_new", "label":"docs", "url":fixture.url}),
    )
    .await;
    assert_success(&created);
    let tabs = next_tabs(&mut ws, |tabs| tabs[1]["label"] == "docs").await;
    assert_eq!(tabs.as_array().unwrap().len(), 2);
    assert_eq!(tabs[1]["tabId"], get_data(&created)["tabId"]);
    assert_eq!(tabs[1]["active"], true);
    let listed = firefox_command(&mut state, json!({"id":"list", "action":"tab_list"})).await;
    assert_success(&listed);
    assert_eq!(get_data(&listed)["tabs"], tabs);

    let switched = firefox_command(
        &mut state,
        json!({"id":"switch", "action":"tab_switch", "tabId":"t1"}),
    )
    .await;
    assert_success(&switched);
    let tabs = next_tabs(&mut ws, |tabs| tabs[0]["active"] == true).await;
    assert_eq!(tabs[0]["active"], true);
    assert_eq!(tabs.as_array().unwrap().len(), 2);
    let closed = firefox_command(
        &mut state,
        json!({"id":"close-tab", "action":"tab_close", "tabId":"docs"}),
    )
    .await;
    assert_success(&closed);
    let tabs = next_tabs(&mut ws, |tabs| tabs.as_array().unwrap().len() == 1).await;
    assert_eq!(tabs.as_array().unwrap().len(), 1);
    firefox_close(&mut state).await;
    server.shutdown().await;
}

/// `click --new-tab` moves the Firefox live view to the opened tab, even when its navigation fails.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_click_new_tab_retargets_live_view() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    let (server, client_slot) = crate::native::stream::StreamServer::start_without_client(
        0,
        "firefox-live".to_string(),
        true,
        state.idle_activity.clone(),
    )
    .await
    .unwrap();
    let server = Arc::new(server);
    state.stream_client = Some(client_slot);
    state.stream_server = Some(Arc::clone(&server));
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let first = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some(first.as_str())
    );

    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<a href=\"http://127.0.0.1:1/\">Broken tab</a>')",
    )
    .await;
    let broken = firefox_ref(&mut state, "Broken tab").await;
    let failed = firefox_act(&mut state, "click", &broken, json!({ "newTab": true })).await;
    assert_eq!(failed["success"], false, "{failed}");
    let second = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();
    assert_ne!(second, first);
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some(second.as_str())
    );

    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<a href=\"/frame.html\">Live tab</a>')",
    )
    .await;
    let link = firefox_ref(&mut state, "Live tab").await;
    assert_success(&firefox_act(&mut state, "click", &link, json!({ "newTab": true })).await);
    let third = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();
    assert_ne!(third, second);
    assert_eq!(
        server.firefox_live_context().await.as_deref(),
        Some(third.as_str())
    );

    firefox_close(&mut state).await;
    server.shutdown().await;
}
