use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_ok,
    firefox_open, firefox_ref, firefox_test_environment, firefox_title, launch_firefox,
    required_firefox_binary,
};

/// A confirm() dialog is resolved with `dialog accept`.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_dialog() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let ask = firefox_ref(&mut state, "Ask").await;
    let resp = firefox_act(&mut state, "click", &ask, json!({})).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["dialogOpened"], true, "{resp}");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "d", "action": "dialog", "response": "accept" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(firefox_title(&mut state).await, "confirmed");

    firefox_eval(
        &mut state,
        "document.getElementById('go').addEventListener('mousedown', () => confirm('mousedown'), { once: true }); true",
    )
    .await;
    let go = firefox_ref(&mut state, "Go").await;
    let resp = firefox_act(&mut state, "click", &go, json!({})).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["dialogOpened"], true, "{resp}");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "release", "action": "dialog", "response": "dismiss" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.mouse_state.buttons, 0);
    assert_success(&firefox_act(&mut state, "click", &go, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "Hello");

    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<div id=drag-source draggable=true></div><div id=drag-target></div>'); document.querySelector('#drag-source').addEventListener('dragstart', () => confirm('drag')); true",
    )
    .await;
    let drag = firefox_command(
        &mut state,
        json!({"id":"dialog-drag", "action":"drag", "source":"#drag-source", "target":"#drag-target"}),
    )
    .await;
    assert_success(&drag);
    assert_eq!(get_data(&drag)["dragged"], false, "{drag}");
    assert_eq!(get_data(&drag)["dialogOpened"], true, "{drag}");
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "drag-dismiss", "action": "dialog", "response": "dismiss" }),
        )
        .await,
    );
    firefox_close(&mut state).await;
}

/// Alerts and beforeunload prompts are auto-accepted, so they never block the next command.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_auto_dialog() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let alert = firefox_ref(&mut state, "Alert").await;
    assert_success(&firefox_act(&mut state, "click", &alert, json!({})).await);
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));

    firefox_eval(&mut state, "window.onbeforeunload = () => 'leave?'").await;
    firefox_open(&mut state, &fixture.other).await;
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));

    let status = firefox_command(
        &mut state,
        json!({ "id": "d", "action": "dialog", "response": "status" }),
    )
    .await;
    assert_success(&status);
    assert_eq!(get_data(&status)["hasDialog"], false);
    firefox_close(&mut state).await;
}

/// A confirm() opened inside a cross-origin iframe stops the click promptly and dismisses.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_dialog() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let ask = firefox_ref(&mut state, "Frame ask").await;
    let resp = firefox_act(&mut state, "click", &ask, json!({})).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["dialogOpened"], true, "{resp}");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "d", "action": "dialog", "response": "dismiss" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["accepted"], false, "{resp}");

    assert_success(&firefox_act(&mut state, "frame", "iframe", json!({})).await);
    firefox_eval(
        &mut state,
        "document.querySelector('#input').addEventListener('input', () => confirm('typed'), { once: true })",
    )
    .await;
    for command in [
        json!({ "id": "dispatch", "action": "dispatch", "selector": "button:nth-of-type(2)", "event": "click" }),
        json!({ "id": "type", "action": "type", "selector": "#input", "text": "abc", "delay": 10 }),
    ] {
        assert_success(&firefox_command(&mut state, command).await);
        let resp = firefox_command(
            &mut state,
            json!({ "id": "dismiss", "action": "dialog", "response": "dismiss" }),
        )
        .await;
        assert_success(&resp);
    }
    assert_eq!(
        firefox_eval(&mut state, "document.querySelector('#input').value").await,
        "a"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_dialog_does_not_block_new_tab() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let owner_context = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();

    let ask = firefox_ref(&mut state, "Frame ask").await;
    let resp = firefox_act(&mut state, "click", &ask, json!({})).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["dialogOpened"], true, "{resp}");

    let resp = firefox_command(&mut state, json!({ "id": "new", "action": "tab_new" })).await;
    assert_success(&resp);
    let dialog = state.pending_dialog.as_ref().unwrap();
    assert_ne!(dialog.session_id.as_deref(), Some(owner_context.as_str()));
    assert_eq!(
        dialog.owner_context.as_deref(),
        Some(owner_context.as_str())
    );
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));

    let resp = firefox_command(
        &mut state,
        json!({ "id": "dismiss", "action": "dialog", "response": "dismiss" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["accepted"], false, "{resp}");
    let resp = firefox_command(&mut state, json!({ "id": "third", "action": "tab_new" })).await;
    assert_success(&resp);
    let opener_context = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();
    assert_eq!(
        firefox_eval(&mut state, "window.open('about:blank'); 'opened'").await,
        "opened"
    );
    for _ in 0..100 {
        state.drain_cdp_events_background().await.unwrap();
        if state.bidi.as_ref().unwrap().contexts.active_tab() != opener_context {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
    let popup_context = state
        .bidi
        .as_ref()
        .unwrap()
        .contexts
        .active_tab()
        .to_string();
    assert_ne!(popup_context, opener_context);
    assert_eq!(
        state.bidi.as_ref().unwrap().contexts.active(),
        popup_context
    );

    assert_eq!(firefox_eval(&mut state, "window.close(); 1").await, 1);
    for _ in 0..100 {
        state.drain_cdp_events_background().await.unwrap();
        if state.bidi.as_ref().unwrap().contexts.active_tab() == opener_context {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        state.bidi.as_ref().unwrap().contexts.active_tab(),
        opener_context
    );
    assert_eq!(
        state.bidi.as_ref().unwrap().contexts.active(),
        opener_context
    );
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, 2);

    assert_eq!(firefox_eval(&mut state, "window.close(); 1").await, 1);
    for _ in 0..100 {
        state.drain_cdp_events_background().await.unwrap();
        if state.bidi.as_ref().unwrap().contexts.active_tab() != opener_context {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, 2);
    let ff = state.bidi.as_ref().unwrap();
    assert_ne!(ff.contexts.active_tab(), opener_context);
    assert_eq!(ff.contexts.active(), ff.contexts.active_tab());
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_vanished_prompt_releases_the_held_button() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "document.body.innerHTML = '<button id=ask>Ask</button>'; window.ups = 0; window.answered = null; document.addEventListener('mouseup', () => ups++); document.getElementById('ask').onmousedown = () => { window.answered = confirm('Proceed?'); }; true",
    )
    .await;

    let ask = firefox_ref(&mut state, "Ask").await;
    let resp = firefox_act(&mut state, "click", &ask, json!({})).await;
    assert_eq!(get_data(&resp)["dialogOpened"], true, "{resp}");
    assert!(
        state.mouse_state.buttons != 0 && state.pending_pointer_release.is_some(),
        "the click keeps its button down and defers the pointer-up while the prompt is open"
    );

    let context = state
        .pending_dialog
        .as_ref()
        .and_then(|dialog| dialog.session_id.clone())
        .expect("the prompt must name the context that opened it");
    state
        .bidi
        .as_ref()
        .expect("Firefox must be running")
        .bidi
        .send(
            "browsingContext.handleUserPrompt",
            json!({ "context": context, "accept": false }),
        )
        .await
        .expect("the prompt must be dismissible over BiDi");

    let late = firefox_command(
        &mut state,
        json!({ "id": "late", "action": "dialog", "response": "dismiss" }),
    )
    .await;
    assert_eq!(
        (
            late["success"].clone(),
            state.mouse_state.buttons,
            state.pending_pointer_release.is_some()
        ),
        (json!(false), 0, false),
        "a prompt that vanished before the daemon dismissed it must still release the held button: {late}"
    );
    assert_eq!(
        firefox_eval(&mut state, "[answered, ups > 0]").await,
        json!([false, true]),
        "the page must resume and receive the deferred pointer-up"
    );

    let ask = firefox_ref(&mut state, "Ask").await;
    let resp = firefox_act(&mut state, "click", &ask, json!({})).await;
    assert_eq!(get_data(&resp)["dialogOpened"], true, "{resp}");
    let prompt_tab = state
        .pending_dialog
        .as_ref()
        .and_then(|dialog| dialog.owner_context.clone())
        .expect("the prompt must name its tab");
    assert_success(&firefox_command(&mut state, json!({ "id": "tab", "action": "tab_new" })).await);
    firefox_ok(
        &mut state,
        json!({ "id": "close", "action": "tab_close", "tabId": prompt_tab }),
    )
    .await;
    let tabs = firefox_command(&mut state, json!({ "id": "tabs", "action": "tab_list" })).await;
    assert_success(&tabs);
    assert_eq!(
        get_data(&tabs)["tabs"].as_array().map(Vec::len),
        Some(1),
        "{tabs}"
    );
    assert!(
        state.pending_dialog.is_none(),
        "destroying the tab that opened the prompt must drop the pending prompt"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_review_live_dialog_setting() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let context = state.bidi.as_ref().unwrap().contexts.active().to_string();
    let before = firefox_command(&mut state, json!({"id":"before", "action":"session_info"})).await;
    assert_success(&before);
    for disabled in [true, false] {
        let setting = if disabled { json!(true) } else { Value::Null };
        let changed = firefox_command(
            &mut state,
            json!({"id":"setting", "action":"url", "settings":{"no-auto-dialog":setting}}),
        )
        .await;
        assert_success(&changed);
        firefox_eval(
            &mut state,
            "setTimeout(() => alert('live setting'), 50); true",
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let status = firefox_command(
            &mut state,
            json!({"id":"status", "action":"dialog", "response":"status"}),
        )
        .await;
        assert_success(&status);
        assert_eq!(get_data(&status)["hasDialog"], disabled, "{status}");
        if disabled {
            assert_success(
                &firefox_command(
                    &mut state,
                    json!({"id":"enable", "action":"url", "settings":{"no-auto-dialog":null}}),
                )
                .await,
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let status = firefox_command(
                        &mut state,
                        json!({"id":"accepted", "action":"dialog", "response":"status"}),
                    )
                    .await;
                    assert_success(&status);
                    if get_data(&status)["hasDialog"] == false {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));
        let after =
            firefox_command(&mut state, json!({"id":"after", "action":"session_info"})).await;
        assert_eq!(
            get_data(&before)["launchHash"],
            get_data(&after)["launchHash"]
        );
        assert_eq!(state.bidi.as_ref().unwrap().contexts.active(), context);
    }
    firefox_eval(
        &mut state,
        "setTimeout(() => confirm('manual confirm'), 50); true",
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let status = firefox_command(
        &mut state,
        json!({"id":"confirm", "action":"dialog", "response":"status"}),
    )
    .await;
    assert_eq!(get_data(&status)["hasDialog"], true);
    assert_eq!(get_data(&status)["type"], "confirm");
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"dismiss", "action":"dialog", "response":"dismiss"}),
        )
        .await,
    );
    firefox_close(&mut state).await;
}
