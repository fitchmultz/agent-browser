use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::DaemonState;

use super::super::exec;

mod capture;
mod http;
mod passive;
mod replay;
mod secrets;
mod settle;

const FLOW_FIXTURE_PAGE: &str = r#"<!doctype html><html><body>
<input id="email" type="text" placeholder="Email">
<input id="code" autocomplete="one-time-code">
<input id="pw" type="password">
<button id="login" onclick="login()">Login</button>
<button id="session" onclick="session()">Session</button>
<button id="items" onclick="items()">Items</button>
<button id="gql" onclick="gql()">Gql</button>
<button id="add" onclick="add()">Add</button>
<button id="flaky" onclick="fetch('/api/flaky?_=' + Date.now())">Flaky</button>
<button id="cartadd" onclick="fetch('/cart/remove?id=7')">CartAdd</button>
<button id="slow" onclick="fetch('/api/slow?q=stove')">Slow</button>
<button id="stream" onclick="fetch('/api/stream')">Stream</button>
<button id="moved" onclick="fetch('/api/moved')">Moved</button>
<button id="hang" onclick="fetch('/api/hang?q=1')">Hang</button>
<button id="hold" onclick="fetch('/api/hold')">Hold</button>
<button id="both" onclick="login(); fetch('/api/hang?q=1')">Both</button>
<button id="hangs" onclick="fetch('/api/hangs/' + document.getElementById('pw').value)">Hangs</button>
<script>
let csrf = ''; let user = '';
async function login() { await fetch('/login', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ email: document.getElementById('email').value, pw: document.getElementById('pw').value }) }); }
async function session() { const r = await fetch('/api/session'); const j = await r.json(); csrf = j.csrf; user = j.user; }
async function items() { await fetch('/api/items?u=' + encodeURIComponent(user)); }
async function gql() { await fetch('/graphql', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ query: 'query Items { items { id name } }' }) }); }
async function add() { await fetch('/api/cart', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ id: 7, csrf }) }); }
</script></body></html>"#;

struct FlowFixture {
    site: String,
    other: String,
    log: Arc<Mutex<Vec<String>>>,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl FlowFixture {
    fn hits(&self, needle: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }
}

/// Clicks that make the fixture page send a request, by the log line it leaves.
const FLOW_FIXTURE_FIRES: &[(&str, &str)] = &[
    ("#login", "POST /login"),
    ("#session", "GET /api/session"),
    ("#items", "GET /api/items"),
    ("#gql", "POST /graphql"),
    ("#add", "POST /api/cart"),
    ("#cartadd", "GET /cart/remove"),
    ("#flaky", "GET /api/flaky"),
];

impl FlowFixture {
    /// Wait until `done` holds, for as long as a replay waits for a response.
    async fn wait_until(&self, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Run a command; for a click that fires a request, wait until the server
    /// has it and the browser has read the whole response.
    async fn run_settled(&self, state: &mut DaemonState, cmd: &Value) -> Value {
        let needle = (cmd["action"] == "click")
            .then(|| cmd["selector"].as_str())
            .flatten()
            .and_then(|sel| FLOW_FIXTURE_FIRES.iter().find(|(s, _)| *s == sel))
            .map(|(_, needle)| *needle);
        let before = needle.map(|n| self.hits(n)).unwrap_or(0);
        let resp = exec(cmd, state).await;
        if let Some(needle) = needle {
            self.wait_until(|| self.hits(needle) > before).await;
        }
        settle_responses(state).await;
        resp
    }
}

/// Wait until every request the browser has seen has finished loading.
async fn settle_responses(state: &mut DaemonState) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let _ = state.drain_cdp_events_background().await;
        let finished = state
            .har_entries
            .iter()
            .all(|e| e.loading_finished_timestamp.is_some());
        if finished || std::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

impl Drop for FlowFixture {
    fn drop(&mut self) {
        for s in &self.servers {
            s.abort();
        }
    }
}

async fn flow_fixture() -> FlowFixture {
    let site_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site_port = site_listener.local_addr().unwrap().port();
    let other_port = other_listener.local_addr().unwrap().port();
    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, String, String, String) {
        let mut data = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&data).to_string();
            if let Some(head_end) = text.find("\r\n\r\n") {
                let length = text[..head_end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if data.len() >= head_end + 4 + length {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&data).to_string();
        let head_end = text.find("\r\n\r\n").unwrap_or(text.len());
        let mut lines = text[..head_end].lines();
        let first = lines.next().unwrap_or("").to_string();
        let mut parts = first.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let cookie = lines
            .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
            .unwrap_or("")
            .to_string();
        let body = text.get(head_end + 4..).unwrap_or("").to_string();
        (method, path, cookie, body)
    }

    async fn reply(
        stream: &mut tokio::net::TcpStream,
        status: &str,
        ctype: &str,
        extra: &str,
        body: &str,
    ) {
        let response = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\n{}Connection: close\r\n\r\n{}",
            status, ctype, body.len(), extra, body
        );
        let _ = stream.write_all(response.as_bytes()).await;
    }

    let site_log = log.clone();
    let site = tokio::spawn(async move {
        loop {
            let (mut stream, _) = site_listener.accept().await.unwrap();
            let (method, path, cookie, body) = read_request(&mut stream).await;
            site_log
                .lock()
                .unwrap()
                .push(format!("site {} {} {}", method, path, body));
            let signed_in = cookie.contains("sid=abc");
            let route = path.split('?').next().unwrap_or("").to_string();
            match (method.as_str(), route.as_str()) {
                ("GET", "/") => {
                    reply(&mut stream, "200 OK", "text/html", "", FLOW_FIXTURE_PAGE).await
                }
                ("POST", "/login") => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "Set-Cookie: sid=abc; Path=/\r\n",
                        r#"{"ok":true}"#,
                    )
                    .await
                }
                ("GET", "/api/flaky") if path.contains("_=") => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"ok":true}"#,
                    )
                    .await
                }
                ("GET", "/api/flaky") => {
                    reply(
                        &mut stream,
                        "401 Unauthorized",
                        "application/json",
                        "",
                        "{}",
                    )
                    .await
                }
                ("GET", "/api/session") if signed_in => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"csrf":"tok-8d41","user":"ana"}"#,
                    )
                    .await
                }
                ("GET", "/api/items") if signed_in => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"items":[{"id":1,"name":"kettle"},{"id":2,"name":"toaster"}]}"#,
                    )
                    .await
                }
                ("GET", "/api/moved") => {
                    reply(
                        &mut stream,
                        "302 Found",
                        "text/plain",
                        "Location: /api/target\r\n",
                        "",
                    )
                    .await
                }
                ("GET", "/api/target") => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"items":[{"id":1,"name":"stove"}]}"#,
                    )
                    .await
                }
                ("GET", "/api/old") => {
                    reply(
                        &mut stream,
                        "302 Found",
                        "text/plain",
                        "Location: /\r\n",
                        "",
                    )
                    .await
                }
                ("GET", r) if r.starts_with("/api/hangs/") => {
                    tokio::spawn(async move {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\n\r\n[")
                            .await;
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    });
                }
                ("GET", "/api/hold") => {
                    // A long poll: the server holds the request and writes nothing.
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                        drop(stream);
                    });
                }
                ("GET", "/api/hang") => {
                    // First-party JSON headers, then a body that never ends.
                    tokio::spawn(async move {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\n\r\n[")
                            .await;
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    });
                }
                ("GET", "/api/stream") => {
                    // Headers go out and the body never ends.
                    tokio::spawn(async move {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nAccess-Control-Allow-Origin: *\r\n\r\ndata: hi\n\n")
                            .await;
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    });
                }
                ("GET", "/api/slow") => {
                    // The request is in flight when the click returns.
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"items":[{"id":1,"name":"stove"}]}"#,
                    )
                    .await
                }
                ("POST", "/graphql") => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"data":{"items":[{"id":1,"name":"kettle"}]}}"#,
                    )
                    .await
                }
                ("POST", "/api/cart") if body.contains("tok-8d41") => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"cart":[7]}"#,
                    )
                    .await
                }
                ("POST", "/api/cart") => {
                    reply(&mut stream, "403 Forbidden", "application/json", "", "{}").await
                }
                ("GET", p) if p.starts_with("/cart/remove") => {
                    reply(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"added":true}"#,
                    )
                    .await
                }
                ("GET", "/go") => {
                    reply(
                        &mut stream,
                        "302 Found",
                        "text/plain",
                        &format!("Location: http://localhost:{}/data\r\n", other_port),
                        "",
                    )
                    .await
                }
                (_, _) if !signed_in && path.starts_with("/api/") => {
                    reply(
                        &mut stream,
                        "401 Unauthorized",
                        "application/json",
                        "",
                        "{}",
                    )
                    .await
                }
                _ => reply(&mut stream, "404 Not Found", "application/json", "", "{}").await,
            }
        }
    });
    let other_log = log.clone();
    let other = tokio::spawn(async move {
        loop {
            let (mut stream, _) = other_listener.accept().await.unwrap();
            let (method, path, _, _) = read_request(&mut stream).await;
            other_log
                .lock()
                .unwrap()
                .push(format!("other {} {}", method, path));
            reply(
                &mut stream,
                "200 OK",
                "application/json",
                "",
                r#"{"other":true}"#,
            )
            .await;
        }
    });
    FlowFixture {
        site: format!("http://127.0.0.1:{}", site_port),
        other: format!("http://localhost:{}", other_port),
        log,
        servers: vec![site, other],
    }
}
