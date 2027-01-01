use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::native::actions::{execute_command, DaemonState};
use crate::native::bidi::network::AbortOnDrop;
use crate::native::cdp::client::CdpClient;
use crate::native::cdp::types::{
    session_matches, EvaluateParams, EvaluateResult, PageNavigateParams, PageNavigateResult,
};

use super::super::super::{assert_success, get_data};
use super::super::{
    binding_test_env, expect_no_stream_url, next_stream_url, seeded_stream_tabs,
    start_stream_navigation_server,
};

async fn wait_for_stream_navigation_ready(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    loop {
        let message = tokio::time::timeout(tokio::time::Duration::from_secs(10), ws.next())
            .await
            .expect("stream navigation observer should become ready")
            .expect("stream should stay open")
            .expect("stream message should be valid");
        if !message.is_text() {
            continue;
        }
        let payload: Value =
            serde_json::from_str(message.to_text().expect("message should be text"))
                .expect("stream payload should be JSON");
        if payload["type"] == "status"
            && payload["connected"] == true
            && payload["screencasting"] == true
        {
            return;
        }
    }
}

async fn next_collected_stream_message(
    messages: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    iteration: usize,
    phase: &str,
) -> Value {
    tokio::time::timeout(tokio::time::Duration::from_secs(5), messages.recv())
        .await
        .unwrap_or_else(|_| panic!("stress iteration {iteration} timed out during {phase}"))
        .unwrap_or_else(|| {
            panic!("stress iteration {iteration} stream collector stopped during {phase}")
        })
}

async fn wait_for_active_stream_tab(
    messages: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    tab_id: &str,
    iteration: usize,
) {
    loop {
        let payload =
            next_collected_stream_message(messages, iteration, "active-tab stream rebind").await;
        if payload["type"] != "tabs" {
            continue;
        }
        let is_active = payload["tabs"].as_array().is_some_and(|tabs| {
            tabs.iter()
                .any(|tab| tab["tabId"] == tab_id && tab["active"].as_bool() == Some(true))
        });
        if is_active {
            return;
        }
    }
}

async fn wait_for_stress_stream_url(
    messages: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    expected_url: &str,
    forbidden_marker: &str,
    iteration: usize,
) {
    loop {
        let payload =
            next_collected_stream_message(messages, iteration, "active URL convergence").await;
        if payload["type"] != "url" {
            continue;
        }
        let url = payload["url"]
            .as_str()
            .expect("stress URL payload should contain a URL");
        assert!(
            !url.contains(forbidden_marker),
            "stress iteration {iteration} attributed the previous tab URL to the new active tab: {payload}"
        );
        if url == expected_url {
            return;
        }
    }
}

async fn expect_no_forbidden_stream_url(
    messages: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    forbidden_marker: &str,
    iteration: usize,
) {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(100);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Some(payload)) = tokio::time::timeout(remaining, messages.recv()).await else {
            return;
        };
        if payload["type"] != "url" {
            continue;
        }
        let url = payload["url"]
            .as_str()
            .expect("stress URL payload should contain a URL");
        assert!(
            !url.contains(forbidden_marker),
            "stress iteration {iteration} emitted a forbidden URL after convergence: {payload}"
        );
    }
}

async fn eval_session_value(
    client: &CdpClient,
    session_id: &str,
    expression: &str,
    context: &str,
) -> Value {
    let EvaluateResult {
        result,
        exception_details,
    } = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: expression.to_owned(),
                return_by_value: Some(true),
                await_promise: Some(true),
            },
            Some(session_id),
        )
        .await
        .unwrap_or_else(|err| panic!("{context} CDP evaluate failed: {err}"));
    assert!(
        exception_details.is_none(),
        "{context} JS exception: {exception_details:?}"
    );
    result
        .value
        .unwrap_or_else(|| panic!("{context} returned no value"))
}

async fn run_old_tab_navigation_sequence(
    client: &CdpClient,
    session_id: &str,
    base_url: &str,
    forbidden_marker: &str,
    delay_ms: u64,
    iteration: usize,
) {
    tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;

    let context = format!("stress iteration {iteration} old tab");
    let spa_url = format!("{base_url}/{forbidden_marker}-old-spa");
    let child_url = format!("{base_url}/{forbidden_marker}-old-child");
    let spa_expression = format!(
        "(() => {{ \
            history.pushState({{}}, '', {}); \
            const child = document.querySelector('#child').contentWindow; \
            child.history.pushState({{}}, '', {}); \
            return [location.href, child.location.href]; \
        }})()",
        json!(spa_url),
        json!(child_url),
    );
    assert_eq!(
        eval_session_value(client, session_id, &spa_expression, &context).await,
        json!([spa_url, child_url]),
        "{context} SPA/child URLs did not update"
    );

    let mut load_events = client.subscribe_methods(&["Page.loadEventFired"]);
    let nav: PageNavigateResult = client
        .send_command_typed(
            "Page.navigate",
            &PageNavigateParams {
                url: format!("{base_url}/redirect/{forbidden_marker}-old-full"),
                referrer: None,
            },
            Some(session_id),
        )
        .await
        .unwrap_or_else(|err| panic!("{context} Page.navigate failed: {err}"));
    assert_eq!(
        nav.error_text, None,
        "{context} redirect returned errorText"
    );

    loop {
        let event = load_events
            .recv()
            .await
            .expect("CDP event stream should stay open until old-tab load");
        if session_matches(Some(session_id), event.session_id.as_deref()) {
            break;
        }
    }

    let landed = eval_session_value(
        client,
        session_id,
        "(() => { \
            const child = document.querySelector('#child').contentWindow; \
            return [location.href, child.location.href, child.document.readyState]; \
        })()",
        &context,
    )
    .await;
    assert_eq!(
        landed,
        json!([
            format!("{base_url}/landed/{forbidden_marker}-old-full"),
            format!("{base_url}/child"),
            "complete"
        ]),
        "{context} redirect did not land with loaded iframe"
    );
}

#[tokio::test]
#[ignore]
async fn e2e_stream_url_tracks_active_main_frame_navigation_categories() {
    let (guard, _socket_dir) = binding_test_env();
    guard.set("AGENT_BROWSER_SESSION", "e2e-stream-url");

    let (base_url, _server) = start_stream_navigation_server().await;
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "stream_enable", "port": 0 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let port = get_data(&resp)["port"]
        .as_u64()
        .expect("stream enable should report the bound port");

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": format!("{base_url}/") }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("websocket client should connect to runtime stream");
    wait_for_stream_navigation_ready(&mut ws).await;

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "evaluate",
            "script": "history.pushState({}, '', '/spa'); location.href"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(next_stream_url(&mut ws).await, format!("{base_url}/spa"));

    let resp = execute_command(
        &json!({
            "id": "4",
            "action": "evaluate",
            "script": "location.hash = 'section'; location.href"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        next_stream_url(&mut ws).await,
        format!("{base_url}/spa#section")
    );

    let resp = execute_command(
        &json!({
            "id": "5",
            "action": "evaluate",
            "script": "document.querySelector('#child').contentWindow.history.pushState({}, '', '/child-spa'); 'done'"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    expect_no_stream_url(&mut ws, tokio::time::Duration::from_millis(500)).await;

    let resp = execute_command(
        &json!({ "id": "6", "action": "navigate", "url": format!("{base_url}/full") }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(next_stream_url(&mut ws).await, format!("{base_url}/full"));

    let resp = execute_command(
        &json!({
            "id": "7",
            "action": "tab_new",
            "url": format!("{base_url}/")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let background_session = state
        .browser
        .as_ref()
        .expect("browser should exist")
        .pages_list()
        .into_iter()
        .find(|page| page.tab_id == 2)
        .expect("background tab should exist")
        .session_id;
    let resp = execute_command(
        &json!({ "id": "8", "action": "tab_switch", "tabId": "t1" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    while tokio::time::timeout(tokio::time::Duration::from_millis(100), ws.next())
        .await
        .is_ok()
    {}

    let resp = execute_command(
        &json!({
            "id": "9",
            "action": "evaluate",
            "script": "history.pushState({}, '', '/after-switch'); location.href"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        next_stream_url(&mut ws).await,
        format!("{base_url}/after-switch")
    );

    state
        .browser
        .as_ref()
        .expect("browser should exist")
        .client
        .send_command(
            "Page.navigate",
            Some(json!({ "url": format!("{base_url}/background-full") })),
            Some(&background_session),
        )
        .await
        .expect("background tab should navigate");
    expect_no_stream_url(&mut ws, tokio::time::Duration::from_millis(500)).await;

    let resp = execute_command(
        &json!({
            "id": "popup-open",
            "action": "evaluate",
            "script": format!("window.open('{base_url}/external'); 1")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

    let resp = execute_command(&json!({ "id": "10", "action": "url" }), &mut state).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["url"], format!("{base_url}/external"));

    let browser = state.browser.as_ref().expect("browser should exist");
    let external_session = browser
        .active_session_id()
        .expect("external tab should become active");
    let expected_url = format!("{base_url}/external-spa");
    assert_eq!(
        eval_session_value(
            &browser.client,
            external_session,
            "history.pushState({}, '', '/external-spa'); location.href",
            "external tab SPA",
        )
        .await,
        expected_url
    );
    assert_eq!(next_stream_url(&mut ws).await, expected_url);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_stream_url_survives_real_world_navigation_stress() {
    let (guard, _socket_dir) = binding_test_env();
    guard.set("AGENT_BROWSER_SESSION", "e2e-stream-url-stress");

    let iterations = std::env::var("AGENT_BROWSER_STRESS_ITERATIONS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(40);
    let mut seed = std::env::var("AGENT_BROWSER_STRESS_SEED")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1677);

    let (base_url, _server) = start_stream_navigation_server().await;
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "stress-stream", "action": "stream_enable", "port": 0 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let port = get_data(&resp)["port"]
        .as_u64()
        .expect("stream enable should report the bound port");

    let resp = execute_command(
        &json!({
            "id": "stress-tab-a",
            "action": "navigate",
            "url": format!("{base_url}/app-a")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({
            "id": "stress-tab-b",
            "action": "tab_new"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({
            "id": "stress-tab-b-load",
            "action": "navigate",
            "url": format!("{base_url}/app-b")
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let pages = state
        .browser
        .as_ref()
        .expect("stress browser should exist")
        .pages_list();
    let session_a = pages
        .iter()
        .find(|page| page.tab_id == 1)
        .expect("stress tab A should exist")
        .session_id
        .clone();
    let session_b = pages
        .iter()
        .find(|page| page.tab_id == 2)
        .expect("stress tab B should exist")
        .session_id
        .clone();
    let client = Arc::clone(
        &state
            .browser
            .as_ref()
            .expect("stress browser should exist")
            .client,
    );

    let (fast_ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("stress collector should connect to runtime stream");
    let (message_tx, mut messages) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let collector = AbortOnDrop(tokio::spawn(async move {
        let mut ws = fast_ws;
        while let Some(Ok(message)) = ws.next().await {
            if !message.is_text() {
                continue;
            }
            let Ok(payload) = serde_json::from_str::<Value>(
                message.to_text().expect("collector message should be text"),
            ) else {
                continue;
            };
            if message_tx.send(payload).is_err() {
                break;
            }
        }
    }));
    wait_for_active_stream_tab(&mut messages, "t2", 0).await;

    let (mut slow_ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("slow stress client should connect to runtime stream");

    let mut active_tab = "t2";
    for iteration in 0..iterations {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let delay_ms = 1 + (seed % 12);
        let target_tab = if active_tab == "t1" { "t2" } else { "t1" };
        let old_session = if active_tab == "t1" {
            session_a.as_str()
        } else {
            session_b.as_str()
        };
        let forbidden_marker = format!("forbidden-{iteration}");

        let switch_and_observe = async {
            let resp = execute_command(
                &json!({
                    "id": format!("stress-switch-{iteration}"),
                    "action": "tab_switch",
                    "tabId": target_tab
                }),
                &mut state,
            )
            .await;
            assert_success(&resp);
            wait_for_active_stream_tab(&mut messages, target_tab, iteration).await;
        };
        let old_tab_sequence = run_old_tab_navigation_sequence(
            &client,
            old_session,
            &base_url,
            &forbidden_marker,
            delay_ms,
            iteration,
        );
        tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
            tokio::join!(switch_and_observe, old_tab_sequence);
        })
        .await
        .unwrap_or_else(|_| panic!("stress iteration {iteration} switch/navigation timed out"));

        let expected_active_child_url = format!("{base_url}/{forbidden_marker}-active-child");
        let resp = execute_command(
            &json!({
                "id": format!("stress-child-{iteration}"),
                "action": "evaluate",
                "script": format!(
                    "(() => {{ \
                        const child = document.querySelector('#child').contentWindow; \
                        child.history.pushState({{}}, '', {}); \
                        return child.location.href; \
                    }})()",
                    json!(expected_active_child_url)
                )
            }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert_eq!(
            get_data(&resp)["result"],
            expected_active_child_url,
            "stress iteration {iteration} active child iframe URL did not update"
        );

        let expected_url = format!("{base_url}/{target_tab}-active-{iteration}");
        let resp = execute_command(
            &json!({
                "id": format!("stress-active-{iteration}"),
                "action": "evaluate",
                "script": format!(
                    "history.replaceState({{}}, '', {}); location.href",
                    serde_json::to_string(&expected_url).expect("stress URL should serialize")
                )
            }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        wait_for_stress_stream_url(&mut messages, &expected_url, &forbidden_marker, iteration)
            .await;

        let resp = execute_command(
            &json!({ "id": format!("stress-url-{iteration}"), "action": "url" }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert_eq!(
            get_data(&resp)["url"],
            expected_url,
            "stress iteration {iteration} active browser URL diverged"
        );
        expect_no_forbidden_stream_url(&mut messages, &forbidden_marker, iteration).await;

        if iteration % 5 == 0 {
            let tabs = seeded_stream_tabs(port, iteration).await;
            let active = tabs
                .iter()
                .find(|tab| tab["active"].as_bool() == Some(true))
                .unwrap_or_else(|| {
                    panic!("stress iteration {iteration} reconnect had no active tab")
                });
            assert_eq!(
                active["tabId"], target_tab,
                "stress iteration {iteration} reconnect seeded the wrong active tab"
            );
            assert_eq!(
                active["url"], expected_url,
                "stress iteration {iteration} reconnect seeded a stale URL"
            );
        }

        if iteration % 7 == 6 {
            drop(slow_ws);
            let (replacement, _) =
                tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
                    .await
                    .expect("replacement slow stress client should connect");
            slow_ws = replacement;
        }

        active_tab = target_tab;
    }

    drop(slow_ws);
    drop(collector);
    let resp = execute_command(
        &json!({ "id": "stress-close", "action": "close" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
}
