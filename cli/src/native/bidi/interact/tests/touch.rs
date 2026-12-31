use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::super::{input_touch, swipe};
use super::{input_requests, recording_session, RecordedRequests};
use crate::native::actions::DaemonState;
use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply};

/// A start that presses two fingers, the shape a pinch or a two-finger scroll uses.
fn two_finger_start() -> Value {
    json!({ "type": "touchStart", "touchPoints": [{ "x": 1, "y": 2 }, { "x": 3, "y": 4 }] })
}

/// The `input.performActions` parameters Firefox received, so a test can assert the pointers a
/// command really dispatched instead of only the state it kept.
fn touch_batches(requests: &RecordedRequests) -> Vec<Value> {
    input_requests(requests)
        .into_iter()
        .map(|request| request["params"].clone())
        .collect()
}

fn finger_ids(params: &Value) -> Vec<String> {
    params["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|source| source["id"].as_str().map(String::from))
        .collect()
}

fn finger_steps(params: &Value, finger: usize) -> Vec<&str> {
    params["actions"][finger]["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["type"].as_str())
        .collect()
}

/// A swipe drives its own short-lived finger, so the two fingers a start left down have to
/// survive it and still be released by the end. Clearing the record on the swipe stranded them:
/// the end then counted zero fingers and sent no pointer-up at all.
#[tokio::test]
async fn a_swipe_keeps_the_fingers_a_previous_start_holds_down() {
    let (mut state, requests) = recording_session().await;

    assert_eq!(
        input_touch(&two_finger_start(), &mut state).await.unwrap(),
        json!({ "dispatched": "touchStart" })
    );
    swipe(&json!({ "direction": "up", "distance": 120 }), &mut state)
        .await
        .unwrap();
    assert_eq!(
        input_touch(&json!({ "type": "touchEnd" }), &mut state)
            .await
            .unwrap(),
        json!({ "dispatched": "touchEnd" })
    );

    let batches = touch_batches(&requests);
    assert_eq!(batches.len(), 3, "{batches:?}");
    assert_eq!(finger_ids(&batches[0]), ["finger0", "finger1"]);
    for finger in 0..2 {
        assert_eq!(
            finger_steps(&batches[0], finger),
            ["pointerMove", "pointerDown"]
        );
    }

    assert_eq!(finger_ids(&batches[1]), ["touch"]);
    let swipe_steps = finger_steps(&batches[1], 0);
    assert_eq!(
        swipe_steps
            .iter()
            .filter(|step| **step == "pointerDown")
            .count(),
        1
    );
    assert_eq!(swipe_steps.last().copied(), Some("pointerUp"));

    assert_eq!(finger_ids(&batches[2]), ["finger0", "finger1"]);
    for finger in 0..2 {
        assert_eq!(
            finger_steps(&batches[2], finger),
            ["pointerUp"],
            "{batches:?}"
        );
    }
    assert!(state.bidi.as_ref().unwrap().touches.is_empty());
}

/// Fingers belong to the tab that pressed them: an end in another tab must not release them,
/// and coming back has to release them in the tab that still holds them.
#[tokio::test]
async fn a_tab_switch_keeps_each_tabs_held_fingers_separate() {
    let (mut state, requests) = recording_session().await;
    state
        .bidi
        .as_mut()
        .unwrap()
        .contexts
        .record(&json!({ "context": "ctx-other" }));

    input_touch(
        &json!({ "type": "touchStart", "touchPoints": [{ "x": 1, "y": 2 }] }),
        &mut state,
    )
    .await
    .unwrap();
    state.bidi.as_mut().unwrap().contexts.activate("ctx-other");
    input_touch(&json!({ "type": "touchEnd" }), &mut state)
        .await
        .unwrap();
    assert_eq!(
        touch_batches(&requests).len(),
        1,
        "the other tab holds no fingers, so it has nothing to release"
    );

    state.bidi.as_mut().unwrap().contexts.activate("ctx-active");
    input_touch(&json!({ "type": "touchEnd" }), &mut state)
        .await
        .unwrap();
    let batches = touch_batches(&requests);
    assert_eq!(batches.len(), 2, "{batches:?}");
    assert_eq!(batches[1]["context"], "ctx-active");
    assert_eq!(finger_steps(&batches[1], 0), ["pointerUp"]);
    assert!(state.bidi.as_ref().unwrap().touches.is_empty());
}

/// A destroyed tab takes its held fingers with it, so a context id Firefox hands to a new tab
/// cannot release pointers that died with the old one.
#[tokio::test]
async fn destroying_a_tab_drops_the_fingers_it_was_holding() {
    let (mut state, requests) = recording_session().await;
    {
        let ff = state.bidi.as_mut().unwrap();
        ff.contexts.record(&json!({ "context": "ctx-other" }));
        ff.contexts.activate("ctx-other");
    }
    input_touch(&two_finger_start(), &mut state).await.unwrap();
    assert_eq!(finger_ids(&touch_batches(&requests)[0]).len(), 2);

    let mut dialog = None;
    state
        .bidi
        .as_mut()
        .unwrap()
        .forget_context("ctx-other", &mut dialog);
    assert!(
        state.bidi.as_ref().unwrap().touches.is_empty(),
        "the destroyed tab keeps no pointers"
    );

    {
        let ff = state.bidi.as_mut().unwrap();
        ff.contexts.record(&json!({ "context": "ctx-other" }));
        ff.contexts.activate("ctx-other");
    }
    input_touch(&json!({ "type": "touchEnd" }), &mut state)
        .await
        .unwrap();
    assert_eq!(
        touch_batches(&requests).len(),
        1,
        "a fresh tab with the dead tab's context id has no fingers to release"
    );
}

/// The active context can be one the registry never recorded, which happens when its
/// `contextCreated` event was lost. The batch still goes to that context, so the fingers it
/// pressed have to be released from it rather than stranded.
#[tokio::test]
async fn a_context_the_registry_never_recorded_still_releases_its_fingers() {
    let (mut state, requests) = recording_session().await;
    state
        .bidi
        .as_mut()
        .unwrap()
        .contexts
        .activate("ctx-unknown");

    input_touch(
        &json!({ "type": "touchStart", "touchPoints": [{ "x": 5, "y": 6 }] }),
        &mut state,
    )
    .await
    .unwrap();
    input_touch(&json!({ "type": "touchEnd" }), &mut state)
        .await
        .unwrap();

    let batches = touch_batches(&requests);
    assert_eq!(batches.len(), 2, "{batches:?}");
    assert_eq!(batches[0]["context"], "ctx-unknown");
    assert_eq!(finger_steps(&batches[0], 0), ["pointerMove", "pointerDown"]);
    assert_eq!(batches[1]["context"], "ctx-unknown");
    assert_eq!(finger_steps(&batches[1], 0), ["pointerUp"]);
    assert!(state.bidi.as_ref().unwrap().touches.is_empty());
}

/// The batch goes out and the prompt wins the race, so the reply never says whether the fingers
/// went down. Recording them would claim a release the browser never confirmed.
#[tokio::test]
async fn a_prompt_that_takes_over_a_start_leaves_no_fingers_behind() {
    let prompt = json!({
        "type": "event",
        "method": "browsingContext.userPromptOpened",
        "params": { "context": "ctx-active", "type": "alert", "message": "stop" },
    });
    let events: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>> =
        Arc::new(Mutex::new(None));
    let sender = events.clone();
    let (ff, tx, calls) = fake_session_with_replies(move |request| {
        if request["method"] == "input.performActions" {
            if let Some(tx) = sender.lock().unwrap().as_ref() {
                tx.send(prompt.clone()).unwrap();
            }
            return FakeReply::Silent;
        }
        FakeReply::Result(json!({}))
    })
    .await;
    *events.lock().unwrap() = Some(tx);
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    assert_eq!(
        input_touch(&two_finger_start(), &mut state).await.unwrap(),
        json!({ "dispatched": "touchStart" })
    );
    assert!(
        state.bidi.as_ref().unwrap().touches.is_empty(),
        "the batch a prompt took over was never confirmed"
    );

    input_touch(&json!({ "type": "touchEnd" }), &mut state)
        .await
        .unwrap();
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|method| *method == "input.performActions")
            .count(),
        1,
        "an unconfirmed start leaves nothing for the end to release"
    );
}

/// A batch that fails moved nothing in the browser, so it must record nothing and report the
/// failure instead of pretending the fingers are down.
#[tokio::test]
async fn a_touch_batch_that_fails_records_nothing_and_reports_the_error() {
    let (ff, _tx, _calls) = fake_session_with_replies(|request| {
        if request["method"] == "input.performActions" {
            FakeReply::Silent
        } else {
            FakeReply::Result(json!({}))
        }
    })
    .await;
    tokio::time::pause();
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    let error = input_touch(
        &json!({ "type": "touchStart", "touchPoints": [{ "x": 1, "y": 2 }] }),
        &mut state,
    )
    .await
    .unwrap_err();

    assert!(error.contains("timed out"), "{error}");
    assert!(state.bidi.as_ref().unwrap().touches.is_empty());
}
