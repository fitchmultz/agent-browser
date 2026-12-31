use serde_json::{json, Value};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Duration, Instant};

use crate::native::actions::DaemonState;
use crate::test_utils::EnvGuard;

use super::super::super::{assert_success, exec};
use super::super::{http_response, read_http_request, LazyServer};

async fn start_http_fixture<T, F>(
    state: T,
    serve: impl Fn(TcpStream, T) -> F + Send + 'static,
) -> (SocketAddr, LazyServer)
where
    T: Clone + Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = LazyServer(tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    connections.spawn(serve(stream, state.clone()));
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    }));
    (addr, server)
}

fn request_parts(request: &str) -> Option<(&str, &str, &str)> {
    let (head, _) = request.split_once("\r\n\r\n")?;
    let (first, headers) = head.split_once("\r\n").unwrap_or((head, ""));
    let mut parts = first.split_whitespace();
    Some((parts.next()?, parts.next()?, headers))
}

fn has_cookie(headers: &str, cookie: &str) -> bool {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(name, value)| {
            name.eq_ignore_ascii_case("cookie") && value.split(';').any(|v| v.trim() == cookie)
        })
}

async fn reply(stream: &mut TcpStream, status: &str, ctype: &str, extra: &str, body: &str) {
    let headers = format!("Content-Type: {ctype}\r\nAccess-Control-Allow-Origin: *\r\n{extra}");
    let _ = stream
        .write_all(http_response(status, &headers, body).as_bytes())
        .await;
}

const BEACON_FIXTURE_PAGE: &str = r#"<!doctype html><html><body>
<input id="q" name="q">
<button id="rows">Rows</button>
<input id="name" name="name">
<input id="email" name="email">
<button id="items">Items</button>
<button id="add">Add</button>
<button id="order">Order</button>
<script>
fetch('/__event', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ app: 'shop', type: 'visit' }), keepalive: true }).catch(function () {});
let items = [];
document.getElementById('rows').addEventListener('click', async function () {
  const r = await fetch('/api/rows?q=' + encodeURIComponent(document.getElementById('q').value));
  const j = await r.json();
  document.title = 'rows ' + j.rows.length;
});
document.getElementById('items').addEventListener('click', async function () {
  const r = await fetch('/api/items');
  items = (await r.json()).items;
  document.title = 'items ' + items.length;
});
document.getElementById('add').addEventListener('click', async function () {
  const r = await fetch('/api/cart/add', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ sku: items[0].sku }) });
  const j = await r.json();
  document.title = 'cart ' + j.cart.length;
});
document.getElementById('order').addEventListener('click', async function () {
  const r = await fetch('/api/order', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ name: document.getElementById('name').value, email: document.getElementById('email').value }) });
  const j = await r.json();
  document.title = 'order ' + j.orderId;
});
</script></body></html>"#;

#[derive(Default)]
struct BeaconFixture {
    log: Mutex<Vec<String>>,
    event_hits: AtomicUsize,
    cart_hits: AtomicUsize,
    order_hits: AtomicUsize,
}

impl BeaconFixture {
    fn hits(&self, request: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.as_str() == request)
            .count()
    }
}

async fn serve_beacon_fixture(mut stream: TcpStream, fixture: Arc<BeaconFixture>) {
    loop {
        let request = read_http_request(&mut stream).await;
        let Some((method, path, headers)) = request_parts(&request) else {
            return;
        };
        fixture.log.lock().unwrap().push(format!("{method} {path}"));
        let route = path.split('?').next().unwrap_or("");
        let (status, ctype, extra, body) = match (method, route) {
            ("GET", "/") => ("200 OK", "text/html", "", BEACON_FIXTURE_PAGE),
            ("POST", "/__event") => {
                fixture.event_hits.fetch_add(1, Ordering::SeqCst);
                // Match the Node fixture's chunked keep-alive response. Route
                // the next request normally if Chrome reuses this connection.
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{\"ok\":true}\r\n0\r\n\r\n";
                if stream.write_all(resp.as_bytes()).await.is_err() || stream.flush().await.is_err()
                {
                    return;
                }
                continue;
            }
            ("GET", "/api/rows") => (
                "200 OK",
                "application/json",
                "",
                r#"{"rows":[{"id":1,"name":"Kettle"},{"id":2,"name":"Toaster"}]}"#,
            ),
            ("GET", "/api/items") => (
                "200 OK",
                "application/json",
                "",
                r#"{"items":[{"sku":"kettle-7","name":"Kettle","price":3949}]}"#,
            ),
            ("POST", "/api/cart/add") => {
                fixture.cart_hits.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    "application/json",
                    "Set-Cookie: sid=abc123; Path=/\r\n",
                    r#"{"cart":[{"sku":"kettle-7","qty":1,"price":3949}],"total":3949,"freeShipping":false}"#,
                )
            }
            ("POST", "/api/order") if has_cookie(headers, "sid=abc123") => {
                fixture.order_hits.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    "application/json",
                    "",
                    r#"{"orderId":1001,"total":3949}"#,
                )
            }
            _ => ("404 Not Found", "application/json", "", "{}"),
        };
        reply(&mut stream, status, ctype, extra, body).await;
        return;
    }
}

/// The page changes its title only after the click's fetch body is consumed.
/// Wait for that signal and the corresponding HAR entry; the beacon need not finish.
async fn settle(state: &mut DaemonState, expected: Option<(&str, &str)>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let browser = state.browser.as_ref().unwrap();
    let mut events = browser.client.subscribe();
    if let Some((_, title)) = expected {
        let script = format!(
            r#"new Promise(resolve => {{
                const check = () => {{
                    if (document.title === {}) {{ observer.disconnect(); resolve(true); }}
                }};
                const observer = new MutationObserver(check);
                observer.observe(document.head, {{ childList: true, characterData: true, subtree: true }});
                check();
            }})"#,
            json!(title)
        );
        timeout_at(deadline, browser.evaluate(&script, None))
            .await
            .unwrap_or_else(|_| panic!("page did not reach title {title:?}"))
            .unwrap();
    }
    loop {
        state.drain_cdp_events_background().await.unwrap();
        let pending: Vec<_> = state
            .har_entries
            .iter()
            .filter(|e| !e.url.ends_with("/__event") && e.loading_finished_timestamp.is_none())
            .map(|e| e.url.as_str())
            .collect();
        let ready = expected.is_none_or(|(path, _)| {
            let Some(entry) = state.har_entries.iter().find(|e| e.url.ends_with(path)) else {
                return false;
            };
            if entry.loading_finished_timestamp.is_none() {
                return false;
            }
            assert_eq!(entry.status, Some(200), "{}: {:?}", entry.url, entry.error);
            // Chrome reports Set-Cookie in a separate responseReceivedExtraInfo event.
            path != "/api/cart/add" || state.flow.set_cookie_requests.contains(&entry.request_id)
        });
        if pending.is_empty() && ready {
            return;
        }
        timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "waiting for {expected:?} and its response headers; still loading: {pending:?}"
                )
            })
            .unwrap();
    }
}

/// A page reports on load with a `keepalive` fetch the site answers with a
/// plain `200`, the way `fixtures/server.ts` does, but the browser never reads
/// the answer, so save finds the request still loading. It cannot have set
/// session state, so a read flow saved from that page still runs cold over
/// HTTP without a write allowance, and a two-step checkout keeps both of its
/// writes on HTTP.
#[tokio::test]
#[ignore]
async fn e2e_flow_keepalive_beacon_does_not_block_cold_http_run_and_checkout() {
    let fixture = Arc::new(BeaconFixture::default());
    let (addr, _server) = start_http_fixture(fixture.clone(), serve_beacon_fixture).await;
    let site = format!("http://{addr}");

    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
    ]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("b{}", n));
        cmd
    }

    assert_success(
        &exec(
            &run(
                &mut n,
                json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
            ),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &run(
                &mut n,
                json!({ "action": "navigate", "url": format!("{}/", site) }),
            ),
            &mut state,
        )
        .await,
    );
    let mut seq_of = std::collections::HashMap::new();
    for (action, selector, value, expected) in [
        ("fill", "#q", Some("Kettle"), None),
        (
            "click",
            "#rows",
            None,
            Some(("/api/rows?q=Kettle", "rows 2")),
        ),
        ("fill", "#name", Some("Ada"), None),
        ("fill", "#email", Some("ada@example.com"), None),
        ("click", "#items", None, Some(("/api/items", "items 1"))),
        ("click", "#add", None, Some(("/api/cart/add", "cart 1"))),
        ("click", "#order", None, Some(("/api/order", "order 1001"))),
    ] {
        let mut cmd = json!({ "action": action, "selector": selector });
        if let Some(v) = value {
            cmd["value"] = json!(v);
        }
        let resp = exec(&run(&mut n, cmd), &mut state).await;
        assert_success(&resp);
        settle(&mut state, expected).await;
        if let Some(seq) = resp["recorded"]["seq"].as_u64() {
            seq_of.insert(selector, seq);
        }
    }
    assert_eq!(
        fixture.cart_hits.load(Ordering::SeqCst),
        1,
        "one successful cart write during recording"
    );
    assert_eq!(
        fixture.order_hits.load(Ordering::SeqCst),
        1,
        "one cookie-authenticated order during recording"
    );

    // The read flow: saved from the page load, so the report is in range.
    state.drain_cdp_events_background().await.unwrap();
    let event_entry = state
        .har_entries
        .iter()
        .find(|e| e.url.ends_with("/__event"))
        .expect("page-load /__event beacon should be recorded in HAR");
    assert_eq!(
        event_entry.status,
        Some(200),
        "beacon answered 200 (got {:?})",
        event_entry.status
    );
    assert!(
        event_entry.loading_finished_timestamp.is_none(),
        "Chrome keeps a keepalive fetch without loadingFinished (got {:?})",
        event_entry.loading_finished_timestamp
    );
    assert!(
        !state
            .flow
            .set_cookie_requests
            .contains(&event_entry.request_id),
        "beacon response carries no Set-Cookie"
    );
    let saved = exec(
        &run(
            &mut n,
            json!({
                "action": "flow_save",
                "name": "rows",
                "from": 1,
                "to": seq_of["#rows"],
                "params": { "q": "Kettle" },
            }),
        ),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let rows_id = saved["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"].as_str().unwrap().contains("/api/rows"))
        .and_then(|r| r["id"].as_str())
        .unwrap()
        .to_string();
    assert_eq!(saved["data"]["output"], rows_id, "{saved}");
    assert!(
        saved["data"]["writes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["url"].as_str().unwrap().ends_with("/__event")),
        "the report is still listed as a write: {saved}"
    );
    assert!(
        saved["data"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == "still loading at save: POST /__event"),
        "the save found the report unfinished: {saved}"
    );
    let path = dir.path().join("127.0.0.1").join("rows.json");
    let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let rows_request = flow["steps"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["requests"].as_array().unwrap().iter())
        .find(|r| r["url"].as_str().unwrap().contains("/api/rows"))
        .unwrap();
    assert_eq!(
        rows_request["tier"],
        Value::Null,
        "the beacon pins nothing: {flow}"
    );
    // No saved request of the read flow starts on the replay tier: the site's
    // answer to the report was never read, so it changed nothing a run would
    // have to repeat.
    for req in flow["steps"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["requests"].as_array().unwrap().iter())
    {
        assert!(
            req.get("tier").is_none_or(Value::is_null),
            "{} must keep its own tier: {flow}",
            req["id"]
        );
    }

    // The checkout flow: two writes, and the order step holds the params the
    // agent passed, so it is what the run answers with.
    let bought = exec(
        &run(
            &mut n,
            json!({
                "action": "flow_save",
                "name": "buy",
                "from": seq_of["#items"],
                "to": seq_of["#order"],
                "params": { "name": "Ada", "email": "ada@example.com" },
            }),
        ),
        &mut state,
    )
    .await;
    assert_success(&bought);
    let order_id = bought["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"].as_str().unwrap().contains("/api/order"))
        .and_then(|r| r["id"].as_str())
        .unwrap()
        .to_string();
    let add_id = bought["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"].as_str().unwrap().contains("/api/cart/add"))
        .and_then(|r| r["id"].as_str())
        .unwrap()
        .to_string();
    assert_eq!(bought["data"]["output"], order_id, "{bought}");
    let bytes_of = |id: &str| {
        bought["data"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .and_then(|r| r["bytes"].as_u64())
            .unwrap()
    };
    assert!(
        bytes_of(&add_id) > bytes_of(&order_id),
        "the cart step answers with the most bytes: {bought}"
    );
    assert!(
        bought["data"]["detectedParams"]
            .to_string()
            .contains("kettle-7"),
        "the cart step repeats a value read from the items response: {bought}"
    );
    let buy_path = dir.path().join("127.0.0.1").join("buy.json");
    let buy_flow: Value =
        serde_json::from_str(&std::fs::read_to_string(&buy_path).unwrap()).unwrap();
    for req in buy_flow["steps"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["requests"].as_array().unwrap().iter())
    {
        assert!(
            req.get("tier").is_none_or(Value::is_null),
            "{} keeps its own tier: {buy_flow}",
            req["id"]
        );
    }

    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
    assert!(state.browser.is_none(), "the session closed its browser");
    // The cold runs are measured on their own: the recording above already
    // sent the page's report and the checkout requests.
    for counter in [&fixture.event_hits, &fixture.cart_hits, &fixture.order_hits] {
        counter.store(0, Ordering::SeqCst);
    }

    // Cold: the read flow needs no write allowance and no browser.
    let before = fixture.hits("GET /api/rows?q=Crimson");
    let rows = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "rows", "params": { "q": "Crimson" } }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(rows["data"]["ok"], true, "{rows}");
    let steps = rows["data"]["steps"].as_array().unwrap();
    assert!(
        steps.iter().all(|s| s["tier"] == "http"),
        "every request runs over HTTP: {rows}"
    );
    assert!(
        rows["data"]["data"]["rows"]
            .as_array()
            .is_some_and(|r| r.len() == 2),
        "{rows}"
    );
    assert_eq!(
        fixture.hits("GET /api/rows?q=Crimson"),
        before + 1,
        "{rows}"
    );
    assert_eq!(
        fixture.event_hits.load(Ordering::SeqCst),
        0,
        "the run replays nothing, so the page never reports again: {rows}"
    );
    assert!(
        state.browser.is_none(),
        "an HTTP run launches no browser: {rows}"
    );

    // Cold checkout: both writes, once each, and the order the site recorded.
    let buy = exec(
        &run(
            &mut n,
            json!({
                "action": "flow_run",
                "name": "buy",
                "params": { "name": "Ada", "email": "ada@example.com" },
                "allowWrite": "all",
            }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(buy["data"]["ok"], true, "{buy}");
    let steps = buy["data"]["steps"].as_array().unwrap();
    let ids: Vec<&str> = steps.iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(
        ids.contains(&add_id.as_str()) && ids.contains(&order_id.as_str()),
        "both steps of the checkout run: {buy}"
    );
    assert!(
        steps.iter().all(|s| s["tier"] == "http"),
        "both writes stay on HTTP: {buy}"
    );
    assert_eq!(buy["data"]["data"]["orderId"], 1001, "{buy}");
    assert_eq!(
        fixture.cart_hits.load(Ordering::SeqCst),
        1,
        "the cart write is sent once: {buy}"
    );
    assert_eq!(
        fixture.order_hits.load(Ordering::SeqCst),
        1,
        "the order is placed once: {buy}"
    );
    assert_eq!(
        fixture.event_hits.load(Ordering::SeqCst),
        0,
        "the run replays nothing, so the page never reports again: {buy}"
    );
    assert!(
        state.browser.is_none(),
        "an HTTP run launches no browser: {buy}"
    );
}

/// A visitor is signed in only by the login click, so a cold run sends the
/// saved request with no cookies: it must ask for a session instead of
/// blaming the login, and must not launch a browser that has none either.
#[tokio::test]
#[ignore]
async fn e2e_flow_cold_auth_returns_session_required_without_launching_browser() {
    const PAGE: &str = r#"<!doctype html><html><body>
<button id="login">Sign in</button>
<button id="me">Load me</button>
<script>
document.getElementById("login").addEventListener("click", () => { fetch("/login", { method: "POST" }); });
document.getElementById("me").addEventListener("click", () => { fetch("/api/me"); });
</script>
</body></html>"#;

    async fn serve(mut stream: TcpStream, hits: Arc<AtomicUsize>) {
        let request = read_http_request(&mut stream).await;
        let Some((method, path, headers)) = request_parts(&request) else {
            return;
        };
        let route = path.split('?').next().unwrap_or("");
        let (status, ctype, extra, body) = match (method, route) {
            ("GET", "/") => ("200 OK", "text/html", "", PAGE),
            ("POST", "/login") => (
                "200 OK",
                "application/json",
                "Set-Cookie: sid=ok; Path=/\r\n",
                r#"{"ok":true}"#,
            ),
            ("GET", "/api/me") => {
                hits.fetch_add(1, Ordering::SeqCst);
                if has_cookie(headers, "sid=ok") {
                    ("200 OK", "application/json", "", r#"{"user":"ana"}"#)
                } else {
                    ("401 Unauthorized", "application/json", "", "{}")
                }
            }
            _ => ("404 Not Found", "application/json", "", "{}"),
        };
        reply(&mut stream, status, ctype, extra, body).await;
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let (addr, _server) = start_http_fixture(hits.clone(), serve).await;
    let site = format!("http://{addr}");

    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("c{}", n));
        cmd
    }
    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{}/", site) }),
        json!({ "action": "click", "selector": "#login" }),
    ] {
        assert_success(&exec(&run(&mut n, cmd), &mut state).await);
    }
    let signed = exec(
        &run(&mut n, json!({ "action": "click", "selector": "#me" })),
        &mut state,
    )
    .await;
    assert_success(&signed);
    let seq = signed["recorded"]["seq"]
        .as_u64()
        .expect("a recorded click");
    let saved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "me", "from": seq, "to": seq }),
        ),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let requests = saved["data"]["requests"].as_array().unwrap();
    let me_id = requests
        .iter()
        .find(|r| r["url"].as_str().unwrap_or("").ends_with("/api/me"))
        .and_then(|r| r["id"].as_str())
        .expect("the saved flow holds the read")
        .to_string();
    let resaved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "me", "from": seq, "to": seq, "output": me_id }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resaved);
    let path = dir.path().join("127.0.0.1").join("me.json");
    let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(flow["output"], json!(me_id), "{flow}");
    assert_eq!(
        flow["writes"].as_array().map(Vec::len),
        Some(0),
        "a read-only flow: {flow}"
    );
    let recorded = hits.load(Ordering::SeqCst);
    assert_eq!(recorded, 1, "the signed-in click was answered: {flow}");

    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
    assert!(state.browser.is_none(), "the session closed its browser");

    // Cold: the saved request goes out with no cookies, and the run asks for
    // a session instead of launching a browser that has none.
    let cold = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "me", "params": {} }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(cold["success"], json!(false), "{cold}");
    assert_eq!(cold["code"], json!("session_required"), "{cold}");
    let error = cold["error"].as_str().unwrap_or("");
    assert!(
        error.contains("(http)"),
        "stopped on the first tier: {error}"
    );
    assert!(error.contains("no browser session is open"), "{cold}");
    assert!(
        !error.contains("Sign in again"),
        "the run must not blame the login: {error}"
    );
    assert!(
        state.browser.is_none(),
        "a cold denial launches no browser: {cold}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        recorded + 1,
        "one anonymous request, then the run stopped: {cold}"
    );

    // Signed in again in the session: the same flow answers with data.
    for cmd in [
        json!({ "action": "launch", "headless": true }),
        json!({ "action": "navigate", "url": format!("{}/", site) }),
        json!({ "action": "click", "selector": "#login" }),
    ] {
        assert_success(&exec(&run(&mut n, cmd), &mut state).await);
    }
    let warm = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "me", "params": {} }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(warm["data"]["ok"], json!(true), "{warm}");
    assert_eq!(warm["data"]["data"]["user"], json!("ana"), "{warm}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        recorded + 2,
        "the signed-in read answered: {warm}"
    );
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}
