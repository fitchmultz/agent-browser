use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_test_environment, firefox_title, launch_firefox, required_firefox_binary,
};

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_headers_requests_and_har() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let har_path = tmp.path().join("session.har");
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    for action in ["requests", "har_start"] {
        let cmd = json!({ "id": action, "action": action });
        assert_success(&firefox_command(&mut state, cmd).await);
    }
    assert_success(
        &firefox_command(
            &mut state,
            json!({
                "id": "open", "action": "navigate", "url": fixture.url,
                "headers": { "X-Scoped-Test": "first-only" }
            }),
        )
        .await,
    );
    let scoped = |value: &Value| {
        value["headers"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-scoped-test"))
            .map(|(_, value)| value.clone())
    };
    let same = firefox_eval(&mut state, "fetch('/echo').then(r => r.json())").await;
    assert_eq!(scoped(&same), Some(json!("first-only")), "{same}");
    let cross = format!("fetch('{}/echo').then(r => r.json())", fixture.other);
    let other = firefox_eval(&mut state, &cross).await;
    assert_eq!(scoped(&other), None, "{other}");

    firefox_eval(
        &mut state,
        "fetch('/har-post', {method: 'POST', body: 'payload'}).then(r => r.text()).then(text => { document.title = text; }); true",
    )
    .await;
    let body = firefox_command(
        &mut state,
        json!({ "id": "body", "action": "responsebody", "url": "har-post", "timeout": 5000 }),
    )
    .await;
    assert_success(&body);
    assert_eq!(get_data(&body)["body"], "ok");
    assert_eq!(get_data(&body)["status"], 200);
    assert_eq!(firefox_title(&mut state).await, "ok");

    let listed = firefox_command(
        &mut state,
        json!({ "id": "listed", "action": "requests", "filter": "/har-post" }),
    )
    .await;
    assert_success(&listed);
    let tracked = get_data(&listed)["requests"].as_array().unwrap();
    let posted = tracked.iter().find(|request| request["method"] == "POST");
    let posted = posted.unwrap_or_else(|| panic!("the POST is not listed: {listed}"));
    assert_eq!(posted["status"], 200);
    assert_eq!(posted["postData"], "payload");
    let detail = firefox_command(
        &mut state,
        json!({ "id": "detail", "action": "request_detail", "requestId": posted["requestId"] }),
    )
    .await;
    assert_success(&detail);
    assert_eq!(get_data(&detail)["method"], "POST");
    assert_eq!(get_data(&detail)["status"], 200);
    assert_eq!(get_data(&detail)["postData"], "payload");
    assert_eq!(get_data(&detail)["responseBody"], "ok");

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "stop", "action": "har_stop", "path": har_path.to_str().unwrap() }),
        )
        .await,
    );
    let har: Value = serde_json::from_slice(&std::fs::read(&har_path).unwrap()).unwrap();
    let entry = har["log"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["request"]["url"] == format!("{}har-post", fixture.url))
        .unwrap_or_else(|| panic!("the POST is missing from the HAR: {har}"));
    assert_eq!(entry["request"]["method"], "POST");
    assert_eq!(entry["response"]["status"], 200);
    assert_eq!(entry["request"]["postData"]["text"], "payload");
    assert_eq!(entry["response"]["content"]["text"], "ok");
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_networkidle_is_scoped_to_the_active_tab() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pending_url = format!("http://{}/pending", listener.local_addr().unwrap());
    let (started, accepted) = tokio::sync::oneshot::channel();
    let pending = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        assert!(stream.read(&mut buf).await.unwrap() > 0);
        let _ = started.send(());
        while stream.read(&mut buf).await.unwrap_or(0) != 0 {}
    });
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        &format!("window.pollController = new AbortController(); fetch('{pending_url}', {{mode:'no-cors', signal:pollController.signal}}).catch(() => {{}}); true"),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), accepted)
        .await
        .unwrap()
        .unwrap();
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"new", "action":"tab_new", "url":fixture.url}),
        )
        .await,
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"idle", "action":"waitforloadstate", "state":"networkidle", "timeout":1500}),
        )
        .await,
    );
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"switch", "action":"tab_switch", "tabId":"t1"}),
        )
        .await,
    );
    let busy = firefox_command(
        &mut state,
        json!({"id":"busy", "action":"waitforloadstate", "state":"networkidle", "timeout":700}),
    )
    .await;
    assert_eq!(busy["success"], false, "{busy}");
    firefox_eval(&mut state, "pollController.abort(); true").await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({"id":"aborted", "action":"waitforloadstate", "state":"networkidle", "timeout":2000}),
        )
        .await,
    );
    firefox_close(&mut state).await;
    pending.abort();
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_navigate_networkidle_waits_for_delayed_request() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    let routed = firefox_command(
        &mut state,
        json!({
            "id": "route",
            "action": "route",
            "url": "**/networkidle",
            "response": {
                "contentType": "text/html",
                "body": "<script>fetch('/har-post', {method:'POST'}).then(() => { document.title = 'request-complete'; })</script>"
            }
        }),
    )
    .await;
    assert_success(&routed);
    let target = format!("{}networkidle", fixture.url);
    let resp = firefox_command(
        &mut state,
        json!({
            "id": "networkidle",
            "action": "navigate",
            "url": target,
            "waitUntil": "networkidle",
            "timeout": 5000
        }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["title"], "request-complete");
    assert!(fixture.hit_count("/har-post") > 0);

    let resp = firefox_command(
        &mut state,
        json!({
            "id": "networkidle-timeout",
            "action": "navigate",
            "url": target,
            "waitUntil": "networkidle",
            "timeout": 50
        }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    let error = resp["error"].as_str().unwrap_or("").to_lowercase();
    assert!(
        error.contains("timeout") || error.contains("timed out"),
        "{resp}"
    );
    firefox_close(&mut state).await;
}

/// PR3: allowed-domains blocks a cross-origin worker fetch and a WebSocket.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_allowed_domains_block_worker_and_websocket() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({ "allowedDomains": ["localhost"] })).await;
    let file = firefox_command(
        &mut state,
        json!({ "id": "file", "action": "navigate", "url": "file:///etc/hosts" }),
    )
    .await;
    assert_eq!(file["success"], false, "{file}");
    let blank = firefox_command(
        &mut state,
        json!({ "id": "blank", "action": "navigate", "url": "about:blank" }),
    )
    .await;
    assert_eq!(blank["success"], true, "{blank}");
    let target = json!({ "id": "tab", "action": "tab_new", "url": &fixture.other });
    assert_eq!(firefox_command(&mut state, target).await["success"], false);
    firefox_open(&mut state, &fixture.url).await;

    let own = format!("runWorker('{}hit')", fixture.url);
    assert_eq!(firefox_eval(&mut state, &own).await, json!("ok"));
    assert!(
        fixture.hit_count("/hit") > 0,
        "allowed origin must be reachable"
    );

    let worker = format!("runWorker('{}/hit')", fixture.other);
    assert_eq!(firefox_eval(&mut state, &worker).await, json!("blocked"));
    let socket = format!(
        "runSocket('{}/ws')",
        fixture.other.replace("http://", "ws://")
    );
    assert_ne!(firefox_eval(&mut state, &socket).await, json!("open"));
    let other_port = fixture.other.rsplit(':').next().unwrap();
    assert_eq!(
        fixture.hit_count(&format!("{other_port}/hit"))
            + fixture.hit_count(&format!("{other_port}/ws")),
        0,
        "blocked requests must never reach the disallowed origin"
    );

    for url in [
        format!("{}/blocked-open", fixture.other),
        "file:///etc/hosts".to_string(),
    ] {
        let resp = firefox_command(
            &mut state,
            json!({ "id": "nav", "action": "navigate", "url": url }),
        )
        .await;
        assert!(resp["error"].as_str().is_some(), "{resp}");
        let resp = firefox_command(
            &mut state,
            json!({ "id": "tab", "action": "tab_new", "url": url }),
        )
        .await;
        assert!(resp["error"].as_str().is_some(), "{resp}");
    }
    assert_eq!(fixture.hit_count("/blocked-open"), 0);
    firefox_close(&mut state).await;
}

/// PR3: console and page errors are recorded, a route serves its mock until unrouted, and offline blocks fetches.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_console_route_and_offline() {
    async fn send(state: &mut DaemonState, action: &str, args: Value) -> Value {
        let mut command = json!({ "id": action, "action": action });
        command
            .as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        firefox_command(state, command).await
    }
    let recorded = |response: &Value, key: &str, marker: &str| {
        get_data(response)[key].as_array().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.to_string().contains(marker))
        })
    };
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    firefox_eval(
        &mut state,
        "console.log('firefox-console-probe'); setTimeout(() => { throw new Error('firefox-error-probe'); }, 0); true",
    )
    .await;
    let (messages, errors) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let messages = send(&mut state, "console", json!({})).await;
            let errors = send(&mut state, "errors", json!({})).await;
            if recorded(&messages, "messages", "firefox-console-probe")
                && recorded(&errors, "errors", "firefox-error-probe")
            {
                break (messages, errors);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("console and page errors must arrive");
    let logged = get_data(&messages)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["text"]
                .as_str()
                .unwrap_or("")
                .contains("firefox-console-probe")
        })
        .unwrap_or_else(|| panic!("{messages}"));
    assert_eq!(logged["type"], "log");
    assert!(
        recorded(&errors, "errors", "firefox-error-probe"),
        "{errors}"
    );

    let fetch_api = "fetch('/api', {cache: 'no-store'}).then(r => r.text())";
    assert_eq!(firefox_eval(&mut state, fetch_api).await, json!("real"));
    let served = fixture.hit_count("/api");
    assert_success(
        &send(
            &mut state,
            "route",
            json!({ "url": "**/api", "response": { "body": "mocked" } }),
        )
        .await,
    );
    assert_eq!(firefox_eval(&mut state, fetch_api).await, json!("mocked"));
    assert_eq!(
        fixture.hit_count("/api"),
        served,
        "a mock must not reach the server"
    );
    assert_success(&send(&mut state, "unroute", json!({ "url": "**/api" })).await);
    assert_eq!(firefox_eval(&mut state, fetch_api).await, json!("real"));
    assert!(
        fixture.hit_count("/api") > served,
        "an unrouted fetch must reach the server"
    );

    assert_success(&send(&mut state, "offline", json!({ "offline": true })).await);
    assert_eq!(
        firefox_eval(&mut state, "navigator.onLine").await,
        json!(false)
    );
    let served = fixture.hit_count("/api");
    let blocked = "fetch('/api', {cache: 'no-store'}).then(() => 'served', () => 'blocked')";
    assert_eq!(firefox_eval(&mut state, blocked).await, json!("blocked"));
    assert_eq!(
        fixture.hit_count("/api"),
        served,
        "an offline fetch must not reach the server"
    );
    assert_success(&send(&mut state, "offline", json!({ "offline": false })).await);
    assert_eq!(firefox_eval(&mut state, fetch_api).await, json!("real"));
    assert!(
        fixture.hit_count("/api") > served,
        "fetches resume once online"
    );
    firefox_close(&mut state).await;
}
