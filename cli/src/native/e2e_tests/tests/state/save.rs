use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};
use crate::test_utils::EnvGuard;

use super::super::super::{assert_success, get_data};
use super::super::binding_test_env;

#[tokio::test]
#[ignore]
async fn e2e_state_management() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "https://example.com" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Set some storage
    let resp = execute_command(
        &json!({ "id": "3", "action": "storage_set", "type": "local", "key": "persist_key", "value": "persist_val" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Save state
    let tmp_state = std::env::temp_dir()
        .join("agent-browser-e2e-state.json")
        .to_string_lossy()
        .to_string();
    let resp = execute_command(
        &json!({ "id": "4", "action": "state_save", "path": &tmp_state }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert!(std::path::Path::new(&tmp_state).exists());

    // State show
    let resp = execute_command(
        &json!({ "id": "5", "action": "state_show", "path": &tmp_state }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let state_data = get_data(&resp);
    assert!(state_data.get("state").is_some());

    // State list
    let resp = execute_command(&json!({ "id": "6", "action": "state_list" }), &mut state).await;
    assert_success(&resp);
    assert!(get_data(&resp)["files"].is_array());

    // Clean up
    let _ = std::fs::remove_file(&tmp_state);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_save_state_cross_domain() {
    let mut state = DaemonState::new();

    // Launch
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Navigate to domain A and set cookie + localStorage
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "https://httpbin.org/html" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "3", "action": "cookies_set",
            "name": "domainA_cookie", "value": "from_httpbin"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "4", "action": "storage_set",
            "type": "local", "key": "domainA_key", "value": "domainA_val"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Navigate to domain B and set cookie + localStorage
    let resp = execute_command(
        &json!({ "id": "5", "action": "navigate", "url": "https://example.com" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "6", "action": "cookies_set",
            "name": "domainB_cookie", "value": "from_example"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({
            "id": "7", "action": "storage_set",
            "type": "local", "key": "domainB_key", "value": "domainB_val"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Save state (currently on example.com)
    let tmp_state = std::env::temp_dir()
        .join("agent-browser-e2e-cross-domain-state.json")
        .to_string_lossy()
        .to_string();
    let resp = execute_command(
        &json!({ "id": "8", "action": "state_save", "path": &tmp_state }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Read and verify saved state
    let saved = std::fs::read_to_string(&tmp_state).expect("State file should exist");
    let state_data: serde_json::Value = serde_json::from_str(&saved).unwrap();

    // Verify BOTH domain cookies are present
    let cookies = state_data["cookies"].as_array().unwrap();
    let has_domain_a = cookies.iter().any(|c| c["name"] == "domainA_cookie");
    let has_domain_b = cookies.iter().any(|c| c["name"] == "domainB_cookie");
    assert!(
        has_domain_a,
        "Should include cross-domain cookie from httpbin.org: {:?}",
        cookies
    );
    assert!(
        has_domain_b,
        "Should include cookie from example.com: {:?}",
        cookies
    );

    // Verify BOTH origins' localStorage are present
    let origins = state_data["origins"].as_array().unwrap();
    let has_origin_a = origins.iter().any(|o| {
        o["origin"].as_str().is_some_and(|s| s.contains("httpbin"))
            && o["localStorage"]
                .as_array()
                .is_some_and(|ls| ls.iter().any(|e| e["name"] == "domainA_key"))
    });
    let has_origin_b = origins.iter().any(|o| {
        o["origin"].as_str().is_some_and(|s| s.contains("example"))
            && o["localStorage"]
                .as_array()
                .is_some_and(|ls| ls.iter().any(|e| e["name"] == "domainB_key"))
    });
    assert!(
        has_origin_a,
        "Should include localStorage from httpbin.org origin: {:?}",
        origins
    );
    assert!(
        has_origin_b,
        "Should include localStorage from example.com origin: {:?}",
        origins
    );

    // Clean up
    let _ = std::fs::remove_file(&tmp_state);

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_state_save_with_allowed_domains_does_not_stall_or_hit_previous_origin() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let p1_hits = Arc::new(AtomicUsize::new(0));
    let p1_hits_srv = Arc::clone(&p1_hits);
    let s1 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l1.accept().await {
            let hits = Arc::clone(&p1_hits_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let body = "<!doctype html><title>p1</title>p1";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    let s2 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l2.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = "<!doctype html><title>p2</title>p2";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let env = EnvGuard::new(&["AGENT_BROWSER_ALLOWED_DOMAINS"]);
    env.set("AGENT_BROWSER_ALLOWED_DOMAINS", "127.0.0.1,localhost");

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{p1}/")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "storage_set", "type": "local", "key": "k1", "value": "v1"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "navigate", "url": format!("http://localhost:{p2}/")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "storage_set", "type": "local", "key": "k2", "value": "v2"}),
            &mut state,
        )
        .await,
    );

    let hits_before = p1_hits.load(Ordering::SeqCst);
    let tmp_dir = tempfile::tempdir().unwrap();
    let save_path = tmp_dir.path().join("state.json");
    let started = std::time::Instant::now();
    assert_success(
        &execute_command(
            &json!({"id": "6", "action": "state_save", "path": save_path.to_str().unwrap()}),
            &mut state,
        )
        .await,
    );
    let elapsed = started.elapsed();
    let hits_after = p1_hits.load(Ordering::SeqCst);

    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "state_save took {:?} with --allowed-domains",
        elapsed
    );
    assert_eq!(
        hits_after, hits_before,
        "state_save should not send HTTP requests to the previously visited origin"
    );

    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
    let origins = saved["origins"].as_array().unwrap();
    assert!(
        origins.iter().any(|o| {
            o["origin"] == format!("http://127.0.0.1:{p1}")
                && o["localStorage"]
                    .as_array()
                    .is_some_and(|ls| ls.iter().any(|e| e["name"] == "k1" && e["value"] == "v1"))
        }),
        "missing p1 storage: {origins:?}"
    );
    assert!(
        origins.iter().any(|o| {
            o["origin"] == format!("http://localhost:{p2}")
                && o["localStorage"]
                    .as_array()
                    .is_some_and(|ls| ls.iter().any(|e| e["name"] == "k2" && e["value"] == "v2"))
        }),
        "missing p2 storage: {origins:?}"
    );

    assert_success(&execute_command(&json!({"id": "99", "action": "close"}), &mut state).await);
    s1.abort();
    s2.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_save_state_includes_attached_session_origin() {
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let spawn_page = |listener: tokio::net::TcpListener, label: &'static str| {
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = format!("<!doctype html><title>{label}</title>{label}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        })
    };
    let s1 = spawn_page(l1, "host");
    let s2 = spawn_page(l2, "attached");

    let (guard, _sock_dir) = binding_test_env();
    guard.set("AGENT_BROWSER_SESSION", "save-state-host");
    let mut host = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut host,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{p1}/")}),
            &mut host,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "storage_set", "type": "local", "key": "host_k", "value": "host_v"}),
            &mut host,
        )
        .await,
    );
    let cdp_resp = execute_command(&json!({"id": "4", "action": "cdp_url"}), &mut host).await;
    assert_success(&cdp_resp);
    let ws_url = get_data(&cdp_resp)["cdpUrl"].as_str().unwrap().to_string();

    // Attached session opens origin p2 in a separate tab and stores a token there.
    guard.set("AGENT_BROWSER_SESSION", "save-state-attached");
    let mut attached = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "a1", "action": "launch", "cdpUrl": ws_url}),
            &mut attached,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "a2", "action": "tab_new", "url": format!("http://localhost:{p2}/")}),
            &mut attached,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "a3", "action": "storage_set", "type": "local", "key": "att_k", "value": "att_v"}),
            &mut attached,
        )
        .await,
    );

    // Host never navigated to localhost:p2; its save must still include it via Target.getTargets.
    let tmp_dir = tempfile::tempdir().unwrap();
    let save_path = tmp_dir.path().join("attached-state.json");
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "state_save", "path": save_path.to_str().unwrap()}),
            &mut host,
        )
        .await,
    );
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
    let origins = saved["origins"].as_array().unwrap();
    assert!(
        origins.iter().any(|o| {
            o["origin"] == format!("http://localhost:{p2}")
                && o["localStorage"].as_array().is_some_and(|ls| {
                    ls.iter()
                        .any(|e| e["name"] == "att_k" && e["value"] == "att_v")
                })
        }),
        "host save should include attached session origin p2: {origins:?}"
    );

    let _ = execute_command(&json!({"id": "98", "action": "close"}), &mut attached).await;
    let _ = execute_command(&json!({"id": "99", "action": "close"}), &mut host).await;
    s1.abort();
    s2.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_save_state_excludes_other_session_pinned_tab_origin() {
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let spawn_page = |listener: tokio::net::TcpListener, label: &'static str| {
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = format!("<!doctype html><title>{label}</title>{label}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        })
    };
    let s1 = spawn_page(l1, "host");
    let s2 = spawn_page(l2, "pinned");

    let sock_dir = tempfile::tempdir().unwrap();
    let env = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
    env.set(
        "AGENT_BROWSER_SOCKET_DIR",
        sock_dir.path().to_str().unwrap(),
    );
    std::fs::write(
        sock_dir.path().join("pinned-b.pid"),
        std::process::id().to_string(),
    )
    .unwrap();

    let mut host = DaemonState::new();
    host.session_id = "host-a".to_string();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut host,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{p1}/")}),
            &mut host,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "storage_set", "type": "local", "key": "host_k", "value": "host_v"}),
            &mut host,
        )
        .await,
    );
    let cdp_resp = execute_command(&json!({"id": "4", "action": "cdp_url"}), &mut host).await;
    assert_success(&cdp_resp);
    let ws_url = get_data(&cdp_resp)["cdpUrl"].as_str().unwrap().to_string();

    // Session B attaches to the same browser with --pin-tab on another origin.
    let mut pinned = DaemonState::new();
    pinned.session_id = "pinned-b".to_string();
    pinned.pin_tab = true;
    assert_success(
        &execute_command(
            &json!({"id": "b1", "action": "launch", "cdpUrl": ws_url}),
            &mut pinned,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "b2", "action": "tab_new", "url": format!("http://localhost:{p2}/")}),
            &mut pinned,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "b3", "action": "storage_set", "type": "local", "key": "pinned_k", "value": "pinned_v"}),
            &mut pinned,
        )
        .await,
    );

    // Host A's state save must include its own origin and exclude B's pinned tab origin.
    let tmp_dir = tempfile::tempdir().unwrap();
    let save_path = tmp_dir.path().join("isolated-state.json");
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "state_save", "path": save_path.to_str().unwrap()}),
            &mut host,
        )
        .await,
    );
    let saved_str = std::fs::read_to_string(&save_path).unwrap();
    assert!(
        saved_str.contains("host_v"),
        "host save should include host origin: {saved_str}"
    );
    assert!(
        !saved_str.contains("pinned_v") && !saved_str.contains(&format!("localhost:{p2}")),
        "host save must not include another session's pinned tab origin: {saved_str}"
    );

    let _ = execute_command(&json!({"id": "98", "action": "close"}), &mut pinned).await;
    let _ = execute_command(&json!({"id": "99", "action": "close"}), &mut host).await;
    s1.abort();
    s2.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_state_save_bypasses_active_service_worker() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let sw_hits = Arc::new(AtomicUsize::new(0));
    let sw_hits_srv = Arc::clone(&sw_hits);
    let s1 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l1.accept().await {
            let sw_hits = Arc::clone(&sw_hits_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (ct, body) = if req.starts_with("GET /sw.js ") {
                    (
                        "application/javascript",
                        "self.addEventListener('install', e => e.waitUntil(self.skipWaiting()));\
                         self.addEventListener('activate', e => e.waitUntil(self.clients.claim()));\
                         self.addEventListener('fetch', e => {\
                           if (new URL(e.request.url).pathname === '/') {\
                             e.respondWith(fetch('/sw-hit').catch(() => null).then(() => new Response(\
                               '<!doctype html><script>localStorage.setItem(\"sw_ran\",\"1\")</script>',\
                               { headers: { 'Content-Type': 'text/html' } }\
                             )));\
                           }\
                         });",
                    )
                } else if req.starts_with("GET /sw-hit ") {
                    sw_hits.fetch_add(1, Ordering::SeqCst);
                    ("text/plain", "ok")
                } else {
                    (
                        "text/html",
                        "<!doctype html><script>\
                         window.__swReady = navigator.serviceWorker.register('/sw.js').then(() => navigator.serviceWorker.ready);\
                         </script>sw-host",
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    let s2 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l2.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = "<!doctype html>other-origin";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{p1}/")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "evaluate", "script": "window.__swReady.then(() => 'ready')"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "storage_set", "type": "local", "key": "k1", "value": "v1"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "navigate", "url": format!("http://localhost:{p2}/")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "6", "action": "storage_set", "type": "local", "key": "k2", "value": "v2"}),
            &mut state,
        )
        .await,
    );

    let hits_before = sw_hits.load(Ordering::SeqCst);
    let tmp = tempfile::tempdir().unwrap();
    let save_path = tmp.path().join("sw-state.json");
    assert_success(
        &execute_command(
            &json!({"id": "7", "action": "state_save", "path": save_path.to_str().unwrap()}),
            &mut state,
        )
        .await,
    );
    assert_eq!(
        sw_hits.load(Ordering::SeqCst),
        hits_before,
        "temp storage navigation must bypass active service workers"
    );
    let saved_str = std::fs::read_to_string(&save_path).unwrap();
    assert!(
        saved_str.contains("\"v1\""),
        "missing p1 storage: {saved_str}"
    );
    assert!(
        saved_str.contains("\"v2\""),
        "missing p2 storage: {saved_str}"
    );
    assert!(
        !saved_str.contains("sw_ran"),
        "service worker script must not run during temp storage collection: {saved_str}"
    );

    assert_success(&execute_command(&json!({"id": "99", "action": "close"}), &mut state).await);
    s1.abort();
    s2.abort();
}
