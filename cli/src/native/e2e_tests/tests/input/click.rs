use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data, native_test_fixture_url};

#[tokio::test]
#[ignore]
async fn e2e_click_reports_covering_overlay() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"
        <html>
        <body>
            <button id="target" onclick="document.getElementById('result').textContent = 'clicked'">
                Target
            </button>
            <div id="consent-banner" style="position:fixed;inset:0;z-index:10;background:rgba(0,0,0,0.1)">
                <button id="dismiss" style="position:absolute;right:20px;bottom:20px"
                    onclick="document.getElementById('consent-banner').remove()">
                    Dismiss
                </button>
            </div>
            <div id="result">idle</div>
        </body>
        </html>
    "#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "click", "selector": "#target" }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "covered target should fail: {resp}");
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("covered by <div#consent-banner>"),
        "unexpected covered-click error: {}",
        error
    );

    let resp = execute_command(
        &json!({ "id": "4", "action": "gettext", "selector": "#result" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["text"], "idle");

    let resp = execute_command(
        &json!({ "id": "5", "action": "click", "selector": "#dismiss" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "6", "action": "click", "selector": "#target" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "7", "action": "gettext", "selector": "#result" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["text"], "clicked");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_click_rejects_unreachable_elements() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"
        <html>
        <body>
            <button id="gone" style="display:none" onclick="document.getElementById('result').textContent = 'gone'">Gone</button>
            <button id="hidden-attr" hidden onclick="document.getElementById('result').textContent = 'hidden'">Hidden</button>
            <button id="invisible" style="visibility:hidden" onclick="document.getElementById('result').textContent = 'invisible'">Invisible</button>
            <button id="collapsed" style="visibility:collapse" onclick="document.getElementById('result').textContent = 'collapsed'">Collapsed</button>
            <button id="off-page" style="position:absolute;left:-9999px" onclick="document.getElementById('result').textContent = 'off'">Off page</button>
            <button id="disabled-btn" disabled onclick="document.getElementById('result').textContent = 'disabled'">Disabled</button>
            <fieldset disabled>
                <button id="fieldset-disabled" onclick="document.getElementById('result').textContent = 'fieldset'">Fieldset</button>
            </fieldset>
            <button id="ok" onclick="document.getElementById('result').textContent = 'clicked'">Ok</button>
            <button id="straddle" style="position:absolute;top:calc(100vh - 10px)" onclick="document.getElementById('result').textContent = 'straddle'">Straddle</button>
            <button id="moving" style="position:absolute;top:2500px" onclick="document.getElementById('result').textContent = 'moving'">Moving</button>
            <div style="position:absolute;top:400px;height:120px;width:200px;overflow:auto">
                <div style="height:300px"></div>
                <button id="clipped" onclick="document.getElementById('result').textContent = 'clipped'">Clipped</button>
            </div>
            <iframe id="scaled" style="position:absolute;top:400px;left:300px;width:400px;height:300px;transform:scale(0.5);transform-origin:0 0"></iframe>
            <iframe id="padded" style="position:absolute;top:600px;left:450px;width:200px;height:150px;border:0;padding:14px"></iframe>
            <iframe id="padded-scaled" style="position:absolute;top:800px;left:450px;width:220px;height:180px;border:solid red;border-width:8px 12px 16px 10px;padding:14px 28px 22px 18px;box-sizing:border-box;transform:scale(0.5);transform-origin:0 0"></iframe>
            <div id="pad-cover" style="position:absolute;left:464px;top:644px;width:16px;height:16px;background:rgba(0,0,0,0.5)"></div>
            <iframe id="zero-content" style="position:absolute;top:600px;left:720px;width:40px;height:40px;border:0;padding:20px;box-sizing:border-box"></iframe>
            <button id="outside-parent" style="position:absolute;left:120px;top:600px;width:120px;height:50px" onclick="document.getElementById('result').textContent = 'parent'">Parent</button>
            <iframe id="wild" style="position:absolute;left:200px;top:600px;width:200px;height:150px;border:0"></iframe>
            <label><input id="hidden-check" type="checkbox" style="display:none"> Accept</label>
            <svg width="300" height="100"><line id="flat-line" x1="20" y1="50" x2="280" y2="50" stroke="black" stroke-width="8" onclick="document.getElementById('result').textContent = 'line'"/></svg>
            <div id="result">idle</div>
            <script>
                let moved = false;
                addEventListener('scroll', () => {
                    if (moved || window.scrollY < 1000) return;
                    moved = true;
                    requestAnimationFrame(() => { document.getElementById('moving').style.top = '2700px'; });
                });
                document.getElementById('scaled').srcdoc = "<button id='inner' style='margin:100px' onclick=\"document.getElementById('r').textContent='scaled'\">Inner</button><div id='r'>idle</div>";
                document.getElementById('padded').srcdoc = "<body style='margin:0'><button id='inner-padded' style='position:absolute;left:0;top:0;width:12px;height:12px;padding:0;border:0' onclick=\"parent.document.getElementById('result').textContent='padded-clicked'\">Padded</button><button id='inner-covered' style='position:absolute;left:2px;top:32px;width:12px;height:12px;padding:0;border:0' onclick=\"parent.document.getElementById('result').textContent='covered-clicked'\">Covered</button></body>";
                document.getElementById('padded-scaled').srcdoc = "<body style='margin:0'><button id='inner-padded-scaled' style='position:absolute;left:0;top:0;width:16px;height:16px;padding:0;border:0' onclick=\"parent.document.getElementById('result').textContent='padded-scaled-clicked'\">Scaled</button></body>";
                document.getElementById('zero-content').srcdoc = "<body style='margin:0'><button id='inner-zero' style='width:12px;height:12px'>Zero</button></body>";
                document.getElementById('wild').srcdoc = "<button id='out' style='position:fixed;left:-100px;top:10px' onclick=\"parent.document.getElementById('result').textContent='child'\">Out</button>";
            </script>
        </body>
        </html>
    "#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let cases = [
        ("#gone", "is not visible"),
        ("#hidden-attr", "is not visible"),
        ("#invisible", "is not visible"),
        ("#collapsed", "is not visible"),
        ("#off-page", "is outside the viewport"),
        ("#disabled-btn", "is disabled"),
        ("#fieldset-disabled", "is disabled"),
    ];
    for (selector, expected) in cases {
        let resp = execute_command(
            &json!({ "id": "3", "action": "click", "selector": selector }),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], false, "{selector} should fail: {resp}");
        let error = resp["error"].as_str().unwrap_or_default();
        assert!(error.contains(expected), "{selector}: {error}");
    }

    async fn result_text(state: &mut DaemonState) -> Value {
        let cmd = json!({ "id": "4", "action": "gettext", "selector": "#result" });
        let resp = execute_command(&cmd, state).await;
        assert_success(&resp);
        get_data(&resp)["text"].clone()
    }
    assert_eq!(result_text(&mut state).await, "idle");

    let snap = execute_command(&json!({ "id": "5", "action": "snapshot" }), &mut state).await;
    assert_success(&snap);
    let find_ref = |name: &str| {
        get_data(&snap)["refs"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, node)| node["name"] == name)
            .unwrap()
            .0
            .clone()
    };
    for (name, expected) in [
        ("Disabled", "is disabled"),
        ("Off page", "is outside the viewport"),
    ] {
        let selector = format!("@{}", find_ref(name));
        let resp = execute_command(
            &json!({ "id": "6", "action": "click", "selector": selector }),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], false, "{name} ref should fail: {resp}");
        let error = resp["error"].as_str().unwrap_or_default();
        assert!(error.contains(expected), "{name}: {error}");
    }
    assert_eq!(result_text(&mut state).await, "idle");

    for (selector, expected) in [("#straddle", "straddle"), ("#moving", "moving")] {
        let resp = execute_command(
            &json!({ "id": "6a", "action": "click", "selector": selector }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert_eq!(result_text(&mut state).await, expected, "{selector}");
    }

    let resp = execute_command(
        &json!({ "id": "6c", "action": "click", "selector": "#clipped" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(result_text(&mut state).await, "clipped");

    let resp = execute_command(
        &json!({ "id": "6b", "action": "click", "selector": format!("@{}", find_ref("Straddle")) }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(result_text(&mut state).await, "straddle");

    let resp = execute_command(
        &json!({ "id": "7", "action": "click", "selector": "#ok" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(result_text(&mut state).await, "clicked");

    let resp = execute_command(
        &json!({ "id": "7b", "action": "click", "selector": "#flat-line" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(result_text(&mut state).await, "line");

    let resp = execute_command(
        &json!({ "id": "8", "action": "isenabled", "selector": "#fieldset-disabled" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["enabled"], false);

    let resp = execute_command(
        &json!({ "id": "9", "action": "hover", "selector": "#disabled-btn" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "10", "action": "check", "selector": "#hidden-check" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "11", "action": "ischecked", "selector": "#hidden-check" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["checked"], true);

    let resp = execute_command(
        &json!({ "id": "12", "action": "frame", "selector": "#scaled" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "13", "action": "click", "selector": "#inner" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "14", "action": "gettext", "selector": "#r" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["text"], "scaled");

    let resp = execute_command(
        &json!({ "id": "14a", "action": "frame", "selector": "#padded" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "14b", "action": "click", "selector": "#inner-padded" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "14c", "action": "click", "selector": "#inner-covered" }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp["success"], false,
        "covered padded target must fail: {resp}"
    );
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("covered by <div#pad-cover>"),
        "{resp}"
    );
    let resp = execute_command(&json!({ "id": "14d", "action": "mainframe" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(result_text(&mut state).await, "padded-clicked");

    let resp = execute_command(
        &json!({ "id": "14e", "action": "frame", "selector": "#padded-scaled" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "14f", "action": "click", "selector": "#inner-padded-scaled" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(&json!({ "id": "14g", "action": "mainframe" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(result_text(&mut state).await, "padded-scaled-clicked");

    let resp = execute_command(
        &json!({ "id": "14h", "action": "frame", "selector": "#zero-content" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "14i", "action": "click", "selector": "#inner-zero" }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp["success"], false,
        "zero-content target must be outside viewport: {resp}"
    );
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("outside the viewport"),
        "{resp}"
    );
    let resp = execute_command(&json!({ "id": "14j", "action": "mainframe" }), &mut state).await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "15", "action": "frame", "selector": "#wild" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snap = execute_command(&json!({ "id": "16", "action": "snapshot" }), &mut state).await;
    assert_success(&snap);
    let out_ref = get_data(&snap)["refs"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, node)| node["name"] == "Out")
        .unwrap()
        .0
        .clone();
    let resp = execute_command(
        &json!({ "id": "17", "action": "click", "selector": format!("@{out_ref}") }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp["success"], false,
        "a ref outside its frame must not reach the parent page: {resp}"
    );
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("outside the viewport"),
        "{resp}"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

async fn click_probe_reset_log(state: &mut DaemonState) {
    let resp = execute_command(
        &json!({ "id": "click-probe-reset", "action": "evaluate", "script": "window.__log = []; 0" }),
        state,
    )
    .await;
    assert_success(&resp);
}

async fn click_probe_read_log(state: &mut DaemonState) -> Vec<String> {
    let resp = execute_command(
        &json!({ "id": "click-probe-read", "action": "evaluate", "script": "window.__log" }),
        state,
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["result"]
        .as_array()
        .unwrap_or_else(|| panic!("click log is not an array: {}", resp))
        .iter()
        .filter_map(|entry| entry.as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
#[ignore]
async fn e2e_click_buttons_modifiers_and_double_click() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": native_test_fixture_url("click_probe")}),
            &mut state,
        )
        .await,
    );

    click_probe_reset_log(&mut state).await;
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "click", "selector": "#target", "button": "right"}),
            &mut state,
        )
        .await,
    );
    let log = click_probe_read_log(&mut state).await;
    assert!(
        log.iter().any(|entry| entry.starts_with("contextmenu:b2")),
        "right click should open a context menu: {:?}",
        log
    );
    assert!(
        !log.iter().any(|entry| entry.starts_with("click:")),
        "right click should not fire a click event: {:?}",
        log
    );

    click_probe_reset_log(&mut state).await;
    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "click", "selector": "#target", "button": "middle"}),
            &mut state,
        )
        .await,
    );
    let log = click_probe_read_log(&mut state).await;
    assert!(
        log.iter().any(|entry| entry.starts_with("auxclick:b1")),
        "middle click should fire auxclick: {:?}",
        log
    );
    assert!(
        !log.iter().any(|entry| entry.starts_with("click:")),
        "middle click should not fire a click event: {:?}",
        log
    );

    click_probe_reset_log(&mut state).await;
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "click", "selector": "#target", "modifiers": 12}),
            &mut state,
        )
        .await,
    );
    let log = click_probe_read_log(&mut state).await;
    assert!(
        log.iter().any(|entry| entry == "click:b0:d1:c0s1a0m1"),
        "meta+shift click should report both modifiers: {:?}",
        log
    );

    click_probe_reset_log(&mut state).await;
    assert_success(
        &execute_command(
            &json!({"id": "6", "action": "dblclick", "selector": "#target"}),
            &mut state,
        )
        .await,
    );
    let log = click_probe_read_log(&mut state).await;
    let double_click_events: Vec<&String> = log
        .iter()
        .filter(|entry| entry.starts_with("click:") || entry.starts_with("dblclick:"))
        .collect();
    assert_eq!(
        double_click_events,
        [
            "click:b0:d1:c0s0a0m0",
            "click:b0:d2:c0s0a0m0",
            "dblclick:b0:d2:c0s0a0m0",
        ],
        "double click event sequence: {:?}",
        log
    );

    click_probe_reset_log(&mut state).await;
    assert_success(
        &execute_command(
            &json!({"id": "7", "action": "dblclick", "selector": "#target", "button": "middle", "modifiers": 8}),
            &mut state,
        )
        .await,
    );
    let log = click_probe_read_log(&mut state).await;
    assert!(
        log.iter().any(|entry| entry == "auxclick:b1:d2:c0s1a0m0"),
        "shift middle double click should reach the page: {:?}",
        log
    );

    click_probe_reset_log(&mut state).await;
    let resp = execute_command(
        &json!({"id": "8", "action": "click", "selector": "#target", "button": "bogus"}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "bogus button must fail: {}", resp);
    let log = click_probe_read_log(&mut state).await;
    assert!(
        log.is_empty(),
        "failed click must not reach the page: {:?}",
        log
    );

    assert_success(&execute_command(&json!({"id": "99", "action": "close"}), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_mouse_interpolation_starts_at_last_element_interaction() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&json!({"id": "2", "action": "setcontent", "html": "<button id='b' style='position:absolute;left:400px;top:300px;width:100px;height:40px'>Target</button><input id='c' type='checkbox' style='position:absolute;left:200px;top:200px'>"}), &mut state).await);
    for action in ["click", "hover", "dblclick", "check", "uncheck"] {
        let selector = if matches!(action, "check" | "uncheck") {
            "#c"
        } else {
            "#b"
        };
        assert_success(
            &execute_command(
                &json!({"id": "3", "action": action, "selector": selector}),
                &mut state,
            )
            .await,
        );
        let start = (state.mouse_state.x, state.mouse_state.y);
        assert!(start.0 >= 200.0 && start.1 >= 200.0, "{action}: {start:?}");
        assert_success(&execute_command(&json!({"id": "4", "action": "evaluate", "script": "window.moves=[];document.onmousemove=e=>moves.push([e.clientX,e.clientY]);"}), &mut state).await);
        assert_success(&execute_command(&json!({"id": "5", "action": "mousemove", "x": start.0 + 100.0, "y": start.1, "steps": 2}), &mut state).await);
        let result = execute_command(
            &json!({"id": "6", "action": "evaluate", "script": "moves"}),
            &mut state,
        )
        .await;
        assert_success(&result);
        let moves = get_data(&result)["result"].as_array().unwrap();
        assert_eq!(moves.len(), 2, "{action}: {moves:?}");
        assert!((moves[0][0].as_f64().unwrap() - (start.0 + 50.0)).abs() <= 1.0);
        assert!((moves[1][0].as_f64().unwrap() - (start.0 + 100.0)).abs() <= 1.0);
    }
    assert_success(&execute_command(&json!({"id": "99", "action": "close"}), &mut state).await);
}
