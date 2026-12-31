use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

use crate::native::actions::{execute_command, DaemonState};

use super::super::{assert_success, get_data};
use super::{read_request_head, LazyServer};

const OBSERVE_FIXTURE_PAGE: &str = "<!doctype html><title>Observe fixture</title>\
<button id=\"post\">Post</button><button id=\"fail\">Fail</button>\
<ul id=\"comments\"></ul>\
<script>\
document.getElementById('post').addEventListener('click', () => {\
  fetch('/api/comment', { method: 'POST' }).then(() => {\
    const item = document.createElement('li');\
    item.textContent = 'posted';\
    document.getElementById('comments').appendChild(item);\
  });\
});\
document.getElementById('fail').addEventListener('click', () => {\
  fetch('/api/fail').catch(() => {});\
  throw new Error('boom from the click handler');\
});\
</script>";

/// A page whose own load starts the slow POST and then adds an interactive
/// control, so the very first observed command on a freshly launched browser has
/// work to settle and a DOM change the snapshot can prove.
const OBSERVE_COLD_PAGE: &str = "<!doctype html><title>Observe cold</title>\
<button id=\"post\">Post</button><div id=\"comments\"></div>\
<script>\
window.addEventListener('load', () => {\
  fetch('/api/comment', { method: 'POST' }).then(() => {\
    const loaded = document.createElement('button');\
    loaded.id = 'loaded';\
    loaded.textContent = 'Loaded Data';\
    document.getElementById('comments').appendChild(loaded);\
  });\
});\
</script>";

struct ObserveFixture {
    base_url: String,
    posts: Arc<AtomicUsize>,
    /// Aborts the accept loop and its connections when the test ends.
    _server: LazyServer,
}

/// Serves the observe fixture, a slow POST that counts itself, and a failing GET.
async fn start_observe_fixture_server() -> ObserveFixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = posts.clone();
    let handle = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    connections.spawn(serve_observe_fixture(stream, counter.clone()));
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    });
    ObserveFixture {
        base_url,
        posts,
        _server: LazyServer(handle),
    }
}

async fn serve_observe_fixture(mut stream: tokio::net::TcpStream, posts: Arc<AtomicUsize>) {
    let request = read_request_head(&mut stream).await;
    let mut request_line = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let method = request_line.next().unwrap_or_default();
    let path = request_line.next().unwrap_or("/");
    let (status, body) = match (method, path) {
        ("POST", "/api/comment") => {
            posts.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(tokio::time::Duration::from_millis(600)).await;
            ("200 OK", "ok".to_string())
        }
        ("GET", "/api/fail") => ("500 Internal Server Error", "nope".to_string()),
        ("GET", "/cold.html") => ("200 OK", OBSERVE_COLD_PAGE.to_string()),
        ("GET", "/") => ("200 OK", OBSERVE_FIXTURE_PAGE.to_string()),
        _ => ("404 Not Found", "not found".to_string()),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

#[tokio::test]
#[ignore]
async fn e2e_observe_waits_for_async_fetch_before_snapshot() {
    let fixture = start_observe_fixture_server().await;
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": fixture.base_url }),
            &mut state,
        )
        .await,
    );
    // A first delta snapshot becomes the baseline the observation continues, and
    // it keeps text-only nodes so the fetched row is part of the tree.
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "snapshot", "delta": true }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "4", "action": "click", "selector": "#post", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let observation = &get_data(&resp)["observation"];
    assert_eq!(
        fixture.posts.load(Ordering::SeqCst),
        1,
        "the server must have handled the POST the click started: {resp}"
    );
    assert_eq!(observation["network"]["settled"], true, "{resp}");
    assert!(
        observation["network"]["requests"].as_u64().unwrap_or(0) >= 1,
        "the settle step must report the request it waited on: {resp}"
    );
    assert!(
        observation.to_string().contains("posted"),
        "the delta must include the row the fetch rendered: {resp}"
    );
    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_reports_failed_fetch_and_page_error() {
    let fixture = start_observe_fixture_server().await;
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": fixture.base_url }),
            &mut state,
        )
        .await,
    );

    let resp = execute_command(
        &json!({ "id": "3", "action": "click", "selector": "#fail", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let network = &get_data(&resp)["observation"]["network"];
    let failed = network["failed"].as_array().cloned().unwrap_or_default();
    assert!(
        failed.iter().any(|entry| entry["status"] == 500
            && entry["url"]
                .as_str()
                .is_some_and(|url| url.contains("/api/fail"))),
        "{resp}"
    );
    let errors = network["pageErrors"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        errors
            .iter()
            .any(|error| error.as_str().is_some_and(|text| text.contains("boom"))),
        "{resp}"
    );
    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

/// A cold `open` has no browser until the command itself launches one, so its
/// observation tap has to open after that implicit launch, before the action.
#[tokio::test]
#[ignore]
async fn e2e_observe_first_command_after_implicit_launch_settles() {
    let fixture = start_observe_fixture_server().await;
    let mut state = DaemonState::new();
    assert!(state.browser.is_none());

    let resp = execute_command(
        &json!({
            "id": "1",
            "action": "navigate",
            "url": format!("{}cold.html", fixture.base_url),
            "headless": true,
            "observe": true,
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        fixture.posts.load(Ordering::SeqCst),
        1,
        "the page must have started its own POST: {resp}"
    );
    let network = &get_data(&resp)["observation"]["network"];
    assert_eq!(network["settled"], true, "{resp}");
    assert!(
        network["requests"].as_u64().unwrap_or(0) >= 1,
        "an implicit launch must not lose the observation tap: {resp}"
    );
    assert!(
        network["waitedMs"].as_u64().unwrap_or(0) > 0,
        "the observation must have waited for the page's own request: {resp}"
    );
    // The cold command's own snapshot, not a later read, holds the fetched DOM.
    assert!(
        observe_data(&resp)["snapshot"]
            .to_string()
            .contains("Loaded Data"),
        "the observation snapshot must include the control the fetch added: {resp}"
    );
    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}

fn observe_data(resp: &Value) -> &Value {
    resp.get("data")
        .and_then(|data| data.get("observation"))
        .unwrap_or_else(|| panic!("no observation in {resp}"))
}

#[tokio::test]
#[ignore]
async fn e2e_observe_click_twice_and_revision_continuity() {
    // The page is large enough that the change is a delta, not a full fallback.
    let items: String = (1..=30)
        .map(|i| format!("<li><button>Item {i}</button></li>"))
        .collect();
    let html = format!(
        "<!doctype html><title>observe</title><ul>{items}</ul>{}",
        "<button id='next' onclick=\"this.textContent = this.textContent === 'Click' ? 'Clicked once' : 'Click'\">Click</button>"
    );
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await,
    );

    let first = execute_command(
        &json!({ "id": "3", "action": "click", "selector": "#next", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&first);
    let snapshot = &observe_data(&first)["snapshot"];
    assert_eq!(snapshot["kind"], "full", "{first}");
    assert_eq!(snapshot["revision"], 1, "{first}");

    let second = execute_command(
        &json!({ "id": "4", "action": "click", "selector": "#next", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&second);
    let snapshot = &observe_data(&second)["snapshot"];
    assert_eq!(snapshot["kind"], "delta", "{second}");
    assert_eq!(snapshot["baseRevision"], 1, "{second}");
    assert_eq!(snapshot["revision"], 2, "{second}");

    // The next explicit delta snapshot continues the observation's series (O7).
    let follow = execute_command(
        &json!({ "id": "5", "action": "snapshot", "delta": true, "interactive": true }),
        &mut state,
    )
    .await;
    assert_success(&follow);
    assert_eq!(
        get_data(&follow)["snapshot"]["baseRevision"],
        2,
        "{}",
        get_data(&follow)
    );

    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_dialog_skipped_without_snapshot() {
    let html = "<!doctype html><button id='ask' onclick=\"confirm('leave?')\">Ask</button>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await,
    );

    let click = execute_command(
        &json!({
            "id": "3",
            "action": "click",
            "selector": "#ask",
            "observe": true,
            "settings": { "no-auto-dialog": true }
        }),
        &mut state,
    )
    .await;
    assert_success(&click);
    assert_eq!(get_data(&click)["dialogOpened"], true, "{click}");
    assert_eq!(observe_data(&click)["skipped"], "dialog", "{click}");
    assert!(
        observe_data(&click).get("snapshot").is_none(),
        "a dialog reply must not carry a snapshot: {click}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "dialog", "response": "dismiss" }),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_failed_click_has_no_observation() {
    let html = "<!doctype html><button id='go'>Go</button>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await,
    );

    let failed = execute_command(
        &json!({ "id": "3", "action": "click", "selector": "#missing", "observe": true }),
        &mut state,
    )
    .await;
    assert_eq!(failed["success"], false, "{failed}");
    assert!(
        failed
            .get("data")
            .and_then(|data| data.get("observation"))
            .is_none(),
        "a failed action must not carry an observation: {failed}"
    );

    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_wait_text_returns_delta() {
    // Enough fixed rows that the late result still yields a delta, not a full fallback.
    let items: String = (1..=30)
        .map(|i| format!("<li><button>Item {i}</button></li>"))
        .collect();
    let html = format!(
        "<!doctype html><title>wait</title><ul>{items}</ul><input id='q'><script>\
         document.getElementById('q').addEventListener('input', () => {{\
           setTimeout(() => {{\
             const results = document.createElement('div');\
             results.id = 'results';\
             results.innerHTML = '<button id=\"item\">Result Alpha</button>';\
             document.body.appendChild(results);\
           }}, 300);\
         }});\
         </script>"
    );
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await,
    );

    let baseline = execute_command(
        &json!({ "id": "3", "action": "snapshot", "delta": true, "interactive": true }),
        &mut state,
    )
    .await;
    assert_success(&baseline);
    assert_eq!(get_data(&baseline)["snapshot"]["revision"], 1, "{baseline}");
    assert!(
        !get_data(&baseline)["snapshot"]["tree"]
            .as_str()
            .unwrap_or_default()
            .contains("Result Alpha"),
        "the baseline must be recorded before the result appears: {baseline}"
    );

    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "fill", "selector": "#q", "value": "alpha" }),
            &mut state,
        )
        .await,
    );

    let waited = execute_command(
        &json!({ "id": "5", "action": "wait", "text": "Result Alpha", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&waited);
    let snapshot = &observe_data(&waited)["snapshot"];
    assert_eq!(snapshot["kind"], "delta", "{waited}");
    assert_eq!(snapshot["baseRevision"], 1, "{waited}");
    assert!(
        snapshot.to_string().contains("Result Alpha"),
        "the delta must carry the element the wait observed: {waited}"
    );

    let missing = execute_command(
        &json!({
            "id": "6",
            "action": "wait",
            "text": "NeverAppears",
            "timeout": 200,
            "observe": true
        }),
        &mut state,
    )
    .await;
    assert_eq!(missing["success"], false, "{missing}");
    let error = missing
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    assert!(
        error.contains("timeout") || error.contains("timed out"),
        "the failed wait must report its timeout: {missing}"
    );
    assert!(
        missing
            .get("data")
            .and_then(|data| data.get("observation"))
            .is_none(),
        "a failed wait must not carry an observation: {missing}"
    );

    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_flow_does_not_record_observation() {
    let html =
        "<!doctype html><button id='next' onclick=\"this.textContent='Done'\">Click</button>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await,
    );

    state.flow.begin_capture(None);
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "click", "selector": "#next" }),
            &mut state,
        )
        .await,
    );
    let plain = execute_command(&json!({ "id": "4", "action": "flow_steps" }), &mut state).await;
    assert_success(&plain);
    let plain_steps = get_data(&plain)["steps"]
        .as_array()
        .expect("flow steps")
        .len();

    // The same click with an observation records the same number of steps (O5).
    state.flow.begin_capture(None);
    let observed = execute_command(
        &json!({ "id": "5", "action": "click", "selector": "#next", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&observed);
    observe_data(&observed);
    let observed_steps =
        execute_command(&json!({ "id": "6", "action": "flow_steps" }), &mut state).await;
    assert_success(&observed_steps);
    let observed_steps = get_data(&observed_steps)["steps"]
        .as_array()
        .expect("flow steps")
        .len();

    assert_eq!(plain_steps, 1, "{plain}");
    assert_eq!(
        observed_steps, plain_steps,
        "an observation must not record a flow step: {observed_steps}"
    );

    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_navigate_and_frame_full() {
    let html = concat!(
        "<!doctype html><button id='go'>Go</button>",
        "<iframe id='f' srcdoc=\"<button id='inner'>Inner</button>\"></iframe>"
    );
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    let nav = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url, "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&nav);
    assert_eq!(observe_data(&nav)["snapshot"]["kind"], "full", "{nav}");

    // A baseline at this URL: without `full`, the framed observation would be a delta.
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "snapshot", "delta": true, "interactive": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "frame", "selector": "#f" }),
            &mut state,
        )
        .await,
    );
    assert!(
        state.active_frame_id.is_some(),
        "the frame command must select a frame"
    );

    let scoped = execute_command(
        &json!({ "id": "5", "action": "click", "selector": "#inner", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&scoped);
    let observation = observe_data(&scoped);
    let tree = observation["snapshot"]
        .as_str()
        .unwrap_or_else(|| panic!("a frame-scoped observation is a plain full tree: {scoped}"));
    assert!(tree.contains("Inner"), "{scoped}");
    assert!(observation.get("origin").is_some(), "{scoped}");

    // Leaving the frame, the tab's delta baseline is still the one the explicit
    // snapshot recorded: the frame observation moved no revision (O8b).
    state.active_frame_id = None;
    let follow = execute_command(
        &json!({ "id": "6", "action": "snapshot", "delta": true, "interactive": true }),
        &mut state,
    )
    .await;
    assert_success(&follow);
    assert_eq!(
        get_data(&follow)["snapshot"]["baseRevision"],
        2,
        "the frame observation must not clobber the tab baseline: {}",
        get_data(&follow)
    );

    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_observe_frame_drops_tab_baseline_selector() {
    let html = concat!(
        "<!doctype html><div id='app'><button id='go'>Go</button></div>",
        "<iframe id='f' srcdoc=\"<button id='inner'>Inner</button>\"></iframe>"
    );
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "navigate", "url": url }),
            &mut state,
        )
        .await,
    );
    // Establish a selector-scoped tab baseline (`#app` does not exist inside `#f`).
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "snapshot", "delta": true, "interactive": true, "selector": "#app" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "4", "action": "frame", "selector": "#f" }),
            &mut state,
        )
        .await,
    );

    let scoped = execute_command(
        &json!({ "id": "5", "action": "click", "selector": "#inner", "observe": true }),
        &mut state,
    )
    .await;
    assert_success(&scoped);
    let observation = observe_data(&scoped);
    assert!(
        observation.get("error").is_none(),
        "tab selector #app must not be replayed inside the frame: {scoped}"
    );
    let tree = observation["snapshot"]
        .as_str()
        .unwrap_or_else(|| panic!("expected plain full frame tree: {scoped}"));
    assert!(tree.contains("Inner"), "{scoped}");

    state.active_frame_id = None;
    let follow = execute_command(
        &json!({ "id": "6", "action": "snapshot", "delta": true, "interactive": true, "selector": "#app" }),
        &mut state,
    )
    .await;
    assert_success(&follow);
    assert_eq!(get_data(&follow)["snapshot"]["baseRevision"], 1, "{follow}");

    assert_success(&execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await);
}
