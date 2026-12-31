use super::*;
use tokio::time::sleep;

#[test]
fn cdp_port_address_needs_an_explicit_port() {
    assert_eq!(cdp_port_address("9222").as_deref(), Some("127.0.0.1:9222"));
    assert_eq!(
        cdp_port_address("ws://localhost:9333/devtools/browser/x").as_deref(),
        Some("localhost:9333")
    );
    assert_eq!(
        cdp_port_address("http://[::1]:9222").as_deref(),
        Some("[::1]:9222")
    );
    assert_eq!(cdp_port_address("wss://cdp.example.com/session"), None);
}

#[test]
fn http_discovery_uses_the_default_port_not_9222() {
    let https = url::Url::parse("https://grid.example/wd/hub").unwrap();
    let authority = cdp_authority(&https).unwrap();
    assert_eq!(authority.host, "grid.example");
    assert_eq!(authority.port, 443);
    assert!(authority.secure);

    let http = url::Url::parse("http://grid.example/wd/hub").unwrap();
    assert_eq!(cdp_authority(&http).unwrap().port, 80);

    let explicit = url::Url::parse("https://grid.example:8443/wd/hub").unwrap();
    assert_eq!(cdp_authority(&explicit).unwrap().port, 8443);
}

#[test]
fn resolved_websocket_keeps_headers_only_on_the_input_origin() {
    let headers = Some(vec![(
        "Authorization".to_string(),
        "Bearer secret".to_string(),
    )]);
    let kept = headers_for_resolved_websocket(
        "https://grid.example/wd/hub",
        "wss://grid.example/devtools/browser/1",
        headers.clone(),
    );
    assert_eq!(kept, headers);
    for other in [
        "ws://grid.example/devtools/browser/1",
        "wss://other.example/devtools/browser/1",
        "wss://grid.example:9222/devtools/browser/1",
    ] {
        assert!(
            headers_for_resolved_websocket("https://grid.example/wd/hub", other, headers.clone())
                .is_none(),
            "{other}"
        );
    }
    assert!(headers_for_resolved_websocket(
        "9222",
        "ws://127.0.0.1:9222/devtools/browser",
        headers
    )
    .is_some());
}

fn free_local_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn port_wait_returns_once_the_port_listens() {
    let port = free_local_port();
    let late_listener = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap()
    });
    let started = Instant::now();
    wait_while_cdp_port_refuses(&port.to_string(), Duration::from_secs(2)).await;
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert!(started.elapsed() < Duration::from_millis(1500));
    drop(late_listener.await.unwrap());
}

#[tokio::test]
async fn port_wait_stops_at_an_error_other_than_refused() {
    let started = Instant::now();
    wait_while_cdp_port_refuses(
        "http://agent-browser-test.invalid:9222",
        Duration::from_secs(10),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn port_wait_gives_up_after_the_window() {
    let port = free_local_port();
    let started = Instant::now();
    wait_while_cdp_port_refuses(&port.to_string(), Duration::from_millis(300)).await;
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(started.elapsed() < Duration::from_secs(1));
}

/// A local address that is not loopback, so proxy routing treats it as a
/// remote target. UDP `connect` picks the route without sending a packet.
fn non_loopback_local_ip() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback()).then_some(ip)
}

#[tokio::test]
async fn cdp_port_wait_leaves_a_proxied_target_without_a_direct_dial() {
    const TARGET: &str = "TEST_CDP_PORT_WAIT_TARGET";
    if let Ok(target) = std::env::var(TARGET) {
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_while_cdp_port_refuses(&target, Duration::from_secs(2)),
        )
        .await
        .expect("proxy routing must skip the port wait");
        return;
    }

    let Some(ip) = non_loopback_local_ip() else {
        return;
    };
    let listener = std::net::TcpListener::bind((ip, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let target = format!("https://{}", std::net::SocketAddr::new(ip, port));
    let test = concat!(
        module_path!(),
        "::cdp_port_wait_leaves_a_proxied_target_without_a_direct_dial"
    )
    .split_once("::")
    .unwrap()
    .1;
    // Both a proxy this client can use and one it rejects stop the wait:
    // neither may fall back to a direct dial.
    for proxy in ["http://proxy.invalid:3128", "socks5://proxy.invalid:1080"] {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(TARGET, &target)
            .env("HTTPS_PROXY", proxy)
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("REQUEST_METHOD")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{proxy}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{proxy} must not cause a direct dial"
        );
    }
}

async fn cdp_probe_server(
    discovered_path: &'static str,
    reject_probe: bool,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let methods = Arc::new(Mutex::new(Vec::new()));
    let recorded = methods.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = [0u8; 128];
            let peeked = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let seen = stream.peek(&mut head).await.unwrap_or(0);
                    if seen == 0 || seen >= 17 {
                        return seen;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or(0);
            if peeked == 0 {
                continue;
            }
            if head.starts_with(b"GET /json/version") {
                let mut req = Vec::with_capacity(512);
                let mut buf = [0u8; 512];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 8192 {
                    let Ok(n) = stream.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let body = format!(
                    r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{}{}"}}"#,
                    port, discovered_path
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
                continue;
            }
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut tx, mut rx) = ws.split();
            while let Some(Ok(message)) = rx.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                recorded
                    .lock()
                    .unwrap()
                    .push(command["method"].as_str().unwrap().to_string());
                let reply = if reject_probe {
                    json!({
                        "id": command["id"],
                        "error": { "code": -32000, "message": "probe rejected" },
                    })
                } else {
                    json!({ "id": command["id"], "result": {} })
                };
                if tx.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
            return;
        }
    });
    (port, methods)
}

#[tokio::test]
async fn resolve_cdp_target_keeps_a_websocket_url_and_probes_read_only() {
    let (port, methods) = cdp_probe_server("/devtools/browser/from-http", false).await;
    let url = format!("ws://127.0.0.1:{}/devtools/browser/direct", port);
    let resolved = BrowserManager::resolve_cdp_target(&url, None)
        .await
        .unwrap();
    assert_eq!(resolved.ws_url(), url);
    assert_eq!(*methods.lock().unwrap(), ["Browser.getVersion"]);
}

#[tokio::test]
async fn resolve_cdp_target_returns_the_discovered_url_after_one_probe() {
    let (port, methods) = cdp_probe_server("/devtools/browser/from-http", false).await;
    let resolved = BrowserManager::resolve_cdp_target(&port.to_string(), None)
        .await
        .unwrap();
    assert_eq!(
        resolved.ws_url(),
        format!("ws://127.0.0.1:{}/devtools/browser/from-http", port)
    );
    assert_eq!(*methods.lock().unwrap(), ["Browser.getVersion"]);
}

#[tokio::test]
async fn resolve_cdp_fallback_retains_the_only_websocket() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = [0; 64];
            let n = loop {
                let n = stream.peek(&mut head).await.unwrap();
                if n == 0 || n >= 17 {
                    break n;
                }
                tokio::task::yield_now().await;
            };
            if n == 0 {
                continue;
            }
            if head.starts_with(b"GET /json/") {
                let mut request = [0; 2048];
                let _ = stream.read(&mut request).await.unwrap();
                stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                continue;
            }
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let Message::Text(text) = ws.next().await.unwrap().unwrap() else {
                panic!("expected command")
            };
            let command: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(command["method"], "Browser.getVersion");
            ws.send(Message::Text(
                json!({"id":command["id"],"result":{}}).to_string(),
            ))
            .await
            .unwrap();
            let Message::Text(text) = ws.next().await.unwrap().unwrap() else {
                panic!("expected command")
            };
            let command: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(command["method"], "Browser.getVersion");
            ws.send(Message::Text(
                json!({"id":command["id"],"result":{}}).to_string(),
            ))
            .await
            .unwrap();
            break;
        }
    });
    let prepared = BrowserManager::resolve_cdp_target(&port.to_string(), None)
        .await
        .unwrap();
    assert_eq!(
        prepared.ws_url(),
        format!("ws://127.0.0.1:{port}/devtools/browser")
    );
    prepared
        .client()
        .send_command("Browser.getVersion", None, None)
        .await
        .unwrap();
    prepared.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn resolve_cdp_target_preserves_a_probe_error() {
    let (port, methods) = cdp_probe_server("/devtools/browser/from-http", true).await;
    let error = BrowserManager::resolve_cdp_target(&port.to_string(), None)
        .await
        .unwrap_err();
    assert_eq!(error, "CDP error (Browser.getVersion): probe rejected");
    assert_eq!(*methods.lock().unwrap(), ["Browser.getVersion"]);
}

#[tokio::test]
async fn resolve_cdp_target_hides_a_credential_bearing_url_in_its_timeout_error() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (closed, observed_close) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut head = [0u8; 64];
            if stream.peek(&mut head).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if matches!(message, Message::Close(_)) {
                    let _ = closed.send(());
                    return;
                }
            }
        }
    });

    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/quiet?token=s3cret",
        port
    );
    let error = BrowserManager::resolve_cdp_target(&url, None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "CDP target 127.0.0.1:{} did not answer Browser.getVersion",
            port
        )
    );
    assert!(!error.contains("s3cret"), "{error}");
    assert!(!error.contains("/devtools/browser"), "{error}");
    tokio::time::timeout(Duration::from_secs(1), observed_close)
        .await
        .expect("a timed out probe must still close its CDP socket")
        .expect("the server should see the close frame");
}

/// Counts WebSocket upgrades and answers enough CDP for a full attach, so a
/// test can prove the attach reuses the socket the preflight opened.
async fn counting_cdp_server(
    discovered_path: &'static str,
) -> (
    u16,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upgrades = Arc::new(AtomicUsize::new(0));
    let counted = upgrades.clone();
    let methods = Arc::new(Mutex::new(Vec::new()));
    let recorded = methods.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = [0u8; 128];
            let peeked = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let seen = stream.peek(&mut head).await.unwrap_or(0);
                    if seen == 0 || seen >= 17 {
                        return seen;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or(0);
            if peeked == 0 {
                continue;
            }
            if head.starts_with(b"GET /json/version") {
                let mut req = Vec::with_capacity(512);
                let mut buf = [0u8; 512];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 8192 {
                    let Ok(n) = stream.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let body = format!(
                    r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{}{}"}}"#,
                    port, discovered_path
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
                continue;
            }
            counted.fetch_add(1, Ordering::SeqCst);
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut tx, mut rx) = ws.split();
            while let Some(Ok(message)) = rx.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                recorded
                    .lock()
                    .unwrap()
                    .push(command["method"].as_str().unwrap_or("").to_string());
                let result = match command["method"].as_str().unwrap_or("") {
                    "Target.getTargets" => json!({
                        "targetInfos": [{
                            "targetId": "page-1",
                            "type": "page",
                            "title": "",
                            "url": "about:blank",
                            "attached": false
                        }]
                    }),
                    "Target.attachToTarget" => json!({ "sessionId": "session-1" }),
                    _ => json!({}),
                };
                let reply = json!({ "id": command["id"], "result": result });
                if tx.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        }
    });
    (port, upgrades, methods)
}

/// Mocks tab liveness: `live` sessions answer `Runtime.evaluate`, `detached`
/// sessions answer with a detach error, and the rest keep their session but
/// never answer, like a Memory-Saver-discarded tab. Returns the URL and the
/// session ids that were probed.
async fn start_mock_liveness_probes(
    live: &[&'static str],
    detached: &[&'static str],
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );
    let probes = Arc::new(Mutex::new(Vec::new()));
    let recorded = probes.clone();
    let live: Vec<&'static str> = live.to_vec();
    let detached: Vec<&'static str> = detached.to_vec();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut tx, mut rx) = ws.split();
        while let Some(Ok(message)) = rx.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(command) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let session = command["sessionId"].as_str().unwrap_or("");
            if command["method"].as_str() != Some("Runtime.evaluate") {
                let reply = json!({ "id": command["id"], "result": {} });
                let _ = tx.send(Message::Text(reply.to_string())).await;
                continue;
            }
            recorded.lock().unwrap().push(session.to_string());
            if detached.contains(&session) {
                let reply = json!({
                    "id": command["id"],
                    "error": {
                        "code": -32000,
                        "message": format!("Target closed: CDP session {session} detached")
                    }
                });
                let _ = tx.send(Message::Text(reply.to_string())).await;
                continue;
            }
            if !live.contains(&session) {
                continue;
            }
            let reply = json!({
                "id": command["id"],
                "result": { "result": { "type": "number", "value": 1 } }
            });
            let _ = tx.send(Message::Text(reply.to_string())).await;
        }
    });
    (url, probes)
}

#[tokio::test]
async fn cdp_attach_uses_one_upgrade_for_ws_and_http_discovery() {
    use std::sync::atomic::Ordering;

    for bare_port in [false, true] {
        let (port, upgrades, methods) = counting_cdp_server("/devtools/browser/probed").await;
        let input = if bare_port {
            port.to_string()
        } else {
            format!("ws://127.0.0.1:{port}/devtools/browser/direct")
        };
        let expected = if bare_port {
            format!("ws://127.0.0.1:{port}/devtools/browser/probed")
        } else {
            input.clone()
        };

        let prepared = BrowserManager::resolve_cdp_target(&input, None)
            .await
            .unwrap();
        assert_eq!(prepared.ws_url(), expected);
        assert_eq!(
            upgrades.load(Ordering::SeqCst),
            1,
            "{input}: the probe opens the only socket"
        );

        let mut mgr = tokio::time::timeout(
            Duration::from_secs(5),
            BrowserManager::connect_cdp_prepared(prepared, false, false),
        )
        .await
        .expect("attach must not hang")
        .expect("the probed transport must attach");
        assert!(mgr.has_pages());
        assert_eq!(
            upgrades.load(Ordering::SeqCst),
            1,
            "{input}: the attach must reuse the probed socket, not dial again"
        );
        assert!(
            methods
                .lock()
                .unwrap()
                .contains(&"Target.getTargets".to_string()),
            "{input}: the attach ran on the probed socket"
        );
        let _ = mgr.close().await;
    }
}

#[tokio::test]
async fn cdp_discarded_tabs_use_one_probe_round() {
    let (url, probes) = start_mock_liveness_probes(&["s-2"], &[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mgr = BrowserManager::for_test(client, url.clone());
    let sessions = vec!["s-0".to_string(), "s-1".to_string(), "s-2".to_string()];

    let started = Instant::now();
    let active = mgr
        .find_live_page_index_within(&sessions, Duration::from_millis(300))
        .await;
    let elapsed = started.elapsed();

    assert_eq!(
        active,
        Some(2),
        "the live tab after two discarded ones becomes active"
    );
    assert!(
        elapsed < Duration::from_millis(450),
        "one shared probe round, not one timeout per discarded tab ({elapsed:?})"
    );
    assert_eq!(
        *probes.lock().unwrap(),
        ["s-0", "s-1", "s-2"],
        "every tab is polled in the same round"
    );
    mgr.client.close().await;
}

#[tokio::test]
async fn cdp_discarded_tabs_skip_detached_lower_index() {
    // A detached lower-index tab answers with an error, which is not a live
    // renderer: the live higher-index tab must win (#2431).
    let (url, probes) = start_mock_liveness_probes(&["s-1"], &["s-0"]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mgr = BrowserManager::for_test(client, url.clone());
    let sessions = vec!["s-0".to_string(), "s-1".to_string()];

    let active = mgr
        .find_live_page_index_within(&sessions, Duration::from_millis(300))
        .await;

    assert_eq!(active, Some(1), "a detached session is not a live renderer");
    assert_eq!(*probes.lock().unwrap(), ["s-0", "s-1"]);
    mgr.client.close().await;
}

#[tokio::test]
async fn cdp_dispatch_slow_liveness_keeps_current_socket() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };
            let (mut tx, mut rx) = ws.split();
            while let Some(Ok(message)) = rx.next().await {
                let text = match message {
                    Message::Text(text) => text,
                    // The transport-level probe must be answered even while
                    // the browser is too busy to reply to a command.
                    Message::Ping(payload) => {
                        let _ = tx.send(Message::Pong(payload)).await;
                        continue;
                    }
                    _ => continue,
                };
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                // A slow browser: the liveness command never answers, but
                // the socket stays open and serves other commands.
                if command["method"].as_str() == Some("Browser.getVersion") {
                    continue;
                }
                let reply = json!({ "id": command["id"], "result": {} });
                let _ = tx.send(Message::Text(reply.to_string())).await;
            }
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mgr = BrowserManager::for_test(client, url.clone());

    assert!(
        mgr.liveness_probe(Duration::from_millis(100)).await,
        "a slow reply on a still-open external socket is attached, not dead"
    );
    mgr.client
        .send_command_no_params("Target.getTargets", None)
        .await
        .expect("the same socket still serves commands");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "a slow liveness reply must not redial"
    );

    // An observed close still condemns the connection.
    mgr.client.close().await;
    assert!(!mgr.liveness_probe(Duration::from_millis(100)).await);
    server.abort();
}

#[test]
fn cdp_dispatch_slow_liveness_requires_open_transport() {
    let reply = Some(Ok(json!({ "product": "Chrome/141.0" })));
    assert!(liveness_verdict(reply.clone(), true, true));
    assert!(
        !liveness_verdict(reply, true, false),
        "a reply delivered as the reader sees EOF must not mask a dead transport"
    );
    // A protocol error still means the socket answered.
    assert!(liveness_verdict(
        Some(Err("CDP error (Browser.getVersion): busy".to_string())),
        true,
        true
    ));
    // A transport failure or a closed socket is death.
    assert!(!liveness_verdict(
        Some(Err("CDP connection closed".to_string())),
        true,
        true
    ));
    assert!(!liveness_verdict(None, true, false));
    // An owned browser that stops answering is relaunched.
    assert!(!liveness_verdict(None, false, true));
}

/// A mock external browser that answers Ping with Pong and never replies to
/// `Browser.getVersion`, the way a busy browser behaves.
#[tokio::test]
async fn cdp_attach_liveness_pings_a_stalled_external_socket() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut tx, mut rx) = ws.split();
        while let Some(Ok(message)) = rx.next().await {
            match message {
                Message::Ping(payload) => {
                    let _ = tx.send(Message::Pong(payload)).await;
                }
                // The liveness command never answers.
                Message::Text(_) => {}
                _ => {}
            }
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mgr = BrowserManager::for_test(client, url.clone());

    assert!(
        mgr.liveness_probe(Duration::from_millis(100)).await,
        "a Pong proves the socket is alive while the command reply stalls"
    );
    mgr.client.close().await;
    server.abort();
}

/// A socket that stops answering without a TCP FIN: the reader never flips
/// `closed`, so only a missing Pong catches it.
#[tokio::test]
async fn cdp_attach_liveness_redials_a_silently_dropped_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        // Hold the socket open without reading or writing: no Pong, no FIN.
        let _held = ws;
        sleep(Duration::from_secs(5)).await;
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mgr = BrowserManager::for_test(client, url.clone());

    assert!(
        !mgr.liveness_probe(Duration::from_millis(100)).await,
        "a socket that never answers a Ping is dead even without EOF"
    );
    mgr.client.close().await;
    server.abort();
}

#[tokio::test]
async fn is_connection_ready_skips_probe_for_owned_and_probes_external() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let get_version_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&get_version_calls);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let (mut tx, mut rx) = ws.split();
                while let Some(Ok(Message::Text(text))) = rx.next().await {
                    let Ok(command) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if command["method"].as_str() == Some("Browser.getVersion") {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let reply = json!({ "id": command["id"], "result": {} });
                    if tx.send(Message::Text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    #[cfg(unix)]
    {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let owned_client = CdpClient::connect(&url).await.unwrap();
        let owned = BrowserManager::for_test_with_process(
            owned_client,
            url.clone(),
            BrowserProcess::Chrome(ChromeProcess::for_test(child)),
        );
        // Before any CDP reply arrives, even an owned browser probes once.
        assert!(owned.is_connection_ready().await);
        assert_eq!(
            get_version_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "first readiness check before any CDP frame must still probe"
        );
        // Immediately after receiving that reply, warm commands skip Browser.getVersion.
        assert!(owned.is_connection_ready().await);
        assert_eq!(
            get_version_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "owned local browser with recent CDP reply must skip Browser.getVersion"
        );
        owned.client.close().await;
        assert!(!owned.is_connection_ready().await);
    }

    let before_ext = get_version_calls.load(std::sync::atomic::Ordering::SeqCst);
    let ext_client = CdpClient::connect(&url).await.unwrap();
    let external = BrowserManager::for_test(ext_client, url);
    assert!(external.is_connection_ready().await);
    assert_eq!(
        get_version_calls.load(std::sync::atomic::Ordering::SeqCst),
        before_ext + 1,
        "external connections must retain bounded pre-dispatch liveness"
    );
    external.client.close().await;
    assert!(!external.is_connection_ready().await);
    server.abort();
}

#[tokio::test]
async fn cdp_attach_live_low_index_returns_before_a_silent_high_index() {
    // Index 0 answers at once, index 1 never replies. The lowest live tab is
    // known as soon as index 0 reports, so the probe must not wait for the
    // silent tab's timeout.
    let (url, _probes) = start_mock_liveness_probes(&["s-0"], &[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mgr = BrowserManager::for_test(client, url.clone());
    let sessions = vec!["s-0".to_string(), "s-1".to_string()];

    let started = Instant::now();
    let active = mgr
        .find_live_page_index_within(&sessions, Duration::from_secs(5))
        .await;
    let elapsed = started.elapsed();

    assert_eq!(active, Some(0), "the live low index wins");
    assert!(
        elapsed < Duration::from_millis(200),
        "the round must end without the silent tab's 5s timeout ({elapsed:?})"
    );
    mgr.client.close().await;
}

// -----------------------------------------------------------------------
// Regression tests for the connect-attach path (#1036).
// -----------------------------------------------------------------------

/// Flexible mock CDP endpoint for connect-path tests. `targets` is the
/// `Target.getTargets` order as `(targetId, initially_alive)`; that order is
/// intentionally NOT activity-sorted, mirroring real Chrome. A tab that is
/// not alive mimics a Memory-Saver-discarded tab: renderer-bound commands on
/// its session get no response, ever, until `Target.activateTarget` revives
/// it (only when `revive_on_activate`). Returns the ws URL and a counter of
/// `Target.activateTarget` calls, so a test can assert a discarded tab is
/// only reactivated when there is no live tab to fall back to.
pub(super) async fn start_mock_cdp_connect(
    targets: Vec<(&'static str, bool)>,
    revive_on_activate: bool,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use futures_util::{SinkExt, StreamExt};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::Message;

    let activations = Arc::new(AtomicUsize::new(0));
    let activations_task = activations.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/mock",
        listener.local_addr().unwrap().port()
    );

    let target_infos: Vec<Value> = targets
        .iter()
        .map(|(id, _)| {
            json!({
                "targetId": id,
                "type": "page",
                "title": id,
                "url": format!("https://{}.test/", id),
                "attached": false,
            })
        })
        .collect();
    let alive_sessions: HashSet<String> = targets
        .iter()
        .filter(|(_, alive)| *alive)
        .map(|(id, _)| format!("S-{}", id))
        .collect();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        let mut revived: HashSet<String> = HashSet::new();

        while let Some(Ok(msg)) = rx.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Ping(p) => {
                    let _ = tx.send(Message::Pong(p)).await;
                    continue;
                }
                _ => continue,
            };
            let cmd: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(id) = cmd["id"].as_u64() else {
                continue;
            };
            let method = cmd["method"].as_str().unwrap_or("");
            let session = cmd["sessionId"].as_str().unwrap_or("").to_string();
            let respond = |result: Value| json!({ "id": id, "result": result }).to_string();

            let reply = match method {
                "Target.getTargets" => Some(respond(json!({ "targetInfos": target_infos }))),
                "Target.attachToTarget" => {
                    let target = cmd["params"]["targetId"].as_str().unwrap_or("");
                    Some(respond(json!({ "sessionId": format!("S-{}", target) })))
                }
                "Target.activateTarget" => {
                    activations_task.fetch_add(1, Ordering::SeqCst);
                    if revive_on_activate {
                        if let Some(t) = cmd["params"]["targetId"].as_str() {
                            revived.insert(format!("S-{}", t));
                        }
                    }
                    Some(respond(json!({})))
                }
                // A discarded session (not alive, not yet revived) never
                // answers any renderer-bound command.
                _ if !session.is_empty()
                    && !alive_sessions.contains(&session)
                    && !revived.contains(&session) =>
                {
                    None
                }
                "Runtime.evaluate" => Some(respond(
                    json!({ "result": { "type": "string", "value": "1" } }),
                )),
                _ => Some(respond(json!({}))),
            };
            if let Some(r) = reply {
                let _ = tx.send(Message::Text(r)).await;
            }
        }
    });

    (url, activations)
}

/// Regression test for #1036: connecting to a browser whose first target is
/// a discarded tab must not hang. `discover_and_attach_targets` used to
/// enable domains blindly on `pages[0]`; if that tab was discarded,
/// `Page.enable` never answered and connect wedged for minutes. The fix
/// probes for a live renderer and makes that tab active instead.
#[tokio::test]
async fn test_connect_skips_discarded_first_target() {
    let (url, activations) =
        start_mock_cdp_connect(vec![("DISCARDED", false), ("ALIVE", true)], false).await;

    let mgr = tokio::time::timeout(Duration::from_secs(15), BrowserManager::connect_cdp(&url))
        .await
        .expect("connect must not hang on a discarded first target")
        .expect("connect should succeed by selecting the live tab");

    assert_eq!(mgr.pages.len(), 2, "all targets should still be listed");
    assert_eq!(
        mgr.active_page_index, 1,
        "the live tab, not the discarded first one, must become active"
    );
    assert_eq!(
        activations.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "with a live tab available, connect must not reactivate (reload/focus) any tab"
    );
}

/// Regression test for #1036: connecting to a browser with many live tabs
/// must stay fast. It was never a raw tab-count problem; the hang came from
/// enabling domains on a discarded tab. The common all-live case probes the
/// conventional active tab once and is done.
#[tokio::test]
async fn test_connect_many_live_tabs_stays_fast() {
    let ids: Vec<&'static str> = vec![
        "t00", "t01", "t02", "t03", "t04", "t05", "t06", "t07", "t08", "t09", "t10", "t11", "t12",
        "t13", "t14", "t15", "t16", "t17", "t18", "t19", "t20", "t21", "t22", "t23", "t24", "t25",
        "t26", "t27", "t28", "t29",
    ];
    let targets: Vec<(&'static str, bool)> = ids.iter().map(|id| (*id, true)).collect();
    let (url, activations) = start_mock_cdp_connect(targets, false).await;

    let mgr = tokio::time::timeout(Duration::from_secs(5), BrowserManager::connect_cdp(&url))
        .await
        .expect("connect with many live tabs must stay fast")
        .expect("connect should succeed");

    assert_eq!(mgr.pages.len(), 30);
    assert_eq!(
        mgr.active_page_index, 0,
        "with the first tab live, it stays the active tab"
    );
    assert_eq!(
        activations.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an all-live browser must never be reactivated"
    );
}

/// When every tab is discarded there is no live tab to fall back to, so
/// connect must revive the first tab (browser-level `Target.activateTarget`,
/// bounded) rather than hang, and succeed (#1036).
#[tokio::test]
async fn test_connect_all_discarded_revives_first_tab() {
    let (url, activations) = start_mock_cdp_connect(vec![("ONLY", false)], true).await;

    let mgr = tokio::time::timeout(Duration::from_secs(20), BrowserManager::connect_cdp(&url))
        .await
        .expect("connect must not hang when all tabs are discarded")
        .expect("connect should succeed after reviving the only tab");

    assert_eq!(mgr.active_page_index, 0);
    assert!(
        activations.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the only (discarded) tab must be revived when there is no live fallback"
    );
}

/// The restore path re-selects a persisted tab that Memory Saver may have
/// discarded; enabling domains on it directly hangs on `Page.enable`, so
/// it must revive first, like tab switch and close. Force-red: swap the
/// revive for a bare `enable_domains` and this times out.
#[tokio::test]
async fn test_revive_and_enable_active_revives_discarded_bound_tab() {
    let (url, activations) =
        start_mock_cdp_connect(vec![("LIVE", true), ("BOUND", false)], true).await;
    let mut mgr = BrowserManager::connect_cdp(&url)
        .await
        .expect("connect should select the live tab");
    let activations_after_connect = activations.load(std::sync::atomic::Ordering::SeqCst);

    // Re-select the discarded tab the way the restore path does.
    assert!(mgr.restore_target_binding("BOUND", "https://bound.example"));

    tokio::time::timeout(Duration::from_secs(20), mgr.revive_and_enable_active())
        .await
        .expect("restoring onto a discarded tab must not hang on Page.enable")
        .expect("domains should enable once the tab is revived");

    assert!(
        activations.load(std::sync::atomic::Ordering::SeqCst) > activations_after_connect,
        "the discarded bound tab must be reactivated before domains are enabled"
    );
}

/// If every tab is discarded and cannot be revived, connect must fail fast
/// with a clear error instead of hanging (#1036).
#[tokio::test]
async fn test_connect_all_discarded_unrevivable_fails_fast() {
    let (url, _activations) = start_mock_cdp_connect(vec![("ONLY", false)], false).await;

    let result = tokio::time::timeout(Duration::from_secs(30), BrowserManager::connect_cdp(&url))
        .await
        .expect("connect must not hang on an unrevivable discarded tab");

    match result {
        Ok(_) => panic!("connect should fail when no tab can be made live"),
        Err(e) => assert!(e.contains("not responding"), "unexpected error: {}", e),
    }
}

/// Adversarial regression for the #1528 failure mode, on the connect path:
/// the connect-time selection fires liveness probes concurrently (via
/// `join_all`), and each probe to a discarded tab times out with no reply.
/// Every one of those cancelled `Runtime.evaluate` requests must be cleaned
/// out of the pending map by the send_command drop guard; otherwise
/// discarded tabs would silently accumulate orphaned pending requests on
/// every connect. Two discarded tabs precede the live one so both the
/// fast-path probe and the concurrent join_all probes are exercised.
#[tokio::test]
async fn test_connect_probes_leave_no_pending_requests() {
    let (url, _activations) = start_mock_cdp_connect(
        vec![("DEAD1", false), ("DEAD2", false), ("ALIVE", true)],
        false,
    )
    .await;

    let mgr = tokio::time::timeout(Duration::from_secs(15), BrowserManager::connect_cdp(&url))
        .await
        .expect("connect must not hang")
        .expect("connect should select the live tab");
    assert_eq!(
        mgr.active_page_index, 2,
        "the live tab (index 2), after two discarded ones, must become active"
    );

    // Drop-guard cleanup runs on a spawned task; let it settle.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        mgr.client.pending_len().await,
        0,
        "cancelled connect-time probes left orphaned CDP requests in the pending map"
    );
}
