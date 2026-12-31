use super::super::*;

#[test]
fn test_find_macos_chrome_searches_system_before_home() {
    let dir = tempfile::tempdir().unwrap();
    let system = dir.path().join("system");
    let home_applications = dir.path().join("home/Applications");
    let user_chrome = home_applications.join("Google Chrome.app/Contents/MacOS/Google Chrome");
    std::fs::create_dir_all(user_chrome.parent().unwrap()).unwrap();
    std::fs::write(&user_chrome, b"").unwrap();

    assert_eq!(
        find_macos_chrome(&system, Some(&home_applications)),
        Some(user_chrome)
    );

    let system_brave = system.join("Brave Browser.app/Contents/MacOS/Brave Browser");
    std::fs::create_dir_all(system_brave.parent().unwrap()).unwrap();
    std::fs::write(&system_brave, b"").unwrap();
    assert_eq!(
        find_macos_chrome(&system, Some(&home_applications)),
        Some(system_brave.clone())
    );
    assert_eq!(find_macos_chrome(&system, None), Some(system_brave));

    let missing = dir.path().join("missing");
    assert_eq!(find_macos_chrome(&missing, None), None);
}

#[test]
fn test_expand_tilde() {
    let home = std::env::home_dir().expect("test host has a home directory");
    assert_eq!(
        PathBuf::from(expand_tilde("~/test/path")),
        home.join("test/path")
    );
    assert_eq!(expand_tilde("/absolute/path"), "/absolute/path");
}

#[test]
fn test_read_devtools_active_port_formats() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("DevToolsActivePort");
    for (contents, expected) in [
        (None, None),
        (Some("not a port\n"), None),
        (Some("9222\n"), Some((9222, "/devtools/browser".into()))),
        (
            Some("9222\n/devtools/browser/local\n"),
            Some((9222, "/devtools/browser/local".into())),
        ),
    ] {
        if let Some(contents) = contents {
            std::fs::write(&file, contents).unwrap();
        }
        assert_eq!(
            read_devtools_active_port(dir.path()),
            expected,
            "{contents:?}"
        );
    }
}

#[test]
fn test_build_linux_playwright_binary_path_finds_arm64() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();

    let arm64 = base.join("chromium-1234");
    let arm64_bin = arm64.join("chrome-linux-arm64/chrome");
    std::fs::create_dir_all(arm64_bin.parent().unwrap()).unwrap();
    std::fs::write(&arm64_bin, b"").unwrap();
    assert_eq!(build_linux_playwright_binary_path(&arm64), arm64_bin);

    let standard = base.join("chromium-1235");
    let standard_bin = standard.join("chrome-linux/chrome");
    std::fs::create_dir_all(standard_bin.parent().unwrap()).unwrap();
    std::fs::write(&standard_bin, b"").unwrap();
    assert_eq!(build_linux_playwright_binary_path(&standard), standard_bin);

    let fallback = base.join("chromium-1236");
    std::fs::create_dir_all(&fallback).unwrap();
    assert_eq!(
        build_linux_playwright_binary_path(&fallback),
        fallback.join("chrome-linux64/chrome")
    );
}

/// Chrome 144+ holds the WebSocket handshake while the remote-debugging
/// permission prompt is open. A handshake that completes after a few
/// seconds must still resolve through the exact ws_path before HTTP discovery
/// (#1210, #1206, #1365).
#[tokio::test]
async fn test_resolve_cdp_from_active_port_waits_for_permission_prompt() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{
        Callback, ErrorResponse, Request, Response,
    };
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    struct ExpectPath(&'static str);
    impl Callback for ExpectPath {
        fn on_request(
            self,
            request: &Request,
            response: Response,
        ) -> Result<Response, ErrorResponse> {
            assert_eq!(request.uri().path(), self.0);
            Ok(response)
        }
    }
    let ws_path = "/devtools/browser/prompt-uuid";

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, ExpectPath(ws_path))
            .await
            .unwrap();
        let Some(Ok(WsMsg::Text(text))) = ws.next().await else {
            panic!("expected a CDP probe");
        };
        let request: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(request["method"], "Browser.getVersion");
        let id = request["id"].as_u64().expect("CDP request ID");
        let reply = format!(
            r#"{{"id":{id},"result":{{"protocolVersion":"1.3","product":"Chrome/148"}}}}"#,
        );
        ws.send(WsMsg::Text(reply)).await.unwrap();
        let _ = ws.close(None).await;
    });

    let result = resolve_cdp_from_active_port(port, ws_path).await;
    assert_eq!(result, Ok(format!("ws://127.0.0.1:{}{}", port, ws_path)));
    server.await.unwrap();
}

/// When the exact ws_path connection fails, `resolve_cdp_from_active_port`
/// should fall back to HTTP discovery.
#[tokio::test]
async fn test_resolve_cdp_from_active_port_falls_back_to_http_discovery() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        // 1st accept: verify_ws_endpoint() ws_path probe — reject (just close)
        let (s1, _) = listener.accept().await.unwrap();
        drop(s1);

        // 2nd accept: HTTP /json/version from discover_cdp_url()
        let (s2, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(s2);
        let mut request_line = String::new();
        stream.read_line(&mut request_line).await.unwrap();
        assert_eq!(request_line, "GET /json/version HTTP/1.1\r\n");
        let body = format!(
            r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{}/devtools/browser/fallback-uuid"}}"#,
            port
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        );
        stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
    });

    let result = resolve_cdp_from_active_port(port, "/devtools/browser/nonexistent-uuid").await;
    assert_eq!(
        result,
        Ok(format!(
            "ws://127.0.0.1:{port}/devtools/browser/fallback-uuid"
        ))
    );
    server.await.unwrap();
}

/// When neither ws_path nor HTTP discovery works, return an error.
#[tokio::test]
async fn test_resolve_cdp_from_active_port_both_fail() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let result = resolve_cdp_from_active_port(port, "/devtools/browser/dead").await;
    assert!(
        matches!(result, Err(ActivePortError::Unreachable(_))),
        "should fail when nothing is listening: {:?}",
        result
    );
}

/// A handshake still held open when the timeout expires means Chrome is
/// showing the permission prompt. Resolution must stop without HTTP
/// discovery, which would open a second prompt (#1365).
#[tokio::test]
async fn test_resolve_cdp_from_active_port_stops_while_prompt_is_open() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (held, _) = listener.accept().await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await;
        drop(held);
        second.is_ok()
    });

    let result = resolve_cdp_from_active_port_within(
        port,
        "/devtools/browser/prompt",
        Duration::from_millis(300),
    )
    .await;
    assert_eq!(result, Err(ActivePortError::AwaitingApproval));
    assert!(
        !server.await.unwrap(),
        "HTTP discovery must not run while the prompt is open"
    );
}

#[test]
fn auto_connect_wait_stays_below_client_read_timeout() {
    let client_floor =
        crate::connection::read_timeout_for(&serde_json::json!({}), "auto-connect-floor");
    assert!(AUTO_CONNECT_WS_VERIFY_TIMEOUT < client_floor);
}
