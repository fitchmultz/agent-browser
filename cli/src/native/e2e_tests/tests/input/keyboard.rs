use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data};

#[tokio::test]
#[ignore]
async fn e2e_hover_scroll_press() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<html><body style='height:3000px'>",
        "<button id='btn' onmouseover=\"this.textContent='hovered'\">Hover me</button>",
        "<input id='input' onkeydown=\"this.dataset.key=event.key\">",
        "</body></html>"
    );

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Hover
    let resp = execute_command(
        &json!({ "id": "3", "action": "hover", "selector": "#btn" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Scroll
    let resp = execute_command(
        &json!({ "id": "4", "action": "scroll", "y": 500 }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "5", "action": "evaluate", "script": "window.scrollY" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let scroll_y = get_data(&resp)["result"].as_f64().unwrap();
    assert!(scroll_y > 0.0, "Should have scrolled down");

    // Press key
    let resp = execute_command(
        &json!({ "id": "6", "action": "press", "key": "Enter" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["pressed"], "Enter");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// One `press` must produce exactly one keydown/keyup pair whose `code`
/// matches the key. Sending the Windows VK code as `nativeVirtualKeyCode`
/// made macOS Chrome resolve a different physical key and repeat keydown
/// thousands of times per second until navigation.
#[tokio::test]
#[ignore]
async fn e2e_press_dispatches_single_keystroke() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<html><body><script>",
        "window.__events=[];",
        "addEventListener('keydown',e=>__events.push('down:'+e.key+'/'+e.code));",
        "addEventListener('keyup',e=>__events.push('up:'+e.key+'/'+e.code));",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    for (i, (key, expected)) in [
        ("a", "a/KeyA"),
        ("Escape", "Escape/Escape"),
        ("End", "End/End"),
        ("Enter", "Enter/Enter"),
    ]
    .into_iter()
    .enumerate()
    {
        let resp = execute_command(
            &json!({ "id": format!("reset-{i}"), "action": "evaluate", "script": "window.__events=[]" }),
            &mut state,
        )
        .await;
        assert_success(&resp);

        let resp = execute_command(
            &json!({ "id": format!("press-{i}"), "action": "press", "key": key }),
            &mut state,
        )
        .await;
        assert_success(&resp);

        // Give a stuck key time to auto-repeat before counting.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let resp = execute_command(
            &json!({ "id": format!("read-{i}"), "action": "evaluate", "script": "window.__events" }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert_eq!(
            get_data(&resp)["result"],
            json!([format!("down:{expected}"), format!("up:{expected}")]),
            "press {key}"
        );
    }

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_type_into_focused_canvas_dispatches_key_events() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // A canvas app reads raw key events; `Input.insertText` writes nothing
    // here, so `type` used to report success while the page saw no input.
    let canvas = concat!(
        "data:text/html,<html><body><canvas id=c tabindex=0 width=300 height=150></canvas><script>",
        "window.__keys=[];",
        "const c=document.getElementById('c');",
        "for(const t of ['keydown','keypress','keyup'])",
        "c.addEventListener(t,e=>__keys.push(t+':'+e.key));",
        "c.focus();",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": canvas }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // `keyboard type` goes to the focused canvas.
    let resp = execute_command(
        &json!({ "id": "3", "action": "keyboard", "subaction": "type", "text": "ab" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_evaluate(
        &mut state,
        "4",
        "__keys",
        json!([
            "keydown:a",
            "keypress:a",
            "keyup:a",
            "keydown:b",
            "keypress:b",
            "keyup:b"
        ]),
    )
    .await;

    // `type <selector>` on the canvas dispatches the same key events.
    let resp = execute_command(
        &json!({ "id": "5", "action": "evaluate", "script": "window.__keys=[]" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "6", "action": "type", "selector": "#c", "text": "cd" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_evaluate(
        &mut state,
        "7",
        "__keys",
        json!([
            "keydown:c",
            "keypress:c",
            "keyup:c",
            "keydown:d",
            "keypress:d",
            "keyup:d"
        ]),
    )
    .await;

    // A text control keeps the insert path: the text lands, and no key events
    // are sent for it.
    let input = concat!(
        "data:text/html,<html><body><input id=i><canvas id=c tabindex=0></canvas><script>",
        "window.__keys=[];",
        "const i=document.getElementById('i');",
        "for(const t of ['keydown','keyup']) i.addEventListener(t,e=>__keys.push(t));",
        "document.getElementById('c').onkeydown=e=>{",
        "if(e.key==='Enter') i.focus(); else window.canvasKey=e.key; };",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "8", "action": "navigate", "url": input }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "9", "action": "type", "selector": "#i", "text": "hi" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_evaluate(
        &mut state,
        "10",
        "({ keys: __keys, value: document.getElementById('i').value })",
        json!({ "keys": [], "value": "hi" }),
    )
    .await;

    // A single call can move from the input to the canvas and back.
    let resp = execute_command(
        &json!({ "id": "mixed", "action": "keyboard", "subaction": "type", "text": "x\ty\nz" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_evaluate(
        &mut state,
        "mixed-result",
        "[window.canvasKey, i.value, __keys.length]",
        json!(["y", "hixz", 2]),
    )
    .await;

    let resp = execute_command(&json!({ "id": "11", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_keydown_keyup_send_code_and_key_code() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<input id='i'><script>",
        "window.__k=[];",
        "for(const t of ['keydown','keypress','keyup'])",
        "addEventListener(t,e=>__k.push(t+' '+e.key+' '+e.code+' '+e.keyCode+' '",
        "+e.location+' '+e.shiftKey),true);",
        "</script>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "focus", "selector": "#i" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let steps = [
        ("keydown", "w"),
        ("keyup", "w"),
        ("keydown", "Shift"),
        ("keyup", "Shift"),
        ("keydown", "KeyD"),
        ("keyup", "KeyD"),
        ("keydown", "ArrowUp"),
        ("keyup", "ArrowUp"),
        ("press", "Shift"),
    ];
    for (i, (action, key)) in steps.iter().enumerate() {
        let resp = execute_command(
            &json!({ "id": format!("k{i}"), "action": action, "key": key }),
            &mut state,
        )
        .await;
        assert_success(&resp);
    }

    assert_evaluate(
        &mut state,
        "4",
        "({ events: __k, value: document.getElementById('i').value })",
        json!({
            "events": [
                "keydown w KeyW 87 0 false",
                "keypress w KeyW 119 0 false",
                "keyup w KeyW 87 0 false",
                "keydown Shift ShiftLeft 16 1 true",
                "keyup Shift ShiftLeft 16 1 false",
                "keydown d KeyD 68 0 false",
                "keypress d KeyD 100 0 false",
                "keyup d KeyD 68 0 false",
                "keydown ArrowUp ArrowUp 38 0 false",
                "keyup ArrowUp ArrowUp 38 0 false",
                "keydown Shift ShiftLeft 16 1 true",
                "keyup Shift ShiftLeft 16 1 false",
            ],
            "value": "wd",
        }),
    )
    .await;

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_press_applies_shift_alt_and_held_modifiers() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<input id=f><script>window.log=[];",
        "addEventListener('keydown',e=>log.push(e.key+' shift='+e.shiftKey+' alt='+e.altKey),true)",
        "</script>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "3", "action": "focus", "selector": "#f" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    for (i, mut cmd) in [
        json!({ "action": "press", "key": "Shift+l" }),
        json!({ "action": "press", "key": "Shift+1" }),
        json!({ "action": "press", "key": "Alt+l" }),
        json!({ "action": "keydown", "key": "Shift" }),
        json!({ "action": "press", "key": "l" }),
        json!({ "action": "keyup", "key": "Shift" }),
        json!({ "action": "press", "key": "l" }),
    ]
    .into_iter()
    .enumerate()
    {
        cmd["id"] = json!(format!("key-{i}"));
        let resp = execute_command(&cmd, &mut state).await;
        assert_success(&resp);
    }

    assert_evaluate(
        &mut state,
        "4",
        "({ log, value: document.getElementById('f').value })",
        json!({
            "log": [
                "Shift shift=true alt=false",
                "L shift=true alt=false",
                "Shift shift=true alt=false",
                "! shift=true alt=false",
                "Alt shift=false alt=true",
                "l shift=false alt=true",
                "Shift shift=true alt=false",
                "L shift=true alt=false",
                "l shift=false alt=false",
            ],
            "value": "L!Ll",
        }),
    )
    .await;

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_held_modifier_reaches_mouse_events() {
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
            "action": "evaluate",
            "script": r#"(() => {
                window.__mods = [];
                for (const type of ['keydown', 'pointermove', 'pointerdown', 'pointerup']) {
                    document.addEventListener(type, (e) => window.__mods.push(`${type}:${e.altKey}:${e.shiftKey}`));
                }
                return true;
            })()"#
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let steps = [
        json!({ "action": "keydown", "key": "Alt" }),
        json!({ "action": "mousemove", "x": 20, "y": 20 }),
        json!({ "action": "mousedown", "button": "left" }),
        json!({ "action": "mousemove", "x": 60, "y": 60 }),
        json!({ "action": "mouseup", "button": "left" }),
        json!({ "action": "keyup", "key": "Alt" }),
        json!({ "action": "keydown", "key": "Shift" }),
        json!({ "action": "mousemove", "x": 80, "y": 80 }),
        json!({ "action": "keyup", "key": "Shift" }),
        json!({ "action": "mousemove", "x": 90, "y": 90 }),
    ];
    for (i, mut step) in steps.into_iter().enumerate() {
        step["id"] = json!(format!("s{i}"));
        assert_success(&execute_command(&step, &mut state).await);
    }

    assert_evaluate(
        &mut state,
        "3",
        "window.__mods",
        json!([
            "keydown:true:false",
            "pointermove:true:false",
            "pointerdown:true:false",
            "pointermove:true:false",
            "pointerup:true:false",
            "keydown:false:true",
            "pointermove:false:true",
            "pointermove:false:false",
        ]),
    )
    .await;

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_press_chord_dispatches_modifier_key_events() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<html><body><input id='input'><script>",
        "window.events=[];const input=document.getElementById('input');",
        "for(const type of ['keydown','keyup'])input.addEventListener(type,e=>",
        "events.push({type,key:e.key,code:e.code,keyCode:e.keyCode,ctrlKey:e.ctrlKey,shiftKey:e.shiftKey}));",
        "input.focus();",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "press", "key": "Control+l" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "4", "action": "press", "key": "Shift+b" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    assert_evaluate(
        &mut state,
        "5",
        "({ events, value: input.value })",
        json!({
            "events": [
                { "type": "keydown", "key": "Control", "code": "ControlLeft", "keyCode": 17, "ctrlKey": true, "shiftKey": false },
                { "type": "keydown", "key": "l", "code": "KeyL", "keyCode": 76, "ctrlKey": true, "shiftKey": false },
                { "type": "keyup", "key": "l", "code": "KeyL", "keyCode": 76, "ctrlKey": true, "shiftKey": false },
                { "type": "keyup", "key": "Control", "code": "ControlLeft", "keyCode": 17, "ctrlKey": false, "shiftKey": false },
                { "type": "keydown", "key": "Shift", "code": "ShiftLeft", "keyCode": 16, "ctrlKey": false, "shiftKey": true },
                { "type": "keydown", "key": "B", "code": "KeyB", "keyCode": 66, "ctrlKey": false, "shiftKey": true },
                { "type": "keyup", "key": "B", "code": "KeyB", "keyCode": 66, "ctrlKey": false, "shiftKey": true },
                { "type": "keyup", "key": "Shift", "code": "ShiftLeft", "keyCode": 16, "ctrlKey": false, "shiftKey": false },
            ],
            "value": "B",
        }),
    )
    .await;

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
