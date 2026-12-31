use serde_json::json;

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_close, firefox_command, firefox_data_url, firefox_eval, firefox_fixture, firefox_ok,
    firefox_open, firefox_test_environment, launch_firefox, required_firefox_binary,
};

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_two_finger_swipe_releases_every_touch_pointer() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let page = r#"<!doctype html><html><head><style>html,body{margin:0;height:100%}</style></head><body>
<script>
window.log = [];
window.open = 0;
window.down = 0;
window.up = 0;
window.moves = 0;
const touching = event => event.pointerType === 'touch';
const note = (kind, event) => {
  log.push([kind, Math.round(event.clientX), Math.round(event.clientY)]);
  if (kind === 'down') { open++; down++; } else { open--; up++; }
};
document.addEventListener('pointerdown', event => { if (touching(event)) note('down', event); });
document.addEventListener('pointerup', event => { if (touching(event)) note('up', event); });
document.addEventListener('pointercancel', event => { if (touching(event)) note('cancel', event); });
document.addEventListener('pointermove', event => { if (touching(event) && event.buttons) moves++; });
</script>
</body></html>"#;
    firefox_open(&mut state, &firefox_data_url(page)).await;

    firefox_ok(
        &mut state,
        json!({ "id": "finger-start", "action": "input_touch", "type": "touchStart", "touchPoints": [{ "x": 200, "y": 300 }, { "x": 260, "y": 300 }] }),
    )
    .await;
    assert_eq!(
        firefox_eval(&mut state, "[open, down]").await,
        json!([2, 2]),
        "two fingers must be down"
    );

    firefox_ok(
        &mut state,
        json!({ "id": "finger-swipe", "action": "swipe", "startX": 200, "startY": 420, "endX": 80, "endY": 420 }),
    )
    .await;
    let log = firefox_eval(&mut state, "log").await;
    let last = log
        .as_array()
        .and_then(|rows| rows.last())
        .cloned()
        .unwrap_or(json!(null));
    assert!(
        last[0] == json!("up") && last[1].as_f64().unwrap_or(f64::NAN) <= 90.0,
        "the swipe must release its own pointer at its end point: {log}"
    );
    assert!(
        firefox_eval(&mut state, "moves")
            .await
            .as_f64()
            .unwrap_or(0.0)
            >= 2.0,
        "the swipe must move the pointer: {log}"
    );

    firefox_ok(
        &mut state,
        json!({ "id": "finger-end", "action": "input_touch", "type": "touchEnd" }),
    )
    .await;
    let log = firefox_eval(&mut state, "log").await;
    assert_eq!(
        firefox_eval(&mut state, "[open, down - up]").await,
        json!([0, 0]),
        "every finger must be released: {log}"
    );

    firefox_close(&mut state).await;
}

/// Pointer motion follows the requested input mode and seed for click and drag.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_pointer_motion_follows_input_mode() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(&mut state, r#"document.body.innerHTML = '<button id="hit" style="position:fixed;left:300px;top:200px;width:80px;height:40px">Hit</button><div id="drag-source" style="position:fixed;left:40px;top:120px;width:60px;height:60px"></div><div id="drag-target" style="position:fixed;left:360px;top:300px;width:80px;height:60px"></div>'; window.moves = []; document.addEventListener('pointermove', event => moves.push([Math.round(event.clientX), Math.round(event.clientY), event.buttons]), true); true"#).await;

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "instant", "action": "click", "selector": "#hit", "inputMode": "instant", "seed": 7 }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "moves.splice(0)").await,
        json!([[340, 220, 0]]),
        "instant input reaches the target in one move"
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "away", "action": "mousemove", "x": 40, "y": 40 }),
        )
        .await,
    );
    firefox_eval(&mut state, "moves = []; true").await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "human", "action": "click", "selector": "#hit", "inputMode": "human", "seed": 42 }),
        )
        .await,
    );
    let moves = firefox_eval(&mut state, "moves").await;
    let moves = moves.as_array().cloned().unwrap_or_default();
    assert!(moves.len() > 2, "human input samples the path: {moves:?}");
    assert_eq!(moves.last(), Some(&json!([340, 220, 0])), "{moves:?}");
    assert!(
        moves
            .iter()
            .any(|point| point[1].as_f64().is_some_and(|y| y > 40.0 && y < 220.0)),
        "human input visits intermediate points: {moves:?}"
    );

    firefox_eval(&mut state, "moves = []; true").await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "drag", "action": "drag", "source": "#drag-source", "target": "#drag-target", "inputMode": "human", "seed": 5 }),
        )
        .await,
    );
    let moves = firefox_eval(&mut state, "moves").await;
    let moves = moves.as_array().cloned().unwrap_or_default();
    assert_eq!(moves.last(), Some(&json!([400, 330, 1])), "{moves:?}");
    assert!(
        moves.iter().filter(|point| point[2] == 1).count() > 2,
        "drag moves through intermediate points while the button is held: {moves:?}"
    );
    assert!(
        moves.iter().any(|point| point[2] == 0),
        "the drag approaches the source before pressing: {moves:?}"
    );

    firefox_eval(&mut state, "window.downs = 0; document.addEventListener('pointerdown', () => downs++, true); document.querySelector('#hit').addEventListener('pointerover', () => confirm('moved'), { once: true }); true").await;
    let blocked = firefox_command(
        &mut state,
        json!({ "id": "dialog-move", "action": "click", "selector": "#hit" }),
    )
    .await;
    assert_success(&blocked);
    assert_eq!(get_data(&blocked)["dialogOpened"], true, "{blocked}");
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "dismiss", "action": "dialog", "response": "dismiss" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "downs").await,
        json!(0),
        "a dialog opened on the way stops the press"
    );

    firefox_eval(&mut state, "window.ups = 0; document.addEventListener('pointerup', () => ups++, true); document.querySelector('#drag-target').addEventListener('pointerover', () => confirm('drop?'), { once: true }); true").await;
    let blocked = firefox_command(
        &mut state,
        json!({ "id": "dialog-drag", "action": "drag", "source": "#drag-source", "target": "#drag-target" }),
    )
    .await;
    assert_success(&blocked);
    assert_eq!(get_data(&blocked)["dialogOpened"], true, "{blocked}");
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "accept", "action": "dialog", "response": "accept" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "ups").await,
        json!(1),
        "a drag a dialog interrupted releases the button once the dialog closes"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_html5_drag_drops_payload() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}html5_drag_probe.html", fixture.url)).await;

    let drag = firefox_command(
        &mut state,
        json!({ "id": "drag", "action": "drag", "source": "#source", "target": "#dest" }),
    )
    .await;
    assert_success(&drag);

    let events = firefox_eval(&mut state, "window.__html5DragProbe.events").await;
    let events = events
        .as_array()
        .expect("html5 drag probe should expose events");
    assert!(events
        .iter()
        .any(|event| event["type"] == "dragover" && event["target"] == "dest"));
    assert!(events.iter().any(|event| {
        event["type"] == "drop" && event["target"] == "dest" && event["dropped"] == "probe"
    }));

    for (selector, event, handler, capture) in [
        ("#source", "dragstart", "event.preventDefault()", false),
        (
            "#dest",
            "dragover",
            "event.stopImmediatePropagation()",
            true,
        ),
    ] {
        firefox_eval(&mut state, &format!(
            "window.__html5DragProbe.events.length = 0; document.querySelector('{selector}').addEventListener('{event}', event => {{ {handler}; }}, {{once: true, capture: {capture}}})"
        )).await;
        assert_success(&firefox_command(
            &mut state,
            json!({ "id": "cancelled-drag", "action": "drag", "source": "#source", "target": "#dest" }),
        ).await);
        let events = firefox_eval(&mut state, "window.__html5DragProbe.events").await;
        assert!(!events
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["type"] == "drop"));
    }

    firefox_eval(&mut state, "dest.style.cssText = 'position:absolute;top:1500px;z-index:2'; source.addEventListener('dragstart', event => { const rect = source.getBoundingClientRect(); window.__dragOffset = event.clientY - rect.top - rect.height / 2; }, {once:true})").await;
    assert_success(&firefox_command(
        &mut state,
        json!({ "id": "offscreen-drag", "action": "drag", "source": "#source", "target": "#dest" }),
    ).await);
    assert_eq!(firefox_eval(&mut state, "window.__dragOffset").await, 0);

    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_drag_scrolls_destination_and_releases_on_failure() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}forms.html", fixture.url)).await;
    firefox_eval(&mut state, "window.__dragTrace = []; document.addEventListener('pointerdown', e => __dragTrace.push(`down:${e.target.id}:${e.buttons}`), true); document.addEventListener('pointerup', e => __dragTrace.push(`up:${e.target.id}:${e.buttons}`), true)").await;

    let drag = firefox_command(
        &mut state,
        json!({ "id": "drag", "action": "drag", "source": "#drag-source", "target": "#drag-target" }),
    )
    .await;
    assert_success(&drag);
    assert_eq!(
        firefox_eval(&mut state, "window.__dragTrace.join('|')").await,
        "down:drag-source:1|up:drag-target:0"
    );

    firefox_eval(
        &mut state,
        "window.__dragTrace = []; document.querySelector('#drag-cover').style.display = 'block'",
    )
    .await;
    let failed_drag = firefox_command(
        &mut state,
        json!({ "id": "blocked-drag", "action": "drag", "source": "#drag-source", "target": "#drag-target" }),
    )
    .await;
    assert!(
        !failed_drag["success"].as_bool().unwrap_or(true),
        "{failed_drag}"
    );
    assert!(failed_drag["error"]
        .as_str()
        .unwrap_or("")
        .contains("drag-cover"));
    assert!(firefox_eval(&mut state, "window.__dragTrace.join('|')")
        .await
        .as_str()
        .unwrap_or("")
        .ends_with(":0"));
    firefox_close(&mut state).await;
}
