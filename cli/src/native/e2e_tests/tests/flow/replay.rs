use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::DaemonState;
use crate::test_utils::EnvGuard;

use super::super::super::{assert_success, exec, get_data};
use super::super::LazyServer;
use super::{flow_fixture, settle_responses};

#[tokio::test]
#[ignore]
async fn e2e_flow_replay_runs_once_per_run() {
    let fx = flow_fixture().await;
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
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "click", "selector": "#login" }),
        json!({ "action": "click", "selector": "#session" }),
        json!({ "action": "click", "selector": "#items" }),
        json!({ "action": "click", "selector": "#add" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    let saved = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "ci" })),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let requests = saved["data"]["requests"].as_array().unwrap();
    let id_of = |suffix: &str| {
        requests
            .iter()
            .find(|r| r["url"].as_str().unwrap().contains(suffix))
            .and_then(|r| r["id"].as_str())
            .unwrap()
            .to_string()
    };
    let (session_id, items_id) = (id_of("/api/session"), id_of("/api/items"));
    let resaved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "ci", "from": 1, "output": items_id }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resaved);

    // The output reads the session response, and both fall back to the replay.
    let path = dir.path().join("127.0.0.1").join("ci.json");
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for step in flow["steps"].as_array_mut().unwrap() {
        for req in step["requests"].as_array_mut().unwrap() {
            if req["id"] == items_id.as_str() {
                req["url"] = json!(format!(
                    "{}/api/items?u={{{{@{}.user}}}}",
                    fx.site, session_id
                ));
            }
            if req["id"] == items_id.as_str() || req["id"] == session_id.as_str() {
                req["tier"] = json!("replay");
            }
        }
    }
    std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();
    assert!(
        dir.path().join("127.0.0.1").join("ci.json").exists()
            && flow["writes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["url"].as_str().unwrap().ends_with("/api/cart"))
    );

    let before = fx.hits("POST /api/cart");
    let sent = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "ci", "params": {}, "allowWrite": "all" }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(sent["data"]["ok"], true, "{sent}");
    assert_eq!(
        fx.hits("POST /api/cart"),
        before + 1,
        "an approved write is sent once per run: {sent}"
    );
    // The items click follows the session click at once; it must send the
    // user the session response set, never an empty one.
    let log_start = fx.log.lock().unwrap().len();
    for _ in 0..4 {
        let again = exec(
            &run(
                &mut n,
                json!({ "action": "flow_run", "name": "ci", "params": {}, "allowWrite": "all" }),
            ),
            &mut state,
        )
        .await;
        assert_eq!(again["data"]["ok"], true, "{again}");
    }
    let log = fx.log.lock().unwrap().clone();
    let items: Vec<&String> = log[log_start..]
        .iter()
        .filter(|l| l.contains("GET /api/items"))
        .collect();
    assert!(!items.is_empty(), "{log:#?}");
    assert!(
        items.iter().all(|l| l.contains("GET /api/items?u=ana ")),
        "an items request went out without the session value: {items:#?}"
    );
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}

/// A write recorded from one of two identically named controls cannot be
/// replayed: the replay refuses before it launches a browser or starts a
/// capture, so the site never sees the request. A uniquely named control
/// replays and sends the one request it recorded.
#[tokio::test]
#[ignore]
async fn e2e_flow_refuses_ambiguous_write_replay() {
    const PAGE: &str = r#"<!doctype html><html><body>
<button class="del" data-row="1">Delete</button>
<button class="del" data-row="2">Delete</button>
<button id="row2" data-row="2">Delete Row 2</button>
<script>
for (const button of document.querySelectorAll("button")) {
  button.addEventListener("click", () => {
    fetch("/api/delete", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ row: button.dataset.row }),
    });
  });
}
</script>
</body></html>"#;

    /// Reads one request, head and body, so a POST payload can be asserted.
    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        const MAX: usize = 32 * 1024;
        const STALL: std::time::Duration = std::time::Duration::from_secs(5);
        let mut data = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            if let Some(head_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&data[..head_end]).to_string();
                let length = head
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
            if data.len() >= MAX {
                break;
            }
            match tokio::time::timeout(STALL, stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => data.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    async fn serve(
        mut stream: tokio::net::TcpStream,
        posts: Arc<Mutex<Vec<String>>>,
        page: &'static str,
    ) {
        let request = read_request(&mut stream).await;
        let split = request.find("\r\n\r\n").map(|at| at + 4).unwrap_or(0);
        let head = &request[..split];
        let body = request[split..].to_string();
        let mut parts = head.lines().next().unwrap_or("").split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let route = path.split('?').next().unwrap_or("");
        let (status, ctype, reply) = match (method.as_str(), route) {
            ("GET", "/") => ("200 OK", "text/html", page),
            ("POST", "/api/delete") => {
                posts.lock().unwrap().push(body);
                ("200 OK", "application/json", r#"{"deleted":true}"#)
            }
            _ => ("404 Not Found", "application/json", "{}"),
        };
        let response = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n{}",
            status,
            ctype,
            reply.len(),
            reply
        );
        let _ = stream.write_all(response.as_bytes()).await;
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let posts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let server_posts = posts.clone();
    let server = LazyServer(tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        for _ in 0..200 {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    connections.spawn(serve(stream, server_posts.clone(), PAGE));
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    }));

    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("a{}", n));
        cmd
    }
    /// Waits for the clicks to be answered, so each step is saved with its write.
    async fn answers(state: &mut DaemonState, posts: &Mutex<Vec<String>>, want: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while posts.lock().unwrap().len() < want && std::time::Instant::now() < deadline {
            let _ = state.drain_cdp_events_background().await;
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        settle_responses(state).await;
    }

    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{site}/") }),
    ] {
        assert_success(&exec(&run(&mut n, cmd), &mut state).await);
    }
    let snapshot = exec(&run(&mut n, json!({ "action": "snapshot" })), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"].as_object().unwrap().clone();
    let mut named: Vec<(usize, String, String)> = refs
        .iter()
        .map(|(reference, meta)| {
            (
                reference
                    .trim_start_matches('e')
                    .parse::<usize>()
                    .unwrap_or(0),
                meta["name"].as_str().unwrap_or_default().to_string(),
                reference.clone(),
            )
        })
        .filter(|(_, name, _)| name == "Delete" || name == "Delete Row 2")
        .collect();
    named.sort();
    let deletes_named: Vec<&(usize, String, String)> = named
        .iter()
        .filter(|(_, name, _)| name == "Delete")
        .collect();
    assert_eq!(deletes_named.len(), 2, "two Delete buttons: {named:?}");
    let ambiguous = format!("@{}", deletes_named[1].2);
    let unique = named
        .iter()
        .find(|(_, name, _)| name == "Delete Row 2")
        .map(|(_, _, reference)| format!("@{reference}"))
        .expect("the uniquely named button");

    let click = exec(
        &run(&mut n, json!({ "action": "click", "selector": ambiguous })),
        &mut state,
    )
    .await;
    assert_success(&click);
    answers(&mut state, &posts, 1).await;
    let seq = click["recorded"]["seq"].as_u64().expect("a recorded click");
    let saved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "del", "from": seq, "to": seq }),
        ),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let path = dir.path().join("127.0.0.1").join("del.json");
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        flow["steps"][0]["command"]["locator"],
        json!({ "role": "button", "name": "Delete", "exact": true, "index": 1 }),
        "the recording keeps the ordinal: {flow}"
    );
    assert!(
        flow["steps"][0]["command"]["selector"]
            .as_str()
            .is_some_and(|s| s.starts_with('@')),
        "the recorded selector stays beside the locator: {flow}"
    );
    let writes = flow["writes"].as_array().cloned().unwrap_or_default();
    assert_eq!(writes.len(), 1, "the click sends one write: {flow}");
    assert_eq!(writes[0]["step"], 1, "the write names its step: {flow}");
    flow["output"] = writes[0]["id"].clone();
    flow["steps"][0]["requests"][0]["tier"] = json!("replay");
    std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();

    let click = exec(
        &run(&mut n, json!({ "action": "click", "selector": unique })),
        &mut state,
    )
    .await;
    assert_success(&click);
    answers(&mut state, &posts, 2).await;
    let seq = click["recorded"]["seq"].as_u64().expect("a recorded click");
    let saved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "row2", "from": seq, "to": seq }),
        ),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let path = dir.path().join("127.0.0.1").join("row2.json");
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        flow["steps"][0]["command"]["locator"],
        json!({ "role": "button", "name": "Delete Row 2", "exact": true }),
        "a unique name records no ordinal: {flow}"
    );
    let writes = flow["writes"].as_array().cloned().unwrap_or_default();
    assert_eq!(writes.len(), 1, "the click sends one write: {flow}");
    flow["output"] = writes[0]["id"].clone();
    flow["steps"][0]["requests"][0]["tier"] = json!("replay");
    std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();

    // The session is cold for the refused run: no browser is left to launch
    // one, and a refused replay must leave it that way.
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
    assert!(state.browser.is_none(), "the session closed its browser");

    let refused = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "del", "params": {}, "allowWrite": "all" }),
        ),
        &mut state,
    )
    .await;
    let text = refused.to_string();
    assert_eq!(refused["success"], json!(false), "{refused}");
    assert!(
        text.contains("ambiguous element on step 1, on a flow that sends writes")
            && text.contains("re-record with a uniquely named control or CSS id/testid"),
        "{refused}"
    );
    assert_eq!(
        posts.lock().unwrap().len(),
        2,
        "the refused replay sends nothing: {text}"
    );
    assert!(
        state.browser.is_none(),
        "a refused replay never launches a browser: {text}"
    );

    let sent = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "row2", "params": {}, "allowWrite": "all" }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(sent["data"]["ok"], json!(true), "{sent}");
    assert!(state.browser.is_some(), "the replay launched a browser");
    let recorded = posts.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3, "the replayed write is sent once: {sent}");
    assert_eq!(
        recorded[2], r#"{"row":"2"}"#,
        "the replay hits the row 2 control, not row 1: {recorded:?}"
    );
    assert!(
        recorded.iter().all(|b| b.contains(r#""row":"2""#)),
        "no click ever hit row 1: {recorded:?}"
    );
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
    drop(server);
}

#[tokio::test]
#[ignore]
async fn e2e_flow_replay_leaves_the_session_capture_untouched() {
    let fx = flow_fixture().await;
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
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "click", "selector": "#login" }),
        json!({ "action": "click", "selector": "#session" }),
        json!({ "action": "click", "selector": "#items" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    let saved = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "ci" })),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let requests = saved["data"]["requests"].as_array().unwrap();
    let id_of = |suffix: &str| {
        requests
            .iter()
            .find(|r| r["url"].as_str().unwrap().contains(suffix))
            .and_then(|r| r["id"].as_str())
            .unwrap()
            .to_string()
    };
    let (session_id, items_id) = (id_of("/api/session"), id_of("/api/items"));
    let path = dir.path().join("127.0.0.1").join("ci.json");
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for step in flow["steps"].as_array_mut().unwrap() {
        for req in step["requests"].as_array_mut().unwrap() {
            if req["id"] == items_id.as_str() || req["id"] == session_id.as_str() {
                req["tier"] = json!("replay");
            }
        }
    }
    std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();

    let steps_before = exec(&run(&mut n, json!({ "action": "flow_steps" })), &mut state).await;
    assert_success(&steps_before);
    let har_before = state.har_entries.len();
    let ids_before: Vec<String> = state
        .har_entries
        .iter()
        .map(|e| e.request_id.clone())
        .collect();

    let hits_before = fx.hits("GET /api/items");
    let sent = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "ci", "params": {}, "allowWrite": "all" }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(sent["data"]["ok"], true, "{sent}");
    assert!(
        fx.hits("GET /api/items") > hits_before,
        "the run did not reach the replay tier"
    );
    settle_responses(&mut state).await;

    let steps_after = exec(&run(&mut n, json!({ "action": "flow_steps" })), &mut state).await;
    assert_success(&steps_after);
    assert_eq!(
        steps_after["data"]["steps"], steps_before["data"]["steps"],
        "a run added steps to the user's recording"
    );
    let leaked: Vec<String> = state
        .har_entries
        .iter()
        .filter(|e| !ids_before.contains(&e.request_id))
        .map(|e| e.url.clone())
        .collect();
    assert_eq!(
        state.har_entries.len(),
        har_before,
        "a run left entries in the session capture: {leaked:#?}"
    );

    // The next save holds only what the user did.
    assert_success(
        &fx.run_settled(
            &mut state,
            &run(&mut n, json!({ "action": "click", "selector": "#add" })),
        )
        .await,
    );
    let next = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "next" })),
        &mut state,
    )
    .await;
    assert_success(&next);
    let urls: Vec<String> = next["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["url"].as_str().unwrap().to_string())
        .collect();
    assert!(
        urls.iter().filter(|u| u.contains("/api/items")).count() <= 1,
        "the next save carries a run's requests: {urls:#?}"
    );
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_a_write_the_replay_sent_is_not_sent_again_by_a_later_request() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("w{}", n));
        cmd
    }
    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "click", "selector": "#login" }),
        json!({ "action": "click", "selector": "#session" }),
        json!({ "action": "click", "selector": "#add" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    let saved = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "cs" })),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let requests = saved["data"]["requests"].as_array().unwrap();
    let id_of = |suffix: &str| {
        requests
            .iter()
            .find(|r| r["url"].as_str().unwrap().contains(suffix))
            .and_then(|r| r["id"].as_str())
            .unwrap()
            .to_string()
    };
    let (session_id, add_id) = (id_of("/api/session"), id_of("/api/cart"));
    assert_success(
        &exec(
            &run(
                &mut n,
                json!({ "action": "flow_save", "name": "cs", "from": 1, "output": add_id }),
            ),
            &mut state,
        )
        .await,
    );
    // The read falls back to the replay, which clicks Add; the write then
    // comes up on the HTTP tier and must not be sent a second time.
    let path = dir.path().join("127.0.0.1").join("cs.json");
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for step in flow["steps"].as_array_mut().unwrap() {
        for req in step["requests"].as_array_mut().unwrap() {
            if req["id"] == session_id.as_str() {
                req["tier"] = json!("replay");
            }
        }
    }
    assert!(flow["steps"]
        .to_string()
        .contains(&format!("{{{{@{}.", session_id)));
    std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();
    let before = fx.hits("POST /api/cart");
    let sent = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "cs", "params": {}, "allowWrite": "all" }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(sent["data"]["ok"], true, "{sent}");
    assert_eq!(
        fx.hits("POST /api/cart"),
        before + 1,
        "one POST per run: {sent}"
    );
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_the_page_tier_fetch_does_not_answer_for_the_replay() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("p{}", n));
        cmd
    }
    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "click", "selector": "#flaky" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    assert_success(
        &exec(
            &run(&mut n, json!({ "action": "flow_save", "name": "pf" })),
            &mut state,
        )
        .await,
    );
    // The page tier asks the exact URL, which the site rejects; the replay's
    // own request carries a cache-buster and is answered.
    let path = dir.path().join("127.0.0.1").join("pf.json");
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for step in flow["steps"].as_array_mut().unwrap() {
        for req in step["requests"].as_array_mut().unwrap() {
            if req["url"].as_str().unwrap().contains("/api/flaky") {
                req["url"] = json!(format!("{}/api/flaky", fx.site));
                req["tier"] = json!("page");
                req["expect"]["strippedAuth"] = json!(true);
            }
        }
    }
    std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();
    let out = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "pf", "params": {} }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(out["data"]["ok"], true, "{out}");
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_a_route_limited_by_resource_type_applies_the_same_on_both_tiers() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("rt{}", n));
        cmd
    }
    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "click", "selector": "#login" }),
        json!({ "action": "click", "selector": "#session" }),
        json!({ "action": "click", "selector": "#add" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    let saved = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "rt" })),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let add_id = saved["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"].as_str().unwrap().contains("/api/cart"))
        .and_then(|r| r["id"].as_str())
        .unwrap()
        .to_string();
    assert_success(
        &exec(
            &run(
                &mut n,
                json!({ "action": "flow_save", "name": "rt", "from": 1, "output": add_id }),
            ),
            &mut state,
        )
        .await,
    );
    let path = dir.path().join("127.0.0.1").join("rt.json");
    let original = std::fs::read_to_string(&path).unwrap();
    for tier in ["http", "page"] {
        let mut flow: Value = serde_json::from_str(&original).unwrap();
        for step in flow["steps"].as_array_mut().unwrap() {
            for req in step["requests"].as_array_mut().unwrap() {
                if req["id"] == add_id.as_str() {
                    req["tier"] = json!(tier);
                }
            }
        }
        std::fs::write(&path, serde_json::to_string(&flow).unwrap()).unwrap();
        // (route limited to, whether the mock answers the write); Chrome
        // reports the in-page fetch() as an XHR to request interception
        for (limit, mocked) in [("fetch", false), ("xhr", true)] {
            assert_success(
                &exec(
                    &run(
                        &mut n,
                        json!({
                            "action": "route",
                            "url": "*/api/cart",
                            "resourceType": limit,
                            "response": { "status": 200, "body": "{\"cart\":[7]}" },
                        }),
                    ),
                    &mut state,
                )
                .await,
            );
            let before = fx.hits("POST /api/cart");
            let out = exec(
                &run(
                    &mut n,
                    json!({ "action": "flow_run", "name": "rt", "params": {}, "allowWrite": "all" }),
                ),
                &mut state,
            )
            .await;
            assert_eq!(out["data"]["ok"], true, "{tier} {limit}: {out}");
            assert_eq!(
                fx.hits("POST /api/cart"),
                before + usize::from(!mocked),
                "{tier} tier, route limited to {limit}: {out}"
            );
            assert_success(
                &exec(
                    &run(&mut n, json!({ "action": "unroute", "url": "*/api/cart" })),
                    &mut state,
                )
                .await,
            );
        }
    }
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}
