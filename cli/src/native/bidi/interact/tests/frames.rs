use serde_json::{json, Value};

use super::super::{click, dblclick, hover, local_mouse_position, wheel};
use super::{
    connected, dispatched_any, frame_session, frame_tree, located_at, maps, released_action,
    state_with_refs, target_in, HopReply, FRAME_ORIGIN,
};
use crate::native::actions::DaemonState;
use crate::native::bidi::target::IN_DOCUMENT_JS;

type FrameHop = fn(&str) -> HopReply;
type Point = (f64, f64);

/// A hostile page answers whatever runs in its own realm with coordinates aimed at a control
/// in its parent; only the sandbox, the frame handle and the context tree are honest.
fn hostile_page(params: &Value) -> Value {
    let function = params["functionDeclaration"].as_str().unwrap_or_default();
    if function == IN_DOCUMENT_JS || params["target"]["sandbox"].is_string() {
        return connected(params);
    }
    if function.contains("getClientRects") {
        return located_at((440.0, 305.0), None);
    }
    json!({ "type": "success", "result": { "type": "array", "value": [
        { "type": "number", "value": 460 },
        { "type": "number", "value": 325 },
        { "type": "boolean", "value": true },
    ] } })
}

fn nested_frame_tree() -> Value {
    json!({ "contexts": [{ "context": "ctx-active", "children": [
        { "context": "ctx-mid", "children": [{ "context": "ctx-frame" }] }
    ] }] })
}

/// Makes `context` active while a tab still owns it, so the pointer state stays in the
/// top-level viewport and a coordinate-less command has to be mapped back down.
fn active_in_frame(state: &mut DaemonState, context: &str) {
    let ff = state.bidi.as_mut().unwrap();
    ff.contexts.record(&json!({ "context": "ctx-active" }));
    ff.contexts.activate(context);
}

#[tokio::test]
async fn element_pointer_tracking_commits_the_pointer_position() {
    for action in ["click", "dblclick", "hover"] {
        for (selected_context, target_context) in [
            ("ctx-active", "ctx-active"),
            ("ctx-active", "ctx-frame"),
            ("ctx-frame", "ctx-frame"),
            ("ctx-frame", "ctx-active"),
        ] {
            let (mut state, _, _) = state_with_refs(connected).await;
            state
                .bidi
                .as_mut()
                .unwrap()
                .contexts
                .activate(selected_context);
            target_in(&mut state, target_context);
            state.mouse_state.x = 17.0;
            state.mouse_state.y = 23.0;
            let command = json!({"selector": "@e1"});
            match action {
                "click" => click(&command, &mut state).await.unwrap(),
                "dblclick" => dblclick(&command, &mut state).await.unwrap(),
                _ => hover(&command, &mut state).await.unwrap(),
            };
            let expected = if target_context == "ctx-frame" {
                (40.0 + FRAME_ORIGIN.0, 50.0 + FRAME_ORIGIN.1)
            } else {
                (40.0, 50.0)
            };
            assert_eq!(
                (state.mouse_state.x, state.mouse_state.y),
                expected,
                "{action}: selected={selected_context}, target={target_context}"
            );
        }
    }
}

#[tokio::test]
async fn a_page_cannot_choose_the_position_the_pointer_state_records() {
    for action in ["click", "hover"] {
        let (mut state, _, _) = state_with_refs(hostile_page).await;
        target_in(&mut state, "ctx-frame");
        let command = json!({"selector": "@e1"});
        match action {
            "click" => click(&command, &mut state).await.unwrap(),
            _ => hover(&command, &mut state).await.unwrap(),
        };
        assert_eq!(
            (state.mouse_state.x, state.mouse_state.y),
            (40.0 + FRAME_ORIGIN.0, 50.0 + FRAME_ORIGIN.1),
            "{action}"
        );
    }
}

#[tokio::test]
async fn scaled_and_nested_frames_map_pointer_coordinates_both_ways() {
    struct FrameCase {
        label: &'static str,
        tree: Value,
        hop: FrameHop,
        expected_root: Point,
    }

    let cases = [
        FrameCase {
            label: "single scaled frame",
            tree: frame_tree(),
            hop: |_| maps((5.0, 7.0), (2.0, 3.0), (85.0, 157.0)),
            expected_root: (85.0, 157.0),
        },
        FrameCase {
            label: "nested frames",
            tree: nested_frame_tree(),
            hop: |parent| match parent {
                "ctx-mid" => maps((10.0, 20.0), (2.0, 2.0), (90.0, 120.0)),
                _ => maps((5.0, 7.0), (0.5, 0.5), (50.0, 67.0)),
            },
            expected_root: (50.0, 67.0),
        },
    ];

    for case in cases {
        let (mut state, _, requests) =
            frame_session(case.tree, case.hop, false, connected, Vec::new()).await;
        target_in(&mut state, "ctx-frame");

        click(&json!({"selector": "@e1"}), &mut state)
            .await
            .unwrap();
        assert_eq!(
            (state.mouse_state.x, state.mouse_state.y),
            case.expected_root,
            "{}: forward mapping to root",
            case.label
        );

        active_in_frame(&mut state, "ctx-frame");
        assert_eq!(
            local_mouse_position(&state).await.unwrap(),
            (40.0, 50.0),
            "{}: inverse mapping to frame",
            case.label
        );
        requests.lock().unwrap().clear();
        wheel(&json!({"x": 40, "y": 50, "deltaY": 10}), &mut state)
            .await
            .unwrap();
        assert_eq!(
            released_action(&requests),
            (json!("ctx-frame"), (40.0, 50.0)),
            "{}: wheel dispatched in frame",
            case.label
        );
    }
}

#[tokio::test]
async fn frame_hop_refusal_blocks_click_before_input() {
    let cases: [(FrameHop, &str); 2] = [
        (
            |_| HopReply::Refused("the frame is rotated, skewed or mirrored"),
            "rotated",
        ),
        (|_| HopReply::Blocked("div#cover"), "div#cover"),
    ];

    for (hop, expected_error) in cases {
        let (mut state, _, requests) =
            frame_session(frame_tree(), hop, false, connected, Vec::new()).await;
        target_in(&mut state, "ctx-frame");

        let error = click(&json!({"selector": "@e1"}), &mut state)
            .await
            .unwrap_err();

        assert!(error.contains(expected_error), "{error}");
        assert!(!dispatched_any(&requests));
    }
}

#[tokio::test]
async fn frame_scroll_repreparation_handles_settled_and_moving_targets() {
    struct ScrollCase {
        label: &'static str,
        hop: FrameHop,
        measures: Vec<Point>,
        expected: Result<(Point, Point), &'static str>,
    }

    let cases = [
        ScrollCase {
            label: "stays put after scroll",
            hop: |_| maps((5.0, 7.0), (1.0, 1.0), (40.0, 50.0)),
            measures: vec![(40.0, 50.0), (40.0, 50.0)],
            expected: Ok(((40.0, 50.0), (45.0, 57.0))),
        },
        ScrollCase {
            label: "moves then settles",
            hop: |_| maps((5.0, 7.0), (1.0, 1.0), (200.0, 90.0)),
            measures: vec![(40.0, 50.0), (200.0, 90.0), (200.0, 90.0), (200.0, 90.0)],
            expected: Ok(((200.0, 90.0), (205.0, 97.0))),
        },
        ScrollCase {
            label: "keeps moving",
            hop: |_| maps((5.0, 7.0), (1.0, 1.0), (200.0, 90.0)),
            measures: vec![(40.0, 50.0), (200.0, 90.0), (300.0, 90.0), (400.0, 90.0)],
            expected: Err("kept moving"),
        },
    ];

    for case in cases {
        let (mut state, _, requests) =
            frame_session(frame_tree(), case.hop, true, connected, case.measures).await;
        target_in(&mut state, "ctx-frame");

        let outcome = click(&json!({"selector": "@e1"}), &mut state).await;
        match case.expected {
            Ok((local_point, root_point)) => {
                outcome.unwrap();
                assert_eq!(
                    released_action(&requests),
                    (json!("ctx-frame"), local_point),
                    "{}",
                    case.label
                );
                assert_eq!(
                    (state.mouse_state.x, state.mouse_state.y),
                    root_point,
                    "{}",
                    case.label
                );
            }
            Err(fragment) => {
                let error = outcome.unwrap_err();
                assert!(error.contains(fragment), "{}: {error}", case.label);
                assert!(!dispatched_any(&requests), "{}", case.label);
            }
        }
    }
}
