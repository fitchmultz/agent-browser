use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

use crate::native::actions::{execute_command, DaemonState};

use super::super::assert_success;
use super::{http_response, read_http_request};

mod address_policy;
mod guards;
mod lifecycle;

struct PublicAddressForTest;

impl PublicAddressForTest {
    fn set(ip: std::net::IpAddr) -> Self {
        *crate::poppy::TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ip);
        Self
    }

    fn rebound(ip: std::net::IpAddr) -> Self {
        crate::poppy::TEST_REBOUND.store(true, Ordering::SeqCst);
        Self::set(ip)
    }

    /// Marks `ip` as the address a public name rebounded to, so it only passes
    /// the checks that see a URL and fails once the address is resolved.
    fn rebound_only(ip: std::net::IpAddr) -> Self {
        *crate::poppy::TEST_REBOUND_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ip);
        Self
    }
}

impl Drop for PublicAddressForTest {
    fn drop(&mut self) {
        *crate::poppy::TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *crate::poppy::TEST_REBOUND_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        crate::poppy::TEST_REBOUND.store(false, Ordering::SeqCst);
    }
}

struct ForbiddenTarget {
    origin: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

async fn poppy_forbidden_target() -> ForbiddenTarget {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let (connected, requested) = (connections.clone(), requests.clone());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            connected.fetch_add(1, Ordering::SeqCst);
            let connected_requests = requested.clone();
            tokio::spawn(async move {
                if read_http_request(&mut stream).await.is_empty() {
                    return;
                }
                connected_requests.fetch_add(1, Ordering::SeqCst);
                let response = http_response(
                    "200 OK",
                    "Content-Type: text/html\r\n",
                    "<p>internal service</p>",
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    ForbiddenTarget {
        origin,
        connections,
        requests,
        server,
    }
}

enum PoppyJoinPage {
    Redirect(String),
    Html(String),
    HtmlWithSpeculationRules { html: String, rules_json: String },
}

const POPPY_FORM: &str =
    r#"<form method="post" action="/join"><input name="code" value="bc_e2e_code"></form>"#;

async fn poppy_site(
    bind: &str,
    join_page: PoppyJoinPage,
    submit_location: String,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let origin = format!("http://{host}");
    let discovery = json!({
        "protocol_version": "1.0",
        "organization": { "domain": host },
        "web": { "browser_session_endpoint": format!("{origin}/join") },
    })
    .to_string();
    let join_page = Arc::new(join_page);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let request = read_http_request(&mut stream).await;
            let response = if request.starts_with("GET /.well-known/poppy.json ") {
                http_response("200 OK", "Content-Type: application/json\r\n", &discovery)
            } else if request.starts_with("GET /join ") {
                match join_page.as_ref() {
                    PoppyJoinPage::Redirect(location) => {
                        http_response("302 Found", &format!("Location: {location}\r\n"), "")
                    }
                    PoppyJoinPage::Html(html) => {
                        http_response("200 OK", "Content-Type: text/html\r\n", html)
                    }
                    PoppyJoinPage::HtmlWithSpeculationRules { html, .. } => http_response(
                        "200 OK",
                        "Content-Type: text/html\r\nSpeculation-Rules: \"/rules.json\"\r\n",
                        html,
                    ),
                }
            } else if request.starts_with("GET /rules.json ") {
                if let PoppyJoinPage::HtmlWithSpeculationRules { rules_json, .. } =
                    join_page.as_ref()
                {
                    http_response(
                        "200 OK",
                        "Content-Type: application/speculationrules+json\r\n",
                        rules_json,
                    )
                } else {
                    http_response("404 Not Found", "Content-Type: text/plain\r\n", "missing")
                }
            } else if request.starts_with("POST /join ") {
                http_response("302 Found", &format!("Location: {submit_location}\r\n"), "")
            } else {
                http_response("200 OK", "Content-Type: text/html\r\n", "<p>joined</p>")
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (origin, server)
}

async fn run_poppy_join(origin: &str) -> Value {
    run_poppy_join_with(origin, "echo '{\"signed_in\":true}'").await
}

async fn run_poppy_join_with(origin: &str, authorizer: &str) -> Value {
    run_poppy_join_with_options(origin, authorizer, None).await
}

async fn run_poppy_join_with_options(
    origin: &str,
    authorizer: &str,
    allowed_domains: Option<&[&str]>,
) -> Value {
    let mut state = DaemonState::new();
    let mut launch = json!({
        "id": "1", "action": "launch", "headless": true,
        "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
    });
    if let Some(domains) = allowed_domains {
        launch["allowedDomains"] = json!(domains);
    }
    let resp = execute_command(&launch, &mut state).await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "poppy_join",
            "url": origin,
            "authorizer": authorizer,
        }),
        &mut state,
    )
    .await;
    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    resp
}

/// A join site that also records every request line and serves a landing page.
struct RecordingSite {
    origin: String,
    requests: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl RecordingSite {
    fn hits(&self, needle: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(needle))
            .count()
    }

    fn query(&self, path: &str, key: &str) -> Option<String> {
        self.requests.lock().unwrap().iter().find_map(|line| {
            let target = line.split_whitespace().nth(1)?;
            let url = url::Url::parse(&format!("http://recording.invalid{target}")).ok()?;
            if url.path() != path {
                return None;
            }
            url.query_pairs()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.to_string())
        })
    }

    fn report(&self, tag: &str) -> Option<Value> {
        self.requests.lock().unwrap().iter().find_map(|line| {
            let target = line.split_whitespace().nth(1)?;
            let url = url::Url::parse(&format!("http://recording.invalid{target}")).ok()?;
            if url.path() != "/report" {
                return None;
            }
            let mut report_tag = None;
            let mut data = None;
            for (name, value) in url.query_pairs() {
                match name.as_ref() {
                    "tag" => report_tag = Some(value.to_string()),
                    "data" => data = Some(value.to_string()),
                    _ => {}
                }
            }
            if report_tag.as_deref() != Some(tag) {
                return None;
            }
            serde_json::from_str(&data?).ok()
        })
    }
}

async fn wait_for_report(site: &RecordingSite, tag: &str) -> Value {
    for _ in 0..200 {
        if let Some(report) = site.report(tag) {
            return report;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!(
        "no {tag} report reached the recording site: {:?}",
        site.requests.lock().unwrap()
    );
}

async fn wait_for_query(site: &RecordingSite, path: &str, key: &str) -> String {
    for _ in 0..200 {
        if let Some(value) = site.query(path, key) {
            return value;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!(
        "no {key} on {path} reached the recording site: {:?}",
        site.requests.lock().unwrap()
    );
}

async fn wait_for_handshake(handshakes: &Arc<AtomicUsize>) {
    for _ in 0..200 {
        if handshakes.load(Ordering::SeqCst) >= 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no WebSocket handshake reached the landing page's server");
}

async fn poppy_site_recording(
    bind: &str,
    join_page: PoppyJoinPage,
    landing_page: String,
    submit_location: String,
) -> RecordingSite {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let origin = format!("http://{host}");
    let discovery = json!({
        "protocol_version": "1.0",
        "organization": { "domain": host },
        "web": { "browser_session_endpoint": format!("{origin}/join") },
    })
    .to_string();
    let join_page = Arc::new(join_page);
    let landing_page = Arc::new(landing_page);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let request = read_http_request(&mut stream).await;
            let line = request.lines().next().unwrap_or_default().to_string();
            recorded.lock().unwrap().push(line);
            let response = if request.starts_with("GET /.well-known/poppy.json ") {
                http_response("200 OK", "Content-Type: application/json\r\n", &discovery)
            } else if request.starts_with("GET /join ") {
                match join_page.as_ref() {
                    PoppyJoinPage::Redirect(location) => {
                        http_response("302 Found", &format!("Location: {location}\r\n"), "")
                    }
                    PoppyJoinPage::Html(html) => {
                        http_response("200 OK", "Content-Type: text/html\r\n", html)
                    }
                    PoppyJoinPage::HtmlWithSpeculationRules { html, .. } => http_response(
                        "200 OK",
                        "Content-Type: text/html\r\nSpeculation-Rules: \"/rules.json\"\r\n",
                        html,
                    ),
                }
            } else if request.starts_with(&format!("GET {submit_location} ")) {
                http_response("200 OK", "Content-Type: text/html\r\n", &landing_page)
            } else if request.starts_with("POST /join ") {
                http_response("302 Found", &format!("Location: {submit_location}\r\n"), "")
            } else {
                http_response("200 OK", "Content-Type: text/html\r\n", "<p>recorded</p>")
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    RecordingSite {
        origin,
        requests,
        server,
    }
}

/// A page probe that records how `fetch` fails, both as a rejected native
/// promise and as a rejected guarded one.
fn fetch_probe_script(mode: &str) -> String {
    let keepalive = if mode == "guarded" {
        "probe('keepalive', () => fetch('/ka', { keepalive: true })),"
    } else {
        ""
    };
    format!(
        r#"<script>(async () => {{
    const out = {{}};
    const name = (e) => (e && e.name) || 'Error';
    const probe = (label, call) => {{
        let promise;
        try {{
            promise = call();
        }} catch (e) {{
            out[label] = 'sync:' + name(e);
            return Promise.resolve();
        }}
        if (!promise || typeof promise.then !== 'function') {{
            out[label] = 'not-a-promise';
            return Promise.resolve();
        }}
        return promise.then(
            () => {{ out[label] = 'resolved'; }},
            (e) => {{ out[label] = 'rejected:' + name(e); }}
        );
    }};
    const usedReq = new Request('/x', {{ method: 'POST', body: 'a' }});
    await usedReq.text();
    const probes = [
        probe('badUrl', () => fetch('http://[bad')),
        probe('getBody', () => fetch('/x', {{ method: 'GET', body: 'a' }})),
        probe('usedRequest', () => fetch(usedReq)),
        probe('throwingInit', () => fetch('/x', {{ get keepalive() {{ throw new RangeError('b'); }} }})),
        probe('symbol', () => fetch(Symbol())),
        probe('nullInit', () => fetch('/x', null)),
        probe('toctou', () => {{
            let reads = 0;
            return fetch('/toc', {{ get keepalive() {{ return ++reads > 1; }} }});
        }}),
        {keepalive}
        probe('ok', () => fetch('/x')),
    ];
    window.__probeDone = Promise.all(probes)
        .then(() => fetch('/report?tag={mode}&data=' + encodeURIComponent(JSON.stringify(out))))
        .then(() => true, () => false);
}})();</script>"#
    )
}
