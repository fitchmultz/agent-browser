use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::native::actions::DaemonState;
use crate::native::bidi::session::tests::{fake_session_with, Calls};
use crate::native::bidi::target::IN_DOCUMENT_JS;

mod dialogs;
mod frames;
mod pointer;
mod scroll;
mod touch;

type RecordedRequests = Arc<Mutex<Vec<Value>>>;

const FRAME_ORIGIN: (f64, f64) = (5.0, 7.0);
const FRAME_SCALE: (f64, f64) = (1.0, 1.0);
const FRAME_VIEWPORT: (f64, f64) = (300.0, 250.0);

/// Where a frame's viewport starts in its parent, the scale one child pixel covers, and the
/// point that frame's own mapping produces in the parent's viewport.
#[derive(Clone, Copy)]
struct FrameGeometry {
    origin: (f64, f64),
    scale: (f64, f64),
    mapped: (f64, f64),
}

/// What a frame element answers: a mapping, or the reason it has none.
#[derive(Clone, Copy)]
enum HopReply {
    Maps(FrameGeometry),
    Blocked(&'static str),
    Refused(&'static str),
}

fn maps(origin: (f64, f64), scale: (f64, f64), mapped: (f64, f64)) -> HopReply {
    HopReply::Maps(FrameGeometry {
        origin,
        scale,
        mapped,
    })
}

fn plain_hop() -> HopReply {
    maps(FRAME_ORIGIN, FRAME_SCALE, FRAME_ORIGIN)
}

fn frame_tree() -> Value {
    json!({ "contexts": [{ "context": "ctx-active", "children": [
        { "context": "ctx-frame" }
    ] }] })
}

fn viewport_reply() -> Value {
    json!({ "type": "success", "result": { "type": "object", "value": [
        ["width", { "type": "number", "value": FRAME_VIEWPORT.0 }],
        ["height", { "type": "number", "value": FRAME_VIEWPORT.1 }],
    ] } })
}

fn frame_reply(geometry: FrameGeometry, scrolled: bool, blocker: Option<&str>) -> Value {
    let mut entries = vec![
        json!(["x", { "type": "number", "value": geometry.mapped.0 }]),
        json!(["y", { "type": "number", "value": geometry.mapped.1 }]),
        json!(["originX", { "type": "number", "value": geometry.origin.0 }]),
        json!(["originY", { "type": "number", "value": geometry.origin.1 }]),
        json!(["scaleX", { "type": "number", "value": geometry.scale.0 }]),
        json!(["scaleY", { "type": "number", "value": geometry.scale.1 }]),
        json!(["scrolled", { "type": "boolean", "value": scrolled }]),
        json!(["blocker", { "type": "null" }]),
        json!(["viewport", { "type": "object", "value": [
            ["width", { "type": "number", "value": FRAME_VIEWPORT.0 }],
            ["height", { "type": "number", "value": FRAME_VIEWPORT.1 }],
        ] }]),
    ];
    if let Some(blocker) = blocker {
        entries[7] = json!(["blocker", { "type": "string", "value": blocker }]);
    }
    json!({ "type": "success", "result": { "type": "object", "value": entries } })
}

fn hop_reply(hop: HopReply, scrolled: bool) -> Value {
    match hop {
        HopReply::Maps(geometry) => frame_reply(geometry, scrolled, None),
        HopReply::Blocked(blocker) => frame_reply(
            FrameGeometry {
                origin: FRAME_ORIGIN,
                scale: FRAME_SCALE,
                mapped: FRAME_ORIGIN,
            },
            scrolled,
            Some(blocker),
        ),
        HopReply::Refused(error) => {
            json!({ "type": "success", "result": { "type": "object", "value": [
                ["error", { "type": "string", "value": error }],
            ] } })
        }
    }
}

fn located(blocker: Option<&str>) -> Value {
    located_at((40.0, 50.0), blocker)
}

fn located_at((x, y): (f64, f64), blocker: Option<&str>) -> Value {
    let mut entries = vec![
        json!(["x", { "type": "number", "value": x }]),
        json!(["y", { "type": "number", "value": y }]),
        json!(["reason", { "type": "null" }]),
        json!(["blocker", { "type": "null" }]),
        json!(["viewport", { "type": "object", "value": [
            ["width", { "type": "number", "value": FRAME_VIEWPORT.0 }],
            ["height", { "type": "number", "value": FRAME_VIEWPORT.1 }],
        ] }]),
    ];
    if let Some(blocker) = blocker {
        entries[3] = json!(["blocker", { "type": "string", "value": blocker }]);
    }
    json!({ "type": "success", "result": { "type": "object", "value": entries } })
}

fn connected(params: &Value) -> Value {
    if params["functionDeclaration"].as_str() == Some(IN_DOCUMENT_JS) {
        return json!({ "type": "success", "result": { "type": "boolean", "value": true } });
    }
    located(None)
}

/// A session whose BiDi socket accepts every command and records every request it received.
async fn recording_session() -> (DaemonState, RecordedRequests) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let (ff, _tx, _calls) = fake_session_with(move |request| {
        captured.lock().unwrap().push(request.clone());
        json!({})
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    (state, requests)
}

async fn state_with_refs(reply: fn(&Value) -> Value) -> (DaemonState, Calls, RecordedRequests) {
    frame_session(frame_tree(), |_| plain_hop(), false, reply, Vec::new()).await
}

/// A session that answers the browser's context tree with `tree`, each frame element with what
/// `hop` reports for its parent context, and the target with the points in `measures` in order
/// (the last one repeating, falling back to `reply` when there are none). Every request is
/// recorded, so a test can see what a command did to the browser.
async fn frame_session(
    tree: Value,
    hop: fn(&str) -> HopReply,
    scrolled: bool,
    reply: fn(&Value) -> Value,
    measures: Vec<(f64, f64)>,
) -> (DaemonState, Calls, RecordedRequests) {
    let queue = Arc::new(Mutex::new(VecDeque::from(measures)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let mut state = DaemonState::new();
    let (mut ff, _tx, calls) = fake_session_with(move |request| {
        captured.lock().unwrap().push(request.clone());
        let params = &request["params"];
        let function = params["functionDeclaration"].as_str().unwrap_or_default();
        match request["method"].as_str() {
            Some("browsingContext.getTree") => tree.clone(),
            Some("browsingContext.locateNodes") => {
                json!({ "nodes": [{ "sharedId": "frame" }] })
            }
            Some("script.callFunction") if function == IN_DOCUMENT_JS => {
                json!({ "type": "success", "result": { "type": "boolean", "value": true } })
            }
            Some("script.callFunction") if function == "() => document" => {
                json!({ "type": "success", "result": { "type": "node", "sharedId": "doc" } })
            }
            Some("script.callFunction") if params["this"]["sharedId"] == "frame" => hop_reply(
                hop(params["target"]["context"].as_str().unwrap_or_default()),
                scrolled,
            ),
            Some("script.callFunction")
                if params["this"].is_null() && function.contains("querySelector") =>
            {
                json!({ "type": "success", "result": { "type": "node", "sharedId": "root" } })
            }
            Some("script.callFunction") if params["this"].is_null() => viewport_reply(),
            Some("script.callFunction") => {
                let next = {
                    let mut queue = queue.lock().unwrap();
                    if queue.len() > 1 {
                        queue.pop_front()
                    } else {
                        queue.front().copied()
                    }
                };
                match next {
                    Some((x, y)) => located_at((x, y), None),
                    None => reply(params),
                }
            }
            _ => json!({}),
        }
    })
    .await;
    ff.contexts
        .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
    ff.refs
        .insert(("ctx-active".into(), "sid-1".into(), "doc".into()), 7);
    ff.refs
        .insert(("ctx-active".into(), "sid-2".into(), "doc".into()), 8);
    state.bidi = Some(ff);
    state
        .ref_map
        .add_with_frame("e1".into(), Some(7), "button", "OK", None, None);
    state
        .ref_map
        .add_with_frame("e2".into(), Some(8), "button", "Cancel", None, None);
    (state, calls, requests)
}

/// Puts the target ref in `context`, so a command has to map out of the frame holding it.
fn target_in(state: &mut DaemonState, context: &str) {
    let ff = state.bidi.as_mut().unwrap();
    ff.refs.retain(|(_, shared_id, _), _| shared_id != "sid-1");
    ff.refs
        .insert((context.into(), "sid-1".into(), "doc".into()), 7);
}

/// The point of the last step in `request` that carries coordinates.
fn dispatch_point(request: &Value) -> Option<(f64, f64)> {
    request["params"]["actions"]
        .as_array()?
        .iter()
        .filter_map(|source| source["actions"].as_array())
        .flatten()
        .rfind(|step| step["x"].is_number() && step["y"].is_number())
        .map(|step| {
            (
                step["x"].as_f64().unwrap_or_default(),
                step["y"].as_f64().unwrap_or_default(),
            )
        })
}

/// The last dispatched pointer batch that carries coordinates.
fn last_pointed_request(requests: &RecordedRequests) -> Option<Value> {
    requests
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|request| {
            request["method"] == "input.performActions" && dispatch_point(request).is_some()
        })
        .cloned()
}

/// The context and the point the pointer was last released at.
fn released_action(requests: &RecordedRequests) -> (Value, (f64, f64)) {
    let request =
        last_pointed_request(requests).expect("a pointer action with coordinates was dispatched");
    (
        request["params"]["context"].clone(),
        dispatch_point(&request).unwrap(),
    )
}

fn dispatched_any(requests: &RecordedRequests) -> bool {
    requests
        .lock()
        .unwrap()
        .iter()
        .any(|request| request["method"] == "input.performActions")
}

/// The action types one `input.performActions` request carries.
fn input_steps(request: &Value) -> Vec<String> {
    request["params"]["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|source| source["actions"].as_array().into_iter().flatten())
        .filter_map(|step| step["type"].as_str().map(str::to_string))
        .collect()
}

/// Every `input.performActions` request the session received, oldest first.
fn input_requests(requests: &RecordedRequests) -> Vec<Value> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request["method"] == "input.performActions")
        .cloned()
        .collect()
}
