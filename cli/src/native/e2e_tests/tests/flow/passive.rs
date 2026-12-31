use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::DaemonState;
use crate::test_utils::EnvGuard;

use super::super::super::{assert_success, exec};

/// A page whose search box debounces a `fetch` of the rows it shows, so the
/// request a flow records is made while the command after the `fill` runs.
const PASSIVE_TABLE_PAGE: &str = r#"<!doctype html>
<title>Rows</title>
<input id="search" type="search" aria-label="Search rows">
<ul id="rows"></ul>
<script>
let timer;
document.getElementById('search').addEventListener('input', (event) => {
  clearTimeout(timer);
  timer = setTimeout(async () => {
    const response = await fetch('/table/api/rows?q=' + encodeURIComponent(event.target.value));
    const body = await response.json();
    document.getElementById('rows').innerHTML = body.rows.map((row) => '<li>' + row.name + '</li>').join('');
  }, 120);
});
</script>
"#;

/// A page whose form posts natively, so the write is a `Document` navigation
/// and a passive recording keeps no request for it. Its search box debounces a
/// `fetch` the same way the table page does, so the flow has a request and a
/// param to answer with.
const PASSIVE_FORM_PAGE: &str = r#"<!doctype html>
<title>Order</title>
<input id="search" type="search" aria-label="Search rows">
<ul id="rows"></ul>
<form id="order" method="post" action="/form/orders">
  <input name="q" value="Kettle">
  <button id="place" type="submit">Place order</button>
</form>
<script>
let timer;
document.getElementById('search').addEventListener('input', (event) => {
  clearTimeout(timer);
  timer = setTimeout(async () => {
    const response = await fetch('/form/api/rows?q=' + encodeURIComponent(event.target.value));
    const body = await response.json();
    document.getElementById('rows').innerHTML = body.rows.map((row) => '<li>' + row.name + '</li>').join('');
  }, 120);
});
</script>
"#;

/// What a native form POST answers with: an HTML document, not a flow request.
const PASSIVE_ORDER_PAGE: &str = "<!doctype html><title>Placed</title><p id='placed'>Placed</p>";

/// A page whose password field lives inside a frame, so the top document's
/// focused element is the `<iframe>` and never the field itself.
const PASSIVE_FRAME_PAGE: &str = r#"<!doctype html>
<title>Sign in</title>
<iframe id="signin" src="/frame/inner" width="320" height="120"></iframe>
"#;

/// The frame's own page: a password field that asks the site for rows as it is
/// typed into, so the value reaches a request a flow would keep.
const PASSIVE_FRAME_INNER: &str = r#"<!doctype html>
<title>Sign in</title>
<label for="pw">Password</label>
<input id="pw" type="password" aria-label="Password">
<ul id="rows"></ul>
<script>
let timer;
document.getElementById('pw').addEventListener('input', (event) => {
  clearTimeout(timer);
  timer = setTimeout(async () => {
    const response = await fetch('/frame/api/rows?q=' + encodeURIComponent(event.target.value));
    const body = await response.json();
    document.getElementById('rows').innerHTML = body.rows.map((row) => '<li>' + row.name + '</li>').join('');
  }, 120);
});
</script>
"#;

struct PassiveFixture {
    site: String,
    log: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl PassiveFixture {
    fn hits(&self, needle: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(needle))
            .count()
    }

    fn table_url(&self) -> String {
        format!("{}/table/", self.site)
    }
}

impl Drop for PassiveFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn passive_fixture() -> PassiveFixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let site_log = log.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&chunk[..n]);
                if String::from_utf8_lossy(&data).contains("\r\n\r\n") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&data).to_string();
            let first = text.lines().next().unwrap_or("").to_string();
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            // A POST sends a body after its headers: read it fully, so the
            // answer is not written while the browser is still sending.
            if method == "POST" {
                let header_end = text.find("\r\n\r\n").map(|at| at + 4).unwrap_or(0);
                let length: usize = text
                    .split("\r\n")
                    .find_map(|line| {
                        let line = line.to_ascii_lowercase();
                        line.strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while data.len() < header_end + length {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
            }
            site_log
                .lock()
                .unwrap()
                .push(format!("site {} {}", method, path));
            let route = path.split('?').next().unwrap_or("").to_string();
            let (status, ctype, body) = match (method.as_str(), route.as_str()) {
                ("GET", "/table/") => ("200 OK", "text/html", PASSIVE_TABLE_PAGE.to_string()),
                ("GET", "/form/") => ("200 OK", "text/html", PASSIVE_FORM_PAGE.to_string()),
                ("GET", "/frame/") => ("200 OK", "text/html", PASSIVE_FRAME_PAGE.to_string()),
                ("GET", "/frame/inner") => ("200 OK", "text/html", PASSIVE_FRAME_INNER.to_string()),
                ("POST", "/form/orders") => ("200 OK", "text/html", PASSIVE_ORDER_PAGE.to_string()),
                ("GET", "/form/api/rows")
                | ("GET", "/table/api/rows")
                | ("GET", "/frame/api/rows") => {
                    let query = path.split_once("q=").map(|(_, q)| q).unwrap_or("");
                    let query = urlencoding::decode(query).unwrap_or_default().to_string();
                    let rows: Vec<String> = [("Kettle", 1), ("Crimson", 2)]
                        .into_iter()
                        .filter(|(name, _)| name.contains(&query))
                        .map(|(name, id)| format!(r#"{{"id":{id},"name":"{name}"}}"#))
                        .collect();
                    (
                        "200 OK",
                        "application/json",
                        format!(r#"{{"rows":[{}],"total":{}}}"#, rows.join(","), rows.len()),
                    )
                }
                _ => ("404 Not Found", "application/json", "{}".to_string()),
            };
            let response = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
                status,
                ctype,
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    PassiveFixture {
        site: format!("http://127.0.0.1:{port}"),
        log,
        server,
    }
}

fn files_under(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path.to_string_lossy().to_string());
        }
    }
    out
}

#[tokio::test]
#[ignore]
async fn e2e_flow_auto_record_distills_on_close_and_reuses_next_session() {
    let fx = passive_fixture().await;
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_FLOW_AUTO",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
    ]);
    guard.remove("AGENT_BROWSER_FLOW_AUTO");
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());

    // Session 1 records passively: no `--capture flow` and no `flow save`.
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let page = fx.table_url();
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut state,
        )
        .await,
    );
    assert!(state.flow_passive, "a local CDP session records passively");
    assert!(!state.flow.active(), "nothing asked for a capture");
    let filled = exec(
        &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
        &mut state,
    )
    .await;
    assert_success(&filled);
    assert!(
        filled.get("recorded").is_none(),
        "a passive step is not reported: {filled}"
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "wait", "timeout": 400 }),
            &mut state,
        )
        .await,
    );
    // Submitting types nothing, so it is no reason to drop the recording.
    assert_success(
        &exec(
            &json!({ "id": "4", "action": "press", "key": "Enter" }),
            &mut state,
        )
        .await,
    );
    // The debounced fetch lands while the `wait` runs; its body has to be on
    // the passive entry before the session closes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !state
        .passive_entries
        .iter()
        .any(|entry| entry.response_body.is_some())
        && std::time::Instant::now() < deadline
    {
        let _ = state.drain_cdp_events_background().await;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        fx.hits("GET /table/api/rows?q=Kettle"),
        1,
        "the page fetched the rows once: {:#?}",
        fx.log.lock().unwrap()
    );
    assert_eq!(state.passive_entries.len(), 1, "one request kept");
    let closed = exec(&json!({ "id": "5", "action": "close" }), &mut state).await;
    assert_success(&closed);
    assert_eq!(closed["data"]["autoSavedFlow"], "table-rows", "{closed}");
    let path = dir.path().join("127.0.0.1").join("table-rows.json");
    let flow: Value = serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .unwrap();
    assert_eq!(flow["provenance"], "auto");
    assert_eq!(flow["startUrl"], page);
    assert_eq!(flow["params"][0]["name"], "search");
    let steps = flow["steps"].as_array().unwrap();
    let (at, saved) = steps
        .iter()
        .enumerate()
        .find_map(|(at, step)| {
            let request = step["requests"].as_array()?.first()?;
            Some((at, request.clone()))
        })
        .expect("the rows request is saved");
    assert_eq!(
        saved["url"],
        format!("{}/table/api/rows?q={{{{search}}}}", fx.site)
    );
    assert_eq!(flow["output"], format!("s{}r1", at + 1));

    // Session 2 is a fresh daemon: it announces the saved flow and runs it.
    let mut second = DaemonState::new();
    second.policy = None;
    second.confirm_actions = None;
    let reopened = exec(
        &json!({ "id": "1", "action": "navigate", "url": page }),
        &mut second,
    )
    .await;
    assert_success(&reopened);
    let announced = reopened["data"]["flows"]
        .as_array()
        .unwrap_or_else(|| panic!("the auto flow is announced: {reopened}"));
    assert!(
        announced
            .iter()
            .any(|flow| flow["name"] == "table-rows" && flow["provenance"] == "auto"),
        "{reopened}"
    );
    let ran = exec(
        &json!({
            "id": "2",
            "action": "flow_run",
            "name": "table-rows",
            "params": { "search": "Crimson" },
        }),
        &mut second,
    )
    .await;
    assert_success(&ran);
    assert_eq!(ran["data"]["ok"], true, "{ran}");
    assert_eq!(ran["data"]["verified"], true, "{ran}");
    assert_eq!(ran["data"]["steps"][0]["tier"], "http", "{ran}");
    assert_eq!(
        ran["data"]["data"]["rows"],
        json!([{ "id": 2, "name": "Crimson" }]),
        "{ran}"
    );
    let _ = exec(&json!({ "id": "3", "action": "close" }), &mut second).await;

    // Opening and snapshotting is not a task: nothing is written.
    let idle_dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", idle_dir.path().to_str().unwrap());
    let mut idle = DaemonState::new();
    idle.policy = None;
    idle.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut idle,
        )
        .await,
    );
    assert_success(&exec(&json!({ "id": "2", "action": "snapshot" }), &mut idle).await);
    let idle_closed = exec(&json!({ "id": "3", "action": "close" }), &mut idle).await;
    assert_success(&idle_closed);
    assert!(
        idle_closed["data"].get("autoSavedFlow").is_none(),
        "{idle_closed}"
    );
    assert!(
        files_under(idle_dir.path()).is_empty(),
        "{:?}",
        files_under(idle_dir.path())
    );

    // The opt-out turns passive recording off entirely.
    let off_dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", off_dir.path().to_str().unwrap());
    guard.set("AGENT_BROWSER_FLOW_AUTO", "0");
    let mut off = DaemonState::new();
    off.policy = None;
    off.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut off,
        )
        .await,
    );
    assert!(!off.flow_passive, "AGENT_BROWSER_FLOW_AUTO=0 opts out");
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
            &mut off,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "wait", "timeout": 300 }),
            &mut off,
        )
        .await,
    );
    let off_closed = exec(&json!({ "id": "4", "action": "close" }), &mut off).await;
    assert_success(&off_closed);
    assert!(
        files_under(off_dir.path()).is_empty(),
        "the opt-out writes nothing: {:?}",
        files_under(off_dir.path())
    );
    guard.remove("AGENT_BROWSER_FLOW_AUTO");

    // The user's HAR recording takes the recorder without an `har_in_use`.
    let har_dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", har_dir.path().to_str().unwrap());
    let mut har = DaemonState::new();
    har.policy = None;
    har.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut har,
        )
        .await,
    );
    assert!(har.flow_passive);
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
            &mut har,
        )
        .await,
    );
    let started = exec(&json!({ "id": "3", "action": "har_start" }), &mut har).await;
    assert_success(&started);
    assert_eq!(started["data"]["started"], true, "{started}");
    assert!(!har.flow_passive, "the user's recording wins");
    assert!(har.passive_entries.is_empty());
    assert!(har.har_recording);
    // The recording the user started keeps the traffic a passive one would
    // have kept, so `network har stop` still answers with it.
    assert_success(
        &exec(
            &json!({ "id": "4", "action": "fill", "selector": "#search", "value": "Crimson" }),
            &mut har,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "5", "action": "wait", "timeout": 400 }),
            &mut har,
        )
        .await,
    );
    let har_path = har_dir.path().join("out.har");
    let stopped = exec(
        &json!({ "id": "6", "action": "har_stop", "path": har_path.to_str().unwrap() }),
        &mut har,
    )
    .await;
    assert_success(&stopped);
    assert!(
        stopped["data"]["requestCount"].as_u64().unwrap_or(0) > 0,
        "{stopped}"
    );
    let har_text = std::fs::read_to_string(&har_path).unwrap();
    assert!(har_text.contains("/table/api/rows"), "{har_text}");
    let har_closed = exec(&json!({ "id": "7", "action": "close" }), &mut har).await;
    assert_success(&har_closed);
    assert!(
        har_closed["data"].get("autoSavedFlow").is_none(),
        "{har_closed}"
    );
}

/// The recording mode a close command carries decides what that close does
/// with the passive recording: an explicit off drops it instead of saving it
/// under the mode the session started with, and `read` keeps a flow that
/// writes out of a file.
#[tokio::test]
#[ignore]
async fn e2e_flow_auto_record_close_honours_the_commands_mode() {
    let fx = passive_fixture().await;
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_FLOW_AUTO",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
    ]);
    guard.remove("AGENT_BROWSER_FLOW_AUTO");
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let page = fx.table_url();

    // A session records passively, and the close that ends it opts out.
    let mut off = DaemonState::new();
    off.policy = None;
    off.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut off,
        )
        .await,
    );
    assert!(off.flow_passive, "the session records passively");
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
            &mut off,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "wait", "timeout": 400 }),
            &mut off,
        )
        .await,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while off.passive_entries.is_empty() && std::time::Instant::now() < deadline {
        let _ = off.drain_cdp_events_background().await;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        off.passive_entries.len(),
        1,
        "the recording holds the request"
    );
    let off_closed = exec(
        &json!({
            "id": "4",
            "action": "close",
            "settings": { "flow-auto": "0" },
        }),
        &mut off,
    )
    .await;
    assert_success(&off_closed);
    assert!(
        off_closed["data"].get("autoSavedFlow").is_none(),
        "the close took its opt-out: {off_closed}"
    );
    assert!(!off.flow_passive, "the recording was dropped");
    assert!(
        files_under(dir.path()).is_empty(),
        "the opt-out writes nothing: {:?}",
        files_under(dir.path())
    );

    // A second session records the same task and closes with `read`.
    let read_dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", read_dir.path().to_str().unwrap());
    let mut read = DaemonState::new();
    read.policy = None;
    read.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut read,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
            &mut read,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "wait", "timeout": 400 }),
            &mut read,
        )
        .await,
    );
    let read_closed = exec(
        &json!({
            "id": "4",
            "action": "close",
            "settings": { "flow-auto": "read" },
        }),
        &mut read,
    )
    .await;
    assert_success(&read_closed);
    assert_eq!(
        read.settings.flow_auto().as_deref(),
        Some("read"),
        "the close took its mode: {read_closed}"
    );
    // The recorded task here only reads, so `read` still saves it, and the
    // close reports it the same way a default-mode close does.
    assert_eq!(
        read_closed["data"]["autoSavedFlow"], "table-rows",
        "{read_closed}"
    );
    let path = read_dir.path().join("127.0.0.1").join("table-rows.json");
    let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(flow["provenance"], "auto");
    assert_eq!(
        flow["writes"].as_array().map(Vec::len),
        Some(0),
        "a read mode saves no flow that writes: {flow}"
    );
}

/// A password field inside a frame is not the top document's focused element,
/// so the after-the-step read cannot tell what it is. The passive recorder reads
/// the field a selector names before the step runs, which reaches into the frame
/// and keeps a signed-in session out of an auto flow.
#[tokio::test]
#[ignore]
async fn e2e_flow_auto_record_saves_nothing_from_a_password_in_a_frame() {
    let fx = passive_fixture().await;
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_FLOW_AUTO",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
    ]);
    guard.remove("AGENT_BROWSER_FLOW_AUTO");
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());

    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": format!("{}/frame/", fx.site) }),
            &mut state,
        )
        .await,
    );
    assert!(state.flow_passive, "a local CDP session records passively");
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "frame", "selector": "#signin" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "fill", "selector": "#pw", "value": "hunter2" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "4", "action": "wait", "timeout": 400 }),
            &mut state,
        )
        .await,
    );
    // The frame's fetch has to land, so the recording has a request the typed
    // value reaches: without the fix that is enough to save a flow.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !state
        .passive_entries
        .iter()
        .any(|entry| entry.response_body.is_some())
        && std::time::Instant::now() < deadline
    {
        let _ = state.drain_cdp_events_background().await;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        fx.hits("GET /frame/api/rows?q=hunter2"),
        1,
        "the frame fetched the rows with the typed value: {:#?}",
        fx.log.lock().unwrap()
    );
    assert_eq!(state.passive_entries.len(), 1, "one request kept");
    let closed = exec(&json!({ "id": "5", "action": "close" }), &mut state).await;
    assert_success(&closed);
    assert!(
        closed["data"].get("autoSavedFlow").is_none(),
        "a password typed in a frame keeps the session out of a flow: {closed}"
    );
    assert!(
        files_under(dir.path()).is_empty(),
        "no flow file of a session that typed a password: {:?}",
        files_under(dir.path())
    );
}

/// A click that submits a native form sends a write no kept request stands
/// for: the flow lists it, a read-only session saves no such flow, and a saved
/// one refuses to replay the step without approval.
#[tokio::test]
#[ignore]
async fn e2e_flow_auto_record_lists_a_native_form_post_as_a_write() {
    let fx = passive_fixture().await;
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_FLOW_AUTO",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
    ]);
    guard.remove("AGENT_BROWSER_FLOW_AUTO");
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let page = format!("{}/form/", fx.site);

    // A session that may write saves the flow, with the form listed.
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut state,
        )
        .await,
    );
    assert!(state.flow_passive, "a local CDP session records passively");
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "wait", "timeout": 400 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "4", "action": "click", "selector": "#place" }),
            &mut state,
        )
        .await,
    );
    // The form post lands while the click or the wait runs: it is a document
    // navigation, so the recording keeps no entry for it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while state.flow.unkept_writes().is_empty() && std::time::Instant::now() < deadline {
        let _ = state.drain_cdp_events_background().await;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        fx.hits("POST /form/orders"),
        1,
        "the form was submitted: {:#?}",
        fx.log.lock().unwrap()
    );
    assert_eq!(
        state.flow.unkept_writes().len(),
        1,
        "the write is kept: {:?}",
        state.flow.unkept_writes()
    );
    assert_eq!(state.flow.unkept_writes()[0].1, "POST");
    assert!(state.flow.unkept_writes()[0].2.ends_with("/form/orders"));
    let closed = exec(&json!({ "id": "5", "action": "close" }), &mut state).await;
    assert_success(&closed);
    assert_eq!(closed["data"]["autoSavedFlow"], "form-rows", "{closed}");
    let path = dir.path().join("127.0.0.1").join("form-rows.json");
    let flow: Value = serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .unwrap();
    let writes = flow["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 1, "{flow}");
    assert_eq!(writes[0]["method"], "POST");
    assert_eq!(writes[0]["kind"], "explicit");
    assert_eq!(writes[0]["url"], format!("{}/form/orders", fx.site));
    // The form is the only write, and no saved request stands for it.
    let requests: Vec<&str> = flow["steps"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|step| step["requests"].as_array().unwrap().iter())
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(
        !requests.contains(&writes[0]["id"].as_str().unwrap()),
        "{flow}"
    );

    // A read-only session keeps the traffic but saves no flow that writes.
    let read_dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", read_dir.path().to_str().unwrap());
    guard.set("AGENT_BROWSER_FLOW_AUTO", "read");
    let mut read = DaemonState::new();
    read.policy = None;
    read.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "navigate", "url": page }),
            &mut read,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "fill", "selector": "#search", "value": "Kettle" }),
            &mut read,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "3", "action": "wait", "timeout": 400 }),
            &mut read,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "4", "action": "click", "selector": "#place" }),
            &mut read,
        )
        .await,
    );
    let read_closed = exec(&json!({ "id": "5", "action": "close" }), &mut read).await;
    assert_success(&read_closed);
    assert!(
        read_closed["data"].get("autoSavedFlow").is_none(),
        "{read_closed}"
    );
    assert!(
        files_under(read_dir.path()).is_empty(),
        "a read-only session saves no flow that writes: {:?}",
        files_under(read_dir.path())
    );
    guard.remove("AGENT_BROWSER_FLOW_AUTO");
}
