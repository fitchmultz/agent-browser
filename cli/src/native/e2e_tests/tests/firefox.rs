use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};
use crate::native::bidi::firefox as bidi_firefox;
use crate::native::bidi::target::Target;
use crate::test_utils::EnvGuard;

use super::super::{assert_success, get_data};
use super::{ENGINE_TEST_ENV_KEYS, SLOTTED_SHADOW_SCROLLER_PAGE, TALL_SMOOTH_SCROLL_PAGE};

mod advanced_input;
mod attach;
mod dialog;
mod download;
mod emulation;
mod forms;
mod frames;
mod input;
mod navigation;
mod network;
mod proxy;
mod restore;
mod screenshot;
mod scroll;
mod snapshot;
mod storage;
mod stream;

fn required_firefox_binary() -> String {
    let path = std::env::var("FIREFOX_BIN")
        .expect("FIREFOX_BIN is required for explicitly invoked Firefox E2E verification");
    assert!(!path.trim().is_empty(), "FIREFOX_BIN must not be empty");
    assert!(
        std::path::Path::new(&path).is_file(),
        "FIREFOX_BIN must point to an existing executable: {path}"
    );
    path
}

type FirefoxHits = Arc<Mutex<Vec<String>>>;

struct FirefoxFixture {
    url: String,
    other: String,
    hits: FirefoxHits,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl FirefoxFixture {
    fn hit_count(&self, needle: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.contains(needle))
            .count()
    }
}

impl Drop for FirefoxFixture {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

fn firefox_serve(
    listener: tokio::net::TcpListener,
    other: String,
    hits: FirefoxHits,
) -> tokio::task::JoinHandle<()> {
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut slow_requests = 0usize;
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&request[..n]);
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            hits.lock().unwrap().push(format!("{port}{path}"));
            if head.to_ascii_lowercase().contains("\r\nauthorization:") {
                hits.lock()
                    .unwrap()
                    .push(format!("{port}{path}#authorization"));
            }
            if matches!(path.as_str(), "/har-post" | "/slow.txt") {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            if path == "/stall" {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"conftest.py\"\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(b"partial").await;
                tokio::time::sleep(std::time::Duration::from_secs(90)).await;
                continue;
            }
            let status = if path == "/auth" {
                "401 Unauthorized"
            } else {
                "200 OK"
            };
            let (content_type, extra, body) = match path.as_str() {
                "/" => (
                    "text/html; charset=utf-8",
                    "",
                    include_str!("../../test_fixtures/firefox_probe.html")
                        .replace("__OTHER__", &other),
                ),
                "/frame.html" => (
                    "text/html; charset=utf-8",
                    "",
                    include_str!("../../test_fixtures/firefox_frame.html").to_string(),
                ),
                "/forms.html" => (
                    "text/html; charset=utf-8",
                    "",
                    include_str!("../../test_fixtures/firefox_forms.html")
                        .replace("__OTHER__", &other),
                ),
                "/forms-frame.html" => (
                    "text/html; charset=utf-8",
                    "",
                    include_str!("../../test_fixtures/firefox_forms_frame.html").to_string(),
                ),
                "/html5_drag_probe.html" => (
                    "text/html; charset=utf-8",
                    "",
                    include_str!("../../test_fixtures/html5_drag_probe.html").to_string(),
                ),
                "/echo" => {
                    let headers: serde_json::Map<String, Value> = head
                        .lines()
                        .skip(1)
                        .filter_map(|line| line.split_once(':'))
                        .map(|(name, value)| (name.to_string(), json!(value.trim())))
                        .collect();
                    (
                        "application/json",
                        "Access-Control-Allow-Origin: *\r\n",
                        json!({ "headers": headers }).to_string(),
                    )
                }
                "/history/a" | "/history/b" => (
                    "text/html; charset=utf-8",
                    "",
                    include_str!("../../test_fixtures/firefox_history.html").to_string(),
                ),
                "/scroll.html" => (
                    "text/html; charset=utf-8",
                    "",
                    TALL_SMOOTH_SCROLL_PAGE.to_string(),
                ),
                "/slotted-scroll.html" => (
                    "text/html; charset=utf-8",
                    "",
                    SLOTTED_SHADOW_SCROLLER_PAGE.to_string(),
                ),
                "/slow" => {
                    slow_requests += 1;
                    (
                        "text/html; charset=utf-8",
                        "Cache-Control: no-store\r\n",
                        include_str!("../../test_fixtures/firefox_history.html")
                            .replace("</head>", r#"<script src="/slow.js"></script></head>"#),
                    )
                }
                "/slow.js" => {
                    if slow_requests > 1 {
                        tokio::time::sleep(tokio::time::Duration::from_millis(1200)).await;
                    }
                    (
                        "application/javascript",
                        "Cache-Control: no-store\r\n",
                        String::new(),
                    )
                }
                "/api" => ("text/plain", "", "real".to_string()),
                "/whoami" => {
                    let agent = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
                        .map(|(_, value)| value.trim().to_string())
                        .unwrap_or_default();
                    (
                        "text/html; charset=utf-8",
                        "",
                        format!("<script>document.title = matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'</script><pre>{agent}</pre>"),
                    )
                }
                "/auth" => (
                    "text/plain",
                    "WWW-Authenticate: Basic realm=\"origin\"\r\n",
                    "denied".to_string(),
                ),
                "/download.txt" => (
                    "text/plain",
                    "Content-Disposition: attachment; filename=\"download.txt\"\r\n",
                    "downloaded".to_string(),
                ),
                "/payload" => (
                    "text/plain",
                    "Content-Disposition: attachment; filename=\"conftest.py\"\r\n",
                    "page chose this name".to_string(),
                ),
                _ => ("text/plain", "", "ok".to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    })
}

/// Serves the probe page on `localhost` and a second origin on `127.0.0.1`.
async fn firefox_fixture() -> FirefoxFixture {
    let main = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let side = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://localhost:{}/", main.local_addr().unwrap().port());
    let other = format!("http://127.0.0.1:{}", side.local_addr().unwrap().port());
    let hits: FirefoxHits = Arc::default();
    let servers = vec![
        firefox_serve(main, other.clone(), hits.clone()),
        firefox_serve(side, other.clone(), hits.clone()),
    ];
    FirefoxFixture {
        url,
        other,
        hits,
        servers,
    }
}

async fn firefox_command(state: &mut DaemonState, command: Value) -> Value {
    tokio::time::timeout(
        tokio::time::Duration::from_secs(60),
        execute_command(&command, state),
    )
    .await
    .expect("Firefox command must not hang")
}

async fn firefox_cookies_get(state: &mut DaemonState, urls: Option<Value>) -> Value {
    let mut command = json!({ "id": "cookies", "action": "cookies_get" });
    if let Some(urls) = urls {
        command["urls"] = urls;
    }
    let resp = firefox_command(state, command).await;
    assert_success(&resp);
    get_data(&resp)["cookies"].clone()
}

fn has_cookie(cookies: &Value, name: &str) -> bool {
    cookies
        .as_array()
        .is_some_and(|cookies| cookies.iter().any(|cookie| cookie["name"] == name))
}

fn firefox_test_environment(tmp: &std::path::Path) -> EnvGuard<'static> {
    let env = EnvGuard::new(
        &[
            &ENGINE_TEST_ENV_KEYS[..],
            &[
                "TMPDIR",
                "TMP",
                "TEMP",
                "HOME",
                "AGENT_BROWSER_ENCRYPTION_KEY",
                "AGENT_BROWSER_SMOOTH_SCROLLING",
            ],
        ]
        .concat(),
    );
    for key in ENGINE_TEST_ENV_KEYS {
        env.remove(key);
    }
    env.remove("AGENT_BROWSER_SMOOTH_SCROLLING");
    // Unix reads TMPDIR for the temp dir, Windows reads TMP, then TEMP.
    for key in ["TMPDIR", "TMP", "TEMP"] {
        env.set(key, tmp.to_str().unwrap());
    }
    env
}

/// True when any process command line mentions `dir`, which is how an owned Firefox shows up.
fn firefox_processes_using(dir: &std::path::Path) -> bool {
    let dir = dir.to_str().unwrap();
    let list = "Get-CimInstance Win32_Process | ForEach-Object CommandLine";
    let out = match cfg!(windows) {
        true => std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", list])
            .output(),
        false => std::process::Command::new("pgrep")
            .args(["-f", dir])
            .output(),
    };
    out.is_ok_and(|out| {
        out.status.success()
            && (!cfg!(windows) || String::from_utf8_lossy(&out.stdout).contains(dir))
    })
}

async fn launch_firefox(state: &mut DaemonState, extra: Value) {
    let mut request = json!({
        "id": "launch", "action": "launch", "headless": true,
        "engine": "firefox", "executablePath": required_firefox_binary(),
    });
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let resp = firefox_command(state, request).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["launched"], true);
    assert_eq!(state.engine, "firefox");
}

async fn firefox_open(state: &mut DaemonState, url: &str) {
    let resp = firefox_command(
        state,
        json!({ "id": "nav", "action": "navigate", "url": url }),
    )
    .await;
    assert_success(&resp);
}

/// Snapshots the Firefox session, merging `extra` into the request.
async fn firefox_snapshot(state: &mut DaemonState, id: &str, extra: Value) -> String {
    let mut request = json!({ "id": id, "action": "snapshot" });
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let resp = firefox_command(state, request).await;
    assert_success(&resp);
    get_data(&resp)["snapshot"].as_str().unwrap().to_string()
}

async fn firefox_log(state: &mut DaemonState) -> Vec<String> {
    firefox_eval(state, "window.__log")
        .await
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

async fn firefox_eval(state: &mut DaemonState, script: &str) -> Value {
    let resp = firefox_command(
        state,
        json!({ "id": "eval", "action": "evaluate", "script": script }),
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["result"].clone()
}

async fn firefox_title(state: &mut DaemonState) -> String {
    let resp = firefox_command(state, json!({ "id": "title", "action": "title" })).await;
    assert_success(&resp);
    get_data(&resp)["title"].as_str().unwrap().to_string()
}

async fn firefox_tab_list(state: &mut DaemonState) -> Vec<Value> {
    let resp = firefox_command(state, json!({ "id": "tabs", "action": "tab_list" })).await;
    assert_success(&resp);
    get_data(&resp)["tabs"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

async fn firefox_switch_to_title(state: &mut DaemonState, title: &str) {
    let tabs = firefox_tab_list(state).await;
    let tab_id = tabs
        .iter()
        .find(|tab| tab["title"] == title)
        .and_then(|tab| tab["tabId"].as_str())
        .unwrap_or_else(|| panic!("tab_list must include {title:?}: {tabs:?}"));
    let resp = firefox_command(
        state,
        json!({ "id": "switch", "action": "tab_switch", "tabId": tab_id }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(firefox_title(state).await, title);
}

async fn firefox_ref(state: &mut DaemonState, name: &str) -> String {
    let resp = firefox_command(
        state,
        json!({ "id": "snap", "action": "snapshot", "interactive": true }),
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["refs"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, node)| node["name"] == name)
        .map(|(ref_id, _)| format!("@{}", ref_id.trim_start_matches('@')))
        .unwrap_or_else(|| panic!("no ref named {name} in {resp}"))
}

async fn firefox_act(state: &mut DaemonState, action: &str, selector: &str, extra: Value) -> Value {
    let mut request = json!({ "id": action, "action": action, "selector": selector });
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    firefox_command(state, request).await
}

/// Runs a history action and asserts it reports the expected URL.
async fn firefox_history_step(state: &mut DaemonState, action: &str, expected: &str) {
    let resp = firefox_command(state, json!({ "id": action, "action": action })).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["url"], expected, "{action}");
}

fn firefox_data_url(html: &str) -> String {
    format!("data:text/html;base64,{}", STANDARD.encode(html))
}

const SCALED_FRAME_STYLE: &str =
    "position:fixed;left:100px;top:50px;width:200px;height:200px;box-sizing:border-box;border:10px solid #333;padding:10px;transform:scale(2);transform-origin:0 0";

const SCALED_FRAME_COVER: &str = "position:fixed;left:150px;top:100px;width:20px;height:20px";

const REFLOW_FRAME_STYLE: &str =
    "position:fixed;left:20px;top:20px;width:600px;height:400px;border:0";

async fn firefox_ok(state: &mut DaemonState, command: Value) {
    assert_success(&firefox_command(state, command).await);
}

async fn firefox_below_fold(state: &mut DaemonState, frame: &str) {
    assert!(
        firefox_eval(
            state,
            "document.getElementById('target').getBoundingClientRect().top > innerHeight"
        )
        .await
        .as_bool()
        .unwrap_or(false),
        "the {frame} target must start below the fold"
    );
}

fn firefox_frame_page(style: &str, cover: &str, child: &str) -> String {
    r#"<!doctype html><html><head><style>html,body{margin:0}</style></head><body><iframe id='frame' src='__CHILD__' style='__STYLE__'></iframe><div id='cover' style='__COVER__'></div></body></html>"#
        .replace("__CHILD__", &firefox_data_url(child))
        .replace("__STYLE__", style)
        .replace("__COVER__", cover)
}

fn firefox_reflow_page(pad: u32, label: &str) -> String {
    const PAGE: &str = r#"<!doctype html><html><head><style>html,body{margin:0;overflow-anchor:none}</style></head><body>
<div id='pad' style='height:__PAD__px'>pad</div>
<button id='target' style='display:block;width:200px;height:80px;border:0'>__LABEL__</button>
<div style='height:__PAD__px'></div>
<script>
window.clicks = [];
window.targetClicks = 0;
window.padClicks = 0;
window.moved = false;
window.armed = false;
document.addEventListener('click', event => clicks.push(event.target.id || event.target.tagName.toLowerCase()), true);
document.getElementById('pad').addEventListener('click', () => padClicks++);
document.getElementById('target').addEventListener('click', () => targetClicks++);
window.rescroll = () => new Promise(resolve => {
  scrollTo(0, 0);
  requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)));
});
window.arm = () => {
  window.addEventListener('scroll', () => {
    if (!window.armed) return;
    window.armed = false;
    requestAnimationFrame(() => {
      const target = document.getElementById('target');
      const before = target.getBoundingClientRect().top;
      const banner = document.createElement('div');
      banner.style.height = '240px';
      document.body.insertBefore(banner, document.getElementById('pad'));
      window.moved = Math.abs(target.getBoundingClientRect().top - before) > 100;
    });
  }, { passive: true });
  window.armed = true;
};
</script>
</body></html>"#;
    PAGE.replace("__PAD__", &pad.to_string())
        .replace("__LABEL__", label)
}

async fn firefox_scaled_frame_box(state: &mut DaemonState) -> Value {
    firefox_eval(
        state,
        "(() => { const frame = document.querySelector('iframe'); const rect = frame.getBoundingClientRect(); let quad = null; if (typeof frame.getBoxQuads === 'function') { try { quad = frame.getBoxQuads().map(quad => [quad.p1.x, quad.p1.y, quad.p2.x, quad.p2.y, quad.p3.x, quad.p3.y]); } catch (error) { quad = String(error); } } return { api: typeof frame.getBoxQuads, x: rect.x, y: rect.y, scale: frame.offsetWidth > 0 ? rect.width / frame.offsetWidth : 1, quad: quad }; })()",
    )
    .await
}

async fn firefox_assert_reflow_hit(state: &mut DaemonState, frame: &str) {
    assert_eq!(
        firefox_eval(state, "[moved, targetClicks, padClicks, clicks]").await,
        json!([true, 1, 0, ["target"]]),
        "the {frame} must reflow after the scroll and click the moved target"
    );
}

async fn firefox_close(state: &mut DaemonState) {
    let resp = firefox_command(state, json!({ "id": "close", "action": "close" })).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["closed"], true);
}

/// A Firefox the test started itself, so the daemon has to attach rather than launch it.
struct RunningFirefox {
    child: bidi_firefox::Child,
    _profile: tempfile::TempDir,
    bidi_port: u16,
}

impl RunningFirefox {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for RunningFirefox {
    fn drop(&mut self) {
        if let Err(error) = bidi_firefox::kill_tree(&mut self.child) {
            eprintln!("Failed to stop the test Firefox: {error}");
        }
    }
}

fn available_port(exclude: Option<u16>) -> u16 {
    loop {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if Some(port) != exclude {
            return port;
        }
    }
}

fn start_running_firefox(pages: &[&str]) -> RunningFirefox {
    let bidi_port = available_port(None);
    let profile = tempfile::tempdir().unwrap();
    let mut args = bidi_firefox::base_args(true);
    args.extend([
        "--remote-debugging-port".into(),
        bidi_port.to_string(),
        "-profile".into(),
        profile.path().to_string_lossy().into_owned(),
        "-no-remote".into(),
    ]);
    args.extend(pages.iter().map(|page| (*page).to_string()));
    let child = bidi_firefox::spawn(
        std::path::Path::new(&required_firefox_binary()),
        &args,
        true,
    )
    .expect("Firefox must start");
    let mut firefox = RunningFirefox {
        child,
        _profile: profile,
        bidi_port,
    };
    let stderr = firefox
        .child
        .stderr
        .take()
        .expect("Firefox stderr is piped");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut ready = false;
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            if !ready && line.contains("WebDriver BiDi listening on") {
                ready = true;
                let _ = tx.send(());
            }
        }
    });
    rx.recv_timeout(std::time::Duration::from_secs(30))
        .expect("Firefox must report WebDriver BiDi readiness");
    firefox
}

async fn firefox_value_of(state: &mut DaemonState, target: &Target) -> String {
    let ff = state.bidi.as_ref().unwrap();
    let this = json!({ "sharedId": target.shared_id });
    let value = ff
        .bidi
        .call_function(
            &target.context,
            "function() { return this.value; }",
            Some(this),
            vec![],
        )
        .await
        .unwrap();
    value.as_str().unwrap().to_string()
}
