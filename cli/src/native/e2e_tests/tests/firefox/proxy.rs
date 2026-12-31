use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::DaemonState;

use super::super::super::assert_success;
use super::{
    firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_test_environment, launch_firefox, required_firefox_binary,
};

/// PR3: proxy credentials are never sent to an origin that answers 401.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_proxy_credentials_not_sent_to_origin() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(
        &mut state,
        json!({ "proxy": {
            "server": "http://127.0.0.1:9",
            "bypass": "localhost,127.0.0.1",
            "username": "proxy-user",
            "password": "proxy-pass",
        } }),
    )
    .await;
    firefox_open(&mut state, &fixture.url).await;
    let request = format!(
        "let image = document.createElement('img'); image.src = '{}auth'; document.body.append(image); 'started'",
        fixture.url
    );
    assert_eq!(firefox_eval(&mut state, &request).await, json!("started"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while fixture.hit_count("/auth") == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(fixture.hit_count("/auth") > 0, "origin must be reached");
    assert_eq!(
        fixture.hit_count("#authorization"),
        0,
        "proxy credentials must not reach the origin"
    );
    firefox_close(&mut state).await;
}

async fn firefox_auth_proxy(accept_credentials: bool) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            let text = String::from_utf8_lossy(&request[..n]).to_string();
            if text.contains("http://example.com/") {
                count.fetch_add(1, Ordering::Relaxed);
            }
            let authorized =
                accept_credentials && text.to_ascii_lowercase().contains("proxy-authorization");
            let response = if authorized {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            } else {
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"proxy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (url, attempts)
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_proxy_credentials() {
    required_firefox_binary();
    let tmp = tempfile::tempdir_in(".").unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    let (rejected_proxy, rejected_attempts) = firefox_auth_proxy(false).await;
    launch_firefox(
        &mut state,
        json!({ "proxy": { "server": rejected_proxy, "username": "proxy-user", "password": "wrong" } }),
    )
    .await;
    let started = std::time::Instant::now();
    let response = firefox_command(
        &mut state,
        json!({ "id": "nav", "action": "navigate", "url": "http://example.com/" }),
    )
    .await;
    let elapsed = started.elapsed();
    firefox_close(&mut state).await;

    assert_eq!(response["success"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("Navigation failed:")),
        "navigation should report a clear error: {response}"
    );
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(rejected_attempts.load(Ordering::Relaxed), 3);
    let (accepted_proxy, _) = firefox_auth_proxy(true).await;
    launch_firefox(
        &mut state,
        json!({ "proxy": { "server": accepted_proxy, "username": "proxy-user", "password": "proxy-pass" } }),
    )
    .await;
    let response = firefox_command(
        &mut state,
        json!({ "id": "nav", "action": "navigate", "url": "http://example.com/" }),
    )
    .await;
    firefox_close(&mut state).await;

    assert_success(&response);
}

/// Relaunching through a different proxy must not offer the previous proxy's credentials.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_stale_proxy_credentials_not_reused() {
    required_firefox_binary();
    let tmp = tempfile::tempdir_in(".").unwrap();
    let env = firefox_test_environment(tmp.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let requests: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = requests.clone();
    let proxy_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&request[..n]).to_string());
            let _ = stream
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"proxy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    let mut state = DaemonState::new();
    launch_firefox(
        &mut state,
        json!({ "proxy": {
            "server": "http://127.0.0.1:9",
            "username": "proxy-a-user",
            "password": "proxy-a-pass",
        } }),
    )
    .await;
    env.set("AGENT_BROWSER_PROXY_USERNAME", "proxy-a-user");
    env.set("AGENT_BROWSER_PROXY_PASSWORD", "proxy-a-pass");
    launch_firefox(&mut state, json!({ "proxy": { "server": proxy } })).await;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        firefox_command(
            &mut state,
            json!({ "id": "nav", "action": "navigate", "url": "http://example.com/" }),
        ),
    )
    .await;
    firefox_close(&mut state).await;
    proxy_server.abort();
    let requests = requests.lock().unwrap().join("\n");

    assert!(!requests.is_empty(), "the second proxy must be used");
    assert!(
        !requests
            .to_ascii_lowercase()
            .contains("proxy-authorization"),
        "the second proxy received the first proxy's credentials: {requests}"
    );
}
