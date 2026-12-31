use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::{
    assert_no_warning, evaluate_value, read_request_head, wait_for_oopif_frame, LazyServer,
};
use super::{scroll_offset, scroll_page_url, scroll_test_environment};

/// A button whose click starts a smooth scroll from the top of a tall page.
const CLICK_SMOOTH_SCROLLTO_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "body{margin:0;height:5000px}#go{position:absolute;top:8px;left:8px}",
    "</style></head><body>",
    "<button id='go' onclick=\"window.scrollTo({ top: 2000, behavior: 'smooth' })\">Go</button>",
    "</body></html>"
);

/// A button whose click defers its smooth scroll to the next animation frame.
const CLICK_RAF_SMOOTH_SCROLLTO_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "body{margin:0;height:5000px}#go{position:absolute;top:8px;left:8px}",
    "</style></head><body>",
    "<button id='go' onclick=\"requestAnimationFrame(() => window.scrollTo({ top: 1500, behavior: 'smooth' }))\">Go</button>",
    "</body></html>"
);

/// A button that starts a smooth scroll inside an overflow container.
const OVERFLOW_SMOOTH_SCROLLTO_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "body{margin:0}#go{display:block;margin:8px}",
    "#box{width:300px;height:200px;overflow:auto}#tall{height:2000px}",
    "</style></head><body><button id='go'>Go</button>",
    "<div id='box'><div id='tall'></div></div><script>",
    "document.getElementById('go').addEventListener('click', () => {",
    "document.getElementById('box').scrollTo({ top: 800, behavior: 'smooth' });",
    "});",
    "</script></body></html>"
);

/// A tall smooth-scrolling page whose input scrolls to a fixed offset when it
/// takes focus, so `fill` has to wait out that scroll before it returns. The
/// `input` handler repeats the move after the browser's own focus scroll.
const SMOOTH_FOCUS_FILL_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html{scroll-behavior:smooth}body{margin:0;height:6000px}",
    "input{margin-top:3000px;width:160px}",
    "</style></head><body><input id='target'><script>",
    "const to = () => window.scrollTo({ top: 2200, behavior: 'smooth' });",
    "const target = document.getElementById('target');",
    "target.addEventListener('focus', to);",
    "target.addEventListener('input', to);",
    "</script></body></html>"
);

/// A parent page on `127.0.0.1` with a tall cross-origin child on `localhost`
/// whose button starts a smooth scroll in the frame's own document.
async fn start_click_smooth_oopif_server() -> (u16, LazyServer) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        for _ in 0..200 {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    connections.spawn(serve_click_smooth_oopif(stream, port));
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    });

    (port, LazyServer(handle))
}

async fn serve_click_smooth_oopif(mut stream: tokio::net::TcpStream, port: u16) {
    let request = read_request_head(&mut stream).await;
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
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
            "</style></head><body><button id='go' ",
            "onclick=\"window.scrollTo({ top: 1200, behavior: 'smooth' })\">Go</button>",
            "</body></html>"
        )
        .to_string(),
        _ => "not found".to_string(),
    };
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

/// The first input after a load is a click that starts a smooth scroll, before
/// any settle run has installed its listener. The click still returns only once
/// the scroll it started has reached its target.
#[tokio::test]
#[ignore]
async fn e2e_click_smooth_scrollto_first_input_after_load() {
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
                "url": scroll_page_url(CLICK_SMOOTH_SCROLLTO_PAGE)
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
    assert_eq!(
        scroll_offset(&mut state, "read-scroll").await,
        2000,
        "the click must return once its smooth scroll has settled: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click whose smooth scroll starts in the next animation frame returns only
/// once that scroll has settled, so no later frame moves the page.
#[tokio::test]
#[ignore]
async fn e2e_click_raf_deferred_smooth_scroll_settles() {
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
                "url": scroll_page_url(CLICK_RAF_SMOOTH_SCROLLTO_PAGE)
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
    assert_eq!(
        scroll_offset(&mut state, "read-scroll").await,
        1500,
        "the click must wait for the deferred scroll it started: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click that starts a smooth scroll inside an overflow container returns
/// only once that container has settled on its target offset.
#[tokio::test]
#[ignore]
async fn e2e_overflow_container_smooth_scroll_settles() {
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
                "url": scroll_page_url(OVERFLOW_SMOOTH_SCROLLTO_PAGE)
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
    assert_eq!(
        evaluate_value(
            &mut state,
            "Math.round(document.getElementById('box').scrollTop)"
        )
        .await,
        json!(800),
        "the click must return once the container's smooth scroll has settled: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A button whose click animates an overflow container from its own animation
/// frames, so the container is still scrolling one frame after the click.
const RAF_OVERFLOW_SCROLL_CLICK_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "body{margin:0}#go{display:block;margin:8px}",
    "#box{width:300px;height:200px;overflow:auto}#tall{height:2000px}",
    "</style></head><body><button id='go'>Go</button>",
    "<div id='box'><div id='tall'></div></div><script>",
    "document.getElementById('go').addEventListener('click', () => {",
    "const box = document.getElementById('box');",
    "const step = () => { box.scrollTop += 40; if (box.scrollTop < 800) requestAnimationFrame(step); };",
    "requestAnimationFrame(step);",
    "});",
    "</script></body></html>"
);

/// A page whose key press animates an overflow container from its own animation
/// frames, so the scroll is still running after the command's frame settle.
const RAF_OVERFLOW_SCROLL_KEY_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "body{margin:0}#box{width:300px;height:200px;overflow:auto}#tall{height:2000px}",
    "</style></head><body>",
    "<div id='box'><div id='tall'></div></div><script>",
    "document.addEventListener('keydown', (e) => {",
    "if (e.key !== 'PageDown') return;",
    "const box = document.getElementById('box');",
    "const step = () => { box.scrollTop += 40; if (box.scrollTop < 800) requestAnimationFrame(step); };",
    "requestAnimationFrame(step);",
    "});",
    "</script></body></html>"
);

/// A click on default owned Chrome, where smooth scrolling is disabled, returns
/// only once the overflow scroll its own animation frame started has finished.
#[tokio::test]
#[ignore]
async fn e2e_default_chrome_waits_for_a_raf_overflow_scroll() {
    let (_env, _dir) = scroll_test_environment();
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
                "url": scroll_page_url(RAF_OVERFLOW_SCROLL_CLICK_PAGE)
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
    assert_eq!(
        evaluate_value(
            &mut state,
            "Math.round(document.getElementById('box').scrollTop)"
        )
        .await,
        json!(800),
        "a click must wait for the overflow scroll it started in an animation frame: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A key press on default owned Chrome returns only once the overflow scroll its
/// own animation frame started has finished.
#[tokio::test]
#[ignore]
async fn e2e_default_chrome_waits_for_a_raf_overflow_scroll_after_a_key() {
    let (_env, _dir) = scroll_test_environment();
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
                "url": scroll_page_url(RAF_OVERFLOW_SCROLL_KEY_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "press", "action": "press", "key": "PageDown" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert_eq!(
        evaluate_value(
            &mut state,
            "Math.round(document.getElementById('box').scrollTop)"
        )
        .await,
        json!(800),
        "a key press must wait for the overflow scroll it started in an animation frame: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// Filling an off-screen input on a smooth-scrolling page waits out the scroll
/// its focus handler starts, so the offset is already final when `fill` returns.
#[tokio::test]
#[ignore]
async fn e2e_fill_offscreen_input_smooth_focus_scroll_settles() {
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
                "url": scroll_page_url(SMOOTH_FOCUS_FILL_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "fill", "action": "fill", "selector": "#target", "value": "hello" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_no_warning(&resp);
    assert_eq!(
        scroll_offset(&mut state, "read-scroll").await,
        2200,
        "the fill must return once the focus scroll has settled: {resp}"
    );
    assert_eq!(
        evaluate_value(&mut state, "document.getElementById('target').value").await,
        json!("hello"),
        "the fill must land in the off-screen input: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click inside a cross-origin frame that starts a smooth scroll returns only
/// once that frame has reached its target offset.
#[tokio::test]
#[ignore]
async fn e2e_oopif_click_smooth_scroll_settles() {
    let (port, _server) = start_click_smooth_oopif_server().await;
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
        &json!({ "id": "click", "action": "click", "selector": "#go" }),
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
        1200,
        "the cross-origin frame must settle on its target offset: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}
