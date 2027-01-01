use super::super::*;
use crate::test_utils::EnvGuard;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves `Browser.getVersion` on one fixed `ws://` address for any number
/// of connections and counts the calls.
pub(super) async fn version_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = calls.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let calls = served.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let request: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if request["method"] == "Browser.getVersion" {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let reply = serde_json::json!({
                        "id": request["id"],
                        "result": { "product": "Chrome/1.0.0.0" },
                    });
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, calls)
}

/// Serves one mock CDP connection, replies to every request from `handler`,
/// and records each request. `Err(message)` becomes a CDP protocol error.
pub(crate) async fn mock_cdp(
    handler: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static,
) -> (CdpClient, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    let (url, calls) = mock_cdp_endpoint(handler).await;
    (CdpClient::connect(&url).await.unwrap(), calls)
}

pub(super) async fn mock_cdp_endpoint(
    handler: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static,
) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = calls.clone();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            recorded.lock().unwrap().push(request.clone());
            let mut response = json!({ "id": request["id"] });
            match handler(&request) {
                Ok(result) => response["result"] = result,
                Err(message) => {
                    response["error"] = json!({ "code": -32000, "message": message });
                }
            }
            if ws.send(Message::Text(response.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, calls)
}

/// Every command a mock browser received, as
/// `(method, sessionId, params.targetId)`.
pub(super) type Recorder = std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

pub(super) fn tab_page(tab_id: u32, target_id: &str) -> crate::native::browser::PageInfo {
    crate::native::browser::PageInfo {
        tab_id,
        label: None,
        target_id: target_id.to_string(),
        session_id: format!("S-{target_id}"),
        url: format!("https://{}.test/", target_id.to_ascii_lowercase()),
        title: target_id.to_string(),
        target_type: "page".to_string(),
    }
}

pub(super) async fn mock_cdp_browser(page: crate::native::browser::PageInfo) -> BrowserManager {
    let (client, _) = mock_cdp(|_| Ok(json!({}))).await;
    let mut browser = BrowserManager::for_test(client, "ws://test".into());
    browser.add_page(page);
    browser
}

pub(super) struct NetworkEvents {
    tx: broadcast::Sender<CdpEvent>,
    session_id: String,
}

impl NetworkEvents {
    pub(super) fn subscribe(state: &mut DaemonState) -> Self {
        let browser = state.browser.as_ref().unwrap();
        let session_id = browser.active_session_id().unwrap().to_string();
        // Room for two complete three-event lifecycles in one drain.
        let (tx, rx) = broadcast::channel(8);
        state.event_rx = Some(rx);
        Self { tx, session_id }
    }

    pub(super) fn extra_info(&self, id: &str, headers: Value) {
        let params = json!({ "requestId": id, "statusCode": 200, "headers": headers });
        self.send("responseReceivedExtraInfo", params);
    }

    pub(super) fn completed(
        &self,
        id: &str,
        method: &str,
        url: &str,
        kind: &str,
        mime: &str,
        has_extra_info: bool,
    ) {
        let wall_time = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs_f64();
        let request = json!({
            "requestId": id, "type": kind, "wallTime": wall_time,
            "request": { "url": url, "method": method, "headers": {} },
        });
        let response = json!({
            "requestId": id, "type": kind, "hasExtraInfo": has_extra_info,
            "response": { "url": url, "status": 200, "mimeType": mime, "headers": {} },
        });
        self.send("requestWillBeSent", request);
        self.send("responseReceived", response);
        self.send(
            "loadingFinished",
            json!({ "requestId": id, "timestamp": 1.0 }),
        );
    }

    fn send(&self, method: &str, params: Value) {
        let event = CdpEvent {
            method: format!("Network.{method}"),
            params,
            session_id: Some(self.session_id.clone()),
        };
        self.tx.send(event).unwrap();
    }
}

pub(super) async fn start_webdriver_response_server(
    responses: Vec<(&'static str, Value)>,
) -> (u16, tokio::task::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let mut handled = 0;
        for (expected_path, body) in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]);
            let (method, path) = expected_path
                .split_once(' ')
                .unwrap_or(("GET", expected_path));
            assert!(request.starts_with(&format!("{} {} ", method, path)));
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            handled += 1;
        }
        handled
    });
    (port, handle)
}

pub(super) fn setup_test_target(target_id: &str, target_type: &str) -> TargetInfo {
    TargetInfo {
        target_id: target_id.to_string(),
        target_type: target_type.to_string(),
        title: String::new(),
        url: "https://example.com/".to_string(),
        attached: Some(true),
        browser_context_id: None,
        opener_id: None,
    }
}

/// Answers every command and records `(method, sessionId)`. Attach answers
/// with `attach_session`, so a duplicate attach shows up in the recording.
pub(super) async fn recording_cdp_server(
    attach_session: &'static str,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>,
    tokio::task::JoinHandle<()>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&methods);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let method = command["method"].as_str().unwrap_or_default().to_string();
            recorded.lock().unwrap().push((
                method.clone(),
                command["sessionId"].as_str().map(str::to_string),
            ));
            let result = match method.as_str() {
                "Target.attachToTarget" => json!({ "sessionId": attach_session }),
                "Runtime.evaluate" => json!({
                    "result": { "type": "string", "value": "https://pinned.test/" }
                }),
                _ => json!({}),
            };
            let reply = json!({ "id": command["id"], "result": result });
            ws.send(Message::Text(reply.to_string())).await.unwrap();
        }
    });
    (url, methods, server)
}

/// Fake CDP endpoint that answers every command and records
/// `(method, sessionId, params)`.
pub(super) async fn spawn_recording_cdp_server(
    reject: &'static [&'static str],
) -> (String, Arc<std::sync::Mutex<Vec<(String, Value)>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    let seen_by_server = seen.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            seen_by_server.lock().unwrap().push((
                format!(
                    "{}@{}",
                    command["method"].as_str().unwrap_or_default(),
                    command["sessionId"].as_str().unwrap_or_default()
                ),
                command["params"].clone(),
            ));
            let method = command["method"].as_str().unwrap_or_default();
            if method == "Test.emit" {
                let event = command["params"]["event"].to_string();
                if ws.send(Message::Text(event)).await.is_err() {
                    return;
                }
            }
            let result = match method {
                "Target.createBrowserContext" => json!({ "browserContextId": "C-W" }),
                "Target.createTarget" => json!({ "targetId": "T-W" }),
                "Target.attachToTarget" => json!({ "sessionId": "S-W" }),
                "Page.addScriptToEvaluateOnNewDocument" => json!({ "identifier": "script-1" }),
                _ => json!({}),
            };
            let reply = if reject.contains(&method) {
                json!({ "id": command["id"], "error": { "code": -32000, "message": "rejected" } })
            } else {
                json!({ "id": command["id"], "result": result })
            };
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, seen)
}

pub(super) fn pending_browser_use_session() -> ActiveProviderSession {
    ActiveProviderSession {
        session: providers::ProviderSession {
            provider: "browser-use".to_string(),
            session_id: "0e6ae5d0-93cf-4b9c-8c62-2c9c07b6c0f7".to_string(),
        },
        plugins: Vec::new(),
        trust: crate::tls::TrustOptions::default(),
    }
}

pub(super) async fn bare_cdp_server() -> (String, tokio::task::JoinHandle<()>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let result = match request["method"].as_str().unwrap_or("") {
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
                let reply = json!({ "id": request["id"], "result": result });
                if ws.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        }
    });
    (url, server)
}

/// A daemon state built from defaults, holding the env lock with every
/// AGENT_BROWSER_* variable cleared so no other test's settings leak in.
pub(super) fn isolated_state() -> (IsolatedEnv, DaemonState) {
    let guard = EnvGuard::clear_prefix("AGENT_BROWSER_", &["AGENT_BROWSER_SOCKET_DIR"]);
    // Session files go to a scratch directory, never the user's.
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    let state = DaemonState::new();
    (
        IsolatedEnv {
            _guard: guard,
            _dir: dir,
        },
        state,
    )
}

pub(super) struct IsolatedEnv {
    // Restores the environment after the directory is gone.
    pub(super) _guard: EnvGuard<'static>,
    pub(super) _dir: tempfile::TempDir,
}

pub(super) fn patch_with(entries: Vec<(Key, Requested)>) -> Patch {
    Patch::from_entries(entries)
}

pub(super) fn set_to(key: Key, value: Value) -> (Key, Requested) {
    (key, Requested::Set(value))
}

pub(super) async fn attached_firefox_state() -> (
    IsolatedEnv,
    DaemonState,
    crate::native::bidi::session::tests::Calls,
) {
    use crate::native::bidi::session::tests::fake_session;

    let (env, mut state) = isolated_state();
    state.settings = Running::defaults();
    state.settings.set(Key::Cdp, json!("9333"));
    state.settings.set(Key::Engine, json!("firefox"));
    let (ff, _tx, calls) = fake_session().await;
    state.bidi = Some(ff);
    (env, state, calls)
}

pub(super) fn provider_plugins() -> Value {
    json!([
        {
            "name": "browserbox",
            "command": "agent-browser-plugin-browserbox",
            "capabilities": ["browser.provider"]
        },
        {
            "name": "stealth",
            "command": "agent-browser-plugin-stealth",
            "capabilities": ["launch.mutate"]
        }
    ])
}
