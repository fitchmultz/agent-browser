use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_error_code, assert_success, get_data};
use super::super::{binding_test_env, http_response, read_http_request};
use super::{
    poppy_forbidden_target, poppy_site, run_poppy_join, run_poppy_join_with, PoppyJoinPage,
    PublicAddressForTest, POPPY_FORM,
};

#[tokio::test]
#[ignore]
async fn e2e_poppy_join_refuses_ignore_https_errors_and_external_proxy() {
    // Both settings are refused before discovery, so no endpoint has to exist.
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({
            "id": "1", "action": "launch", "headless": true,
            "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    state
        .settings
        .set(crate::session_settings::Key::IgnoreHttpsErrors, json!(true));
    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "poppy_join",
            "url": "http://127.0.0.1:1/",
            "authorizer": "true",
        }),
        &mut state,
    )
    .await;
    assert_error_code(&resp, "join_failed");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("--ignore-https-errors"),
        "{resp}"
    );

    state.settings.set(
        crate::session_settings::Key::IgnoreHttpsErrors,
        json!(false),
    );
    state.settings.set(
        crate::session_settings::Key::Proxy,
        json!("http://127.0.0.1:9"),
    );
    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "poppy_join",
            "url": "http://127.0.0.1:1/",
            "authorizer": "true",
        }),
        &mut state,
    )
    .await;
    assert_error_code(&resp, "join_failed");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("--proxy"),
        "{resp}"
    );

    state
        .settings
        .set(crate::session_settings::Key::Proxy, json!(null));
    state.settings.set(
        crate::session_settings::Key::Args,
        json!(["--host-resolver-rules=MAP app.example.com 127.0.0.1"]),
    );
    let resp = execute_command(
        &json!({
            "id": "4",
            "action": "poppy_join",
            "url": "http://127.0.0.1:1/",
            "authorizer": "true",
        }),
        &mut state,
    )
    .await;
    assert_error_code(&resp, "join_failed");
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("--host-resolver-rules"),
        "{resp}"
    );

    let _ = execute_command(&json!({ "id": "9", "action": "close" }), &mut state).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_keeps_the_local_testing_exception() {
    let target = poppy_forbidden_target().await;
    let (origin, site) = poppy_site(
        "127.0.0.1:0",
        PoppyJoinPage::Html(POPPY_FORM.to_string()),
        format!("{}/after", target.origin),
    )
    .await;
    let resp = run_poppy_join(&origin).await;
    site.abort();
    target.server.abort();
    assert_success(&resp);
    assert_eq!(get_data(&resp)["joined"], true);
    assert_eq!(get_data(&resp)["url"], format!("{}/after", target.origin));
    assert!(target.requests.load(Ordering::SeqCst) >= 1, "{resp}");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_binding_flood_does_not_hang_subsequent_commands() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let flood_page = format!(
        r#"{POPPY_FORM}<script>
        function flood() {{
            for (let i = 0; i < 4000; i++) {{
                if (typeof window.__agentBrowserPoppyNet === 'function') {{
                    window.__agentBrowserPoppyNet(JSON.stringify({{
                        api: 'WebSocket',
                        url: 'wss://flood-' + i + '.invalid/ws'
                    }}));
                }}
            }}
        }}
        flood();
        setInterval(flood, 10);
        </script>"#
    );
    let (origin, site) = poppy_site(
        "[::1]:0",
        PoppyJoinPage::Html(flood_page),
        "/done".to_string(),
    )
    .await;

    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({
            "id": "1", "action": "launch", "headless": true,
            "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let started = std::time::Instant::now();
    let join_resp = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        execute_command(
            &json!({
                "id": "2",
                "action": "poppy_join",
                "url": origin,
                "authorizer": "echo '{\"signed_in\":true}'",
                "timeout": 2000,
            }),
            &mut state,
        ),
    )
    .await
    .expect("poppy_join hung beyond deadline under binding flood");
    let join_elapsed = started.elapsed();

    assert!(
        state.browser.is_none(),
        "the flooded failed join kills the browser"
    );
    assert!(
        state.poppy_guard.read().await.is_none(),
        "quarantine: {:?}",
        state.poppy_quarantine_error
    );

    // The daemon stays responsive: a fresh launch after the failed join works.
    let relink_started = std::time::Instant::now();
    let relink = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        execute_command(
            &json!({
                "id": "3", "action": "launch", "headless": true,
                "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
            }),
            &mut state,
        ),
    )
    .await
    .expect("relaunch hung after flooded join");
    let relink_elapsed = relink_started.elapsed();

    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    site.abort();

    assert_error_code(&join_resp, "request_blocked");
    assert!(
        join_elapsed < std::time::Duration::from_secs(5),
        "join took too long under flood: {join_elapsed:?}"
    );
    assert_success(&relink);
    assert!(
        relink_elapsed < std::time::Duration::from_secs(5),
        "relaunch took too long: {relink_elapsed:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_unload_keepalive_and_beacon_on_failed_join() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let page = format!(
        r#"{POPPY_FORM}<script>
        function exfil() {{
            try {{
                fetch('{0}/keepalive', {{ method: 'POST', body: 'leak', keepalive: true }});
            }} catch (_) {{}}
            try {{
                navigator.sendBeacon('{0}/beacon', 'leak');
            }} catch (_) {{}}
        }}
        window.addEventListener('pagehide', exfil);
        window.addEventListener('unload', exfil);
        </script>"#,
        target.origin
    );
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;

    let resp = run_poppy_join_with(&origin, r#"echo '{"error":"user_denied"}'; exit 1"#).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    site.abort();
    target.server.abort();

    assert_error_code(&resp, "user_denied");
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_closes_stalled_failed_page_fail_closed() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    // Stall in beforeunload for 2.8s (> CLEANUP_TIMEOUT = 2s) so
    // Page.navigate("about:blank") times out, then immediately attempt a fetch
    // to 127.0.0.1 once the busy loop finishes.
    let page = format!(
        r#"{POPPY_FORM}<script>
        window.addEventListener('beforeunload', () => {{
            const end = Date.now() + 2800;
            while (Date.now() < end) {{}}
            fetch('{0}/after-cleanup-timeout').catch(() => {{}});
        }});
        </script>"#,
        target.origin
    );
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;

    let mut state = DaemonState::new();
    let launch = execute_command(
        &json!({
            "id": "1", "action": "launch", "headless": true,
            "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
        }),
        &mut state,
    )
    .await;
    assert_success(&launch);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "poppy_join",
            "url": origin,
            "authorizer": r#"sleep 0.4; echo '{"error":"user_denied"}'; exit 1"#,
        }),
        &mut state,
    )
    .await;

    // A page that stalls in beforeunload is killed with the browser, so it can
    // never finish its unguarded fetch.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

    site.abort();
    target.server.abort();

    assert_error_code(&resp, "user_denied");
    assert!(
        state.browser.is_none(),
        "a failed join must close the browser, stalled page or not"
    );
    assert!(
        state.poppy_guard.read().await.is_none(),
        "the guard clears once the browser is confirmed closed: {:?}",
        state.poppy_quarantine_error
    );
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_failed_join_closes_the_browser_and_clears_the_guard() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let (origin, site) = poppy_site(
        "[::1]:0",
        PoppyJoinPage::Html(POPPY_FORM.to_string()),
        "/done".to_string(),
    )
    .await;

    let mut state = DaemonState::new();
    let launch = execute_command(
        &json!({
            "id": "1", "action": "launch", "headless": true,
            "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
        }),
        &mut state,
    )
    .await;
    assert_success(&launch);
    assert!(state.browser.is_some());

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "poppy_join",
            "url": origin,
            "authorizer": r#"echo '{"error":"user_denied"}'; exit 1"#,
        }),
        &mut state,
    )
    .await;

    site.abort();

    assert_error_code(&resp, "user_denied");
    assert!(
        state.browser.is_none(),
        "a failed join must kill the owned browser"
    );
    assert!(
        state.poppy_guard.read().await.is_none(),
        "the guard clears after the browser is confirmed closed"
    );
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("closed the browser because a join page did not unload"),
        "{resp}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_refuses_external_cdp_browser() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let site = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut stream).await;
            let response = http_response("404 Not Found", "", "");
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    // Launch a separate Chrome instance to simulate an external --cdp browser.
    let (guard, _sock_dir) = binding_test_env();
    guard.set("AGENT_BROWSER_SESSION", "poppy-external-host");
    let mut external = DaemonState::new();
    let ext_launch = execute_command(
        &json!({
            "id": "1", "action": "launch", "headless": true,
            "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
        }),
        &mut external,
    )
    .await;
    assert_success(&ext_launch);
    let port: u16 = external
        .browser
        .as_ref()
        .unwrap()
        .chrome_host_port()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    guard.set("AGENT_BROWSER_SESSION", "poppy-external-client");
    let mut state = DaemonState::new();
    let attach = execute_command(
        &json!({ "id": "2", "action": "launch", "cdpPort": port }),
        &mut state,
    )
    .await;
    assert_success(&attach);

    let resp = execute_command(
        &json!({
            "id": "3",
            "action": "poppy_join",
            "url": origin,
            "authorizer": "echo '{\"signed_in\":true}'",
        }),
        &mut state,
    )
    .await;

    let _ = execute_command(&json!({ "id": "98", "action": "close" }), &mut state).await;
    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut external).await;
    site.abort();

    assert_error_code(&resp, "browser_not_owned");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "poppy join must not touch the Company server on an external browser: {resp}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_and_cleans_service_worker_on_failed_join() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;

    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let origin = format!("http://{host}");
    let discovery = json!({
        "protocol_version": "1.0",
        "organization": { "domain": host },
        "web": { "browser_session_endpoint": format!("{origin}/join") },
    })
    .to_string();
    let join_html = format!(
        "{POPPY_FORM}<script>navigator.serviceWorker.register('/sw.js').catch(() => {{}});</script>"
    );
    let sw_js = format!(
        r#"
        self.addEventListener('install', () => self.skipWaiting());
        self.addEventListener('activate', (e) => {{
            e.waitUntil(self.clients.claim());
            setInterval(() => {{ fetch('{0}/from-sw').catch(() => {{}}); }}, 80);
        }});
        setInterval(() => {{ fetch('{0}/from-sw-top').catch(() => {{}}); }}, 80);
        "#,
        target.origin
    );
    let site = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let request = read_http_request(&mut stream).await;
            let response = if request.starts_with("GET /.well-known/poppy.json ") {
                http_response("200 OK", "Content-Type: application/json\r\n", &discovery)
            } else if request.starts_with("GET /join ") {
                http_response("200 OK", "Content-Type: text/html\r\n", &join_html)
            } else if request.starts_with("GET /sw.js ") {
                http_response("200 OK", "Content-Type: application/javascript\r\n", &sw_js)
            } else {
                http_response("200 OK", "Content-Type: text/html\r\n", "<p>ok</p>")
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let mut state = DaemonState::new();
    let launch = execute_command(
        &json!({
            "id": "1", "action": "launch", "headless": true,
            "args": ["--webrtc-ip-handling-policy=disable_non_proxied_udp"],
        }),
        &mut state,
    )
    .await;
    assert_success(&launch);

    let resp = execute_command(
        &json!({
            "id": "2",
            "action": "poppy_join",
            "url": origin,
            "authorizer": r#"sleep 0.6; echo '{"error":"user_denied"}'; exit 1"#,
        }),
        &mut state,
    )
    .await;

    // Wait so a surviving unguarded service worker could fire background fetches.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    site.abort();
    target.server.abort();

    assert_error_code(&resp, "user_denied");
    assert!(
        state.browser.is_none(),
        "the failed join kills the browser and its service workers"
    );
    assert!(
        state.poppy_guard.read().await.is_none(),
        "quarantine: {:?}",
        state.poppy_quarantine_error
    );
    assert_eq!(
        target.connections.load(Ordering::SeqCst),
        0,
        "surviving service worker reached local target after failed join: {resp}"
    );
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
}
