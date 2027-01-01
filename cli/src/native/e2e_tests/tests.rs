use futures_util::StreamExt;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, LOCATION};
use hyper::http::{request::Parts, response::Builder};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::native::actions::{execute_command, DaemonState};
use crate::test_utils::EnvGuard;

use super::{assert_success, get_data};

mod a11y;
mod auth;
mod browser;
mod elements;
mod firefox;
mod flow;
mod forms;
mod frames;
mod input;
mod lightpanda;
mod network;
mod obscura;
mod observe;
mod poppy;
mod recording;
mod screenshot;
mod scroll;
mod snapshot;
mod state;
mod storage;
mod stream;
mod webmcp;

const ENGINE_TEST_ENV_KEYS: [&str; 17] = [
    "AGENT_BROWSER_CDP",
    "AGENT_BROWSER_AUTO_CONNECT",
    "AGENT_BROWSER_PROVIDER",
    "AGENT_BROWSER_ENGINE",
    "AGENT_BROWSER_EXECUTABLE_PATH",
    "AGENT_BROWSER_PROXY",
    "AGENT_BROWSER_PROXY_BYPASS",
    "AGENT_BROWSER_PROXY_USERNAME",
    "AGENT_BROWSER_PROXY_PASSWORD",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

async fn evaluate_value(state: &mut DaemonState, script: &str) -> Value {
    let resp = execute_command(
        &json!({ "id": "eval", "action": "evaluate", "script": script }),
        state,
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["result"].clone()
}

fn snapshot_ref(resp: &Value, label: &str) -> String {
    let snapshot = get_data(resp)["snapshot"].as_str().unwrap();
    let line = snapshot
        .lines()
        .find(|line| line.contains(label))
        .unwrap_or_else(|| panic!("no {label} in {snapshot}"));
    let start = line.find("ref=").unwrap() + 4;
    let id: String = line[start..]
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    format!("@{id}")
}

/// Share of pixels in a screenshot that are pure red (#c00), for checking
/// that an element clip actually contains the element.
fn red_fraction(path: &str) -> (u32, u32, f64) {
    let img = image::open(path).expect("decode screenshot").to_rgb8();
    let (w, h) = img.dimensions();
    let red = img
        .pixels()
        .filter(|p| p[0] > 150 && p[1] < 60 && p[2] < 60)
        .count();
    (w, h, red as f64 / (w * h) as f64)
}

/// Starts a tiny cookie-gated app that behaves like a Next dev target with
/// cookie-backed login state.
async fn start_cookie_login_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{}", port);

    let handle = tokio::spawn(async move {
        for _ in 0..100 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };

            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let request_line = request.lines().next().unwrap_or_default();
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let has_auth_cookie = request.lines().any(|line| {
                    line.to_ascii_lowercase().starts_with("cookie:")
                        && line.contains("next_dev_loop_auth=1")
                });

                let mut headers = vec!["Content-Type: text/html".to_string()];
                let body = if path.starts_with("/login") {
                    headers.push(
                        "Set-Cookie: next_dev_loop_auth=1; Path=/; Max-Age=3600; SameSite=Lax"
                            .to_string(),
                    );
                    "<!doctype html><title>Logged in</title><main>Login complete</main>".to_string()
                } else if has_auth_cookie {
                    "<!doctype html><title>Home</title><main>Welcome back</main>".to_string()
                } else {
                    "<!doctype html><title>Home</title><main>Please sign in</main>".to_string()
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\n{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    headers.join("\r\n"),
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (base_url, handle)
}

type FixtureResponse = Response<Full<Bytes>>;

fn fixture_response(builder: Builder, body: &'static str) -> FixtureResponse {
    builder
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap()
}

async fn start_http_fixture(
    handle: impl Fn(Parts) -> FixtureResponse + Clone + Send + Sync + 'static,
) -> (SocketAddr, LazyServer) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = LazyServer(tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handle = handle.clone();
                    connections.spawn(async move {
                        let handle = &handle;
                        let service = service_fn(move |request: Request<Incoming>| async move {
                            let (parts, body) = request.into_parts();
                            body.collect().await.map(|_| handle(parts))
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    }));
    (addr, server)
}

async fn start_stream_navigation_server() -> (String, LazyServer) {
    let (addr, server) = start_http_fixture(|request| {
        let path = request.uri.path();
        if let Some(destination) = path.strip_prefix("/redirect/") {
            return fixture_response(
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(LOCATION, format!("/landed/{destination}")),
                "",
            );
        }
        let body = match path {
            "/child" => "<!doctype html><title>child</title><p id=\"child\">child</p>",
            _ => "<!doctype html><title>main</title><a id=\"anchor\" href=\"#section\">anchor</a><div id=\"section\">section</div><iframe id=\"child\" src=\"/child\"></iframe>",
        };
        fixture_response(Response::builder().header(CONTENT_TYPE, "text/html"), body)
    })
    .await;
    (format!("http://{addr}"), server)
}

async fn next_stream_url(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> String {
    loop {
        let message = tokio::time::timeout(tokio::time::Duration::from_secs(5), ws.next())
            .await
            .expect("stream should emit a URL message")
            .expect("stream should stay open")
            .expect("stream message should be valid");
        if !message.is_text() {
            continue;
        }
        let payload: Value =
            serde_json::from_str(message.to_text().expect("message should be text"))
                .expect("stream payload should be JSON");
        if payload["type"] == "url" {
            return payload["url"]
                .as_str()
                .expect("URL message should carry a URL")
                .to_string();
        }
    }
}

async fn expect_no_stream_url(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    duration: tokio::time::Duration,
) {
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let result = tokio::time::timeout(remaining, ws.next()).await;
        let Ok(Some(Ok(message))) = result else {
            return;
        };
        if !message.is_text() {
            continue;
        }
        let payload: Value =
            serde_json::from_str(message.to_text().expect("message should be text"))
                .expect("stream payload should be JSON");
        assert_ne!(
            payload["type"], "url",
            "unexpected background or child URL: {payload}"
        );
    }
}

async fn seeded_stream_tabs(port: u64, iteration: usize) -> Vec<Value> {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("stress probe should connect to runtime stream");
    loop {
        let message = tokio::time::timeout(tokio::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap_or_else(|_| {
                panic!("stress iteration {iteration} probe timed out waiting for tabs")
            })
            .expect("stress probe stream should stay open")
            .expect("stress probe message should be valid");
        if !message.is_text() {
            continue;
        }
        let payload: Value =
            serde_json::from_str(message.to_text().expect("probe message should be text"))
                .expect("probe stream payload should be JSON");
        if payload["type"] == "tabs" {
            return payload["tabs"]
                .as_array()
                .expect("probe tabs payload should be an array")
                .clone();
        }
    }
}

async fn start_a11y_frame_server() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let handle = tokio::spawn(async move {
        for _ in 0..100 {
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

                let (status, content_type, body) = match path {
                    "/top" => (
                        "200 OK",
                        "text/html",
                        format!(
                            r#"<!doctype html><html lang="en"><head><title>Top</title></head>
<body><main aria-label="Top"><h1>Top</h1>
<iframe id="outer" title="Outer" src="http://127.0.0.1:{port}/outer"></iframe>
</main></body></html>"#
                        ),
                    ),
                    "/outer" => (
                        "200 OK",
                        "text/html",
                        r#"<!doctype html><html lang="en"><head><title>Outer</title></head>
<body><main aria-label="Outer"><h1>Outer</h1><img id="outer-image" src="/missing-outer.png">
<iframe id="inner" title="Inner" src="/inner"></iframe></main></body></html>"#
                            .to_string(),
                    ),
                    "/inner" => (
                        "200 OK",
                        "text/html",
                        r#"<!doctype html><html lang="en"><head><title>Inner</title></head>
<body><main aria-label="Inner"><h1>Inner</h1><img id="inner-image" src="/missing-inner.png"></main></body></html>"#
                            .to_string(),
                    ),
                    "/siblings" => (
                        "200 OK",
                        "text/html",
                        format!(
                            r#"<!doctype html><html lang="en"><head><title>Siblings</title></head>
<body><main><h1>Siblings</h1>
<iframe id="first-frame" title="First" src="http://127.0.0.1:{port}/first-frame"></iframe>
<iframe id="second-frame" title="Second" src="http://127.0.0.1:{port}/second-frame"></iframe>
</main></body></html>"#
                        ),
                    ),
                    "/first-frame" => (
                        "200 OK",
                        "text/html",
                        r#"<!doctype html><html lang="en"><head><title>First</title></head>
<body><main><h1>First</h1><img id="first-image" src="/missing-first.png"></main></body></html>"#
                            .to_string(),
                    ),
                    "/second-frame" => (
                        "200 OK",
                        "text/html",
                        r#"<!doctype html><html lang="en"><head><title>Second</title></head>
<body><main><h1>Second</h1><img id="second-image" src="/missing-second.png"></main></body></html>"#
                            .to_string(),
                    ),
                    "/background" => (
                        "200 OK",
                        "text/html",
                        format!(
                            r#"<!doctype html><html lang="en"><head><title>Background</title></head>
<body><main><h1>Background</h1>
<iframe id="background-frame" title="Background frame" src="http://127.0.0.1:{port}/background-frame"></iframe>
</main></body></html>"#
                        ),
                    ),
                    "/background-frame" => (
                        "200 OK",
                        "text/html",
                        r#"<!doctype html><html lang="en"><head><title>Background frame</title></head>
<body><main><h1>Background frame</h1><img id="background-image" src="/missing-background.png"></main></body></html>"#
                            .to_string(),
                    ),
                    _ => ("404 Not Found", "text/plain", "not found".to_string()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (port, handle)
}

/// Environment guard for binding tests: isolated socket dir (so binding
/// files cannot leak between test runs) plus per-session env vars.
fn binding_test_env() -> (EnvGuard<'static>, tempfile::TempDir) {
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_PIN_TAB",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.remove("AGENT_BROWSER_NAMESPACE");
    guard.remove("AGENT_BROWSER_PIN_TAB");
    (guard, dir)
}

/// Launch a host Chrome and return (host_state, ws_url) for other sessions
/// to attach to over CDP.
async fn launch_binding_host(guard: &EnvGuard<'static>) -> (DaemonState, String) {
    guard.set("AGENT_BROWSER_SESSION", "e2e-bind-host");
    let mut host = DaemonState::new();
    let resp = execute_command(
        &json!({
            "id": "host-1",
            "action": "launch",
            "headless": true,
            "args": ["--no-sandbox", "--disable-dev-shm-usage"]
        }),
        &mut host,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(&json!({ "id": "host-2", "action": "cdp_url" }), &mut host).await;
    assert_success(&resp);
    let ws_url = get_data(&resp)["cdpUrl"]
        .as_str()
        .expect("cdpUrl should be a string")
        .to_string();
    (host, ws_url)
}

async fn current_url(state: &mut DaemonState, id: &str) -> Value {
    execute_command(&json!({ "id": id, "action": "url" }), state).await
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&data).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if data.len() >= end + 4 + length {
                return text;
            }
        }
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&data).to_string(),
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
}

fn http_response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A local page for restore tests: cookies need an http origin.
async fn restore_fixture_page() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let body = "<!doctype html><title>restore</title><body>restore fixture</body>";
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (url, server)
}

fn isolated_browser_home() -> (EnvGuard<'static>, tempfile::TempDir) {
    let env = EnvGuard::new(&[
        "HOME",
        "AGENT_BROWSER_SESSION_NAME",
        "AGENT_BROWSER_RESTORE_SAVE",
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_STATE",
        "AGENT_BROWSER_ENCRYPTION_KEY",
        "AGENT_BROWSER_EXECUTABLE_PATH",
    ]);
    // Chrome is looked up under HOME: pin it before HOME moves.
    let chrome = std::env::var("AGENT_BROWSER_EXECUTABLE_PATH")
        .ok()
        .or_else(|| {
            crate::native::cdp::chrome::find_chrome()
                .map(|path| path.to_string_lossy().into_owned())
        });
    let home = tempfile::tempdir().unwrap();
    env.set("HOME", home.path().to_str().unwrap());
    for key in [
        "AGENT_BROWSER_SESSION_NAME",
        "AGENT_BROWSER_RESTORE_SAVE",
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_STATE",
        "AGENT_BROWSER_ENCRYPTION_KEY",
    ] {
        env.remove(key);
    }
    if let Some(chrome) = chrome {
        env.set("AGENT_BROWSER_EXECUTABLE_PATH", &chrome);
    }
    (env, home)
}

async fn wait_for_oopif_frame(state: &mut DaemonState, url_substr: &str) -> (String, String) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let _ = state.drain_cdp_events_background().await;
        if let Some(browser) = state.browser.as_ref() {
            if let Ok(active_sid) = browser.active_session_id().map(ToString::to_string) {
                for (fid, sid) in &state.iframe_sessions {
                    if let Ok(Some(host)) = crate::native::a11y::frame_host_info(
                        &browser.client,
                        &active_sid,
                        &state.iframe_sessions,
                        fid,
                    )
                    .await
                    {
                        if host.url.contains(url_substr) {
                            return (fid.clone(), sid.clone());
                        }
                    }
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for OOPIF matching '{url_substr}'");
}

/// A tall page that animates its own scrolls, with `#deep` far below the fold.
const TALL_SMOOTH_SCROLL_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html{scroll-behavior:smooth}body{margin:0;height:6000px}",
    "#deep{position:absolute;top:2800px;left:8px;width:120px;height:40px}",
    "</style></head><body><button id='deep'>Deep</button></body></html>"
);

/// Returns the page to the top without animating, and reports the offset it landed on.
const RESET_SCROLL_SCRIPT: &str =
    "window.scrollTo({ top: 0, behavior: 'instant' }), Math.round(window.scrollY)";

const SLOTTED_SHADOW_SCROLLER_PAGE: &str = concat!(
    "<!doctype html><html><body style='margin:0'>",
    "<div id='underneath' style='position:fixed;top:340px;left:0;width:400px;height:140px;z-index:-1'>under</div>",
    "<div id='open-host'><button id='open-slot' onclick='window.__open=true'>Open</button></div>",
    "<div id='closed-host'><button id='closed-slot' onclick='window.__closed=true'>Closed</button></div>",
    "<script>",
    "const os = document.getElementById('open-host').attachShadow({ mode: 'open' });",
    "os.innerHTML = \"<div style='width:240px;height:100px;overflow:auto;scroll-behavior:smooth'><div style='height:360px'></div><slot></slot></div>\";",
    "const cs = document.getElementById('closed-host').attachShadow({ mode: 'closed' });",
    "cs.innerHTML = \"<div style='width:240px;height:100px;overflow:auto;scroll-behavior:smooth'><div style='height:360px'></div><slot></slot></div>\";",
    "</script></body></html>"
);

/// A page whose click starts a smooth scroll and then opens `confirm()`, so the
/// click returns while the page is still animating and a dialog waits.
const SMOOTH_SCROLL_CONFIRM_CLICK_PAGE: &str = concat!(
    "<!doctype html><html><head><style>",
    "html{scroll-behavior:smooth}body{margin:0;height:6000px}",
    "</style></head><body>",
    "<button id='go' onclick=\"window.scrollBy(0, 1500); confirm('Proceed?')\">Go</button>",
    "</body></html>"
);

/// Fails when a response carries a warning, printing it for diagnosis.
fn assert_no_warning(resp: &Value) {
    assert!(resp["warning"].is_null(), "unexpected warning: {resp}");
}

/// Aborts a test server when the test ends, including when it panics.
struct LazyServer(tokio::task::JoinHandle<()>);

impl Drop for LazyServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Reads one HTTP request head, stopping at the blank line, a 5s stall, or the
/// 8 KiB bound instead of assuming a single read holds the whole request.
async fn read_request_head(stream: &mut tokio::net::TcpStream) -> String {
    const MAX_HEAD: usize = 8 * 1024;
    const STALL: std::time::Duration = std::time::Duration::from_secs(5);
    let mut head = Vec::new();
    let mut buf = [0u8; 512];
    while head.len() < MAX_HEAD && !head.ends_with(b"\r\n\r\n") {
        match tokio::time::timeout(STALL, stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => head.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}
