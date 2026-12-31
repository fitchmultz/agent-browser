use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::{
    assert_no_warning, wait_for_oopif_frame, RESET_SCROLL_SCRIPT, SMOOTH_SCROLL_CONFIRM_CLICK_PAGE,
    TALL_SMOOTH_SCROLL_PAGE,
};
use super::{scroll_offset, scroll_page_url, scroll_test_environment};

/// A page whose click starts a smooth scroll and opens `confirm()` from a timer,
/// so the click returns before the dialog exists.
const SMOOTH_SCROLL_DEFERRED_CONFIRM_CLICK_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html{scroll-behavior:smooth}body{margin:0;height:6000px}",
    "</style></head><body>",
    "<button id='go' onclick=\"window.scrollBy(0, 1500); setTimeout(() => confirm('Later?'), 50)\">Go</button>",
    "</body></html>"
);

/// A page whose click never stops scrolling: every animation frame moves it.
const ENDLESS_SCROLL_CLICK_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "body{margin:0;height:100000px}",
    "</style></head><body><button id='spin'>Spin</button><script>",
    "document.getElementById('spin').addEventListener('click', () => {",
    "const step = () => { window.scrollBy(0, 5); requestAnimationFrame(step); };",
    "requestAnimationFrame(step);",
    "});",
    "</script></body></html>"
);

/// A parent page on `127.0.0.1` with a tall cross-origin child on `localhost`
/// that animates its own scrolls.
async fn start_smooth_oopif_server() -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        for _ in 0..200 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/" => format!(
                        "<!doctype html><html><head><style>body{{margin:0;height:4000px}}\
                         </style></head><body>\
                         <iframe id='oopif' src='http://localhost:{port}/child.html' \
                         style='width:600px;height:400px'></iframe>\
                         </body></html>"
                    ),
                    "/child.html" => concat!(
                        "<!doctype html><html><head><style>",
                        "html{scroll-behavior:smooth}body{margin:0;height:5000px}",
                        "</style></head><body></body></html>"
                    )
                    .to_string(),
                    _ => "not found".to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    (port, handle)
}

/// A page whose click starts a smooth scroll and navigates away mid-animation.
async fn start_mid_scroll_navigation_server() -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        for _ in 0..200 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/start" => concat!(
                        "<!doctype html><html><head><style>",
                        "html{scroll-behavior:smooth}body{margin:0;height:6000px}",
                        "</style></head><body><button id='go'>Go</button><script>",
                        "document.getElementById('go').addEventListener('click', () => {",
                        "window.scrollBy(0, 1500);",
                        "location.href = '/done';",
                        "});",
                        "</script></body></html>"
                    ),
                    "/done" => "<!doctype html><html><body><p id='done'>done</p></body></html>",
                    _ => "not found",
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    (port, handle)
}

/// With native smooth scrolling kept on, `scroll` and `wheel` return only once
/// the animation they started has settled.
#[tokio::test]
#[ignore]
async fn e2e_smooth_wheel_and_scroll_settle_before_return() {
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "launch",
                "action": "launch",
                "headless": true,
                "smoothScrolling": true
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(TALL_SMOOTH_SCROLL_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 1200 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert_eq!(
        scroll_offset(&mut state, "read-scroll").await,
        1200,
        "scroll must return once its smooth animation has settled"
    );

    let resp = execute_command(
        &json!({ "id": "reset", "action": "evaluate", "script": RESET_SCROLL_SCRIPT }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        0,
        "the reset must land at the top: {resp}"
    );

    let resp = execute_command(
        &json!({ "id": "wheel", "action": "wheel", "x": 300, "y": 300, "deltaY": 700 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert_eq!(
        scroll_offset(&mut state, "read-wheel").await,
        700,
        "wheel must return once its smooth animation has settled"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A scroll inside a cross-origin frame waits for that frame's own smooth
/// animation, so the frame is at its target offset when the command returns.
#[tokio::test]
#[ignore]
async fn e2e_oopif_smooth_scroll_settles_before_return() {
    let (port, server) = start_smooth_oopif_server().await;
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "launch",
                "action": "launch",
                "headless": true,
                "smoothScrolling": true
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": format!("http://127.0.0.1:{port}/")
            }),
            &mut state,
        )
        .await,
    );
    wait_for_oopif_frame(&mut state, "/child.html").await;

    assert_success(
        &execute_command(
            &json!({ "id": "frame", "action": "frame", "selector": "#oopif" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 1000 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    let resp = execute_command(
        &json!({ "id": "read", "action": "evaluate", "script": "Math.round(window.scrollY)" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        1000,
        "the cross-origin frame must settle on its target offset: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
    server.abort();
}

/// Input sent to a tab the browser no longer shows returns promptly and without
/// a warning, because a hidden document never animates its scrolls. The session
/// is pinned first, so the tab created below is registered without becoming the
/// session's target.
#[tokio::test]
#[ignore]
async fn e2e_hidden_tab_input_returns_promptly_without_warning() {
    let (env, _dir) = scroll_test_environment();
    env.set("AGENT_BROWSER_SESSION", "e2e-hidden-tab-input");
    env.remove("AGENT_BROWSER_PIN_TAB");
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "launch", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(TALL_SMOOTH_SCROLL_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "pin", "action": "tab_list", "settings": { "pin-tab": true } }),
            &mut state,
        )
        .await,
    );

    let browser_client = state.browser.as_ref().unwrap().client.clone();
    let created = browser_client
        .send_command(
            "Target.createTarget",
            Some(json!({ "url": "data:text/html,<p id='fg'>foreground tab</p>" })),
            None,
        )
        .await
        .expect("Target.createTarget should succeed");
    let foreground_target = created["targetId"]
        .as_str()
        .expect("targetId should be a string")
        .to_string();
    browser_client
        .send_command(
            "Target.activateTarget",
            Some(json!({ "targetId": foreground_target })),
            None,
        )
        .await
        .expect("Target.activateTarget should succeed");

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let resp = execute_command(&json!({ "id": "tabs", "action": "tab_list" }), &mut state).await;
    assert_success(&resp);
    let scrolling_tab = get_data(&resp)["tabs"]
        .as_array()
        .and_then(|tabs| {
            tabs.iter().find(|tab| {
                tab["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:text/html;base64,"))
            })
        })
        .unwrap_or_else(|| panic!("the scrolling tab must still be listed: {resp}"));
    assert_eq!(
        scrolling_tab["active"], true,
        "the session must stay on its own tab while the foreground tab takes over: {resp}"
    );

    let resp = execute_command(
        &json!({ "id": "visibility", "action": "evaluate", "script": "document.visibilityState" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        "hidden",
        "the session's tab must be hidden for this test to mean anything: {resp}"
    );

    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 600 }),
        &mut state,
    )
    .await;
    let elapsed = started.elapsed();
    assert_success(&resp);
    assert_no_warning(&resp);
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "scroll on a hidden tab took {elapsed:?}: {resp}"
    );

    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "press", "action": "press", "key": "PageDown" }),
        &mut state,
    )
    .await;
    let elapsed = started.elapsed();
    assert_success(&resp);
    assert_no_warning(&resp);
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "press on a hidden tab took {elapsed:?}: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click that starts a smooth scroll and leaves `confirm()` open returns
/// promptly with `dialogOpened`, instead of waiting on the still-moving page.
#[tokio::test]
#[ignore]
async fn e2e_click_starting_scroll_and_confirm_dialog_returns_promptly() {
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "launch",
                "action": "launch",
                "headless": true,
                "smoothScrolling": true,
                "settings": { "no-auto-dialog": true }
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(SMOOTH_SCROLL_CONFIRM_CLICK_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "click", "action": "click", "selector": "#go" }),
        &mut state,
    )
    .await;
    let elapsed = started.elapsed();
    assert_success(&resp);
    assert!(
        elapsed < std::time::Duration::from_millis(2000),
        "a click that opens a dialog took {elapsed:?}: {resp}"
    );
    assert_eq!(
        get_data(&resp)["dialogOpened"],
        json!(true),
        "the click must report the open dialog: {resp}"
    );
    assert!(
        !resp["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("still scrolling"),
        "an open dialog must not be reported as a still-scrolling warning: {resp}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "dismiss", "action": "dialog", "response": "dismiss" }),
            &mut state,
        )
        .await,
    );
    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click that starts a smooth scroll and opens `confirm()` from a timer
/// returns before the dialog exists, so the settle wait has to notice the
/// dialog opening and end the wait without a still-scrolling warning.
#[tokio::test]
#[ignore]
async fn e2e_async_confirm_dialog_during_scroll_ends_settle_promptly() {
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "launch",
                "action": "launch",
                "headless": true,
                "smoothScrolling": true,
                "settings": { "no-auto-dialog": true }
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(SMOOTH_SCROLL_DEFERRED_CONFIRM_CLICK_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "click", "action": "click", "selector": "#go" }),
        &mut state,
    )
    .await;
    let elapsed = started.elapsed();
    assert_success(&resp);
    assert!(
        get_data(&resp)["dialogOpened"].is_null(),
        "the click must return before the timer opens the dialog: {resp}"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "the dialog that opens during the scroll must end the wait, which took {elapsed:?}: {resp}"
    );
    assert!(
        !resp["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("still scrolling"),
        "a dialog that opens during the settle must not be reported as still scrolling: {resp}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "dismiss", "action": "dialog", "response": "dismiss" }),
            &mut state,
        )
        .await,
    );
    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click whose scroll is cut short by a navigation returns cleanly, with no
/// still-scrolling warning and no wedged page.
#[tokio::test]
#[ignore]
async fn e2e_click_navigating_mid_scroll_gives_no_warning() {
    let (port, server) = start_mid_scroll_navigation_server().await;
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "launch",
                "action": "launch",
                "headless": true,
                "smoothScrolling": true
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": format!("http://127.0.0.1:{port}/start")
            }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "click", "action": "click", "selector": "#go" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
    server.abort();
}

/// A page that scrolls on every frame only costs the click its settle budget:
/// the command warns after the cap and the page stays usable.
#[tokio::test]
#[ignore]
async fn e2e_endless_scroll_loop_warns_after_cap_without_wedge() {
    let (env, _dir) = scroll_test_environment();
    env.remove("AGENT_BROWSER_TEST_CDP_TIMEOUT_MS");
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "launch", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(ENDLESS_SCROLL_CLICK_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "click", "action": "click", "selector": "#spin" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert!(
        resp["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("still scrolling 3s"),
        "a page that never stops scrolling must warn after the cap: {resp}"
    );

    let resp = execute_command(
        &json!({ "id": "read", "action": "evaluate", "script": "1 + 1" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        2,
        "the page must stay responsive after the warning: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}
