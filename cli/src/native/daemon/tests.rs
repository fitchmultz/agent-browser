use super::connection::{close_completed_response, MAX_REQUEST_BYTES};
use super::*;
use crate::native::{actions::tests::mock_cdp, browser::BrowserManager};
use crate::session_settings::{resolve_idle_timeout, IdleTimeout, MemStore};
use serde_json::Value;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(unix)]
fn test_daemon_files<'a>(dir: &'a Path, session: &'a str) -> DaemonFiles<'a> {
    DaemonFiles {
        dir,
        session,
        pending_socket: None,
        wrote_pid: false,
        published: true,
    }
}

#[cfg(unix)]
#[test]
fn redirect_fd_keeps_reused_stdio_descriptors_open() {
    use std::os::fd::AsRawFd;

    // Only change the test subprocess's standard descriptors.
    const LOG: &str = "TEST_DAEMON_STDERR_LOG";
    if let Some(path) = env::var_os(LOG) {
        for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
            // SAFETY: This subprocess runs only this test and owns its stdio.
            assert_eq!(unsafe { libc::close(target) }, 0);
        }
        fill_closed_stdio().unwrap();
        // SAFETY: This subprocess owns stderr. Opening the log must obtain
        // descriptor 2, proving that 0 and 1 remained open as well.
        assert_eq!(unsafe { libc::close(libc::STDERR_FILENO) }, 0);
        let file = fs::File::create(path).unwrap();
        assert_eq!(file.as_raw_fd(), libc::STDERR_FILENO);
        redirect_fd(file, libc::STDERR_FILENO).unwrap();
        // exec must retain all three descriptors, including the aliases.
        assert!(process::Command::new("sh")
            .args(["-c", "true <&0 && true >&1 && printf ready >&2"])
            .status()
            .unwrap()
            .success());
        return;
    }
    let log = tempfile::NamedTempFile::new().unwrap();
    let status = process::Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "native::daemon::tests::redirect_fd_keeps_reused_stdio_descriptors_open",
        ])
        .env(LOG, log.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(log.path()).unwrap(), b"ready");
}

#[cfg(unix)]
#[test]
fn failed_redirection_returns_the_open_source() {
    let file = tempfile::tempfile().unwrap();
    let (error, mut file) = redirect_fd(file, -1).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    file.write_all(b"still open").unwrap();
}

#[cfg(unix)]
#[test]
fn closed_stderr_does_not_replace_the_runtime_reactor() {
    const LOG: &str = "TEST_DAEMON_RUNTIME_LOG";
    if let Some(path) = env::var_os(LOG) {
        // Rust may have filled fd 2 at exec. Recreate the vacancy just
        // before daemon startup in this isolated, single-test process.
        // SAFETY: Only the subprocess's own stderr is closed.
        unsafe { libc::close(libc::STDERR_FILENO) };
        let runtime = crate::build_daemon_runtime();
        // Check fd 2 before redirecting it: never overwrite a reactor fd
        // even if startup regresses.
        use std::os::unix::fs::MetadataExt;
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: The descriptor is only queried, and stat is writable.
        assert_eq!(
            unsafe { libc::fstat(libc::STDERR_FILENO, stat.as_mut_ptr()) },
            0
        );
        // SAFETY: The successful fstat call initialized stat.
        let device = unsafe { stat.assume_init() }.st_rdev;
        #[cfg(target_os = "macos")]
        let device = u64::try_from(device).expect("/dev/null has a nonnegative device ID");
        assert_eq!(device, fs::metadata("/dev/null").unwrap().rdev());
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            redirect_fd(fs::File::create(path).unwrap(), libc::STDERR_FILENO).unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::try_join!(listener.accept(), tokio::net::TcpStream::connect(addr)).unwrap();
                assert!(tokio::process::Command::new("sh")
                    .args(["-c", "printf ready >&2"])
                    .status()
                    .await
                    .unwrap()
                    .success());
            })
            .await
            .unwrap();
        });
        return;
    }
    let log = tempfile::NamedTempFile::new().unwrap();
    let status = process::Command::new("sh")
        .args(["-c", "exec \"$@\" 2>&-", "sh"])
        .arg(env::current_exe().unwrap())
        .args([
            "--exact",
            "native::daemon::tests::closed_stderr_does_not_replace_the_runtime_reactor",
        ])
        .env(LOG, log.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(log.path()).unwrap(), b"ready");
}

#[cfg(unix)]
#[test]
fn sigterm_survives_concurrent_daemon_activity() {
    // Never deliver a real shutdown signal to a shared test process.
    const CHILD: &str = "TEST_DAEMON_SIGNAL_CHILD";
    if env::var_os(CHILD).is_none() {
        let status = process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "native::daemon::tests::sigterm_survives_concurrent_daemon_activity",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    crate::build_daemon_runtime().block_on(async {
        let mut delivered = signal::unix::signal(signal::unix::SignalKind::terminate()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        // select! randomizes its starting branch. Make activity and a
        // delivered SIGTERM ready together, exercising both orders.
        for round in 0..32 {
            let listener =
                tokio::net::UnixListener::bind(dir.path().join(round.to_string())).unwrap();
            let mut files = test_daemon_files(dir.path(), "test");
            let activity = Arc::new(IdleActivity::new());
            let mut server = std::pin::pin!(serve_connections(
                listener,
                &mut files,
                maintenance_state(),
                activity.clone(),
                0,
                DaemonSignals::install().unwrap(),
            ));
            assert!(futures_util::poll!(&mut server).is_pending());
            activity.mark();
            // SAFETY: This test subprocess has installed its SIGTERM listener.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            tokio::time::timeout(Duration::from_secs(3), async {
                delivered.recv().await.unwrap();
                server.await.unwrap();
            })
            .await
            .expect("concurrent activity lost SIGTERM");
        }
    });
}

#[cfg(unix)]
#[tokio::test]
async fn test_socket_is_unreachable_until_published() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("pub.sock");

    let listener = bind_listener(dir.path(), &socket_path, "pub")
        .await
        .unwrap();
    assert!(
        std::os::unix::net::UnixStream::connect(&socket_path).is_err(),
        "a bound socket must not accept before the pid and version are written"
    );

    publish_listener(&socket_path).unwrap();
    let client = std::thread::spawn({
        let socket_path = socket_path.clone();
        move || std::os::unix::net::UnixStream::connect(socket_path).is_ok()
    });
    let (_stream, _) = listener.accept().await.unwrap();
    assert!(client.join().unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn test_losing_bind_leaves_live_socket_alone() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("live.sock");

    let _live = bind_listener(dir.path(), &socket_path, "live")
        .await
        .unwrap();
    publish_listener(&socket_path).unwrap();

    let err = bind_listener(dir.path(), &socket_path, "live")
        .await
        .expect_err("second bind must lose to the live daemon");
    assert!(err.contains("Address already in use"));
    assert!(std::os::unix::net::UnixStream::connect(&socket_path).is_ok());
}

#[test]
fn test_a_ready_daemon_restores_settings_a_sweep_removed() {
    let store = MemStore::default();
    let security = SecurityView {
        allowed_domains: Some(vec!["example.com".into()]),
        ..SecurityView::default()
    };
    assert_eq!(store.stored(), None);

    repair_stored_security(&store, &security);

    assert_eq!(store.stored(), Some(security));
}

#[test]
fn test_a_ready_daemon_without_security_settings_stores_nothing() {
    let store = MemStore::default();
    repair_stored_security(&store, &SecurityView::default());
    assert_eq!(store.stored(), None);
}

#[test]
fn test_resolve_idle_timeout_unset_applies_default() {
    let t = resolve_idle_timeout(None).expect("default should apply when unset");
    assert_eq!(t.ms, DEFAULT_IDLE_TIMEOUT_MS);
    assert!(t.is_default);
}

#[test]
fn test_resolve_idle_timeout_explicit_zero_disables() {
    assert!(resolve_idle_timeout(Some("0".to_string())).is_none());
    assert!(resolve_idle_timeout(Some(" 0 ".to_string())).is_none());
}

#[test]
fn test_resolve_idle_timeout_explicit_value_is_not_default() {
    let t = resolve_idle_timeout(Some("5000".to_string())).expect("explicit value");
    assert_eq!(t.ms, 5000);
    assert!(!t.is_default);
}

#[test]
fn test_resolve_idle_timeout_unparseable_falls_back_to_default() {
    for raw in ["banana", "", "-1", "30s"] {
        let t = resolve_idle_timeout(Some(raw.to_string()))
            .unwrap_or_else(|| panic!("{:?} should fall back to default", raw));
        assert_eq!(t.ms, DEFAULT_IDLE_TIMEOUT_MS);
        assert!(t.is_default);
    }
}

#[test]
fn test_default_idle_timeout_does_not_close_webdriver_sessions() {
    let mut state = DaemonState::new();
    assert!(!state.blocks_default_idle_shutdown());

    state.webdriver = Some(crate::native::webdriver::backend::WebDriverSession::stub());
    assert!(state.blocks_default_idle_shutdown());
}

#[tokio::test]
async fn test_idle_activity_receives_dashboard_activity() {
    let activity = Arc::new(IdleActivity::new());
    activity.mark();

    tokio::time::timeout(Duration::from_millis(100), activity.notified())
        .await
        .expect("dashboard input notification should wake the idle loop");
}

#[tokio::test]
async fn test_idle_timer_rearms_from_the_timeout_in_effect_now() {
    let activity = IdleActivity::new();
    assert!(arm_idle_sleep(&activity).is_none(), "no timeout, no timer");

    activity.set_timeout(Some(IdleTimeout {
        ms: 3_600_000,
        is_default: false,
    }));
    activity.mark();
    // A command lowers the timeout live; the re-armed timer must use it.
    activity.set_timeout(Some(IdleTimeout {
        ms: 50,
        is_default: false,
    }));
    let sleep = arm_idle_sleep(&activity).expect("timer armed");
    let left = sleep.deadline() - tokio::time::Instant::now();
    assert!(left <= Duration::from_millis(50), "re-armed for {left:?}");

    activity.set_timeout(None);
    assert!(arm_idle_sleep(&activity).is_none(), "disabled live");
}

#[tokio::test]
async fn test_command_completion_rearms_expired_idle_timeout() {
    let activity = IdleActivity::new();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        remaining_idle_timeout(&activity, 1).is_none(),
        "the original idle deadline should have expired"
    );

    // A command that held the daemon state lock past the deadline marks
    // completion before releasing the lock. The timeout path must then
    // wait for a new full idle period instead of closing immediately.
    activity.mark();
    assert!(remaining_idle_timeout(&activity, 100).is_some());
}

#[test]
fn test_daemon_socket_dir_matches_client_namespace() {
    let guard = crate::test_utils::EnvGuard::new(&[
        "AGENT_BROWSER_SOCKET_DIR",
        "XDG_RUNTIME_DIR",
        "AGENT_BROWSER_NAMESPACE",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    guard.remove("XDG_RUNTIME_DIR");
    guard.set("AGENT_BROWSER_NAMESPACE", "Worktree: One");

    let socket_dir = get_daemon_socket_dir();

    assert_eq!(socket_dir, crate::connection::get_socket_dir());
    assert!(socket_dir.ends_with(
        std::path::PathBuf::from("namespaces")
            .join("worktree-one")
            .join("run")
    ));
}

#[cfg(windows)]
#[test]
fn test_port_matches_client_algorithm() {
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_NAMESPACE"]);
    guard.remove("AGENT_BROWSER_NAMESPACE");

    assert_eq!(get_port_for_session("default"), 50838);
    assert_eq!(get_port_for_session("my-session"), 63105);
    assert_eq!(get_port_for_session("work"), 51184);
    assert_eq!(get_port_for_session(""), 49152);
}

#[test]
fn test_close_completed_response_requires_actual_close_result() {
    let confirmation_response = serde_json::json!({
        "success": true,
        "data": {
            "confirmation_required": true,
            "confirmation_id": "close-1",
            "action": "close"
        }
    });

    assert!(!close_completed_response("close", &confirmation_response));
}

#[test]
fn test_close_completed_response_requires_a_session_close() {
    let direct = serde_json::json!({
        "success": true,
        "data": { "closed": true }
    });
    let confirmed = |action: &str| {
        serde_json::json!({
            "success": true,
            "data": { "confirmed": true, "action": action, "result": direct }
        })
    };

    assert!(close_completed_response("close", &direct));
    assert!(close_completed_response(
        crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION,
        &direct
    ));
    assert!(close_completed_response("confirm", &confirmed("close")));
    assert!(!close_completed_response(
        "confirm",
        &confirmed("tab_close")
    ));
    assert!(!close_completed_response("confirm", &direct));
    assert!(!close_completed_response("close", &confirmed("close")));
}

async fn external_browser() -> BrowserManager {
    let (client, _) = mock_cdp(|_| Ok(Value::Null)).await;
    BrowserManager::for_test(client, String::new())
}

#[tokio::test]
async fn disconnect_wait_follows_the_first_attachment_without_a_tick() {
    let state = Mutex::new(DaemonState::new());
    let changed = Notify::new();
    let mut disconnect = std::pin::pin!(wait_for_disconnected_attachment(&state, &changed));
    assert!(futures_util::poll!(&mut disconnect).is_pending());

    let browser = external_browser().await;
    let client = browser.client.clone();
    state.try_lock().unwrap().browser = Some(browser);
    changed.notify_waiters();
    assert!(futures_util::poll!(&mut disconnect).is_pending());
    client.close().await;
    assert!(futures_util::poll!(disconnect).is_ready());
}

#[cfg(unix)]
#[tokio::test]
async fn external_disconnect_drains_the_accept_loops_pending_reply() {
    use tokio::net::{UnixListener, UnixStream};

    let dir = tempfile::tempdir().unwrap();
    let env =
        crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
    env.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    env.remove("AGENT_BROWSER_NAMESPACE");
    // A CLI can wait for shutdown while holding its own spawn lock.
    let _cli_lock = SpawnLock::acquire("attached").unwrap();
    let mut files = test_daemon_files(dir.path(), "attached");
    let pid_path = SessionFile::Pid.path_in(dir.path(), "attached");
    fs::write(&pid_path, process::id().to_string()).unwrap();
    files.wrote_pid = true;

    let path = dir.path().join("attached.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let mut state = maintenance_state();
    let browser = external_browser().await;
    let transport = browser.client.clone();
    state.browser = Some(browser);
    let server = serve_connections(
        listener,
        &mut files,
        state,
        Arc::new(IdleActivity::new()),
        0,
        DaemonSignals::install().unwrap(),
    );
    let clients = async {
        let mut idle = BufReader::new(UnixStream::connect(&path).await.unwrap());
        idle.get_mut()
            .write_all(b"{\"action\":\"cdp_url\"}\n")
            .await
            .unwrap();
        let mut first = String::new();
        idle.read_line(&mut first).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap()["success"],
            true
        );

        // The echoed ID exceeds the Unix socket buffer. Hold the reader
        // after one byte until the idle peer sees the watcher start draining.
        let mut client = UnixStream::connect(&path).await.unwrap();
        let id = "x".repeat(1024 * 1024);
        let request = serde_json::json!({ "id": id, "action": "cdp_url" });
        client
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = vec![client.read_u8().await.unwrap()];
        transport.close().await;
        assert_eq!(idle.read(&mut [0]).await.unwrap(), 0);
        assert!(!path.exists());
        assert!(!pid_path.exists());
        client.read_to_end(&mut reply).await.unwrap();
        let reply: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply["success"], true);
        assert!(reply["id"] == id);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (result, ()) = tokio::join!(server, clients);
        result.unwrap();
    })
    .await
    .expect("attached server did not retire on disconnect");
}

#[tokio::test(start_paused = true)]
async fn disconnect_drains_replies_without_waiting_for_idle_clients() {
    let state = Arc::new(Mutex::new(maintenance_state()));
    let close = Arc::new(CloseHandshake::default());
    let mut connections = JoinSet::new();
    let mut connect = || {
        let (client, stream) = tokio::io::duplex(1);
        connections.spawn(handle_connection(
            stream,
            state.clone(),
            Arc::new(IdleActivity::new()),
            close.clone(),
            Arc::new(Notify::new()),
        ));
        client
    };
    let mut idle = connect();
    let mut queued = connect();
    let mut client = connect();
    client
        .write_all(b"{\"id\":\"cdp\",\"action\":\"cdp_url\"}\n")
        .await
        .unwrap();

    // The one-byte socket keeps the reply in flight until the client reads it.
    let mut reply = vec![client.read_u8().await.unwrap()];
    let _held = state.lock().await;
    queued.write_all(b"{}\n").await.unwrap();
    let start = Instant::now();
    let ((), result) = tokio::join!(
        close.drain(&mut connections),
        client.read_to_end(&mut reply),
    );
    result.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&reply).unwrap()["id"],
        "cdp"
    );
    assert_eq!(idle.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(queued.read(&mut [0]).await.unwrap(), 0);
    assert!(connections.is_empty());
    assert_eq!(Instant::now(), start);
}

#[tokio::test(start_paused = true)]
async fn concurrent_close_commands_all_reply_after_the_listener_closes() {
    let state = Arc::new(Mutex::new(maintenance_state()));
    let close = Arc::new(CloseHandshake::default());
    let browser_changed = Arc::new(Notify::new());
    let mut connections = JoinSet::new();
    let mut clients = Vec::new();
    for id in ["first", "second"] {
        let (mut client, stream) = tokio::io::duplex(512);
        connections.spawn(handle_connection(
            stream,
            state.clone(),
            Arc::new(IdleActivity::new()),
            close.clone(),
            browser_changed.clone(),
        ));
        let command = serde_json::json!({
            "action": crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION,
            "id": id,
        });
        let completed = browser_changed.notified();
        client
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        completed.await;
        clients.push((id, client));
    }
    close.wait_requested().await;
    let start = Instant::now();
    close.drain(&mut connections).await;
    for (id, mut client) in clients {
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        let value: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["id"], id);
        assert!(close_completed_response(
            crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION,
            &value,
        ));
    }
    assert_eq!(Instant::now(), start);
}

#[tokio::test]
async fn oversized_request_is_rejected_without_waiting_for_a_newline() {
    let (mut client, stream) = tokio::io::duplex(64 * 1024);
    let server = handle_connection(
        stream,
        Arc::new(Mutex::new(maintenance_state())),
        Arc::new(IdleActivity::new()),
        Arc::new(CloseHandshake::default()),
        Arc::new(Notify::new()),
    );
    let send = async {
        let chunk = [b'x'; 64 * 1024];
        for _ in 0..MAX_REQUEST_BYTES / u64::try_from(chunk.len()).unwrap() {
            client.write_all(&chunk).await.unwrap();
        }
        client.write_u8(b'x').await.unwrap();

        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        let value: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["success"], false);
        assert!(value["error"].as_str().unwrap().contains("byte limit"));
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(server, send);
    })
    .await
    .expect("daemon didn't reject the oversized frame");
}

#[cfg(unix)]
#[tokio::test]
async fn owned_browser_disconnect_waits_for_process_exit() {
    use crate::native::{browser::BrowserProcess, cdp::chrome::ChromeProcess};

    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let process = BrowserProcess::Chrome(ChromeProcess::for_test(child));
    let (client, _) = mock_cdp(|_| Ok(Value::Null)).await;
    client.close().await;
    let state = Mutex::new(DaemonState::new());
    let browser = BrowserManager::for_test_with_process(client, String::new(), process);
    state.lock().await.browser = Some(browser);
    let changed = Notify::new();
    let mut disconnect = std::pin::pin!(wait_for_disconnected_attachment(&state, &changed));
    assert!(futures_util::poll!(&mut disconnect).is_pending());
    let mut guard = state.try_lock().unwrap();
    assert!(!guard.browser.as_mut().unwrap().has_process_exited());
}

#[tokio::test]
async fn disconnect_of_replaced_client_does_not_retire_attachment() {
    let state = Mutex::new(DaemonState::new());
    let changed = Notify::new();
    state.lock().await.browser = Some(external_browser().await);
    let mut disconnect = std::pin::pin!(wait_for_disconnected_attachment(&state, &changed));
    assert!(futures_util::poll!(&mut disconnect).is_pending());

    let second = external_browser().await;
    let current = second.client.clone();
    let old = state.try_lock().unwrap().browser.replace(second).unwrap();
    old.client.close().await;
    assert!(futures_util::poll!(&mut disconnect).is_pending());
    current.close().await;
    assert!(futures_util::poll!(disconnect).is_ready());
}

fn maintenance_state() -> DaemonState {
    DaemonState::with_store(Running::defaults(), Arc::new(MemStore::default()))
}

#[cfg(target_os = "macos")]
async fn draining_browser() -> (DaemonState, std::process::Child, u32) {
    use crate::native::{
        browser::BrowserProcess, cdp::chrome::tests::exited_chrome_with_unreaped_helper,
    };

    let (process, helper) = exited_chrome_with_unreaped_helper();
    let id = process.id();
    let (client, _) = mock_cdp(|_| Ok(Value::Null)).await;
    let mut state = maintenance_state();
    state.browser = Some(BrowserManager::for_test_with_process(
        client,
        String::new(),
        BrowserProcess::Chrome(process),
    ));
    (state, helper, id)
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn failed_close_retries_without_reinstalling_the_closed_browser() {
    use crate::native::{actions::close_current_browser, browser_process::leader_exited};

    let (mut state, mut helper, id) = draining_browser().await;
    let result = close_current_browser(&mut state).await;
    assert!(result.unwrap_err().contains("browser process group"));
    assert!(state.browser.is_none());
    assert_eq!(state.pending_teardown.len(), 1);
    let retry = crate::native::actions::handle_close(&mut state).await;
    assert!(retry.unwrap_err().contains("browser process group"));
    assert_eq!(state.pending_teardown.len(), 1);
    assert!(leader_exited(id).unwrap());
    let wake = state.maintenance_wake.clone();
    let shared = Arc::new(Mutex::new(state));
    let mut worker = std::pin::pin!(browser_maintenance(shared.clone(), wake.clone(), 0));
    assert!(futures_util::poll!(&mut worker).is_pending());
    shared.lock().await.pending_teardown.join_workers().await;
    assert!(futures_util::poll!(&mut worker).is_pending());
    helper.wait().unwrap();

    // A browser event must not bypass the backoff. Once it expires,
    // maintenance should service the failed group without another event.
    tokio::time::advance(Duration::from_millis(99)).await;
    wake.notify_one();
    assert!(futures_util::poll!(&mut worker).is_pending());
    assert_eq!(shared.try_lock().unwrap().pending_teardown.len(), 1);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(futures_util::poll!(&mut worker).is_pending());
    let mut state = shared.lock().await;
    state.pending_teardown.join_workers().await;
    assert!(state.pending_teardown.is_empty());
    assert!(state.browser.is_none());
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(unix)]
#[test]
fn browser_maintenance_services_replacement_during_a_blocked_teardown() {
    use crate::native::browser_process::GroupChild;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let (firefox, events, _) = crate::native::bidi::session::tests::fake_session().await;
            let mut received = firefox.bidi.subscribe_matching(|_| true);
            let mut state = maintenance_state();
            let wake = state.maintenance_wake.clone();
            firefox.bidi.wake_maintenance_on_events(wake.clone());
            state.bidi = Some(firefox);
            state.session_name = Some("replacement".into());
            state.restore_save = "auto".into();
            state.restore_load_failed = true;
            let now = Instant::now();
            state.last_autosave_attempt = Some(now);
            let child = GroupChild::spawn(process::Command::new("sleep").arg("30")).unwrap();
            state.pending_teardown.push(child.into());
            let state = Arc::new(Mutex::new(state));
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.blocking_recv());
            let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake, 25));
            assert!(futures_util::poll!(&mut worker).is_pending());
            assert!(state.try_lock().unwrap().pending_teardown.is_empty());
            tokio::time::advance(Duration::from_millis(25)).await;
            assert!(futures_util::poll!(&mut worker).is_pending());
            let saved = state.try_lock().unwrap().last_autosave_attempt;
            let event = serde_json::json!({
                "type": "event", "method": "browsingContext.userPromptOpened",
                "params": {"context": "ctx-active", "type": "confirm", "message": "replacement"}
            });
            events.send(event.clone()).unwrap();
            assert_eq!(received.recv().await, Some(event));
            assert!(futures_util::poll!(&mut worker).is_pending());
            let dialog = state.try_lock().unwrap().pending_dialog.is_some();
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            state.lock().await.pending_teardown.join_workers().await;
            assert_eq!(saved, Some(now + Duration::from_millis(25)));
            assert!(dialog, "the teardown receipt blocked a dialog wake");
        });
}

#[cfg(unix)]
#[test]
fn pending_teardown_does_not_lock_out_replacement_commands() {
    use crate::native::{
        actions::PendingTeardown, browser::BrowserProcess, cdp::chrome::ChromeProcess,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let mut state = maintenance_state();
            state.browser = Some(external_browser().await);
            let child = process::Command::new("sleep").arg("60").spawn().unwrap();
            state
                .pending_teardown
                .push(PendingTeardown::Browser(BrowserProcess::Chrome(
                    ChromeProcess::for_test(child),
                )));
            let wake = state.maintenance_wake.clone();
            let state = Arc::new(Mutex::new(state));
            // Occupy the only blocking thread so a queued kill cannot finish.
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.blocking_recv());
            let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake, 0));
            assert!(futures_util::poll!(&mut worker).is_pending());
            let mut guard = state.try_lock().expect("maintenance held the daemon lock");
            assert!(guard.browser.as_ref().unwrap().client.is_transport_open());
            assert!(guard.pending_teardown.is_empty());

            // A close arriving now must see the outstanding work and be
            // able to collect it even while holding the command lock.
            let mut close = std::pin::pin!(async move {
                guard.pending_teardown.retry().await.unwrap();
                assert!(guard.pending_teardown.is_empty());
            });
            assert!(futures_util::poll!(&mut close).is_pending());
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            close.await;
            assert!(futures_util::poll!(&mut worker).is_pending());
        });
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_joins_late_chrome_and_cancelled_teardowns() {
    use crate::native::{
        browser_process::{leader_exited, GroupChild},
        cdp::chrome::ChromeProcess,
    };
    let mut state = maintenance_state();
    let late = process::Command::new("sleep").arg("30").spawn().unwrap();
    let startup = GroupChild::spawn(process::Command::new("sleep").arg("30")).unwrap();
    let retry = GroupChild::spawn(process::Command::new("sleep").arg("30")).unwrap();
    let ids = [late.id(), startup.id(), retry.id()];
    let pending = &state.pending_teardown;
    pending.push(retry.into());
    drop(pending.start_retry());
    drop(pending.stop(startup.into()));
    pending.defer_chrome(tokio::task::spawn_blocking(move || {
        Ok(ChromeProcess::for_test(late))
    }));
    shutdown_backends(&mut state).await;
    assert!(state.pending_teardown.is_empty());
    for id in ids {
        assert_eq!(
            leader_exited(id).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn cancelled_teardown_receipts_preserve_unresolved_groups() {
    use crate::native::browser_process::{leader_exited, GroupChild};
    let (process, mut helper) = GroupChild::exited_with_zombie();
    let id = process.id();
    let mut state = maintenance_state();
    let pending = &mut state.pending_teardown;
    drop(pending.stop(process.into()));
    pending.join_workers().await;
    let after_stop = pending.len();
    drop(pending.start_retry());
    pending.join_workers().await;
    let after_retry = pending.len();
    let reserved = leader_exited(id);
    helper.wait().unwrap();
    shutdown_backends(&mut state).await;
    assert_eq!((after_stop, after_retry), (1, 1));
    assert!(reserved.unwrap());
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pending_teardown_kills_live_leaders_without_closing_the_replacement() {
    use crate::native::{
        actions::PendingTeardown, browser::BrowserProcess, browser_process::leader_exited,
        cdp::chrome::ChromeProcess,
    };

    let mut state = maintenance_state();
    let replacement = external_browser().await;
    let client = replacement.client.clone();
    state.browser = Some(replacement);
    let child = process::Command::new("sleep").arg("60").spawn().unwrap();
    let id = child.id();
    assert!(!leader_exited(id).unwrap());
    state
        .pending_teardown
        .push(PendingTeardown::Browser(BrowserProcess::Chrome(
            ChromeProcess::for_test(child),
        )));
    let wake = state.maintenance_wake.clone();
    let shared = Arc::new(Mutex::new(state));
    let mut worker = std::pin::pin!(browser_maintenance(shared.clone(), wake, 0));
    assert!(futures_util::poll!(&mut worker).is_pending());
    let mut state = shared.lock().await;
    state.pending_teardown.join_workers().await;
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert!(state.pending_teardown.is_empty());
    assert!(Arc::ptr_eq(
        &state.browser.as_ref().unwrap().client,
        &client
    ));
    assert!(client.is_transport_open());
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn draining_group_keeps_the_earlier_autosave_deadline() {
    let (mut state, mut helper, _) = draining_browser().await;
    state.session_name = Some("draining-autosave".into());
    // Exercise the autosave policy without writing a session file.
    state.restore_save = "auto".into();
    state.restore_load_failed = true;
    let now = Instant::now();
    state.last_autosave_attempt = Some(now);
    let due = maintain_active_browser(&mut state, 25).await;
    tokio::time::advance(Duration::from_millis(25)).await;
    maintain_active_browser(&mut state, 25).await;
    let retry = maintain_active_browser(&mut state, 1_000).await;
    helper.wait().unwrap();
    assert_eq!(due, Some(now + Duration::from_millis(25)));
    assert_eq!(state.last_autosave_attempt, due);
    assert_eq!(state.restore_save_status, "skipped_restore_failed");
    assert_eq!(retry, Some(Instant::now() + Duration::from_millis(100)));
}

#[cfg(unix)]
#[tokio::test]
async fn idle_timeout_stops_a_draining_appium_session() {
    use crate::native::webdriver::{
        appium::AppiumManager,
        backend::{OwnedDriver, WebDriverSession},
        client::WebDriverClient,
    };
    use std::os::unix::process::ExitStatusExt;

    let (manager, mut helper) = AppiumManager::draining_for_test();
    let mut session = WebDriverSession::with_driver(
        WebDriverClient::new_stub(),
        Some(OwnedDriver::Appium(manager)),
    );
    assert_eq!(session.process_state(), ProcessState::Draining);
    let mut state = maintenance_state();
    state.webdriver = Some(session);
    state.maintenance_wake.notify_one();
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::UnixListener::bind(dir.path().join("idle.sock")).unwrap();
    let mut files = test_daemon_files(dir.path(), "idle");
    let activity = Arc::new(IdleActivity::new());
    activity.set_timeout(Some(IdleTimeout {
        ms: 150,
        is_default: false,
    }));
    let server = serve_connections(
        listener,
        &mut files,
        state,
        activity,
        0,
        DaemonSignals::install().unwrap(),
    );
    let exited = tokio::task::spawn_blocking(move || helper.wait().unwrap());
    tokio::time::timeout(Duration::from_secs(3), async {
        server.await.unwrap();
        assert_eq!(exited.await.unwrap().signal(), Some(libc::SIGKILL));
    })
    .await
    .expect("draining session outlived its idle timeout");
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn browser_maintenance_reaps_draining_group_without_another_wake() {
    use crate::native::browser_process::leader_exited;

    let (state, mut helper, id) = draining_browser().await;
    let wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake.clone(), 0));
    wake.notify_one();
    assert!(futures_util::poll!(&mut worker).is_pending());
    assert!(state.try_lock().unwrap().browser.is_some());
    assert!(leader_exited(id).unwrap());
    helper.wait().unwrap();
    // No SIGCHLD listener or autosave timer to give the worker another pass.
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::select! {
        biased;
        _ = &mut worker => panic!("maintenance stopped"),
        state = state.lock() => assert!(state.browser.is_none()),
    }
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn unsupported_collector_waits_for_new_work_instead_of_polling() {
    use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply};

    let (firefox, _events, calls) = fake_session_with_replies(|_| FakeReply::Error {
        error: "unknown command",
        message: "network.addDataCollector is not supported",
    })
    .await;
    let mut state = maintenance_state();
    state.bidi = Some(firefox);
    state.request_tracking = true;

    assert_eq!(maintain_active_browser(&mut state, 0).await, None);
    state.har_recording = true;
    assert_eq!(maintain_active_browser(&mut state, 0).await, None);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["network.addDataCollector"; 2]
    );
}

#[tokio::test(start_paused = true)]
async fn test_browser_maintenance_does_not_wake_when_idle() {
    let (firefox, _events, _) = crate::native::bidi::session::tests::fake_session().await;
    let mut state = maintenance_state();
    state.bidi = Some(firefox);
    let wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake.clone(), 30_000));

    // Finish the installation pass before checking that no timer is armed.
    wake.notify_one();
    assert!(futures_util::poll!(&mut worker).is_pending());
    let held = state.try_lock().unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(futures_util::poll!(&mut worker).is_pending());
    drop(held);
    assert!(state.try_lock().is_ok(), "idle maintenance queued a pass");
}

#[tokio::test(start_paused = true)]
async fn test_browser_maintenance_coalesces_events_while_busy() {
    let (firefox, events, _) = crate::native::bidi::session::tests::fake_session().await;
    let mut received = firefox.bidi.subscribe_matching(|_| true);
    let mut state = maintenance_state();
    let wake = state.maintenance_wake.clone();
    firefox.bidi.wake_maintenance_on_events(wake.clone());
    state.bidi = Some(firefox);
    let state = Arc::new(Mutex::new(state));
    let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake, 0));

    let held = state.lock().await;
    for i in 0..3 {
        let event = serde_json::json!({
            "type": "event",
            "method": "browsingContext.userPromptOpened",
            "params": {"context": "ctx-active", "type": "confirm", "message": format!("prompt {i}")}
        });
        events.send(event.clone()).unwrap();
        assert_eq!(received.recv().await, Some(event));
        assert!(futures_util::poll!(&mut worker).is_pending());
    }
    assert!(held.pending_dialog.is_none());
    drop(held);
    assert!(
        state.try_lock().is_err(),
        "the worker should be waiting for the lock"
    );
    assert!(futures_util::poll!(&mut worker).is_pending());
    let held = state.try_lock().unwrap();
    assert_eq!(held.pending_dialog.as_ref().unwrap().message, "prompt 2");

    // There should be no extra pass queued from the other reader wakeups.
    assert!(futures_util::poll!(&mut worker).is_pending());
    drop(held);
    assert!(state.try_lock().is_ok());
}

#[tokio::test(start_paused = true)]
async fn test_browser_maintenance_autosaves_on_one_shot_deadlines() {
    use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply};

    let home = tempfile::tempdir().unwrap();
    let env = crate::test_utils::EnvGuard::new(&["HOME", "USERPROFILE"]);
    env.set("HOME", home.path().to_str().unwrap());
    env.set("USERPROFILE", home.path().to_str().unwrap());
    let (firefox, _events, calls) = fake_session_with_replies(|request| {
        assert_eq!(request["method"], "storage.getCookies");
        FakeReply::Error {
            error: "unknown error",
            message: "cannot read cookies",
        }
    })
    .await;
    let mut state = maintenance_state();
    state.bidi = Some(firefox);
    state.session_name = Some("autosave-deadline".into());
    state.restore_save = "always".into();
    let now = Instant::now();
    state.last_command_finished = Some(now);
    let wake = state.maintenance_wake.clone();
    wake.notify_one();
    let state = Arc::new(Mutex::new(state));
    let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake, 1_000));
    assert!(futures_util::poll!(&mut worker).is_pending());

    let mut last_attempt = None;
    // First wait for command quiet, then save again after the interval without a command.
    for due in [now + Duration::from_secs(2), now + Duration::from_secs(3)] {
        tokio::time::advance(due - Instant::now() - Duration::from_millis(1)).await;
        assert!(futures_util::poll!(&mut worker).is_pending());
        assert_eq!(
            state.try_lock().unwrap().last_autosave_attempt,
            last_attempt
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(futures_util::poll!(&mut worker).is_pending());
        assert!(
            state.try_lock().is_err(),
            "autosave should have started at {due:?}"
        );
        // The fake BiDi server uses real TCP. Don't let paused time jump
        // to the command timeout while the OS delivers its response.
        tokio::time::resume();
        let guard = tokio::select! {
            _ = &mut worker => panic!("maintenance worker stopped"),
            guard = state.lock() => guard,
        };
        tokio::time::pause();
        last_attempt = Some(due);
        assert_eq!(guard.last_autosave_attempt, last_attempt);
        assert_eq!(guard.restore_save_status, "error");
    }
    assert_eq!(calls.lock().unwrap().as_slice(), ["storage.getCookies"; 2]);
}

/// Guard against re-introducing `waitpid(-1)` in daemon code.
///
/// Issue #1035: a SIGCHLD handler that called `waitpid(-1, WNOHANG)` was
/// added in v0.22.3 to reap zombie Chrome processes. This races with
/// Rust's `Child::try_wait()` / `Child::wait()` because `waitpid(-1)`
/// reaps *any* child, stealing the exit status before Rust can collect
/// it. The result is ECHILD errors in `BrowserManager::has_process_exited()`
/// and `ChromeProcess::kill()`, which can leave the daemon in a broken
/// state or cause hangs on certain Linux configurations.
///
/// The daemon uses SIGCHLD to wake maintenance, which calls
/// `has_process_exited()` (which delegates to `Child::try_wait()`)
/// for targeted, race-free zombie detection.
#[test]
fn test_no_waitpid_minus_one_in_daemon() {
    let source = include_str!("../daemon.rs");
    // Only check production code (everything before `#[cfg(test)]`)
    let production_code = source.split("#[cfg(test)]").next().unwrap_or(source);
    assert!(
        !production_code.contains("waitpid(-1"),
        "daemon.rs production code must not call waitpid(-1, ...). \
         Use Child::try_wait() via has_process_exited() instead. \
         See issue #1035."
    );
}

/// Verify that `Child::try_wait()` correctly detects a crashed child
/// without needing a global SIGCHLD handler or `waitpid(-1)`.
/// This is what `has_process_exited()` uses in the fixed code.
#[cfg(unix)]
#[test]
fn test_child_try_wait_detects_exit_without_sigchld_handler() {
    use std::process::{Command, Stdio};

    let mut child = Command::new("/bin/sh")
        .args(["-c", "exit 42"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn child");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not exit before the deadline");
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(e) => panic!("try_wait() should succeed without waitpid(-1): {}", e),
        }
    };

    assert_eq!(status.code(), Some(42));
}

/// Regression test for #1101: idle timeout must fire even while the
/// drain interval ticks every 500 ms.  The bug was that `sleep_future`
/// was created **inside** the loop, so each drain tick dropped the
/// in-progress sleep and replaced it with a fresh one – the timer
/// could never reach its deadline.
#[tokio::test]
async fn test_idle_timeout_fires_despite_drain_interval() {
    let idle_timeout_ms: u64 = 1000;
    let mut drain_interval = tokio::time::interval(Duration::from_millis(500));
    drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let activity = IdleActivity::new();

    let start = tokio::time::Instant::now();

    let exited = tokio::time::timeout(Duration::from_secs(5), async {
        let mut idle_sleep_pin = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
            idle_timeout_ms,
        ))));

        loop {
            tokio::select! {
                _ = drain_interval.tick() => {}
                _ = async {
                    match idle_sleep_pin {
                        Some(ref mut s) => s.as_mut().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    break;
                }
                _ = activity.notified() => {
                    idle_sleep_pin = Some(Box::pin(
                        tokio::time::sleep(Duration::from_millis(idle_timeout_ms)),
                    ));
                    continue;
                }
            }
        }
    })
    .await;

    let elapsed = start.elapsed();

    assert!(
        exited.is_ok(),
        "idle timeout never fired – loop ran for >5 s (bug #1101)"
    );
    assert!(
        elapsed < Duration::from_millis(idle_timeout_ms + 500),
        "idle timeout took too long: {:?} (expected ~{} ms)",
        elapsed,
        idle_timeout_ms,
    );
}

/// Verify that `ChromeProcess::has_exited()` (which uses `Child::try_wait()`)
/// correctly detects a killed child, as browser maintenance does after
/// a child-exit notification.
#[cfg(unix)]
#[test]
fn test_has_exited_detects_killed_process() {
    use std::process::{Command, Stdio};

    let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn child");

    // Process should be running
    match child.try_wait() {
        Ok(None) => {} // expected
        other => panic!("expected Ok(None) for running process, got {:?}", other),
    }

    // Kill it (simulates Chrome crash)
    child.kill().expect("failed to kill child");
    std::thread::sleep(std::time::Duration::from_millis(100));

    // try_wait should detect the exit
    match child.try_wait() {
        Ok(Some(_)) => {} // expected: detected the crash
        other => panic!("expected Ok(Some(_)) after kill, got {:?}.", other),
    }
}
