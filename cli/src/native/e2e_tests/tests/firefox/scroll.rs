use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::super::{assert_no_warning, RESET_SCROLL_SCRIPT, SMOOTH_SCROLL_CONFIRM_CLICK_PAGE};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_test_environment, launch_firefox, required_firefox_binary, start_running_firefox,
};

/// The active Firefox tab's vertical scroll offset, in whole pixels.
async fn firefox_scroll_offset(state: &mut DaemonState, id: &str) -> i64 {
    let resp = firefox_command(
        state,
        json!({ "id": id, "action": "evaluate", "script": "Math.round(window.scrollY)" }),
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["result"]
        .as_i64()
        .unwrap_or_else(|| panic!("scrollY must be a number: {resp}"))
}

/// Firefox click preflight also scrolls slotted targets clipped by open or closed
/// shadow-root scrollers when the target sits within the window viewport.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_click_scrolls_slotted_target_in_shadow_scroller() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({ "smoothScrolling": true })).await;
    firefox_open(&mut state, &format!("{}slotted-scroll.html", fixture.url)).await;

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "click-open", "action": "click", "selector": "#open-slot" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "window.__open === true").await,
        json!(true),
        "Firefox must click a slotted button clipped by an open shadow scroller"
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "click-closed", "action": "click", "selector": "#closed-slot" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "window.__closed === true").await,
        json!(true),
        "Firefox must click a slotted button clipped by a closed shadow scroller"
    );

    firefox_close(&mut state).await;
}

/// A Firefox the test started itself keeps Firefox's own smooth scrolling, and
/// the attached session still lands each scroll in one jump.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_attached_scroll_is_instant() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let firefox = start_running_firefox(&["about:blank"]);
    let target = format!("http://127.0.0.1:{}", firefox.bidi_port);
    let mut state = DaemonState::new();
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "attach", "action": "launch", "cdpUrl": target }),
        )
        .await,
    );
    firefox_open(&mut state, &format!("{}scroll.html", fixture.url)).await;

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 1200 }),
        )
        .await,
    );
    assert_eq!(
        firefox_scroll_offset(&mut state, "read-scroll").await,
        1200,
        "scroll must land in one jump on an attached Firefox whose page scrolls smoothly"
    );

    assert_eq!(
        firefox_eval(&mut state, RESET_SCROLL_SCRIPT).await,
        json!(0),
        "the reset must land at the top"
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "scrollintoview", "action": "scrollintoview", "selector": "#deep" }),
        )
        .await,
    );
    assert!(
        firefox_scroll_offset(&mut state, "read-scrollintoview").await > 1500,
        "scrollintoview must reach #deep in one jump on an attached Firefox"
    );

    firefox_close(&mut state).await;
}

/// A parent page whose iframe holds room to scroll and animates the move.
const SMOOTH_FRAME_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html,body{margin:0}body{height:3000px}#f{width:300px;height:200px;border:0}",
    "</style></head><body><iframe id='f' src='/frame.html'></iframe></body></html>"
);

/// The iframe document the parent loads, with smooth scrolling of its own.
const SMOOTH_FRAME_CHILD_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html{scroll-behavior:smooth}html,body{margin:0}div{height:3000px}",
    "</style></head><body><div></div></body></html>"
);

/// Serves the given path and body pairs on one loopback origin, for a test that
/// needs real HTTP documents instead of a data URL.
async fn start_firefox_page_server(
    pages: &'static [(&'static str, &'static str)],
) -> (u16, tokio::task::JoinHandle<()>) {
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
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = pages
                    .iter()
                    .find(|entry| entry.0 == path)
                    .map(|entry| entry.1)
                    .unwrap_or("not found");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    (port, handle)
}

/// A wheel and a keyboard scroll settle before they return, so the offset is
/// readable on the very next command even though Firefox fires no `scrollend`.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_wheel_and_pagedown_settle_before_return() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}scroll.html", fixture.url)).await;

    let started = std::time::Instant::now();
    let resp = firefox_command(
        &mut state,
        json!({ "id": "wheel", "action": "wheel", "x": 300, "y": 300, "deltaY": 700 }),
    )
    .await;
    let elapsed = started.elapsed();
    assert_success(&resp);
    assert_no_warning(&resp);
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "a wheel must settle well inside the cap, not run to it: {elapsed:?} {resp}"
    );
    assert_eq!(
        firefox_scroll_offset(&mut state, "read-wheel").await,
        700,
        "wheel must return once its scrolling has settled"
    );

    assert_eq!(
        firefox_eval(&mut state, RESET_SCROLL_SCRIPT).await,
        json!(0),
        "the reset must land at the top"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "pagedown", "action": "press", "key": "PageDown" }),
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert!(
        firefox_scroll_offset(&mut state, "read-pagedown").await > 200,
        "PageDown must move the page before the command returns"
    );

    firefox_close(&mut state).await;
}

/// With native smooth scrolling kept on, `scroll` returns only once its
/// animation reaches the target offset, so the next read sees the new position.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_smooth_scrolling_opt_in_settles_before_return() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({ "smoothScrolling": true })).await;
    firefox_open(&mut state, &format!("{}scroll.html", fixture.url)).await;

    let resp = firefox_command(
        &mut state,
        json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 1200 }),
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert_eq!(
        firefox_scroll_offset(&mut state, "read-scroll").await,
        1200,
        "scroll must return once its smooth animation has settled: {resp}"
    );

    firefox_close(&mut state).await;
}

/// A scroll inside a frame waits for that frame's own smooth animation, so the
/// frame rests on the target offset before the top window is read again.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_smooth_scroll_settles_before_return() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let (port, server) = start_firefox_page_server(&[
        ("/", SMOOTH_FRAME_PAGE),
        ("/frame.html", SMOOTH_FRAME_CHILD_PAGE),
    ])
    .await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({ "smoothScrolling": true })).await;
    firefox_open(&mut state, &format!("http://127.0.0.1:{port}/")).await;

    assert_success(&firefox_act(&mut state, "frame", "#f", json!({})).await);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 800 }),
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert_eq!(
        firefox_scroll_offset(&mut state, "read-frame").await,
        800,
        "the frame must settle on its target offset: {resp}"
    );

    assert_success(
        &firefox_command(&mut state, json!({ "id": "main", "action": "mainframe" })).await,
    );
    assert_eq!(
        firefox_scroll_offset(&mut state, "read-top").await,
        0,
        "the top window must stay where it was"
    );

    firefox_close(&mut state).await;
    server.abort();
}

/// A click that starts a smooth scroll and leaves `confirm()` open returns
/// promptly with `dialogOpened`, instead of waiting on the moving page.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_click_starting_scroll_and_prompt_returns_promptly() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let (port, server) =
        start_firefox_page_server(&[("/", SMOOTH_SCROLL_CONFIRM_CLICK_PAGE)]).await;
    let mut state = DaemonState::new();
    launch_firefox(
        &mut state,
        json!({ "smoothScrolling": true, "settings": { "no-auto-dialog": true } }),
    )
    .await;
    firefox_open(&mut state, &format!("http://127.0.0.1:{port}/")).await;

    let started = std::time::Instant::now();
    let resp = firefox_act(&mut state, "click", "#go", json!({})).await;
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
        "an open prompt must not be reported as a still-scrolling warning: {resp}"
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "dismiss", "action": "dialog", "response": "dismiss" }),
        )
        .await,
    );
    firefox_close(&mut state).await;
    server.abort();
}
