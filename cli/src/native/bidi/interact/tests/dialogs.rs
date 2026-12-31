use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::super::{click, dialog, hold_release, input_mouse, mouseup, release_pending};
use super::{
    connected, frame_tree, hop_reply, input_requests, input_steps, located, located_at, maps,
    plain_hop, recording_session, released_action, state_with_refs, target_in, viewport_reply,
    RecordedRequests,
};
use crate::native::actions::{DaemonState, PendingDialog};
use crate::native::bidi::contexts::Contexts;
use crate::native::bidi::session::tests::{
    fake_session_with, fake_session_with_replies, FakeReply,
};
use crate::native::bidi::session::BidiSession;
use crate::native::bidi::target::IN_DOCUMENT_JS;
use crate::native::interaction::PendingRelease;
use crate::native::pointer::{Modifiers, MouseButton};

const LOCAL_POINT: (f64, f64) = (40.0, 50.0);
const OWNER_POINT: (f64, f64) = (140.0, 250.0);

#[derive(Debug)]
struct SentRequest {
    method: String,
    context: String,
    point: (f64, f64),
}

fn held_release(tab: &str, context: &str, button: MouseButton) -> PendingRelease {
    PendingRelease {
        session_id: context.to_string(),
        owner_tab: Some(tab.to_string()),
        blocked: true,
        owner_position: OWNER_POINT,
        x: LOCAL_POINT.0,
        y: LOCAL_POINT.1,
        button: Some(button),
        click_count: 1,
        modifiers: Modifiers::default(),
    }
}

fn unblocked(tab: &str, context: &str, button: MouseButton) -> Option<PendingRelease> {
    let mut release = held_release(tab, context, button);
    release.blocked = false;
    Some(release)
}

/// The event Firefox sends when a `confirm` prompt opens in `context`.
fn prompt_event(context: &str) -> Value {
    json!({
        "type": "event",
        "method": "browsingContext.userPromptOpened",
        "params": { "context": context, "type": "confirm", "message": "sure?" },
    })
}

/// The prompt the daemon tracks for `context`.
fn pending_prompt(context: &str) -> PendingDialog {
    PendingDialog {
        dialog_type: "confirm".into(),
        message: "sure?".into(),
        session_id: Some(context.into()),
        owner_context: Some(context.into()),
        ..Default::default()
    }
}

/// True when one of the recorded requests carries `step`.
fn sent_step(requests: &RecordedRequests, step: &str) -> bool {
    input_requests(requests)
        .iter()
        .any(|request| input_steps(request).iter().any(|name| name == step))
}

/// The last recorded request that carries `step`.
fn request_with(requests: &RecordedRequests, step: &str) -> Option<Value> {
    input_requests(requests)
        .into_iter()
        .rev()
        .find(|request| input_steps(request).iter().any(|name| name == step))
}

/// A session where clicking one element opens a prompt at the `prompt_on` input step and leaves
/// that command unanswered. Every request is recorded.
async fn clicking_session(prompt_on: &'static str) -> (DaemonState, RecordedRequests) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let events: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>> =
        Arc::new(Mutex::new(None));
    let sender = events.clone();
    let (mut ff, tx, _calls) = fake_session_with_replies(move |request| {
        recorded.lock().unwrap().push(request.clone());
        let params = &request["params"];
        let function = params["functionDeclaration"].as_str().unwrap_or_default();
        match request["method"].as_str() {
            Some("browsingContext.getTree") => FakeReply::Result(json!({
                "contexts": [{ "context": "ctx-active", "url": "https://example.test/" }]
            })),
            Some("script.callFunction") if params["this"]["sharedId"].as_str().is_some() => {
                FakeReply::Result(located_at(LOCAL_POINT, None))
            }
            Some("script.callFunction") if function.contains("innerWidth") => {
                FakeReply::Result(viewport_reply())
            }
            Some("script.callFunction") => FakeReply::Result(json!({
                "type": "success",
                "result": { "type": "node", "sharedId": "sid-1" }
            })),
            Some("input.performActions") => {
                if input_steps(request).iter().any(|step| step == prompt_on) {
                    if let Some(tx) = sender.lock().unwrap().as_ref() {
                        tx.send(prompt_event("ctx-active")).unwrap();
                    }
                    return FakeReply::Silent;
                }
                FakeReply::Result(json!({}))
            }
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    *events.lock().unwrap() = Some(tx);
    ff.contexts = Contexts::from_tree(&json!({
        "contexts": [{ "context": "ctx-active", "url": "https://example.test/" }]
    }))
    .unwrap();
    ff.contexts.activate("ctx-active");
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    (state, requests)
}

/// A BiDi session that answers `input.performActions` aimed at `release_error_context` (every
/// one when it is `None`) with `release_error` and every other command with `prompt_error`,
/// recording each request's method, context and pointer point.
async fn session_answering(
    prompt_error: Option<&'static str>,
    release_error: Option<&'static str>,
    release_error_context: Option<&'static str>,
) -> (BidiSession, Arc<Mutex<Vec<SentRequest>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let (ff, _tx, _calls) = fake_session_with_replies(move |request| {
        let method = request["method"].as_str().unwrap_or_default().to_string();
        let context = request["params"]["context"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let action = &request["params"]["actions"][0]["actions"][0];
        log.lock().unwrap().push(SentRequest {
            method: method.clone(),
            context: context.clone(),
            point: (
                action["x"].as_f64().unwrap_or_default(),
                action["y"].as_f64().unwrap_or_default(),
            ),
        });
        let failure = match (method.as_str(), release_error_context) {
            ("input.performActions", Some(only)) if only != context => None,
            ("input.performActions", _) => release_error,
            _ => prompt_error,
        };
        match failure {
            Some(code) => FakeReply::Error {
                error: code,
                message: "test",
            },
            None => FakeReply::Result(json!({})),
        }
    })
    .await;
    (ff, sent)
}

#[tokio::test]
async fn dialog_reports_and_dismisses_the_pending_prompt() {
    let (mut state, calls, _requests) = state_with_refs(connected).await;
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "prompt".into(),
        message: "name?".into(),
        default_prompt: Some("Ada".into()),
        session_id: Some("ctx-active".into()),
        ..Default::default()
    });

    assert_eq!(
        dialog(&json!({ "response": "status" }), &mut state)
            .await
            .unwrap(),
        json!({
            "hasDialog": true,
            "type": "prompt",
            "message": "name?",
            "defaultPrompt": "Ada",
        })
    );
    assert_eq!(
        dialog(
            &json!({ "response": "dismiss", "promptText": "Bob" }),
            &mut state
        )
        .await
        .unwrap(),
        json!({ "handled": true, "accepted": false })
    );

    assert!(state.pending_dialog.is_none());
    assert_eq!(*calls.lock().unwrap(), ["browsingContext.handleUserPrompt"]);
}

#[tokio::test]
async fn dialog_targets_the_tab_that_opened_the_prompt() {
    let (mut state, requests) = recording_session().await;
    state.bidi.as_mut().unwrap().contexts.activate("ctx-active");
    state.pending_dialog = Some(PendingDialog {
        dialog_type: "confirm".into(),
        message: "sure?".into(),
        session_id: Some("ctx-other".into()),
        ..Default::default()
    });

    dialog(&json!({ "response": "accept" }), &mut state)
        .await
        .unwrap();

    let params = requests
        .lock()
        .unwrap()
        .iter()
        .find(|request| request["method"] == "browsingContext.handleUserPrompt")
        .map(|request| request["params"].clone())
        .expect("the prompt command is sent");
    assert_eq!(params["context"], "ctx-other");
    assert!(state.pending_dialog.is_none());
}

#[tokio::test]
async fn modified_click_releases_modifiers_on_parent_tab_when_iframe_is_removed() {
    let key_up_contexts = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = key_up_contexts.clone();
    let (mut ff, _tx, _calls) = fake_session_with_replies(move |request| {
        let params = &request["params"];
        match request["method"].as_str() {
            Some("browsingContext.getTree") => FakeReply::Result(json!({
                "contexts": [{ "context": "ctx-tab", "children": [{ "context": "ctx-iframe" }] }]
            })),
            Some("browsingContext.locateNodes") => FakeReply::Result(json!({
                "nodes": [{ "sharedId": "frame" }]
            })),
            Some("script.callFunction") if params["this"]["sharedId"] == "frame" => {
                FakeReply::Result(hop_reply(plain_hop(), false))
            }
            Some("script.callFunction")
                if params.get("this").is_none()
                    && params["functionDeclaration"]
                        .as_str()
                        .is_some_and(|source| source.contains("innerWidth")) =>
            {
                FakeReply::Result(viewport_reply())
            }
            Some("script.callFunction") if params.get("this").is_none() => {
                FakeReply::Result(json!({
                    "type": "success",
                    "result": { "type": "node", "sharedId": "iframe-btn" }
                }))
            }
            Some("script.callFunction") => FakeReply::Result(located_at((10.0, 12.0), None)),
            Some("input.performActions") => {
                let context = request["params"]["context"].as_str().unwrap_or("");
                if input_steps(request).iter().any(|step| step == "keyUp") {
                    recorded.lock().unwrap().push(context.to_string());
                    if context == "ctx-iframe" {
                        return FakeReply::Error {
                            error: "no such frame",
                            message: "frame was removed",
                        };
                    }
                }
                FakeReply::Result(json!({}))
            }
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    ff.contexts = Contexts::from_tree(&json!({
        "contexts": [{
            "context": "ctx-tab",
            "url": "https://example.test/",
            "children": [{
                "context": "ctx-iframe",
                "url": "https://example.test/frame",
                "children": []
            }]
        }]
    }))
    .unwrap();
    ff.contexts.activate("ctx-iframe");
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    let result = click(
        &json!({ "selector": "#close-iframe", "modifiers": 8 }),
        &mut state,
    )
    .await
    .unwrap();

    assert_eq!(result, json!({ "clicked": "#close-iframe" }));
    assert_eq!(*key_up_contexts.lock().unwrap(), ["ctx-iframe", "ctx-tab"]);
}

#[tokio::test]
async fn modified_click_opening_prompt_on_pointer_up_returns_dialog_opened_and_defers_key_up() {
    let (mut state, requests) = clicking_session("pointerUp").await;

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        click(
            &json!({ "selector": "#dialog", "modifiers": 8 }),
            &mut state,
        ),
    )
    .await
    .expect("a modified click must not wait for the prompt")
    .unwrap();

    assert_eq!(
        result,
        json!({ "clicked": "#dialog", "dialogOpened": true })
    );
    let hold = state
        .pending_pointer_release
        .as_ref()
        .expect("the held shift waits for the prompt");
    assert!(hold.button.is_none(), "the button was already released");
    assert_eq!(hold.modifiers, Modifiers::parse_list("shift").unwrap());
    assert!(
        !sent_step(&requests, "keyUp"),
        "no key release may be sent while the prompt is open"
    );

    state.pending_dialog = Some(pending_prompt("ctx-active"));
    dialog(&json!({ "response": "accept" }), &mut state)
        .await
        .unwrap();

    assert!(state.pending_pointer_release.is_none());
    let release = request_with(&requests, "keyUp").expect("the shift is released");
    assert_eq!(release["params"]["context"], "ctx-active");
    assert_eq!(
        release["params"]["actions"],
        json!([{
            "type": "key",
            "id": "key",
            "actions": [{ "type": "keyUp", "value": "\u{E008}" }],
        }])
    );
}

#[tokio::test]
async fn modified_click_opening_prompt_on_pointer_down_releases_button_and_modifiers_after_dialog()
{
    let (mut state, requests) = clicking_session("pointerDown").await;

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        click(
            &json!({ "selector": "#dialog", "modifiers": 8 }),
            &mut state,
        ),
    )
    .await
    .expect("a modified click must not wait for the prompt")
    .unwrap();

    assert_eq!(
        result,
        json!({ "clicked": "#dialog", "dialogOpened": true })
    );
    let hold = state
        .pending_pointer_release
        .as_ref()
        .expect("the press waits for the prompt");
    assert_eq!(hold.button, Some(MouseButton::Left));
    assert_eq!(hold.modifiers, Modifiers::parse_list("shift").unwrap());
    assert_eq!(state.mouse_state.buttons, 1);

    state.pending_dialog = Some(pending_prompt("ctx-active"));
    dialog(&json!({ "response": "accept" }), &mut state)
        .await
        .unwrap();

    assert!(state.pending_pointer_release.is_none());
    assert_eq!(state.mouse_state.buttons, 0);
    let release = request_with(&requests, "keyUp").expect("the press and shift are released");
    let actions = release["params"]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["type"], "pointer");
    assert_eq!(
        actions[0]["actions"][1],
        json!({ "type": "pointerUp", "button": 0 })
    );
    assert_eq!(
        actions[1]["actions"],
        json!([
            { "type": "pause", "duration": 0 },
            { "type": "pause", "duration": 0 },
            { "type": "keyUp", "value": "\u{E008}" },
        ])
    );
}

#[tokio::test]
async fn hold_modifiers_opening_prompt_defers_release_without_clicking() {
    let (mut state, requests) = clicking_session("keyDown").await;

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        click(
            &json!({ "selector": "#dialog", "modifiers": 8 }),
            &mut state,
        ),
    )
    .await
    .expect("a modified click must not wait for the prompt")
    .unwrap();

    assert_eq!(
        result,
        json!({ "clicked": "#dialog", "dialogOpened": true })
    );
    assert!(
        !sent_step(&requests, "pointerDown") && !sent_step(&requests, "pointerUp"),
        "the click must not be pressed once a prompt took the key down"
    );
    let hold = state
        .pending_pointer_release
        .as_ref()
        .expect("the held shift waits for the prompt");
    assert!(hold.button.is_none(), "no button was pressed");
    assert_eq!(hold.modifiers, Modifiers::parse_list("shift").unwrap());
}

#[tokio::test]
async fn input_mouse_defers_modifier_release_when_prompt_opens() {
    let (mut state, requests) = clicking_session("pointerDown").await;
    state.mouse_state.x = 10.0;
    state.mouse_state.y = 20.0;

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        input_mouse(
            &json!({ "type": "mousePressed", "x": 40, "y": 50, "modifiers": 8 }),
            &mut state,
        ),
    )
    .await
    .expect("a modified raw press must not wait for the prompt")
    .unwrap();

    assert_eq!(result, json!({ "dispatched": "mousePressed" }));
    let hold = state
        .pending_pointer_release
        .as_ref()
        .expect("the press and shift wait for the prompt");
    assert_eq!(hold.button, Some(MouseButton::Left));
    assert_eq!(hold.modifiers, Modifiers::parse_list("shift").unwrap());
    assert_eq!(state.mouse_state.buttons, 1);
    assert!(
        !sent_step(&requests, "keyUp"),
        "no key release may be sent while the prompt is open"
    );
}

#[tokio::test]
async fn a_gone_prompt_still_releases_the_button_it_left_held() {
    let (ff, sent) = session_answering(Some("no such alert"), None, None).await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state.pending_dialog = Some(pending_prompt("ctx-active"));
    state.pending_pointer_release =
        Some(held_release("ctx-active", "ctx-active", MouseButton::Right));
    state.mouse_state.buttons = 3;

    let error = dialog(&json!({ "response": "accept" }), &mut state)
        .await
        .unwrap_err();

    assert!(error.contains("no such alert"), "{error}");
    assert!(state.pending_dialog.is_none());
    assert!(state.pending_pointer_release.is_none());
    assert_eq!(state.mouse_state.buttons, 1);
    assert!(
        sent.lock().unwrap().iter().any(|req| {
            req.method == "input.performActions"
                && req.context == "ctx-active"
                && req.point == OWNER_POINT
        }),
        "{sent:?}"
    );
}

#[tokio::test]
async fn an_unrelated_release_error_keeps_the_held_button() {
    for code in ["internal error", "no such alert"] {
        let (ff, sent) = session_answering(None, Some(code), None).await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        state.pending_dialog = Some(pending_prompt("ctx-active"));
        state.pending_pointer_release =
            Some(held_release("ctx-active", "ctx-active", MouseButton::Left));
        state.mouse_state.buttons = 1;

        dialog(&json!({ "response": "accept" }), &mut state)
            .await
            .unwrap();

        assert!(state.pending_dialog.is_none());
        assert!(state.pending_pointer_release.is_some(), "{code}");
        assert_eq!(state.mouse_state.buttons, 1);
        assert!(sent
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.method == "input.performActions"));
    }
}

#[tokio::test]
async fn an_unrelated_prompt_error_keeps_the_dialog_and_the_held_button() {
    let (ff, _sent) = session_answering(Some("internal error"), None, None).await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state.pending_dialog = Some(pending_prompt("ctx-active"));
    state.pending_pointer_release =
        Some(held_release("ctx-active", "ctx-active", MouseButton::Left));
    state.mouse_state.buttons = 1;

    let error = dialog(&json!({ "response": "accept" }), &mut state)
        .await
        .unwrap_err();

    assert!(error.contains("internal error"), "{error}");
    assert!(state.pending_dialog.is_some());
    assert!(state.pending_pointer_release.is_some());
    assert_eq!(state.mouse_state.buttons, 1);
}

#[tokio::test]
async fn a_release_whose_frame_is_gone_goes_to_its_tab() {
    let (mut state, requests) = recording_session().await;
    state.pending_pointer_release = unblocked("ctx-active", "ctx-frame", MouseButton::Right);
    state.mouse_state.buttons = 2;

    let (firefox, hold, buttons) = (
        &state.bidi,
        &mut state.pending_pointer_release,
        &mut state.mouse_state.buttons,
    );
    release_pending(firefox.as_ref().unwrap(), None, hold, buttons).await;

    assert!(state.pending_pointer_release.is_none());
    assert_eq!(state.mouse_state.buttons, 0);
    let released: Vec<(Value, Value, Value)> = input_requests(&requests)
        .into_iter()
        .map(|request| {
            let action = &request["params"]["actions"][0]["actions"][0];
            (
                request["params"]["context"].clone(),
                action["x"].clone(),
                action["y"].clone(),
            )
        })
        .collect();
    assert_eq!(
        released,
        [(
            json!("ctx-active"),
            json!(OWNER_POINT.0),
            json!(OWNER_POINT.1)
        )]
    );
}

#[tokio::test]
async fn a_held_button_dies_with_its_tab() {
    let (mut state, requests) = recording_session().await;
    state.pending_pointer_release = unblocked("ctx-closed", "ctx-closed", MouseButton::Left);
    state.mouse_state.buttons = 3;

    let (firefox, hold, buttons) = (
        &state.bidi,
        &mut state.pending_pointer_release,
        &mut state.mouse_state.buttons,
    );
    release_pending(firefox.as_ref().unwrap(), None, hold, buttons).await;

    assert!(state.pending_pointer_release.is_none());
    assert_eq!(state.mouse_state.buttons, 2);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_open_prompt_keeps_the_button_even_without_its_blocked_flag() {
    let (mut state, requests) = recording_session().await;
    state.pending_dialog = Some(pending_prompt("ctx-active"));
    state.pending_pointer_release = unblocked("ctx-active", "ctx-active", MouseButton::Left);
    state.mouse_state.buttons = 1;

    let (firefox, dialog, hold, buttons) = (
        &state.bidi,
        state.pending_dialog.as_ref(),
        &mut state.pending_pointer_release,
        &mut state.mouse_state.buttons,
    );
    release_pending(firefox.as_ref().unwrap(), dialog, hold, buttons).await;

    assert!(state.pending_pointer_release.is_some());
    assert_eq!(state.mouse_state.buttons, 1);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn release_pending_falls_back_to_owner_tab_when_frame_dies_before_send() {
    let shift = Modifiers::parse_list("shift").unwrap();
    for (label, button, modifiers, initial_buttons, check_points) in [
        (
            "button hold",
            Some(MouseButton::Right),
            Modifiers::default(),
            2,
            true,
        ),
        ("modifier-only hold", None, shift, 0, false),
    ] {
        let (mut ff, sent) =
            session_answering(None, Some("no such frame"), Some("ctx-frame")).await;
        ff.contexts
            .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        let mut hold = hold_release(
            "ctx-frame",
            "ctx-active",
            LOCAL_POINT,
            OWNER_POINT,
            button,
            modifiers,
        );
        hold.blocked = false;
        state.pending_pointer_release = Some(hold);
        state.mouse_state.buttons = initial_buttons;

        let (firefox, hold, buttons) = (
            &state.bidi,
            &mut state.pending_pointer_release,
            &mut state.mouse_state.buttons,
        );
        release_pending(firefox.as_ref().unwrap(), None, hold, buttons).await;

        assert!(state.pending_pointer_release.is_none(), "{label}");
        assert_eq!(state.mouse_state.buttons, 0, "{label}");
        let sent = sent.lock().unwrap();
        let released: Vec<(&str, (f64, f64))> = sent
            .iter()
            .filter(|req| req.method == "input.performActions")
            .map(|req| (req.context.as_str(), req.point))
            .collect();
        if check_points {
            assert_eq!(
                released,
                [("ctx-frame", LOCAL_POINT), ("ctx-active", OWNER_POINT)],
                "{label}"
            );
        } else {
            let contexts: Vec<&str> = released.iter().map(|(ctx, _)| *ctx).collect();
            assert_eq!(contexts, ["ctx-frame", "ctx-active"], "{label}");
        }
    }
}

/// A press inside a scaled frame that a prompt takes over records the frame's own point for a
/// release in the frame, and the top-level point the pointer state already holds for a release
/// in the tab.
#[tokio::test]
async fn a_scaled_frames_prompted_press_records_both_points() {
    let prompt = prompt_event("ctx-frame");
    let events: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>> =
        Arc::new(Mutex::new(None));
    let sender = events.clone();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let (mut ff, tx, _) = fake_session_with_replies(move |request| {
        captured.lock().unwrap().push(request.clone());
        let params = &request["params"];
        let function = params["functionDeclaration"].as_str().unwrap_or_default();
        match request["method"].as_str() {
            Some("input.performActions") => {
                if input_steps(request)
                    .iter()
                    .any(|step| step == "pointerDown")
                {
                    if let Some(tx) = sender.lock().unwrap().as_ref() {
                        tx.send(prompt.clone()).unwrap();
                    }
                    return FakeReply::Silent;
                }
                FakeReply::Result(json!({}))
            }
            Some("browsingContext.getTree") => FakeReply::Result(frame_tree()),
            Some("browsingContext.locateNodes") => {
                FakeReply::Result(json!({ "nodes": [{ "sharedId": "frame" }] }))
            }
            Some("script.callFunction") if function == IN_DOCUMENT_JS => {
                FakeReply::Result(connected(params))
            }
            Some("script.callFunction") if function == "() => document" => FakeReply::Result(
                json!({ "type": "success", "result": { "type": "node", "sharedId": "doc" } }),
            ),
            Some("script.callFunction") if params["this"]["sharedId"] == "frame" => {
                FakeReply::Result(hop_reply(
                    maps((5.0, 7.0), (2.0, 3.0), (85.0, 157.0)),
                    false,
                ))
            }
            Some("script.callFunction") if params["this"].is_null() => {
                FakeReply::Result(viewport_reply())
            }
            Some("script.callFunction") => FakeReply::Result(located(None)),
            _ => FakeReply::Result(json!({})),
        }
    })
    .await;
    *events.lock().unwrap() = Some(tx);
    ff.contexts
        .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
    ff.refs
        .insert(("ctx-active".into(), "sid-1".into(), "doc".into()), 7);
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state
        .ref_map
        .add_with_frame("e1".into(), Some(7), "button", "OK", None, None);
    target_in(&mut state, "ctx-frame");

    click(&json!({ "selector": "@e1" }), &mut state)
        .await
        .unwrap();

    let hold = state
        .pending_pointer_release
        .as_ref()
        .expect("the interrupted press leaves a hold");
    assert_eq!(hold.session_id, "ctx-frame");
    assert_eq!(hold.owner_tab.as_deref(), Some("ctx-active"));
    assert!(hold.blocked);
    assert_eq!(
        (hold.x, hold.y),
        (40.0, 50.0),
        "the frame's own point is the one a release in the frame takes"
    );
    assert_eq!(
        hold.owner_position,
        (85.0, 157.0),
        "the committed top-level point is the one a release in the tab takes"
    );

    state.pending_pointer_release.as_mut().unwrap().blocked = false;
    let (firefox, hold, buttons) = (
        &state.bidi,
        &mut state.pending_pointer_release,
        &mut state.mouse_state.buttons,
    );
    release_pending(firefox.as_ref().unwrap(), None, hold, buttons).await;

    assert!(state.pending_pointer_release.is_none());
    assert_eq!(state.mouse_state.buttons, 0);
    assert_eq!(
        released_action(&requests),
        (json!("ctx-frame"), (40.0, 50.0))
    );

    click(&json!({ "selector": "@e1" }), &mut state)
        .await
        .unwrap();
    state.bidi.as_mut().unwrap().contexts.remove("ctx-frame");
    state.pending_pointer_release.as_mut().unwrap().blocked = false;
    let (firefox, hold, buttons) = (
        &state.bidi,
        &mut state.pending_pointer_release,
        &mut state.mouse_state.buttons,
    );
    release_pending(firefox.as_ref().unwrap(), None, hold, buttons).await;

    assert!(state.pending_pointer_release.is_none());
    assert_eq!(
        released_action(&requests),
        (json!("ctx-active"), (85.0, 157.0))
    );
}

#[tokio::test]
async fn mouseup_in_another_tab_keeps_the_pending_release() {
    let (mut state, _requests) = recording_session().await;
    let ff = state.bidi.as_mut().unwrap();
    ff.contexts.record(&json!({"context": "ctx-second"}));
    ff.contexts.activate("ctx-second");
    state.pending_pointer_release =
        Some(held_release("ctx-active", "ctx-active", MouseButton::Left));
    state.mouse_state.buttons = 1;

    mouseup(&json!({}), &mut state).await.unwrap();

    assert_eq!(state.mouse_state.buttons, 1);
    assert_eq!(
        state.pending_pointer_release.as_ref().unwrap().owner_tab(),
        "ctx-active"
    );
}

#[tokio::test]
async fn dialog_accept_releases_only_holds_owned_by_the_prompt() {
    for (label, prompt_ctx, hold_tab, hold_ctx, releases) in [
        (
            "prompt in another tab",
            "ctx-active",
            "ctx-second",
            "ctx-second",
            false,
        ),
        (
            "prompt in parent tab",
            "ctx-active",
            "ctx-active",
            "ctx-frame",
            true,
        ),
        (
            "prompt in sibling frame",
            "ctx-other",
            "ctx-active",
            "ctx-frame",
            false,
        ),
    ] {
        let (mut state, requests) = recording_session().await;
        {
            let ff = state.bidi.as_mut().unwrap();
            ff.contexts.record(&json!({ "context": "ctx-second" }));
            ff.contexts
                .record(&json!({ "context": "ctx-frame", "parent": "ctx-active" }));
            ff.contexts
                .record(&json!({ "context": "ctx-other", "parent": "ctx-active" }));
        }
        state.pending_dialog = Some(pending_prompt(prompt_ctx));
        state.pending_pointer_release = Some(held_release(hold_tab, hold_ctx, MouseButton::Left));
        state.mouse_state.buttons = 1;

        dialog(&json!({ "response": "accept" }), &mut state)
            .await
            .unwrap();

        assert!(state.pending_dialog.is_none(), "{label}");
        if releases {
            assert!(state.pending_pointer_release.is_none(), "{label}");
            assert_eq!(state.mouse_state.buttons, 0, "{label}");
            assert_eq!(
                released_action(&requests),
                (json!(hold_ctx), LOCAL_POINT),
                "{label}"
            );
        } else {
            assert!(state.pending_pointer_release.is_some(), "{label}");
            assert_eq!(state.mouse_state.buttons, 1, "{label}");
        }
    }
}

#[tokio::test]
async fn prompt_close_event_unblocks_only_matching_holds() {
    let close = |context: &str| {
        json!({
            "type": "event",
            "method": "browsingContext.userPromptClosed",
            "params": { "context": context },
        })
    };

    for (label, hold_ctx, tracked, close_ctx, should_unblock) in [
        (
            "tab hold ignores other context",
            "ctx-active",
            None,
            "ctx-other",
            false,
        ),
        (
            "tab hold unblocks on own close",
            "ctx-active",
            None,
            "ctx-active",
            true,
        ),
        (
            "frame hold ignores tracked sibling",
            "ctx-frame",
            Some("ctx-other"),
            "ctx-other",
            false,
        ),
        (
            "frame hold ignores tracked other tab",
            "ctx-frame",
            Some("ctx-two"),
            "ctx-two",
            false,
        ),
        (
            "frame hold ignores untracked sibling",
            "ctx-frame",
            None,
            "ctx-other",
            false,
        ),
        (
            "frame hold unblocks on tracked own frame",
            "ctx-frame",
            Some("ctx-frame"),
            "ctx-frame",
            true,
        ),
        (
            "frame hold unblocks on tracked parent tab",
            "ctx-frame",
            Some("ctx-active"),
            "ctx-active",
            true,
        ),
        (
            "frame hold unblocks on untracked own frame",
            "ctx-frame",
            None,
            "ctx-frame",
            true,
        ),
    ] {
        let (mut ff, tx, _) = fake_session_with(|_| json!({})).await;
        ff.contexts
            .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
        ff.contexts
            .record(&json!({"context": "ctx-other", "parent": "ctx-active"}));
        ff.contexts.record(&json!({"context": "ctx-two"}));
        let mut dialog = tracked.map(pending_prompt);
        let mut release = Some(held_release("ctx-active", hold_ctx, MouseButton::Left));

        tx.send(close(close_ctx)).unwrap();
        if should_unblock {
            tokio::time::timeout(Duration::from_secs(5), async {
                while release.as_ref().is_some_and(|hold| hold.blocked) {
                    ff.drain_events_with(&mut dialog, &mut release);
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(!release.as_ref().unwrap().blocked, "{label}");
        } else {
            for _ in 0..200 {
                ff.drain_events_with(&mut dialog, &mut release);
                tokio::task::yield_now().await;
            }
            assert!(release.as_ref().unwrap().blocked, "{label}");
        }
    }
}
