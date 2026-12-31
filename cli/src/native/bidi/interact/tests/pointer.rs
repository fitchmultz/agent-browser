use serde_json::{json, Value};

use super::super::{
    click, drag, input_mouse, mouse, mousedown, mousemove, mouseup, prepare, swipe, wheel,
    PointerAction,
};
use super::{
    connected, dispatched_any, input_requests, input_steps, located, recording_session,
    state_with_refs,
};
use crate::native::actions::DaemonState;
use crate::native::bidi::session::tests::{
    fake_session_with_replies, fake_session_with_script, FakeReply,
};
use crate::native::bidi::target::{Target, IN_DOCUMENT_JS};

fn blocked(params: &Value) -> Value {
    if params["functionDeclaration"].as_str() == Some(IN_DOCUMENT_JS) {
        return json!({ "type": "success", "result": { "type": "boolean", "value": true } });
    }
    located(Some("div#overlay"))
}

fn disabled(params: &Value) -> Value {
    let mut result = located(None);
    if params["functionDeclaration"].as_str() != Some(IN_DOCUMENT_JS) {
        result["result"]["value"][2] = json!(["reason", {"type": "string", "value": "disabled"}]);
    }
    result
}

#[tokio::test]
async fn mousemove_honors_session_modes_overrides_and_explicit_timing() {
    let (mut state, requests) = recording_session().await;
    for (mode, options, count, duration) in [
        ("instant", json!({}), 1, 0),
        ("smooth", json!({}), 10, 0),
        ("human", json!({}), 10, 122),
        ("human", json!({"inputMode": "instant"}), 1, 0),
        (
            "instant",
            json!({"inputMode": "human", "seed": 42}),
            10,
            122,
        ),
        ("instant", json!({"steps": 3}), 3, 0),
        ("instant", json!({"duration": 101}), 10, 101),
        ("instant", json!({"duration": 101, "steps": 4}), 4, 101),
    ] {
        state.input_mode = mode.into();
        state.mouse_state.x = 10.0;
        state.mouse_state.y = 20.0;
        state.mouse_state.buttons = 1;
        let mut command = json!({"x": 130, "y": 20});
        command
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        mousemove(&command, &mut state).await.unwrap();
        let request = requests.lock().unwrap().pop().unwrap();
        let moves = request["params"]["actions"][0]["actions"]
            .as_array()
            .unwrap();
        assert_eq!(moves.len(), count, "{mode}: {command}");
        assert_eq!(
            moves
                .iter()
                .map(|action| action["duration"].as_u64().unwrap())
                .sum::<u64>(),
            duration
        );
        assert_eq!(moves.last().unwrap()["x"], json!(130.0));
        assert_eq!(moves.last().unwrap()["y"], json!(20.0));
        assert!(moves.iter().all(|action| action["type"] == "pointerMove"));
        assert_eq!(
            (
                state.mouse_state.x,
                state.mouse_state.y,
                state.mouse_state.buttons
            ),
            (130.0, 20.0, 1)
        );
        assert_eq!(state.input_mode, mode);
    }
}

#[tokio::test]
async fn extra_buttons_dispatch_and_track_the_same_button() {
    let (mut state, requests) = recording_session().await;
    for (button, code, mask) in [("back", 3, 8), ("forward", 4, 16)] {
        mousedown(&json!({"button": button}), &mut state)
            .await
            .unwrap();
        assert_eq!(state.mouse_state.buttons, mask);
        mouseup(&json!({"button": button}), &mut state)
            .await
            .unwrap();
        assert_eq!(state.mouse_state.buttons, 0);
        let requests = requests.lock().unwrap();
        let down = &requests[requests.len() - 3]["params"]["actions"][0]["actions"][0];
        let up = &requests[requests.len() - 1]["params"]["actions"][0]["actions"][0];
        assert_eq!(down, &json!({"type": "pointerDown", "button": code}));
        assert_eq!(up, &json!({"type": "pointerUp", "button": code}));
    }
}

#[tokio::test]
async fn input_mouse_holds_modifiers_around_the_pointer_action() {
    let (mut state, requests) = recording_session().await;
    state.mouse_state.x = 10.0;
    state.mouse_state.y = 20.0;

    assert_eq!(
        input_mouse(
            &json!({"type": "mousePressed", "x": 40, "y": 50, "modifiers": 8}),
            &mut state
        )
        .await
        .unwrap(),
        json!({"dispatched": "mousePressed"})
    );

    let actions: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["params"]["actions"][0]["actions"][0].clone())
        .collect();
    assert_eq!(
        actions.first(),
        Some(&json!({"type": "keyDown", "value": "\u{E008}"}))
    );
    assert_eq!(
        actions.last(),
        Some(&json!({"type": "keyUp", "value": "\u{E008}"}))
    );
    assert!(actions.contains(&json!({"type": "pointerDown", "button": 0})));
    assert_eq!(state.mouse_state.buttons, 1);
}

#[tokio::test]
async fn input_mouse_presses_the_buttons_a_mask_holds_around_a_move() {
    let (mut state, requests) = recording_session().await;

    assert_eq!(
        input_mouse(
            &json!({"type": "mouseMoved", "x": 40, "y": 50, "buttons": 1}),
            &mut state
        )
        .await
        .unwrap(),
        json!({"dispatched": "mouseMoved"})
    );

    let actions: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["params"]["actions"][0]["actions"][0].clone())
        .collect();
    assert_eq!(
        actions,
        vec![
            json!({"type": "pointerMove", "x": 40.0, "y": 50.0, "origin": "viewport"}),
            json!({"type": "pointerDown", "button": 0}),
        ]
    );
    assert_eq!(state.mouse_state.buttons, 1);
}

#[tokio::test]
async fn wheel_uses_and_commits_each_coordinate_independently() {
    let (mut state, requests) = recording_session().await;
    state.mouse_state.x = 17.0;
    state.mouse_state.y = 23.0;
    state.mouse_state.buttons = 1;
    for (command, expected) in [
        (json!({"deltaY": 12}), (17.0, 23.0)),
        (json!({"x": 80, "deltaY": 12}), (80.0, 23.0)),
        (json!({"y": 90, "deltaY": 12}), (80.0, 90.0)),
        (json!({"deltaY": 12}), (80.0, 90.0)),
    ] {
        wheel(&command, &mut state).await.unwrap();
        let request = requests.lock().unwrap().pop().unwrap();
        let scroll = &request["params"]["actions"][0]["actions"][0];
        assert_eq!(scroll["x"].as_f64(), Some(expected.0));
        assert_eq!(scroll["y"].as_f64(), Some(expected.1));
        assert_eq!(scroll["deltaY"].as_f64(), Some(12.0));
        assert_eq!((state.mouse_state.x, state.mouse_state.y), expected);
        assert_eq!(state.mouse_state.buttons, 1);
    }
}

#[tokio::test]
async fn rejected_pointer_dispatches_preserve_coordinates_and_buttons() {
    let (ff, _tx, _) = fake_session_with_replies(|request| match request["method"].as_str() {
        Some("input.performActions") => FakeReply::Error {
            error: "invalid argument",
            message: "rejected pointer action",
        },
        _ => FakeReply::Result(json!({})),
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state.mouse_state.x = 17.0;
    state.mouse_state.y = 23.0;
    state.mouse_state.buttons = 1;
    let command = json!({
        "x": 80,
        "y": 90,
        "deltaY": 12,
        "button": "right",
        "eventType": "mousePressed",
        "type": "mousePressed",
    });
    for action in [
        "mouse",
        "mousemove",
        "wheel",
        "input_mouse",
        "mousedown",
        "mouseup",
    ] {
        let result = match action {
            "mouse" => mouse(&command, &mut state).await,
            "mousemove" => mousemove(&command, &mut state).await,
            "wheel" => wheel(&command, &mut state).await,
            "input_mouse" => input_mouse(&command, &mut state).await,
            "mousedown" => mousedown(&command, &mut state).await,
            _ => mouseup(&json!({"button": "left"}), &mut state).await,
        };
        let error = result.unwrap_err();
        assert!(
            error.contains("rejected pointer action"),
            "{action}: {error}"
        );
        assert_eq!(
            (
                state.mouse_state.x,
                state.mouse_state.y,
                state.mouse_state.buttons
            ),
            (17.0, 23.0, 1),
            "{action}"
        );
    }
}

#[tokio::test]
async fn action_kind_owns_the_actionability_policy() {
    let (ff, _, _) = fake_session_with_script(disabled).await;
    let target = Target {
        context: "ctx-active".into(),
        shared_id: "sid-1".into(),
    };

    assert_eq!(
        prepare(&ff, &target, "@e1", PointerAction::Hover)
            .await
            .unwrap(),
        (40.0, 50.0)
    );
    assert!(prepare(&ff, &target, "@e1", PointerAction::Click)
        .await
        .unwrap_err()
        .contains("disabled"));
}

#[tokio::test]
async fn click_scrolls_checks_and_performs_the_pointer_action() {
    let (mut state, _calls, requests) = state_with_refs(connected).await;

    let result = click(&json!({ "selector": "@e1" }), &mut state)
        .await
        .unwrap();

    assert_eq!(result, json!({ "clicked": "@e1" }));
    let batches = input_requests(&requests);
    assert_eq!(batches.len(), 3);
    assert_eq!(input_steps(&batches[0]), ["pointerMove"]);
    assert_eq!(input_steps(&batches[1]), ["pointerDown"]);
    assert_eq!(input_steps(&batches[2]), ["pointerUp"]);
}

#[tokio::test]
async fn a_covered_target_fails_before_any_pointer_action() {
    let (mut state, _calls, requests) = state_with_refs(blocked).await;

    let error = click(&json!({ "selector": "@e1" }), &mut state)
        .await
        .unwrap_err();

    assert!(error.contains("covered by <div#overlay>"), "{error}");
    assert!(!dispatched_any(&requests));
}

#[tokio::test]
async fn raw_pointer_commands_return_chrome_shapes() {
    let (mut state, _calls, _requests) = state_with_refs(connected).await;

    assert_eq!(
        wheel(&json!({ "x": 5, "y": 6, "deltaY": 100 }), &mut state)
            .await
            .unwrap(),
        json!({ "scrolled": true, "deltaX": 0.0, "deltaY": 100.0 })
    );
    assert_eq!(
        swipe(&json!({ "direction": "up" }), &mut state)
            .await
            .unwrap(),
        json!({ "swiped": "up" })
    );
    assert_eq!(
        swipe(&json!({}), &mut state).await.unwrap(),
        json!({ "swiped": true, "from": [200.0, 400.0], "to": [200.0, 100.0] })
    );
    assert_eq!(
        drag(&json!({ "source": "@e1", "target": "@e2" }), &mut state)
            .await
            .unwrap(),
        json!({ "dragged": true, "source": "@e1", "target": "@e2" })
    );
}

#[tokio::test]
async fn drag_updates_position_for_following_wheel() {
    let (mut state, _calls, requests) = state_with_refs(connected).await;
    state.mouse_state.x = 17.0;
    state.mouse_state.y = 23.0;
    drag(&json!({"source": "@e1", "target": "@e2"}), &mut state)
        .await
        .unwrap();
    assert_eq!(
        (
            state.mouse_state.x,
            state.mouse_state.y,
            state.mouse_state.buttons
        ),
        (40.0, 50.0, 0)
    );
    wheel(&json!({"deltaY": 12}), &mut state).await.unwrap();
    let wheel_req = requests.lock().unwrap().pop().unwrap();
    let scroll = &wheel_req["params"]["actions"][0]["actions"][0];
    assert_eq!(scroll["x"].as_f64(), Some(40.0));
    assert_eq!(scroll["y"].as_f64(), Some(50.0));
    assert_eq!((state.mouse_state.x, state.mouse_state.y), (40.0, 50.0));
}

#[tokio::test]
async fn raw_click_count_is_rejected_without_action_or_state_change() {
    let (mut state, calls, _requests) = state_with_refs(connected).await;
    state.mouse_state.x = 17.0;
    state.mouse_state.y = 23.0;
    state.mouse_state.buttons = 1;

    let error = input_mouse(
        &json!({ "type": "mousePressed", "x": 80, "y": 90, "clickCount": 2 }),
        &mut state,
    )
    .await
    .unwrap_err();
    assert_eq!(error, "Raw clickCount is not supported on BiDi");

    let error = mouse(
        &json!({ "eventType": "mousePressed", "x": 80, "y": 90, "clickCount": 2 }),
        &mut state,
    )
    .await
    .unwrap_err();
    assert_eq!(error, "Raw clickCount is not supported on BiDi");
    assert_eq!(
        (
            state.mouse_state.x,
            state.mouse_state.y,
            state.mouse_state.buttons
        ),
        (17.0, 23.0, 1)
    );
    assert!(calls.lock().unwrap().is_empty());
}
