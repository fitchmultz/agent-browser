use serde_json::{json, Value};

use super::super::{scroll, scroll_target_error};
use crate::native::actions::DaemonState;
use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply};

fn scrolled_reply(x: f64, y: f64) -> Value {
    json!({ "type": "success", "result": { "type": "object", "value": [
        ["scrolled", { "type": "boolean", "value": true }],
        ["x", { "type": "number", "value": x }],
        ["y", { "type": "number", "value": y }],
    ] } })
}

fn found_node() -> Value {
    json!({ "type": "success", "result": { "type": "node", "sharedId": "sid-1" } })
}

async fn scroll_session_with(reply: Value) -> DaemonState {
    let (ff, _tx, _calls) =
        fake_session_with_replies(move |request| match request["method"].as_str() {
            Some("script.callFunction") => {
                let function = request["params"]["functionDeclaration"]
                    .as_str()
                    .unwrap_or_default();
                if function.contains("querySelector") {
                    FakeReply::Result(found_node())
                } else {
                    FakeReply::Result(reply.clone())
                }
            }
            Some("script.evaluate") => FakeReply::Result(reply.clone()),
            _ => FakeReply::Result(json!({})),
        })
        .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    state
}

#[tokio::test]
async fn scroll_reports_the_deltas_the_page_measured() {
    let mut state = scroll_session_with(scrolled_reply(0.0, 120.0)).await;

    for command in [
        json!({ "selector": "div.scroller", "y": 120 }),
        json!({ "y": 120 }),
    ] {
        assert_eq!(
            scroll(&command, &mut state).await.unwrap(),
            json!({ "scrolled": true, "x": 0.0, "y": 120.0 }),
            "{command}"
        );
    }
}

#[tokio::test]
async fn scroll_treats_a_page_exception_as_no_movement() {
    let exception = json!({ "type": "exception", "exceptionDetails": { "text": "cannot scroll" } });
    let mut state = scroll_session_with(exception).await;

    for command in [
        json!({ "selector": "div.scroller", "y": 120 }),
        json!({ "y": 120 }),
    ] {
        assert_eq!(
            scroll(&command, &mut state).await.unwrap(),
            json!({ "scrolled": false, "x": 0.0, "y": 0.0 }),
            "{command}"
        );
    }
}

#[tokio::test]
async fn scroll_keeps_a_bidi_failure_instead_of_calling_it_a_missing_element() {
    let (ff, _tx, _calls) = fake_session_with_replies(|request| match request["method"].as_str() {
        Some("script.callFunction") | Some("script.evaluate") => FakeReply::Error {
            error: "no such frame",
            message: "Browsing context ctx-active not found",
        },
        _ => FakeReply::Result(json!({})),
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    for command in [
        json!({ "selector": "div.scroller", "y": 120 }),
        json!({ "y": 120 }),
    ] {
        let error = scroll(&command, &mut state).await.unwrap_err();
        assert_eq!(
            error, "no such frame: Browsing context ctx-active not found",
            "{command}"
        );
    }
}

#[test]
fn scroll_errors_keep_browser_failures_verbatim() {
    assert_eq!(
        scroll_target_error("div", "BiDi connection closed".into()),
        "BiDi connection closed"
    );
    assert_eq!(
        scroll_target_error("div", "BiDi command script.evaluate timed out".into()),
        "BiDi command script.evaluate timed out"
    );
    let stale = "Stale ref for role=button name=OK: the page changed since the snapshot. Run snapshot again and use a fresh ref.";
    assert_eq!(scroll_target_error("@e1", stale.into()), stale);
    assert_eq!(
        scroll_target_error(
            "div",
            "Could not resolve selector 'div': SyntaxError".into()
        ),
        "Element not found: div"
    );
}
