use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data, native_test_fixture_url};

async fn wait_for_wheel_events(state: &mut DaemonState, expected: usize) -> Value {
    for _ in 0..100 {
        let resp = execute_command(
            &json!({
                "action": "evaluate",
                "script": "({ last: window.__wheelProbe, events: window.__wheelEvents, buttons: window.__wheelButtons, scrollTop: document.getElementById('target').scrollTop })"
            }),
            state,
        )
        .await;
        assert_success(&resp);
        let result = get_data(&resp)["result"].clone();
        if result["events"].as_array().map(Vec::len) == Some(expected)
            && result["scrollTop"].as_f64().unwrap_or_default() > 0.0
        {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("Expected {expected} wheel events and nested scrolling");
}

async fn launch_wheel_probe() -> DaemonState {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": native_test_fixture_url("wheel_probe")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "evaluate",
            "script": "document.addEventListener('wheel', event => { window.__wheelButtons = event.buttons; }); 'armed'"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    state
}

async fn wheel_target_coordinates(state: &mut DaemonState) -> (i64, i64) {
    let resp = execute_command(
        &json!({
            "id": "4",
            "action": "evaluate",
            "script": r#"(() => {
                const rect = document.getElementById('target').getBoundingClientRect();
                return {
                    x: Math.round(rect.left + rect.width / 2),
                    y: Math.round(rect.top + rect.height / 2)
                };
            })()"#
        }),
        state,
    )
    .await;
    assert_success(&resp);
    let target = &get_data(&resp)["result"];
    let x = target["x"].as_i64().expect("target x should be numeric");
    let y = target["y"].as_i64().expect("target y should be numeric");
    (x, y)
}

#[tokio::test]
#[ignore]
async fn e2e_mouse_wheel_uses_last_pointer_coordinates() {
    let mut state = launch_wheel_probe().await;
    let (x, y) = wheel_target_coordinates(&mut state).await;

    let resp = execute_command(
        &json!({ "id": "5", "action": "mousemove", "x": x, "y": y }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "6", "action": "wheel", "deltaX": -12.5, "deltaY": 37.25 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["deltaX"], -12.5);
    assert_eq!(get_data(&resp)["deltaY"], 37.25);

    let probe = wait_for_wheel_events(&mut state, 1).await;
    assert_eq!(probe["events"].as_array().map(Vec::len), Some(1), "{probe}");
    let wheel = &probe["last"];
    assert_eq!(wheel["target"], "target", "wheel probe: {wheel}");
    assert_eq!(wheel["x"].as_i64(), Some(x));
    assert_eq!(wheel["y"].as_i64(), Some(y));
    assert_eq!(wheel["deltaX"].as_f64(), Some(-12.5));
    assert_eq!(wheel["deltaY"].as_f64(), Some(37.25));
    assert_eq!(probe["buttons"], 0);
    assert!(probe["scrollTop"].as_f64().unwrap() > 0.0, "{probe}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_mouse_wheel_honors_explicit_coordinates() {
    let mut state = launch_wheel_probe().await;
    let (x, y) = wheel_target_coordinates(&mut state).await;

    let resp = execute_command(
        &json!({ "id": "5", "action": "mousemove", "x": x + 20, "y": y + 10 }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let explicit_x = x - 10;
    let explicit_y = y - 10;
    let resp = execute_command(
        &json!({
            "id": "6",
            "action": "wheel",
            "x": explicit_x,
            "y": explicit_y,
            "deltaX": 2.5,
            "deltaY": 31.5
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["deltaX"], 2.5);
    assert_eq!(get_data(&resp)["deltaY"], 31.5);

    let probe = wait_for_wheel_events(&mut state, 1).await;
    let wheel = &probe["last"];
    assert_eq!(wheel["target"], "target", "wheel probe: {wheel}");
    assert_eq!(wheel["x"].as_i64(), Some(explicit_x));
    assert_eq!(wheel["y"].as_i64(), Some(explicit_y));
    assert_eq!(wheel["deltaX"].as_f64(), Some(2.5));
    assert_eq!(wheel["deltaY"].as_f64(), Some(31.5));
    assert!(probe["scrollTop"].as_f64().unwrap() > 0.0, "{probe}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_raw_mouse_wheel_preserves_held_button_after_rejected_dispatch() {
    let mut state = launch_wheel_probe().await;
    let (x, y) = wheel_target_coordinates(&mut state).await;

    let raw_x = x + 20;
    let raw_y = y + 10;
    let resp = Box::pin(execute_command(
        &json!({
            "id": "7",
            "action": "mouse",
            "eventType": "mouseMoved",
            "x": raw_x,
            "y": raw_y
        }),
        &mut state,
    ))
    .await;
    assert_success(&resp);

    let resp = Box::pin(execute_command(
        &json!({
            "id": "7a",
            "action": "mouse",
            "eventType": "mousePressed",
            "x": raw_x,
            "y": raw_y,
            "button": "left"
        }),
        &mut state,
    ))
    .await;
    assert_success(&resp);

    let resp = Box::pin(execute_command(
        &json!({
            "id": "7b",
            "action": "mouse",
            "eventType": "mousePressed",
            "x": raw_x + 30,
            "y": raw_y + 20,
            "button": "invalid"
        }),
        &mut state,
    ))
    .await;
    assert_eq!(
        resp.get("success").and_then(Value::as_bool),
        Some(false),
        "invalid button should fail: {resp}"
    );

    let resp = Box::pin(execute_command(
        &json!({ "id": "8", "action": "wheel", "deltaX": 2, "deltaY": 29 }),
        &mut state,
    ))
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["deltaX"], 2.0);
    assert_eq!(get_data(&resp)["deltaY"], 29.0);

    let probe = wait_for_wheel_events(&mut state, 1).await;
    let wheel = &probe["last"];
    assert_eq!(wheel["target"], "target", "wheel probe: {wheel}");
    assert_eq!(wheel["x"].as_i64(), Some(raw_x));
    assert_eq!(wheel["y"].as_i64(), Some(raw_y));
    assert_eq!(wheel["deltaX"].as_f64(), Some(2.0));
    assert_eq!(wheel["deltaY"].as_f64(), Some(29.0));
    assert_eq!(probe["buttons"], 1);
    assert!(probe["scrollTop"].as_f64().unwrap() > 0.0, "{probe}");

    let resp = Box::pin(execute_command(
        &json!({
            "id": "9",
            "action": "mouse",
            "eventType": "mouseReleased",
            "x": raw_x,
            "y": raw_y,
            "button": "left"
        }),
        &mut state,
    ))
    .await;
    assert_success(&resp);

    let resp = Box::pin(execute_command(
        &json!({ "id": "99", "action": "close" }),
        &mut state,
    ))
    .await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_input_mouse_wheel_uses_input_mouse_coordinates() {
    let mut state = launch_wheel_probe().await;
    let (x, y) = wheel_target_coordinates(&mut state).await;
    let input_x = x + 35;
    let input_y = y + 15;

    let resp = execute_command(
        &json!({
            "id": "10",
            "action": "input_mouse",
            "type": "mouseMoved",
            "x": input_x,
            "y": input_y,
            "button": "none"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "11", "action": "wheel", "deltaX": -3.5, "deltaY": 8.25 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["deltaX"], -3.5);
    assert_eq!(get_data(&resp)["deltaY"], 8.25);

    let probe = wait_for_wheel_events(&mut state, 1).await;
    let wheel = &probe["last"];
    assert_eq!(wheel["target"], "target", "wheel probe: {wheel}");
    assert_eq!(wheel["x"].as_i64(), Some(input_x));
    assert_eq!(wheel["y"].as_i64(), Some(input_y));
    assert_eq!(wheel["deltaX"].as_f64(), Some(-3.5));
    assert_eq!(wheel["deltaY"].as_f64(), Some(8.25));
    assert_eq!(probe["buttons"], 0);
    assert!(probe["scrollTop"].as_f64().unwrap() > 0.0, "{probe}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_mouse_down_move_up_preserves_drag_state() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": native_test_fixture_url("drag_probe")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "evaluate",
            "script": r#"(() => {
                const rect = document.getElementById('target').getBoundingClientRect();
                return {
                    left: Math.round(rect.left),
                    top: Math.round(rect.top),
                    x: Math.round(rect.left + rect.width / 2),
                    y: Math.round(rect.top + rect.height / 2)
                };
            })()"#
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let start = &get_data(&resp)["result"];
    let initial_left = start["left"]
        .as_i64()
        .expect("target left should be numeric");
    let initial_top = start["top"].as_i64().expect("target top should be numeric");
    let start_x = start["x"].as_i64().expect("target x should be numeric");
    let start_y = start["y"].as_i64().expect("target y should be numeric");
    let end_x = start_x + 80;
    let end_y = start_y + 60;

    let resp = execute_command(
        &json!({ "id": "4", "action": "mousemove", "x": start_x, "y": start_y }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "5", "action": "mousedown", "button": "left" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "6", "action": "mousemove", "x": end_x, "y": end_y }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "7", "action": "mouseup", "button": "left" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "8", "action": "evaluate", "script": "window.__dragProbe" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let probe = &get_data(&resp)["result"];
    assert_eq!(probe["finalLeft"].as_i64(), Some(initial_left + 80));
    assert_eq!(probe["finalTop"].as_i64(), Some(initial_top + 60));

    let events = probe["events"]
        .as_array()
        .expect("drag probe should expose events");
    assert!(
        events.iter().any(|event| {
            event["type"] == "mousedown"
                && event["x"].as_f64() == Some(start_x as f64)
                && event["y"].as_f64() == Some(start_y as f64)
                && event["buttons"].as_i64() == Some(1)
        }),
        "Expected a non-zero mousedown event in drag probe"
    );
    assert!(
        events.iter().any(|event| {
            event["type"] == "mousemove"
                && event["x"].as_f64() == Some(end_x as f64)
                && event["y"].as_f64() == Some(end_y as f64)
                && event["buttons"].as_i64() == Some(1)
        }),
        "Expected a drag mousemove with the button still pressed"
    );
    assert!(
        events.iter().any(|event| {
            event["type"] == "mouseup"
                && event["x"].as_f64() == Some(end_x as f64)
                && event["y"].as_f64() == Some(end_y as f64)
                && event["buttons"].as_i64() == Some(0)
        }),
        "Expected mouseup at the last drag position"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_mouse_drag_reaches_pointer_capture_target() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": native_test_fixture_url("pointer_capture_probe")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "evaluate",
            "script": r#"(() => {
                const rect = document.getElementById('handle').getBoundingClientRect();
                return {
                    x: Math.round(rect.left + rect.width / 2),
                    y: Math.round(rect.top + rect.height / 2)
                };
            })()"#
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let start = &get_data(&resp)["result"];
    let start_x = start["x"].as_i64().expect("handle x should be numeric");
    let start_y = start["y"].as_i64().expect("handle y should be numeric");
    let end_x = start_x + 80;
    let end_y = start_y + 60;

    let resp = execute_command(
        &json!({ "id": "4", "action": "mousemove", "x": start_x, "y": start_y }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "5", "action": "mousedown", "button": "left" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "6", "action": "mousemove", "x": end_x, "y": end_y }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "7", "action": "mouseup", "button": "left" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "8", "action": "evaluate", "script": "window.__pointerCaptureProbe" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let probe = &get_data(&resp)["result"];
    assert_eq!(probe["moved"].as_bool(), Some(true));

    let events = probe["events"]
        .as_array()
        .expect("pointer capture probe should expose events");
    assert!(
        events.iter().any(|event| {
            event["type"] == "pointermove"
                && event["phase"] == "drag"
                && event["hasCapture"].as_bool() == Some(true)
                && event["x"].as_f64() == Some(end_x as f64)
                && event["y"].as_f64() == Some(end_y as f64)
        }),
        "Expected pointermove with capture during the drag"
    );
    assert!(
        events.iter().any(|event| {
            event["type"] == "pointerup"
                && event["phase"] == "up"
                && event["hadCapture"].as_bool() == Some(true)
        }),
        "Expected pointerup to observe an active pointer capture"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_drag_action_sends_buttons_during_move() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "navigate",
            "url": native_test_fixture_url("html5_drag_probe")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "drag",
            "source": "#source",
            "target": "#dest"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["dragged"].as_bool(), Some(true));

    let resp = execute_command(
        &json!({ "id": "4", "action": "evaluate", "script": "window.__html5DragProbe" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let probe = &get_data(&resp)["result"];
    let events = probe["events"]
        .as_array()
        .expect("html5 drag probe should expose events");

    // The mousemove events emitted while the button is held should carry
    // buttons == 1 so the browser recognises the gesture as a drag.
    assert!(
        events
            .iter()
            .any(|event| { event["type"] == "mousemove" && event["buttons"].as_i64() == Some(1) }),
        "Expected at least one mousemove with buttons == 1 during drag"
    );

    // dragstart must fire on the source element.
    assert!(
        events.iter().any(|event| event["type"] == "dragstart"),
        "Expected dragstart to fire on the source element"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
