use serde_json::json;

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_assert_reflow_hit, firefox_below_fold, firefox_close, firefox_command,
    firefox_data_url, firefox_eval, firefox_fixture, firefox_frame_page, firefox_log, firefox_ok,
    firefox_open, firefox_ref, firefox_reflow_page, firefox_scaled_frame_box,
    firefox_test_environment, launch_firefox, required_firefox_binary, REFLOW_FRAME_STYLE,
    SCALED_FRAME_COVER, SCALED_FRAME_STYLE,
};

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_click_buttons_modifiers_and_double_click() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let setup = r#"
        document.body.innerHTML = '<button id="target" style="width:200px;height:80px">t</button>';
        window.__log = [];
        for (const type of ["mousedown", "mouseup", "click", "auxclick", "dblclick", "contextmenu"]) {
            document.addEventListener(type, (e) => {
                if (type === "contextmenu") e.preventDefault();
                window.__log.push(`${type}:${e.button}:${e.detail}:${+e.metaKey}${+e.shiftKey}`);
            }, true);
        }
        true
    "#;
    assert_eq!(firefox_eval(&mut state, setup).await, json!(true));

    let reset = "window.__log = []; true";
    assert_eq!(firefox_eval(&mut state, reset).await, json!(true));
    assert_success(
        &firefox_act(&mut state, "click", "#target", json!({ "button": "right" })).await,
    );
    let lines = firefox_log(&mut state).await;
    assert!(
        lines.iter().any(|line| line.starts_with("contextmenu:2:")),
        "a right click must open the context menu: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.starts_with("click:")),
        "a right click must not fire click: {lines:?}"
    );

    assert_eq!(firefox_eval(&mut state, reset).await, json!(true));
    assert_success(
        &firefox_act(
            &mut state,
            "click",
            "#target",
            json!({ "button": "middle" }),
        )
        .await,
    );
    let lines = firefox_log(&mut state).await;
    assert!(
        lines.iter().any(|line| line.starts_with("auxclick:1:")),
        "a middle click must fire auxclick with button 1: {lines:?}"
    );

    assert_eq!(firefox_eval(&mut state, reset).await, json!(true));
    assert_success(
        &firefox_act(
            &mut state,
            "click",
            "#target",
            json!({ "modifiers": 4 | 8 }),
        )
        .await,
    );
    let lines = firefox_log(&mut state).await;
    assert!(
        lines.iter().any(|line| line == "click:0:1:11"),
        "meta and shift must be held during the click: {lines:?}"
    );

    assert_eq!(firefox_eval(&mut state, reset).await, json!(true));
    assert_success(&firefox_act(&mut state, "dblclick", "#target", json!({})).await);
    let log = firefox_log(&mut state).await;
    let clicks = log.iter().filter(|line| line.starts_with("click:")).count();
    assert_eq!(clicks, 2, "a double click must send two full clicks");
    assert!(
        log.contains(&"dblclick:0:2:00".into()),
        "no dblclick: {log:?}"
    );

    let rejected = firefox_act(&mut state, "click", "#target", json!({ "button": "bogus" })).await;
    assert!(
        rejected.get("error").is_some(),
        "an unknown button must fail: {rejected}"
    );

    firefox_close(&mut state).await;
}

/// Clicking with `--modifiers` when `onclick` or `onmousedown` opens `confirm()` returns
/// `dialogOpened` promptly and releases the modifier (and any held button) once the dialog closes.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_modified_click_opening_dialog_defers_modifier_release() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(
        &mut state,
        "data:text/html,\
        <button id=on-click>Click confirm</button>\
        <button id=on-down>Down confirm</button>\
        <button id=plain>Plain</button>\
        <script>\
          window.log = [];\
          document.getElementById('on-click').addEventListener('click', e => {\
            window.log.push('click:' + e.shiftKey);\
            confirm('from click');\
          });\
          document.getElementById('on-down').addEventListener('mousedown', e => {\
            window.log.push('down:' + e.shiftKey);\
            confirm('from down');\
          });\
          document.getElementById('plain').addEventListener('click', e => {\
            window.log.push('plain:' + e.shiftKey + ':' + e.buttons);\
          });\
        </script>",
    )
    .await;

    let click_resp = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        firefox_act(&mut state, "click", "#on-click", json!({ "modifiers": 8 })),
    )
    .await
    .expect("shift-click opening confirm() must not block on modifier release");
    assert_success(&click_resp);
    assert_eq!(get_data(&click_resp)["dialogOpened"], true, "{click_resp}");
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "d1", "action": "dialog", "response": "accept" }),
        )
        .await,
    );
    assert_success(&firefox_act(&mut state, "click", "#plain", json!({})).await);

    let down_resp = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        firefox_act(&mut state, "click", "#on-down", json!({ "modifiers": 8 })),
    )
    .await
    .expect("shift-mousedown opening confirm() must not block on modifier release");
    assert_success(&down_resp);
    assert_eq!(get_data(&down_resp)["dialogOpened"], true, "{down_resp}");
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "d2", "action": "dialog", "response": "accept" }),
        )
        .await,
    );
    assert_success(&firefox_act(&mut state, "click", "#plain", json!({})).await);

    assert_eq!(
        firefox_eval(&mut state, "JSON.stringify(window.log)").await,
        "[\"click:true\",\"plain:false:0\",\"down:true\",\"plain:false:0\"]"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_review_pointer_motion_and_wheel() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(&mut state, r#"document.body.innerHTML = '<div id="right" style="position:fixed;left:320px;top:20px;width:200px;height:200px"></div>'; window.moves=[]; window.wheels=[]; document.addEventListener('pointermove', e => moves.push([e.clientX,e.clientY])); document.addEventListener('wheel', e => { wheels.push([e.clientX,e.clientY,e.target.id]); e.preventDefault(); }, {passive:false}); true"#).await;
    firefox_eval(&mut state, "document.querySelector('#right').style.cssText='position:fixed;left:-100px;top:0;width:300px;height:200px'; moves=[]; true").await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"clipped-hover", "action":"hover", "selector":"#right"}),
        )
        .await,
    );
    let actual_pointer = firefox_eval(&mut state, "moves.at(-1)").await;
    assert_eq!(actual_pointer, json!([100, 100]));
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"clipped-wheel", "action":"wheel", "deltaY":20}),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "wheels.at(-1)").await,
        json!([100, 100, "right"])
    );
    firefox_open(&mut state, &fixture.url).await;
    for _ in 0..100 {
        if firefox_eval(&mut state, "document.readyState").await == json!("complete") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    firefox_eval(
        &mut state,
        "document.body.innerHTML = '<div style=\"height:4000px\">tall</div>'; window.scrollTo(0, 0); document.body.scrollHeight",
    )
    .await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"fractional-wheel", "action":"wheel", "x":100.5, "y":100.5, "deltaY":150.5}),
        )
        .await,
    );
    let mut scroll = firefox_eval(
        &mut state,
        "({ y: window.scrollY, height: document.body.scrollHeight })",
    )
    .await;
    for _ in 0..100 {
        if scroll["y"].as_f64().is_some_and(|scroll_y| scroll_y > 0.0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        scroll = firefox_eval(
            &mut state,
            "({ y: window.scrollY, height: document.body.scrollHeight })",
        )
        .await;
    }
    assert!(
        scroll["y"].as_f64().is_some_and(|scroll_y| scroll_y > 0.0),
        "fractional wheel must scroll the page: {scroll}"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_mouse_uses_local_coordinates() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(&mut state, r#"document.body.innerHTML = '<iframe id="f" style="position:fixed;left:150px;top:100px;width:300px;height:250px;border:10px solid" srcdoc="<button id=target style=width:100px;height:100px>Target</button>"></iframe>'; true"#).await;
    assert_success(&firefox_act(&mut state, "frame", "#f", json!({})).await);
    firefox_eval(&mut state, "window.events=[]; for (const t of ['mousedown','mouseup','wheel']) document.addEventListener(t, e => { events.push([t,e.clientX,e.clientY,e.target.id]); if (t === 'wheel') e.preventDefault(); }, {passive:false}); true").await;
    assert_success(&firefox_act(&mut state, "hover", "#target", json!({})).await);
    for command in [
        json!({"id":"down", "action":"mousedown"}),
        json!({"id":"up", "action":"mouseup"}),
        json!({"id":"wheel", "action":"wheel", "deltaY":10}),
        json!({"id":"raw", "action":"input_mouse", "type":"mousePressed"}),
        json!({"id":"raw-up", "action":"input_mouse", "type":"mouseReleased"}),
    ] {
        assert_success(&firefox_command(&mut state, command).await);
    }
    assert_eq!(
        firefox_eval(&mut state, "events").await,
        json!([
            ["mousedown", 58, 58, "target"],
            ["mouseup", 58, 58, "target"],
            ["wheel", 58, 58, "target"],
            ["mousedown", 58, 58, "target"],
            ["mouseup", 58, 58, "target"]
        ])
    );
    assert_success(&firefox_command(&mut state, json!({"id":"main", "action":"mainframe"})).await);
    firefox_eval(&mut state, &format!("new Promise(resolve => {{ document.body.innerHTML = '<iframe id=other style=\"position:fixed;left:150px;top:100px;width:300px;height:250px;border:10px solid;transform:scale(1.5);transform-origin:0 0\" src=\"{}/frame.html\"></iframe>'; document.querySelector('#other').onload = () => resolve(true); }})", fixture.other)).await;
    assert_success(&firefox_act(&mut state, "frame", "#other", json!({})).await);
    firefox_eval(&mut state, "document.body.innerHTML='<button id=target style=width:100px;height:100px>Target</button>'; window.events=[]; for (const t of ['mousedown','mouseup','wheel']) document.addEventListener(t, e => { events.push([t,e.clientX,e.clientY,e.target.id]); if (t === 'wheel') e.preventDefault(); }, {passive:false}); true").await;
    assert_success(&firefox_act(&mut state, "hover", "#target", json!({})).await);
    for command in [
        json!({"id":"down2", "action":"mousedown"}),
        json!({"id":"up2", "action":"mouseup"}),
        json!({"id":"wheel2", "action":"wheel", "deltaY":10}),
    ] {
        assert_success(&firefox_command(&mut state, command).await);
    }
    assert_eq!(
        firefox_eval(&mut state, "events").await,
        json!([
            ["mousedown", 58, 58, "target"],
            ["mouseup", 58, 58, "target"],
            ["wheel", 58, 58, "target"]
        ])
    );

    firefox_ok(&mut state, json!({ "id": "main", "action": "mainframe" })).await;
    firefox_eval(
        &mut state,
        &format!(
            "new Promise(resolve => {{ document.body.style.margin='0'; document.body.innerHTML = '<iframe id=frame style=\"{SCALED_FRAME_STYLE}\" src=\"{}/frame.html\"></iframe><div id=cover style=\"{SCALED_FRAME_COVER}\"></div>'; document.querySelector('#frame').onload = () => resolve(true); }})",
            fixture.other
        ),
    )
    .await;
    let frame_box = firefox_scaled_frame_box(&mut state).await;
    let api = frame_box["api"].as_str().unwrap_or("");
    let origin = (
        frame_box["x"].as_f64().unwrap_or(f64::NAN),
        frame_box["y"].as_f64().unwrap_or(f64::NAN),
    );
    let scale = frame_box["scale"].as_f64().unwrap_or(f64::NAN);
    assert!(
        (api == "function" || api == "undefined")
            && (origin.0 - 100.0).abs() <= 0.5
            && (origin.1 - 50.0).abs() <= 0.5
            && (scale - 2.0).abs() <= 0.01,
        "the rect fallback must report the frame's scaled box at (100, 50): {frame_box}"
    );
    if api == "function" {
        let quad = &frame_box["quad"][0];
        assert!(
            quad.is_array()
                && (quad[0].as_f64().unwrap_or(f64::NAN) - origin.0).abs() <= 0.5
                && (quad[1].as_f64().unwrap_or(f64::NAN) - origin.1).abs() <= 0.5,
            "getBoxQuads must report the origin the rect fallback reports: {frame_box}"
        );
    }

    assert_success(&firefox_act(&mut state, "frame", "#frame", json!({})).await);
    firefox_eval(
        &mut state,
        "document.documentElement.style.margin='0'; document.body.style.margin='0'; document.body.innerHTML='<button id=target style=\"position:absolute;left:0;top:0;width:80px;height:80px;border:0\">Target</button><button id=ghost style=\"position:absolute;left:80px;top:80px;width:80px;height:80px;border:0\">Ghost</button>'; window.events=[]; for (const type of ['mousedown','mouseup','wheel']) document.addEventListener(type, event => { events.push([type, Math.round(event.clientX), Math.round(event.clientY), event.target.id || event.target.tagName.toLowerCase()]); if (type === 'wheel') event.preventDefault(); }, { passive: false }); window.clicks=[]; for (const button of document.querySelectorAll('button')) button.onclick = () => clicks.push(button.id); true",
    )
    .await;
    firefox_ok(&mut state, json!({ "id": "main", "action": "mainframe" })).await;

    let visible = (origin.0 + scale * 60.0, origin.1 + scale * 60.0);
    firefox_ok(
        &mut state,
        json!({ "id": "move", "action": "mousemove", "x": visible.0, "y": visible.1 }),
    )
    .await;
    assert_success(&firefox_act(&mut state, "frame", "#frame", json!({})).await);
    firefox_eval(&mut state, "events = []; true").await;
    for command in [
        json!({ "id": "down", "action": "mousedown" }),
        json!({ "id": "up", "action": "mouseup" }),
        json!({ "id": "wheel", "action": "wheel", "deltaY": 10 }),
    ] {
        assert_success(&firefox_command(&mut state, command).await);
    }
    assert_eq!(
        firefox_eval(&mut state, "events").await,
        json!([
            ["mousedown", 40, 40, "target"],
            ["mouseup", 40, 40, "target"],
            ["wheel", 40, 40, "target"]
        ]),
        "coordinate-less input must land in the scaled frame's own coordinates"
    );

    firefox_eval(&mut state, "clicks = []; true").await;
    let target = firefox_ref(&mut state, "Target").await;
    let blocked = firefox_act(&mut state, "click", &target, json!({})).await;
    assert_eq!(
        firefox_eval(&mut state, "clicks").await,
        json!(["target"]),
        "a cover over the unscaled point must not refuse a click through a scaled frame: {blocked}"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_reflow_after_scroll_clicks_the_moved_target() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    firefox_open(
        &mut state,
        &firefox_data_url(&firefox_reflow_page(1400, "Target")),
    )
    .await;

    let target = firefox_ref(&mut state, "Target").await;
    firefox_eval(&mut state, "rescroll()").await;
    firefox_eval(&mut state, "arm(); true").await;
    firefox_below_fold(&mut state, "page").await;

    assert_success(&firefox_act(&mut state, "click", &target, json!({})).await);
    firefox_assert_reflow_hit(&mut state, "page").await;

    firefox_open(
        &mut state,
        &firefox_data_url(&firefox_frame_page(
            REFLOW_FRAME_STYLE,
            "display:none",
            &firefox_reflow_page(900, "Inner target"),
        )),
    )
    .await;
    assert_success(&firefox_act(&mut state, "frame", "#frame", json!({})).await);
    let inner = firefox_ref(&mut state, "Inner target").await;
    firefox_eval(&mut state, "rescroll()").await;
    firefox_eval(&mut state, "arm(); true").await;
    firefox_below_fold(&mut state, "frame").await;

    assert_success(&firefox_act(&mut state, "click", &inner, json!({})).await);
    firefox_assert_reflow_hit(&mut state, "frame").await;
    firefox_close(&mut state).await;
}
