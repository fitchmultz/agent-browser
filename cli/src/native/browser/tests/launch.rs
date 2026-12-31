use super::*;
use tokio::time::sleep;

/// A blocking kill that panics must still hand the process handle back, so a
/// quarantine keeps a way to retry.
#[cfg(unix)]
#[tokio::test]
async fn a_panicking_kill_keeps_the_process_handle() {
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let process = BrowserProcess::Chrome(ChromeProcess::for_test(child));

    let (leftover, result) = kill_shared_process(process, |_| panic!("boom")).await;

    assert!(result.is_err(), "a panicking kill does not succeed");
    let mut leftover = leftover.expect("the process handle survives a panicking kill");
    leftover.kill_and_wait().unwrap();
    assert!(
        !crate::connection::is_pid_alive(pid),
        "the recovered handle still owns the process"
    );
}

#[tokio::test]
async fn test_obscura_rejects_unsupported_options_before_spawn() {
    assert!(validate_obscura_options(&LaunchOptions::default()).is_ok());
    let cases = [
        (
            LaunchOptions {
                extensions: Some(vec!["extension".into()]),
                ..Default::default()
            },
            "Extensions",
        ),
        (
            LaunchOptions {
                profile: Some("profile".into()),
                ..Default::default()
            },
            "Profiles",
        ),
        (
            LaunchOptions {
                storage_state: Some("state.json".into()),
                ..Default::default()
            },
            "Storage state",
        ),
        (
            LaunchOptions {
                allow_file_access: true,
                ..Default::default()
            },
            "File access",
        ),
        (
            LaunchOptions {
                headless: false,
                ..Default::default()
            },
            "Headed mode",
        ),
        (
            LaunchOptions {
                webgpu: true,
                ..Default::default()
            },
            "WebGPU",
        ),
        (
            LaunchOptions {
                ca_cert: Some("root.pem".into()),
                ..Default::default()
            },
            "--ca-cert",
        ),
        (
            LaunchOptions {
                args: vec!["--no-sandbox".into()],
                ..Default::default()
            },
            "--args",
        ),
        (
            LaunchOptions {
                proxy: Some("http://localhost:8080".into()),
                proxy_bypass: Some("localhost".into()),
                ..Default::default()
            },
            "--proxy-bypass",
        ),
        (
            LaunchOptions {
                proxy_bypass: Some(String::new()),
                ..Default::default()
            },
            "--proxy-bypass",
        ),
    ];
    for (mut options, expected) in cases {
        options.executable_path = Some("/nonexistent/obscura".into());
        let error = BrowserManager::launch(options, Some("obscura"), false, &Default::default())
            .await
            .err()
            .expect("unsupported option must fail before spawn");
        assert!(error.contains(expected), "{error}");
    }
    assert!(validate_obscura_options(&LaunchOptions {
        proxy: Some("http://localhost:8080".into()),
        ..Default::default()
    })
    .is_ok());
}

#[test]
fn launch_option_conflicts_explain_the_rejected_combination() {
    let extension = ["/ext".to_string()];
    let ext = Some(extension.as_slice());
    let profile = Some("/profile");
    let state = Some("/state.json");
    for (extensions, cdp, profile, state, file_access, executable, expected) in [
        (
            ext,
            true,
            None,
            None,
            false,
            None,
            "extensions with cdp_url",
        ),
        (
            None,
            true,
            profile,
            None,
            false,
            None,
            "profile with cdp_url",
        ),
        (
            None,
            false,
            profile,
            state,
            false,
            None,
            "storage_state with profile",
        ),
        (
            ext,
            false,
            None,
            state,
            false,
            None,
            "storage_state with extensions",
        ),
        (
            None,
            false,
            None,
            None,
            true,
            Some("/usr/bin/firefox"),
            "not supported with non-Chromium browsers",
        ),
    ] {
        let error = validate_launch_options(
            extensions,
            cdp,
            profile,
            state,
            file_access,
            executable,
            None,
        )
        .unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
    assert!(validate_launch_options(None, false, None, None, false, None, None).is_ok());
}

#[tokio::test]
async fn test_run_with_lightpanda_deadline_enforces_timeout() {
    let deadline = Instant::now() + Duration::from_millis(25);
    let err = tokio::time::timeout(
        Duration::from_secs(1),
        run_with_lightpanda_deadline(
            deadline,
            async {
                sleep(Duration::from_millis(100)).await;
                Ok::<(), String>(())
            },
            "Target domain initialization attempt exceeded the remaining startup deadline",
        ),
    )
    .await
    .expect("outer timeout should not fire")
    .unwrap_err();

    assert!(
        err.contains("Timed out after 10000ms waiting for Lightpanda Target domain to initialize")
    );
    assert!(err.contains("remaining startup deadline"));
}

#[test]
fn test_lightpanda_target_init_timeout_includes_last_error() {
    let err = lightpanda_target_init_timeout(Some("Target.setDiscoverTargets failed"));
    assert!(
        err.contains("Timed out after 10000ms waiting for Lightpanda Target domain to initialize")
    );
    assert!(err.contains("Target.setDiscoverTargets failed"));
}

#[test]
fn test_validate_lightpanda_rejects_webgpu() {
    let options = LaunchOptions {
        webgpu: true,
        ..Default::default()
    };
    let err = validate_lightpanda_options(&options).unwrap_err();
    assert!(err.contains("WebGPU"));
    assert!(validate_lightpanda_options(&LaunchOptions::default()).is_ok());
}

#[tokio::test]
async fn test_close_external_manager_disconnects_without_closing_browser() {
    use futures_util::StreamExt;
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut browser_close_seen = false;

        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let command: Value = serde_json::from_str(&text).unwrap();
                    browser_close_seen |= command["method"] == "Browser.close";
                }
                Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }

        let mut byte = [0u8; 1];
        let count = tokio::time::timeout(Duration::from_secs(1), ws.get_mut().read(&mut byte))
            .await
            .expect("external manager close should shut down TCP")
            .expect("external manager TCP read should succeed");
        (browser_close_seen, count)
    });

    let url = format!("ws://{addr}");
    let client = CdpClient::connect(&url).await.unwrap();
    let mut manager = BrowserManager::for_test(client, url);
    assert!(!manager.owns_obscura_process());
    manager.close().await.unwrap();

    let (browser_close_seen, count) = server.await.unwrap();
    assert!(!browser_close_seen);
    assert_eq!(count, 0);
}

async fn initialization_server(
    fail_method: &'static str,
    existing_target: bool,
    attempts: usize,
    ignore_browser_close: bool,
) -> (String, tokio::task::JoinHandle<Vec<Vec<String>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut observed = Vec::new();
        for attempt in 0..attempts {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut methods = Vec::new();
            loop {
                let message = tokio::time::timeout(Duration::from_secs(2), ws.next())
                    .await
                    .expect("failed initialization must disconnect before retry or return");
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let command: Value = serde_json::from_str(&text).unwrap();
                        let method = command["method"].as_str().unwrap();
                        methods.push(method.to_string());
                        if ignore_browser_close && method == "Browser.close" {
                            continue;
                        }
                        let response = if attempt == 0 && method == fail_method {
                            json!({"id": command["id"], "error": {
                                "code": -32000, "message": "injected initialization failure"
                            }})
                        } else {
                            let result = match method {
                                "Target.getTargets" if existing_target => {
                                    json!({"targetInfos": [{
                                        "targetId": "page-1", "type": "page", "url": "about:blank",
                                        "title": "", "attached": false
                                    }]})
                                }
                                "Target.getTargets" => json!({"targetInfos": []}),
                                "Target.createTarget" => json!({"targetId": "page-1"}),
                                "Target.attachToTarget" => json!({"sessionId": "session-1"}),
                                "Runtime.evaluate" => {
                                    json!({"result": {"type": "number", "value": 1}})
                                }
                                _ => json!({}),
                            };
                            json!({"id": command["id"], "result": result})
                        };
                        ws.send(Message::Text(response.to_string())).await.unwrap();
                    }
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                    other => panic!("expected client close, got {other:?}"),
                }
            }
            let mut byte = [0u8; 1];
            let count = tokio::time::timeout(Duration::from_secs(1), ws.get_mut().read(&mut byte))
                .await
                .expect("initialization cleanup must shut down TCP");
            assert!(
                matches!(count, Ok(0))
                    || matches!(count, Err(ref error) if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    )),
                "connection remained readable: {count:?}"
            );
            observed.push(methods);
        }
        observed
    });
    (url, server)
}

async fn assert_failed_external_initialization(
    fail_method: &'static str,
    direct: bool,
    existing: bool,
) {
    let (url, server) = initialization_server(fail_method, existing, 2, false).await;
    let trust = crate::tls::TrustOptions::default();
    let error = BrowserManager::connect_cdp_inner(&url, direct, None, &trust, false)
        .await
        .err()
        .expect("initialization should fail");
    assert!(error.contains("injected initialization failure"), "{error}");
    let mut manager = tokio::time::timeout(
        Duration::from_secs(4),
        BrowserManager::connect_cdp_inner(&url, direct, None, &trust, false),
    )
    .await
    .expect("retry should succeed after cleanup")
    .unwrap();
    manager.close().await.unwrap();
    for methods in server.await.unwrap() {
        assert!(!methods.iter().any(|method| method == "Browser.close"));
    }
}

#[tokio::test]
async fn failed_external_initialization_disconnects_before_retry() {
    for (method, direct, existing) in [
        ("Target.setDiscoverTargets", false, false),
        ("Target.getTargets", false, false),
        ("Target.createTarget", false, false),
        ("Target.attachToTarget", false, false),
        ("Page.enable", true, false),
        ("Runtime.enable", false, false),
        ("Network.enable", false, true),
    ] {
        assert_failed_external_initialization(method, direct, existing).await;
    }
}

#[cfg(unix)]
fn initialization_process(url: &str) -> (tempfile::TempDir, LaunchOptions) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("chrome");
    let port = url::Url::parse(url).unwrap().port().unwrap();
    std::fs::write(&executable, format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\ncase \"$arg\" in\n--user-data-dir=*) profile=${{arg#*=}} ;;\nesac\ndone\nprintf '%s\\n' {port} /devtools/browser/test > \"$profile/DevToolsActivePort\"\nprintf '%s\\n' \"$$\" > '{}/pid'\nexec sleep 60\n",
        dir.path().display()
    )).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let options = LaunchOptions {
        executable_path: Some(executable.to_string_lossy().into_owned()),
        ..Default::default()
    };
    (dir, options)
}

#[cfg(unix)]
fn assert_initialization_process_reaped(dir: &std::path::Path) {
    let pid: i32 = std::fs::read_to_string(dir.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "browser process is still alive"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_failed_local_initialization_disconnects_and_reaps() {
    for (method, ignore_close) in [
        ("Target.getTargets", false),
        ("Network.enable", false),
        ("Network.enable", true),
    ] {
        let (url, server) = initialization_server(method, false, 1, ignore_close).await;
        let (dir, options) = initialization_process(&url);
        let pending = crate::native::actions::TeardownQueue::default();
        let error = BrowserManager::launch(options, None, false, &pending)
            .await
            .err()
            .expect("launch should fail");
        assert!(pending.is_empty());
        assert!(error.contains("injected initialization failure"), "{error}");
        let observed = server.await.unwrap();
        assert!(observed[0].iter().any(|method| method == "Browser.close"));
        assert_initialization_process_reaped(dir.path());
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn failed_initialization_reserves_the_leader_until_maintenance_succeeds() {
    use crate::native::{
        actions::{tests::mock_cdp, DaemonState},
        browser_process::leader_exited,
        cdp::chrome::tests::exited_chrome_with_unreaped_helper,
    };
    use crate::session_settings::{MemStore, Running};

    let mut state = DaemonState::with_store(Running::defaults(), Arc::new(MemStore::default()));
    let (process, mut helper) = exited_chrome_with_unreaped_helper();
    let id = process.id();
    let (client, _) = mock_cdp(|_| Ok(Value::Null)).await;
    let manager = BrowserManager::for_test_with_process(
        client,
        String::new(),
        BrowserProcess::Chrome(process),
    );
    let error = manager
        .failed_initialization("initialization failed".into(), |process| {
            state.defer_browser_teardown(process)
        })
        .await;
    let reserved = leader_exited(id);
    helper.wait().unwrap();
    assert!(error.contains("initialization failed"), "{error}");
    assert!(error.contains("browser process group"), "{error}");
    assert!(reserved.unwrap());
    assert_eq!(state.pending_teardown.len(), 1);
    assert!(state.browser.is_none());
    state.pending_teardown.retry().await.unwrap();
    assert!(state.pending_teardown.is_empty());
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_failed_lightpanda_initialization_disconnects_before_retry() {
    let (url, server) = initialization_server("Network.enable", false, 2, false).await;
    let (dir, options) = initialization_process(&url);
    let process = tokio::task::spawn_blocking(move || {
        launch_chrome(&options, Instant::now() + CHROME_STARTUP_BUDGET)
    })
    .await
    .unwrap()
    .unwrap();
    let mut manager = tokio::time::timeout(
        Duration::from_secs(4),
        initialize_lightpanda_manager(url, BrowserProcess::Chrome(process), false, drop),
    )
    .await
    .expect("Lightpanda should release the failed connection and retry")
    .unwrap();
    assert!(!manager.browser_process.as_mut().unwrap().has_exited());
    manager.close().await.unwrap();
    let observed = server.await.unwrap();
    assert!(!observed[0].iter().any(|method| method == "Browser.close"));
    assert!(observed[1].iter().any(|method| method == "Browser.close"));
    assert_initialization_process_reaped(dir.path());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn failed_engine_initialization_keeps_the_group_for_maintenance() {
    use crate::native::browser_process::{leader_exited, GroupChild};

    async fn check(engine: &str) {
        let (child, mut helper) = GroupChild::exited_with_zombie();
        let id = child.id();
        let url = "ws://127.0.0.1:0".to_string();
        let mut pending = None;
        let defer = |process| pending = Some(process);
        let result = if engine == "lightpanda" {
            let process =
                BrowserProcess::Lightpanda(LightpandaProcess::for_test(child, url.clone()));
            initialize_lightpanda_manager(url, process, false, defer).await
        } else {
            let process = BrowserProcess::Obscura(ObscuraProcess::for_test(child, url.clone()));
            initialize_obscura_manager(url, process, false, defer).await
        };
        let reserved = leader_exited(id);
        helper.wait().unwrap();
        let error = result.err().expect("failed connection must fail launch");
        assert!(reserved.unwrap(), "{engine} lost its group");
        assert!(error.contains("browser process group"), "{error}");
        pending.unwrap().kill_and_wait().unwrap();
        assert_eq!(
            leader_exited(id).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
    tokio::join!(check("lightpanda"), check("obscura"));
}

#[cfg(unix)]
fn obscura_initialization_process(url: &str) -> (tempfile::TempDir, BrowserProcess) {
    let dir = tempfile::tempdir().unwrap();
    let child = crate::native::browser_process::GroupChild::spawn(
        std::process::Command::new("/bin/sleep").arg("60"),
    )
    .unwrap();
    std::fs::write(dir.path().join("pid"), child.id().to_string()).unwrap();
    (
        dir,
        BrowserProcess::Obscura(ObscuraProcess::for_test(child, url.to_string())),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn test_obscura_failed_initialization_disconnects_before_retry() {
    for method in [
        "Target.setDiscoverTargets",
        "Target.getTargets",
        "Target.createTarget",
        "Target.attachToTarget",
        "Page.enable",
        "Runtime.enable",
        "Network.enable",
    ] {
        let (url, server) = initialization_server(method, false, 2, false).await;
        let (dir, process) = obscura_initialization_process(&url);
        let mut manager = tokio::time::timeout(
            Duration::from_secs(4),
            initialize_obscura_manager(url, process, false, drop),
        )
        .await
        .expect("Obscura should disconnect before retrying")
        .unwrap();
        assert!(manager.owns_obscura_process());
        assert!(!manager.browser_process.as_mut().unwrap().has_exited());
        manager.close().await.unwrap();
        let observed = server.await.unwrap();
        assert!(!observed[0].iter().any(|method| method == "Browser.close"));
        assert!(observed[1].iter().any(|method| method == "Browser.close"));
        assert_initialization_process_reaped(dir.path());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_obscura_stalled_websocket_handshake_is_bounded_and_reaps() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        stream.read_to_end(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request).contains("Upgrade: websocket"));
    });
    let (dir, process) = obscura_initialization_process(&url);
    let started = Instant::now();
    let error = tokio::time::timeout(
        OBSCURA_TARGET_INIT_TIMEOUT + Duration::from_secs(2),
        initialize_obscura_manager(url, process, false, drop),
    )
    .await
    .expect("Obscura handshake must obey its startup deadline")
    .err()
    .expect("stalled handshake must fail");
    assert!(error.contains("CDP WebSocket connection"), "{error}");
    assert!(started.elapsed() >= OBSCURA_TARGET_INIT_TIMEOUT);
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();
    assert_initialization_process_reaped(dir.path());
}

#[cfg(unix)]
#[tokio::test]
async fn test_obscura_stalled_target_initialization_disconnects_and_reaps() {
    use futures_util::StreamExt;
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut target_seen = false;
        while let Some(Ok(message)) = ws.next().await {
            match message {
                Message::Text(text) => {
                    let command: Value = serde_json::from_str(&text).unwrap();
                    assert_ne!(command["method"], "Browser.close");
                    target_seen |= command["method"] == "Target.setDiscoverTargets";
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        assert!(target_seen);
        let mut byte = [0u8; 1];
        assert_eq!(ws.get_mut().read(&mut byte).await.unwrap(), 0);
    });
    let (dir, process) = obscura_initialization_process(&url);
    let error = tokio::time::timeout(
        OBSCURA_TARGET_INIT_TIMEOUT + Duration::from_secs(2),
        initialize_obscura_manager(url, process, false, drop),
    )
    .await
    .expect("Obscura target setup must obey its startup deadline")
    .err()
    .expect("stalled target setup must fail");
    assert!(
        error.contains("Target domain initialization attempt"),
        "{error}"
    );
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();
    assert_initialization_process_reaped(dir.path());
}
