use super::super::{call_on, drag_steps, eval_top, outer_dimension, pointer_move, ELEMENT_KEY};
use super::{
    classic_session, classic_state, execute, state_with_classic_session, WebDriverSession,
};
use crate::native::connect::Endpoint;
use crate::native::element::RefMap;
use crate::native::test_wire::{spawn_http, HttpReply, RecordedRequest};
use crate::native::webdriver::client::WebDriverClient;
use serde_json::{json, Value};

/// Every pointer move carries whole numbers, so a fractional request cannot reach the wire.
#[test]
fn pointer_moves_carry_whole_coordinates() {
    let moved = pointer_move(10.6, -3.2, json!("viewport"), 0).unwrap();
    assert_eq!(moved["x"].as_i64(), Some(11));
    assert_eq!(moved["y"].as_i64(), Some(-3));
    assert_eq!(moved["origin"], json!("viewport"));
    assert!(pointer_move(f64::NAN, 0.0, json!("viewport"), 0).is_err());
}

/// A cross-frame drag path is a press, ten interpolated moves and a release, all whole.
#[test]
fn drag_path_is_whole_and_reaches_the_target() {
    let steps = drag_steps((10.0, 20.0), (110.0, 220.0)).unwrap();
    assert_eq!(steps.len(), 13);
    assert_eq!(steps[1], json!({ "type": "pointerDown", "button": 0 }));
    for step in &steps[2..12] {
        assert!(step["x"].as_i64().is_some(), "{step}");
        assert!(step["y"].as_i64().is_some(), "{step}");
    }
    assert_eq!(steps[11]["x"].as_i64(), Some(110));
    assert_eq!(steps[11]["y"].as_i64(), Some(220));
    assert_eq!(steps[12], json!({ "type": "pointerUp", "button": 0 }));
}

/// The chrome around the client area is added to a window rect request, and a driver that
/// reports no usable size gets no compensation.
#[test]
fn window_chrome_is_measured_from_the_outer_and_inner_size() {
    assert_eq!(
        outer_dimension(800, &json!(1000), &json!(980)).unwrap(),
        820
    );
    assert_eq!(
        outer_dimension(800, &json!(980), &json!(1000)).unwrap(),
        780
    );
    assert_eq!(outer_dimension(800, &json!(0), &json!(800)).unwrap(), 800);
    assert!(outer_dimension(i64::MAX, &json!(1000), &json!(980)).is_err());
}

/// An element call passes the element as `this` and every argument after it.
#[tokio::test]
async fn call_on_runs_the_function_with_the_element_as_this() {
    let server = spawn_http(|request| {
        if request.path.ends_with("/element") {
            HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"e1"}}"#)
        } else if request.path.ends_with("/execute/sync") {
            HttpReply::json(r#"{"value":"read"}"#)
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut wb = classic_session(server.port);
    let value = call_on(
        &mut wb,
        &RefMap::new(),
        "#name",
        "function () { return 1; }",
        vec![json!("x")],
    )
    .await
    .expect("the mock driver answers");
    assert_eq!(value, json!("read"));
    let call = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/execute/sync"))
        .expect("the script reaches the driver");
    assert_eq!(
        call.body["script"],
        json!("return (function () { return 1; }).call(arguments[0], arguments[1]);")
    );
    assert_eq!(
        call.body["args"],
        json!([{ "element-6066-11e4-a52e-4f735466cecf": "e1" }, "x"])
    );
}

/// Evaluating in the top-level document gives the caller's frame chain back.
#[tokio::test]
async fn eval_top_returns_to_the_callers_frames() {
    let server = spawn_http(|request| {
        if request.path.ends_with("/execute/sync") {
            HttpReply::json(r#"{"value":7}"#)
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut wb = classic_session(server.port);
    wb.active_frames = vec!["f1".to_string()];
    assert_eq!(eval_top(&mut wb, "return 7;").await.unwrap(), json!(7));
    let frames = server
        .requests()
        .into_iter()
        .filter(|request| request.path.ends_with("/frame"))
        .map(|request| request.body["id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        frames,
        vec![
            Value::Null,
            Value::Null,
            json!({ "element-6066-11e4-a52e-4f735466cecf": "f1" }),
        ]
    );
}

/// A tap given coordinates becomes a touch pointer gesture, with supplied points winning
/// over a selector so a caller can aim at the viewport directly.
#[tokio::test]
async fn tap_at_coordinates_sends_a_touch_gesture() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
    let mut state = classic_state(server.port);
    let result = execute(
        "tap",
        &json!({ "selector": "#ignored", "x": 10.6, "y": 20.4 }),
        &mut state,
    )
    .await
    .expect("the mock driver accepts the gesture");
    assert_eq!(result, json!({ "tapped": true, "x": 10.6, "y": 20.4 }));

    let requests = server.requests();
    assert!(requests
        .iter()
        .all(|request| !request.path.ends_with("/element")));
    let gesture = requests
        .iter()
        .find(|request| request.path.ends_with("/actions"))
        .expect("the gesture reaches the driver");
    assert_eq!(
        gesture.body["actions"][0]["parameters"]["pointerType"],
        json!("touch")
    );
    assert_eq!(gesture.body["actions"][0]["actions"][0]["x"], json!(11));
    assert_eq!(gesture.body["actions"][0]["actions"][0]["y"], json!(20));
}

/// A tap with only a selector dispatches an element-origin touch gesture.
#[tokio::test]
async fn tap_on_a_selector_targets_the_element() {
    let server = spawn_http(|request| {
        if request.path.ends_with("/element") {
            HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"e1"}}"#)
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    let result = execute("tap", &json!({ "selector": "#go" }), &mut state)
        .await
        .expect("the mock driver accepts the gesture");
    assert_eq!(result, json!({ "tapped": "#go" }));

    let gesture = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/actions"))
        .expect("the gesture reaches the driver");
    assert_eq!(
        gesture.body["actions"][0]["parameters"]["pointerType"],
        json!("touch")
    );
    assert_eq!(
        gesture.body["actions"][0]["actions"][0]["origin"],
        json!({ ELEMENT_KEY: "e1" })
    );
    assert_eq!(gesture.body["actions"][0]["actions"][0]["x"], json!(0));
    assert_eq!(gesture.body["actions"][0]["actions"][0]["y"], json!(0));
}

/// A directional swipe starts at the given point and moves the requested distance.
#[tokio::test]
async fn swipe_direction_moves_from_the_start_point() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
    let mut state = classic_state(server.port);
    let result = execute(
        "swipe",
        &json!({ "direction": "up", "distance": 120.0 }),
        &mut state,
    )
    .await
    .expect("the mock driver accepts the gesture");
    assert_eq!(result, json!({ "swiped": "up" }));

    let gesture = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/actions"))
        .expect("the gesture reaches the driver");
    let moves = &gesture.body["actions"][0]["actions"];
    assert_eq!(
        moves[0],
        json!({ "type": "pointerMove", "duration": 0, "x": 200, "y": 400 })
    );
    assert_eq!(
        moves[2],
        json!({ "type": "pointerMove", "duration": 800, "x": 200, "y": 280 })
    );
}

/// An explicit swipe spans the two given points, and the wire carries whole numbers.
#[tokio::test]
async fn swipe_between_coordinates_rounds_the_pointer_moves() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
    let mut state = classic_state(server.port);
    let command = json!({
        "startX": 10.4,
        "startY": 20.6,
        "endX": 30.4,
        "endY": 40.6,
        "duration": 400,
    });
    let result = execute("swipe", &command, &mut state)
        .await
        .expect("the mock driver accepts the gesture");
    assert_eq!(
        result,
        json!({ "swiped": true, "from": [10.4, 20.6], "to": [30.4, 40.6] })
    );

    let gesture = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/actions"))
        .expect("the gesture reaches the driver");
    let moves = &gesture.body["actions"][0]["actions"];
    assert_eq!(
        moves[0],
        json!({ "type": "pointerMove", "duration": 0, "x": 10, "y": 21 })
    );
    assert_eq!(
        moves[2],
        json!({ "type": "pointerMove", "duration": 400, "x": 30, "y": 41 })
    );
}

/// A frame reset behind the session is repaired once before the next non-tab action.
#[tokio::test]
async fn a_dirty_frame_chain_is_restored_once_before_the_next_action() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
    let mut state = classic_state(server.port);
    {
        let wb = state.webdriver.as_mut().unwrap();
        wb.active_frames = vec!["f1".to_string()];
        wb.client().set_frames_dirty(true);
    }

    execute("evaluate", &json!({ "script": "1" }), &mut state)
        .await
        .expect("the mock driver runs the script");

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/session/classic/frame");
    assert_eq!(requests[0].body, json!({ "id": null }));
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].path, "/session/classic/frame");
    assert_eq!(requests[1].body, json!({ "id": { ELEMENT_KEY: "f1" } }));

    execute("evaluate", &json!({ "script": "1" }), &mut state)
        .await
        .expect("the second action runs without another frame reset");
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|request| request.path.ends_with("/frame"))
            .count(),
        2
    );
}

/// An iOS Appium session clicks a selector target and refuses wheel input.
#[tokio::test]
async fn ios_appium_taps_a_selector_by_clicking_the_element() {
    let server = spawn_http(|request| {
        if request.method == "POST" && request.path.ends_with("/session") {
            HttpReply::json(
                r#"{"value":{"sessionId":"ios","capabilities":{"platformName":"iOS"}}}"#,
            )
        } else if request.path.ends_with("/element") {
            HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"e1"}}"#)
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let endpoint = Endpoint::parse(&server.port.to_string(), Vec::new(), Default::default())
        .expect("the mock driver endpoint parses");
    let client = WebDriverClient::new_session(&endpoint, json!({}))
        .await
        .expect("the mock driver opens an iOS session");
    let mut state = state_with_classic_session(WebDriverSession::new(client));

    let created = server.requests().len();
    let error = execute("wheel", &json!({ "deltaY": 10 }), &mut state)
        .await
        .expect_err("wheel is not supported on iOS Appium sessions");
    assert_eq!(
        error,
        "`wheel` is not supported on iOS Appium sessions; use `scroll` or `swipe`"
    );
    assert_eq!(
        server.requests().len(),
        created,
        "wheel must not reach the driver"
    );

    let result = execute("tap", &json!({ "selector": "#go" }), &mut state)
        .await
        .expect("the mock driver accepts the click");
    assert_eq!(result, json!({ "tapped": "#go" }));

    let requests = server.requests();
    assert!(requests
        .iter()
        .any(|request| request.path.ends_with("/element/e1/click")));
    assert!(requests
        .iter()
        .all(|request| !request.path.ends_with("/actions")));
}

/// Rejects upload paths containing embedded newlines before touching the driver,
/// while ordinary multi-file uploads still join cleanly on `\n`.
#[tokio::test]
async fn upload_rejects_newline_paths_and_joins_normal_files() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();

    let server = spawn_http(|req| {
        if req.method == "POST" && req.path.ends_with("/element") {
            HttpReply::json(json!({ "value": { ELEMENT_KEY: "file-el" } }).to_string())
        } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
            HttpReply::json(json!({ "value": true }).to_string())
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);

    let bad = format!("{}\n{}", a.display(), b.display());
    let err = execute(
        "upload",
        &json!({ "selector": "#f", "files": [bad] }),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(err.contains("newline"), "unexpected error: {err}");
    assert!(
        server.requests().is_empty(),
        "newline path must fail before any WebDriver request"
    );

    let a_str = a.to_string_lossy().into_owned();
    let b_str = b.to_string_lossy().into_owned();
    let ok = execute(
        "upload",
        &json!({ "selector": "#f", "files": [&a_str, &b_str] }),
        &mut state,
    )
    .await
    .expect("normal multi-file upload should succeed");
    assert_eq!(ok["uploaded"], json!(2));
    let sent = server
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/element/file-el/value"))
        .expect("value request");
    assert_eq!(sent.body["text"], json!(format!("{a_str}\n{b_str}")));
}

/// A failed Classic `select` exposes `data.options` through `state.error_data`, matching Chrome.
#[tokio::test]
async fn select_not_found_populates_error_data_options() {
    use crate::native::webdriver::client::ELEMENT_KEY;

    let server = spawn_http(|req| {
        if req.method == "POST" && req.path.ends_with("/element") {
            HttpReply::json(json!({ "value": { ELEMENT_KEY: "sel1" } }).to_string())
        } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
            HttpReply::json(
                json!({
                    "value": {
                        "ok": false,
                        "kind": "not_found_select",
                        "n": 2,
                        "options": [
                            { "value": "us", "label": "United States" },
                            { "value": "uk", "label": "United Kingdom" }
                        ]
                    }
                })
                .to_string(),
            )
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    let resp = crate::native::actions::execute_command(
        &json!({ "id": "sel-1", "action": "select", "selector": "#country", "values": ["Canada"] }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], json!(false), "{resp}");
    assert_eq!(resp["code"], json!("option_not_found"), "{resp}");
    assert_eq!(
        resp["data"]["options"],
        json!([
            { "value": "us", "label": "United States" },
            { "value": "uk", "label": "United Kingdom" }
        ])
    );
}

/// `dialog` skips restoring dirty frames so an open JS alert is not dismissed or rejected
/// by a preceding `POST /frame` request.
#[tokio::test]
async fn dialog_skips_dirty_frame_restore() {
    let server = spawn_http(|req| {
        if req.method == "POST" && req.path.ends_with("/frame") {
            HttpReply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"unexpected alert open","message":"alert open"}}"#,
            )
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    {
        let wb = state.webdriver.as_mut().unwrap();
        wb.active_frames.push("f1".to_string());
        wb.client().set_frames_dirty(true);
    }
    let res = execute("dialog", &json!({ "response": "accept" }), &mut state)
        .await
        .expect("dialog accept must not restore dirty frames first");
    assert_eq!(res["accepted"], json!(true));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/session/classic/alert/accept");
}

pub(super) async fn selector_scroll_fixture() -> (Value, RecordedRequest) {
    let server = spawn_http(|req| {
        if req.method == "POST" && req.path.ends_with("/element") {
            HttpReply::json(json!({ "value": { ELEMENT_KEY: "panel-1" } }).to_string())
        } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
            HttpReply::json(r#"{"value":{"scrolled":true,"x":0,"y":35}}"#)
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    let res = execute(
        "scroll",
        &json!({ "selector": "#panel", "direction": "down", "amount": 100 }),
        &mut state,
    )
    .await
    .expect("panel scroll");
    let call = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/execute/sync"))
        .expect("the scroll script reached the driver");
    (res, call)
}

/// A selector scroll returns the element's actual movement, even when it cannot scroll the full amount.
#[tokio::test]
async fn scroll_selector_reports_panel_delta() {
    let (res, call) = selector_scroll_fixture().await;
    assert_eq!(res, json!({ "scrolled": true, "x": 0.0, "y": 35.0 }));
    assert_eq!(
        call.body["args"],
        json!([{ ELEMENT_KEY: "panel-1" }, 0.0, 100.0, false])
    );
}
