use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::{RESET_SCROLL_SCRIPT, SLOTTED_SHADOW_SCROLLER_PAGE, TALL_SMOOTH_SCROLL_PAGE};
use super::{scroll_offset, scroll_page_url, scroll_test_environment};

/// Default Chrome launches pass `--disable-smooth-scrolling` so keyboard and CSS
/// smooth scrolls land in one jump instead of animating across many frames.
#[tokio::test]
#[ignore]
async fn e2e_default_launch_disables_smooth_scrolling() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<!doctype html><html><head><style>",
        "html{scroll-behavior:smooth}body{margin:0;height:5000px}",
        "</style></head><body><script>",
        "window.__scrollEvents=0;",
        "document.addEventListener('scroll',()=>{window.__scrollEvents++;},true);",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "press", "key": "PageDown" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "4", "action": "evaluate", "script": "({ y: Math.round(window.scrollY), events: window.__scrollEvents })" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let data = &get_data(&resp)["result"];
    assert!(
        data["y"].as_i64().unwrap_or(0) > 200,
        "expected PageDown to scroll synchronously, got: {data}"
    );
    assert!(
        data["events"].as_i64().unwrap_or(99) <= 2,
        "expected <= 2 scroll events with --disable-smooth-scrolling, got: {data}"
    );

    let resp = execute_command(
        &json!({
            "id": "5",
            "action": "evaluate",
            "script": "(() => { window.scrollTo({top:0,behavior:'instant'}); window.__scrollEvents = 0; window.scrollBy(0, 1500); return { y: Math.round(window.scrollY), events: window.__scrollEvents }; })()"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let data = &get_data(&resp)["result"];
    assert_eq!(
        data["y"].as_i64(),
        Some(1500),
        "expected window.scrollBy to land in one step on a CSS scroll-behavior: smooth page, got: {data}"
    );
    assert!(
        data["events"].as_i64().unwrap_or(99) <= 2,
        "expected <= 2 scroll events from a CSS smooth scroll with --disable-smooth-scrolling, got: {data}"
    );

    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

/// A scrollable iframe inside a tall page, so a frame scroll and a top scroll
/// are told apart by their own offsets.
const FRAME_SCROLL_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html,body{margin:0}body{height:3000px}#f{width:300px;height:200px;border:0}",
    "</style></head><body><iframe id='f' srcdoc=\"",
    "<!doctype html><style>html,body{margin:0}div{height:3000px}</style><div></div>",
    "\"></iframe></body></html>"
);

/// A button clipped below an overflow container that also scrolls smoothly.
const CLIPPED_CLICK_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html,#box{scroll-behavior:smooth}body{margin:0;height:3000px}",
    "#box{width:300px;height:200px;overflow:auto}",
    "#deep-btn{display:block;margin-top:1200px;width:200px;height:40px}",
    "</style></head><body><div id='box'>",
    "<button id='deep-btn' onclick=\"window.__clicked = true\">Deep</button>",
    "</div></body></html>"
);

/// An absolute button that escapes a static overflow container's clip, and one
/// that a positioned overflow container really clips.
const ABSOLUTE_CLICK_PAGE: &str = concat!(
    "<!doctype html><html><head><style>body{margin:0;height:2000px}",
    "#escape{position:static;width:200px;height:80px;overflow:auto}",
    "#clip{position:relative;width:200px;height:80px;overflow:auto;margin-top:240px}",
    "</style></head><body><div id='escape'><div style='height:1000px'></div>",
    "<button id='escaped' style='position:absolute;top:260px;left:20px' ",
    "onclick=\"window.__escaped = true\">Escaped</button></div>",
    "<div id='clip'>",
    "<button id='contained' style='position:absolute;top:600px;left:10px' ",
    "onclick=\"window.__contained = true\">Contained</button>",
    "</div></body></html>"
);

/// An attached browser keeps its native smooth scrolling, and instant commands
/// still land before the next read reads the page.
#[tokio::test]
#[ignore]
async fn e2e_attached_scroll_and_scrollintoview_are_instant() {
    let (env, _dir) = scroll_test_environment();
    env.set("AGENT_BROWSER_SESSION", "e2e-instant-scroll-host");
    let mut host = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({
                "id": "host-launch",
                "action": "launch",
                "headless": true,
                "smoothScrolling": true
            }),
            &mut host,
        )
        .await,
    );
    let resp = execute_command(&json!({ "id": "host-cdp", "action": "cdp_url" }), &mut host).await;
    assert_success(&resp);
    let ws_url = get_data(&resp)["cdpUrl"]
        .as_str()
        .expect("cdpUrl should be a string")
        .to_string();

    env.set("AGENT_BROWSER_SESSION", "e2e-instant-scroll-page");
    let mut page = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "attach", "action": "launch", "settings": { "cdp": ws_url } }),
            &mut page,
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
            &mut page,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 1200 }),
            &mut page,
        )
        .await,
    );
    assert_eq!(
        scroll_offset(&mut page, "read-scroll").await,
        1200,
        "scroll must land in one jump on an attached browser whose page scrolls smoothly"
    );

    let resp = execute_command(
        &json!({ "id": "reset", "action": "evaluate", "script": RESET_SCROLL_SCRIPT }),
        &mut page,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        0,
        "the reset must land at the top: {resp}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "scrollintoview", "action": "scrollintoview", "selector": "#deep" }),
            &mut page,
        )
        .await,
    );
    assert!(
        scroll_offset(&mut page, "read-scrollintoview").await > 1500,
        "scrollintoview must reach #deep in one jump on an attached browser"
    );

    let _ = execute_command(&json!({ "id": "page-close", "action": "close" }), &mut page).await;
    let _ = execute_command(&json!({ "id": "host-close", "action": "close" }), &mut host).await;
}

/// `scroll` without a selector moves the frame the `frame` command selected,
/// and leaves the top window where it was.
#[tokio::test]
#[ignore]
async fn e2e_scroll_without_selector_honors_active_frame() {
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
                "url": scroll_page_url(FRAME_SCROLL_PAGE)
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "frame", "action": "frame", "selector": "#f" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "scroll", "action": "scroll", "direction": "down", "amount": 500 }),
            &mut state,
        )
        .await,
    );
    assert_eq!(
        scroll_offset(&mut state, "read-frame").await,
        500,
        "scroll without a selector must move the frame selected by frame"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "mainframe", "action": "mainframe" }),
            &mut state,
        )
        .await,
    );
    assert_eq!(
        scroll_offset(&mut state, "read-top").await,
        0,
        "scroll inside a frame must leave the top window at rest"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click reaches a button clipped below an overflow container, and scrolls
/// that container to it, even when both scroll smoothly.
#[tokio::test]
#[ignore]
async fn e2e_click_scrolls_clipped_item_in_overflow_container() {
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "launch", "action": "launch", "headless": true, "smoothScrolling": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(CLIPPED_CLICK_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click", "action": "click", "selector": "#deep-btn" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({
            "id": "read",
            "action": "evaluate",
            "script": "({ clicked: window.__clicked === true, scrolled: document.getElementById('box').scrollTop })"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let data = &get_data(&resp)["result"];
    assert_eq!(
        data["clicked"], true,
        "the click must reach the clipped button: {resp}"
    );
    assert!(
        data["scrolled"].as_f64().unwrap_or(0.0) > 500.0,
        "the click must scroll the overflow container to the button: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click reaches an absolutely positioned button that escapes its static
/// overflow ancestor's clip, and still scrolls one that a positioned ancestor
/// really clips.
#[tokio::test]
#[ignore]
async fn e2e_click_reaches_absolute_target_escaping_overflow_ancestor() {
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
                "url": scroll_page_url(ABSOLUTE_CLICK_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click-escaped", "action": "click", "selector": "#escaped" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({
            "id": "read-escaped",
            "action": "evaluate",
            "script": "window.__escaped === true"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        true,
        "the click must reach a button painted outside its static overflow ancestor: {resp}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click-contained", "action": "click", "selector": "#contained" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({
            "id": "read-contained",
            "action": "evaluate",
            "script": "window.__contained === true"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        true,
        "the click must scroll a button its positioned overflow ancestor clips: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// A click inside an iframe whose target sits within the window viewport but is
/// clipped by an outer scroll container scrolls that container into view first.
#[tokio::test]
#[ignore]
async fn e2e_click_scrolls_iframe_clipped_by_outer_scroll_container() {
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "launch", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    let page = concat!(
        "<!doctype html><html><body style='margin:0'>",
        "<div id='outer' style='width:400px;height:200px;overflow:auto;border:1px solid #000'>",
        "<iframe id='f' style='width:360px;height:800px;border:0;display:block' srcdoc=\"",
        "<!doctype html><html><body style='margin:0;height:800px'>",
        "<button id='mid' style='position:absolute;top:400px;left:20px' onclick='window.__mid=true'>Mid</button>",
        "<button id='low' style='position:absolute;top:700px;left:20px' onclick='window.__low=true'>Low</button>",
        "</body></html>\"></iframe>",
        "</div></body></html>"
    );
    assert_success(
        &execute_command(
            &json!({ "id": "open", "action": "navigate", "url": scroll_page_url(page) }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "frame", "action": "frame", "selector": "#f" }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click-mid", "action": "click", "selector": "#mid" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({ "id": "read-mid", "action": "evaluate", "script": "window.__mid === true" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        true,
        "clicking a clipped iframe target within the viewport must scroll the outer container: {resp}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click-low", "action": "click", "selector": "#low" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({ "id": "read-low", "action": "evaluate", "script": "window.__low === true" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        true,
        "clicking a target near the bottom of a tall clipped iframe must reach it: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}

/// Clicking slotted targets clipped by open or closed shadow-root scrollers scrolls
/// each shadow scroller into view even when the target sits within the window viewport.
#[tokio::test]
#[ignore]
async fn e2e_click_scrolls_slotted_target_in_shadow_scroller() {
    let (_env, _dir) = scroll_test_environment();
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "launch", "action": "launch", "headless": true, "smoothScrolling": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "id": "open",
                "action": "navigate",
                "url": scroll_page_url(SLOTTED_SHADOW_SCROLLER_PAGE)
            }),
            &mut state,
        )
        .await,
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click-open", "action": "click", "selector": "#open-slot" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({ "id": "read-open", "action": "evaluate", "script": "window.__open === true" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        true,
        "clicking a slotted button inside an open shadow scroller must reach it: {resp}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "click-closed", "action": "click", "selector": "#closed-slot" }),
            &mut state,
        )
        .await,
    );
    let resp = execute_command(
        &json!({ "id": "read-closed", "action": "evaluate", "script": "window.__closed === true" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["result"],
        true,
        "clicking a slotted button inside a closed shadow scroller must reach it: {resp}"
    );

    let _ = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
}
