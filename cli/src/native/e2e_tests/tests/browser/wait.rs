use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};

#[tokio::test]
#[ignore]
async fn e2e_wait() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<html><body>",
        "<div id='target' style='display:none'>Appeared!</div>",
        "<script>setTimeout(() => document.getElementById('target').style.display='block', 500)</script>",
        "</body></html>"
    );

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Wait for selector to become visible
    let resp = execute_command(
        &json!({ "id": "3", "action": "wait", "selector": "#target", "state": "visible", "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Wait for text
    let resp = execute_command(
        &json!({ "id": "4", "action": "wait", "text": "Appeared!", "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Timeout wait
    let start = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "5", "action": "wait", "timeout": 200 }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert!(
        start.elapsed().as_millis() >= 150,
        "Timeout wait should sleep at least 150ms"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

// wait --text and wait --fn read the frame selected with `frame`, and wait
// resolves snapshot refs, XPath and invalid selectors (#2842, #2405).
#[tokio::test]
#[ignore]
async fn e2e_wait_follows_frame_and_resolves_refs() {
    let mut state = DaemonState::new();

    assert_success(
        &execute_command(&json!({ "action": "launch", "headless": true }), &mut state).await,
    );
    let html = r#"<button id='outer'>Outer</button><iframe id='fixture' srcdoc="<div id='log' role='log'>Accepted</div><a href='/x'>link</a><script>window.frameReady = true;</script>"></iframe>"#;
    assert_success(
        &execute_command(&json!({ "action": "setcontent", "html": html }), &mut state).await,
    );

    // The frame's document and globals, not the top document.
    assert_success(
        &execute_command(
            &json!({ "action": "frame", "selector": "#fixture" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "wait", "text": "Accepted", "timeout": 2000 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({
                "action": "waitforfunction",
                "expression": "document.querySelector('[role=log]') !== null && window.frameReady === true",
                "timeout": 2000
            }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "wait", "selector": "[role=log]", "timeout": 2000 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "wait", "selector": "xpath=//a[@href]", "state": "attached", "timeout": 2000 }),
            &mut state,
        )
        .await,
    );

    assert_success(&execute_command(&json!({ "action": "mainframe" }), &mut state).await);
    let snapshot = execute_command(
        &json!({ "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs");
    let reference = format!(
        "@{}",
        refs.keys().next().expect("an interactive snapshot ref")
    );

    assert_success(
        &execute_command(
            &json!({ "action": "wait", "selector": reference, "timeout": 2000 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "wait", "selector": "xpath=//button", "state": "attached", "timeout": 2000 }),
            &mut state,
        )
        .await,
    );

    // A malformed selector fails at once rather than polling to the timeout.
    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "action": "wait", "selector": "@invalid[", "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Invalid selector"),
        "{resp}"
    );
    assert!(
        started.elapsed().as_millis() < 3000,
        "an invalid selector must not poll to the timeout"
    );

    // An unknown ref fails at once too.
    let started = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "action": "wait", "selector": "@e999", "timeout": 5000 }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Unknown ref"),
        "{resp}"
    );
    assert!(started.elapsed().as_millis() < 3000, "{resp}");

    // A removed element satisfies `--state detached` for its ref.
    assert_success(
        &execute_command(
            &json!({ "action": "evaluate", "script": "document.getElementById('outer').remove()" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "wait", "selector": reference, "state": "detached", "timeout": 5000 }),
            &mut state,
        )
        .await,
    );

    assert_success(&execute_command(&json!({ "action": "close" }), &mut state).await);
}

// A frame that navigates from the page's own process into its own out-of-process
// target mid-wait keeps its logical frame id, so the wait re-resolves the session
// and context hosting it instead of failing on the session it started with (#2842).
#[tokio::test]
#[ignore]
async fn e2e_wait_follows_a_frame_across_a_cross_process_navigation() {
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let s1 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l1.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                // The frame's first document is same-process. It then moves the
                // frame to the other site, which Chrome loads out of process.
                let body = if request.starts_with("GET /frame") {
                    format!(
                        "<!doctype html><body><div id='same'>same</div><script>\
                         setTimeout(() => {{ location.href = 'http://localhost:{p2}/oopif'; }}, 300);\
                         </script></body>"
                    )
                } else {
                    format!(
                        "<!doctype html><iframe id='frame' src='http://127.0.0.1:{p1}/frame' width='400' height='200'></iframe>"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let s2 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l2.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let body = "<!doctype html><body><div id='oopif-marker'>ready</div></body>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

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
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{p1}/")}),
            &mut state,
        )
        .await,
    );

    // The frame starts inside the page's own process.
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "wait", "selector": "#frame", "state": "attached", "timeout": 5000}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "frame", "selector": "#frame"}),
            &mut state,
        )
        .await,
    );
    let frame_id = state.active_frame_id.clone().expect("a selected frame id");
    assert!(
        !state.iframe_sessions.contains_key(&frame_id),
        "the fixture must start in-process: {:?}",
        state.iframe_sessions
    );

    // The marker only exists in the document the frame navigates to, and that
    // document loads out of process, so matching it means the wait followed the
    // frame across the navigation.
    assert_success(
        &execute_command(
            &json!({
                "id": "5",
                "action": "wait",
                "function": "document.querySelector('#oopif-marker') !== null",
                "timeout": 10000
            }),
            &mut state,
        )
        .await,
    );
    assert!(
        state.iframe_sessions.contains_key(&frame_id),
        "the wait must re-resolve to the frame's own target: {:?}",
        state.iframe_sessions
    );
    let text = execute_command(
        &json!({"id": "6", "action": "gettext", "selector": "#oopif-marker"}),
        &mut state,
    )
    .await;
    assert_success(&text);
    assert_eq!(get_data(&text)["text"], "ready");

    assert_success(&execute_command(&json!({"id": "7", "action": "mainframe"}), &mut state).await);
    assert_success(&execute_command(&json!({"id": "8", "action": "close"}), &mut state).await);
    s1.abort();
    s2.abort();
}

// wait --load on a page that already finished loading must resolve
// immediately instead of waiting for a Page.loadEventFired that will never
// come (the common case after a click that triggers an SPA navigation).
#[tokio::test]
#[ignore]
async fn e2e_wait_load_state_resolves_immediately_when_already_loaded() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<h1>Loaded</h1>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    for (id, load_state) in [("3", "load"), ("4", "domcontentloaded")] {
        let start = std::time::Instant::now();
        let resp = execute_command(
            &json!({ "id": id, "action": "waitforloadstate", "state": load_state, "timeout": 10000 }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        assert!(
            start.elapsed().as_millis() < 3000,
            "wait --load {} on an already-loaded page should resolve immediately, took {}ms",
            load_state,
            start.elapsed().as_millis()
        );
    }

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_wait_network_idle_reports_timeout_on_busy_page() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            if String::from_utf8_lossy(&request[..n]).starts_with("GET /hang") {
                held.push(stream);
                continue;
            }
            let body = "<h1>Busy</h1><script>setInterval(() => fetch('/hang'), 200)</script>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let started = std::time::Instant::now();
    let wait_resp = execute_command(
        &json!({ "id": "3", "action": "waitforloadstate", "state": "networkidle", "timeout": 30000 }),
        &mut state,
    )
    .await;
    let waited = started.elapsed();
    let close_resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    server.abort();
    assert_success(&close_resp);
    assert_eq!(wait_resp["success"], false, "{wait_resp}");
    // The requested budget is the one that counts. The inner wait used to stop
    // at the browser's hardcoded 25s default, so a 30s wait failed early.
    assert!(
        waited >= std::time::Duration::from_millis(28_000),
        "network-idle wait returned after {waited:?}, expected to use the 30000ms budget"
    );
    assert!(
        wait_resp["error"].as_str().is_some_and(|error| {
            error.contains("Timed out after 30000ms") && error.contains("load state 'networkidle'")
        }),
        "expected the network-idle timeout error: {}",
        serde_json::to_string_pretty(&wait_resp).unwrap_or_default()
    );
}
