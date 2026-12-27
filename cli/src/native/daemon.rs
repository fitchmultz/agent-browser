use futures_util::{future::FusedFuture, FutureExt};
use serde_json::Value;
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::signal;
use tokio::sync::{Mutex, MutexGuard, Notify, RwLock};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::actions::{
    auto_save_restore_state, close_all_browser_backends, execute_command,
    maybe_autosave_restore_state, next_autosave_deadline, DaemonState,
};
use super::browser_process::ProcessState;
use super::cdp::client::CdpClient;
use super::state;
use super::stream::{IdleActivity, StreamServer};
use crate::admission;
use crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION;
use crate::session_files::{owns_session, remove_daemon_files, SessionFile};
use crate::session_settings::{FsStore, Running, SecurityView, Store, DEFAULT_IDLE_TIMEOUT_MS};
use crate::validation::{is_valid_session_name, session_name_error};

/// What the daemon starts a session with: its settings and where the security
/// part of them is kept.
pub(super) struct Startup {
    pub settings: Running,
    pub store: Arc<dyn Store>,
}

#[cfg(unix)]
fn redirect_fd(
    file: fs::File,
    target: std::os::fd::RawFd,
) -> Result<(), (std::io::Error, fs::File)> {
    use std::os::fd::{AsRawFd, IntoRawFd};
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: The file owns fd throughout the call. Only daemon stdio
        // is replaced. dup2(fd, fd) would leave FD_CLOEXEC set.
        let result = unsafe {
            if fd == target {
                libc::fcntl(fd, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, target)
            }
        };
        if result != -1 {
            if fd == target {
                let _ = file.into_raw_fd();
            }
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err((error, file));
        }
    }
}

#[cfg(unix)]
pub(crate) fn fill_closed_stdio() -> std::io::Result<()> {
    // The CLI normally supplies null handles. Preserve any open descriptors
    // when the daemon is started directly, before opening sockets or logs.
    for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: F_GETFD queries the descriptor without taking ownership.
        if unsafe { libc::fcntl(target, libc::F_GETFD) } == -1 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/null")?;
            redirect_fd(file, target).map_err(|(e, _)| e)?;
        }
    }
    Ok(())
}

pub async fn run_daemon(session: &str) {
    if !is_valid_session_name(session) {
        eprintln!("{}", session_name_error(session));
        process::exit(1);
    }

    let socket_dir = get_daemon_socket_dir();
    if !socket_dir.exists() {
        let _ = fs::create_dir_all(&socket_dir);
    }

    // A stored security setting that cannot be used must stop the start with a
    // message the parent can show, so this runs before stderr goes away.
    if let Err(e) = super::network::check_allowed_domains_env() {
        eprintln!("{}", e);
        process::exit(1);
    }
    let store: Arc<dyn Store> = Arc::new(FsStore::new(&socket_dir, session));

    // On Unix the daemon listens on a Unix domain socket; on Windows it uses
    // TCP, so there is no .sock file, only a .port file written by the server.
    let socket_path = SessionFile::Socket.path_in(&socket_dir, session);

    // Bind before any session file is written or removed: a daemon that loses
    // the bind to a live one must leave that one's files alone, and it exits
    // here without taking the admission lock. On Unix the socket stays
    // unreachable until publish_listener, after the pid and version are
    // written; on Windows the port file, written by the server, makes the
    // daemon reachable.
    let listener = match bind_listener(&socket_dir, &socket_path, session).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("{}", e);
            process::exit(1);
        }
    };

    // The ceiling is the value the CLI resolved and passed down. It is checked
    // before any pid, version, or settings write, so a refused start leaves
    // nothing of this session behind; the guard holds the directory-wide
    // reservation until the daemon is visible.
    let admission_guard = match admission::limit_from_env() {
        Some(limit) => match admission::admit(&socket_dir, session, limit) {
            Ok(guard) => Some(guard),
            Err(message) => {
                #[cfg(unix)]
                let _ = fs::remove_file(pending_socket_path(&socket_path));
                eprintln!("{}", message);
                process::exit(1);
            }
        },
        None => None,
    };

    // Settings are read only after admission, so a refused start stores
    // nothing, and before stderr goes away, so a stored setting that cannot be
    // used still reaches the parent.
    let settings = match Running::boot(store.as_ref(), session) {
        Ok(settings) => settings,
        Err(e) => {
            // Nothing can reach this daemon, so its pending socket must not
            // outlive it either.
            #[cfg(unix)]
            let _ = fs::remove_file(pending_socket_path(&socket_path));
            eprintln!("{}", e);
            process::exit(1);
        }
    };

    // When debug mode is on, redirect stderr to a log file so daemon
    // output can be inspected (the daemon normally has stderr piped to its
    // parent which drops the read end after startup). This happens after
    // admission so a refusal reaches the parent, and before anything is
    // published so nothing is written to a pipe the parent may have dropped.
    #[cfg(unix)]
    if env::var("AGENT_BROWSER_DEBUG").is_ok() {
        let log_path = SessionFile::Log.path_in(&socket_dir, session);
        if let Ok(file) = fs::File::create(&log_path) {
            let _ = redirect_fd(file, libc::STDERR_FILENO);
            let _ = writeln!(
                std::io::stderr(),
                "[daemon] Debug logging started for session: {}",
                session
            );
        }
    } else {
        // Redirect stderr to /dev/null to prevent daemon crash when the
        // parent CLI drops the piped stderr handle after startup.  Cloud
        // providers (AgentCore, Browserbase, etc.) may write to stderr
        // during connection setup; a broken pipe would kill the daemon.
        if let Ok(devnull) = fs::File::create("/dev/null") {
            let _ = redirect_fd(devnull, libc::STDERR_FILENO);
        }
    }

    let pid_path = SessionFile::Pid.path_in(&socket_dir, session);
    let _ = fs::write(&pid_path, process::id().to_string());

    let version_path = SessionFile::Version.path_in(&socket_dir, session);
    let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));

    // A daemon that a `close` started runs without the ceiling. The marker
    // says so while it runs, so a later command for the session applies the
    // ceiling again instead of keeping an uncapped daemon for good.
    if env::var(admission::CLOSE_EXEMPT_ENV).is_ok() {
        let _ = fs::write(
            SessionFile::Exempt.path_in(&socket_dir, session),
            process::id().to_string(),
        );
    }

    let stream_path = SessionFile::Stream.path_in(&socket_dir, session);
    let _ = fs::remove_file(&stream_path);
    let _ = fs::remove_file(SessionFile::Engine.path_in(&socket_dir, session));
    let _ = fs::remove_file(SessionFile::Provider.path_in(&socket_dir, session));
    let _ = fs::remove_file(SessionFile::Extensions.path_in(&socket_dir, session));

    // The pid and version exist now, so the socket may become reachable.
    #[cfg(unix)]
    if let Err(e) = publish_listener(&socket_path) {
        // Nothing can reach this daemon, so it must not leave files that look
        // like a running session or keep its slot.
        if owns_session(&socket_dir, session, process::id()) {
            let _ = fs::remove_file(&pid_path);
            let _ = fs::remove_file(&version_path);
            let _ = fs::remove_file(SessionFile::Exempt.path_in(&socket_dir, session));
        }
        let _ = fs::remove_file(pending_socket_path(&socket_path));
        eprintln!("{}", e);
        process::exit(1);
    }

    #[cfg(windows)]
    {
        let _ = fs::remove_file(SessionFile::Port.path_in(&socket_dir, session));
    }

    // The reservation is visible now (a pid record, and on Unix a socket that
    // accepts), so the next starter may count this session.
    drop(admission_guard);

    if let Ok(days_str) = env::var("AGENT_BROWSER_STATE_EXPIRE_DAYS") {
        if let Ok(days) = days_str.parse::<u64>() {
            if days > 0 {
                let _ = state::state_clean(days);
            }
        }
    }

    let mut stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>> = None;
    let mut stream_server_instance: Option<Arc<StreamServer>> = None;
    let idle_activity = Arc::new(IdleActivity::new());
    let preferred_port = env::var("AGENT_BROWSER_STREAM_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    match StreamServer::start_without_client(
        preferred_port,
        session.to_string(),
        true,
        idle_activity.clone(),
    )
    .await
    {
        Ok((stream_server, client_slot)) => {
            stream_client = Some(client_slot.clone());
            if let Err(e) = fs::write(&stream_path, stream_server.port().to_string()) {
                let _ = writeln!(std::io::stderr(), "Failed to write .stream file: {}", e);
            }
            stream_server_instance = Some(Arc::new(stream_server));
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "Stream server failed to start: {}", e);
        }
    }

    let autosave_interval_ms = autosave_interval_ms_from_env();

    let result = run_socket_server(
        listener,
        session,
        stream_client,
        stream_server_instance,
        idle_activity,
        autosave_interval_ms,
        Startup { settings, store },
    )
    .await;

    // Leave the files alone if a replacement daemon for this session has
    // already taken over.
    if owns_session(&socket_dir, session, process::id()) {
        remove_daemon_files(&socket_dir, session);
    }

    if let Err(e) = result {
        let _ = writeln!(std::io::stderr(), "Daemon error: {}", e);
        process::exit(1);
    }
}

/// Where the socket is bound until the daemon's files are written.
#[cfg(unix)]
pub(crate) fn pending_socket_path(socket_path: &std::path::Path) -> PathBuf {
    socket_path.with_extension("tmp")
}

/// Binds the listening endpoint without touching a live daemon's files. A
/// socket nobody accepts on is stale and replaced; one that accepts means
/// another daemon owns the session, and the bind fails. The socket is bound
/// at a pending path, so nothing can connect before `publish_listener`.
#[cfg(unix)]
async fn bind_listener(
    _socket_dir: &std::path::Path,
    socket_path: &std::path::Path,
    _session: &str,
) -> Result<tokio::net::UnixListener, String> {
    if socket_path.exists() {
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            return Err("Failed to bind socket: Address already in use".to_string());
        }
        let _ = fs::remove_file(socket_path);
    }
    let pending = pending_socket_path(socket_path);
    let _ = fs::remove_file(&pending);
    tokio::net::UnixListener::bind(&pending).map_err(|e| format!("Failed to bind socket: {}", e))
}

/// Makes the bound socket reachable at its session path. The rename is atomic
/// and the listener keeps accepting on the renamed socket.
#[cfg(unix)]
fn publish_listener(socket_path: &std::path::Path) -> Result<(), String> {
    fs::rename(pending_socket_path(socket_path), socket_path)
        .map_err(|e| format!("Failed to publish socket: {}", e))
}

/// Binds the listening endpoint without touching a live daemon's files. A port
/// file that still accepts means another daemon owns the session.
#[cfg(windows)]
async fn bind_listener(
    socket_dir: &std::path::Path,
    _socket_path: &std::path::Path,
    session: &str,
) -> Result<tokio::net::TcpListener, String> {
    use tokio::net::TcpListener;

    let live_port = fs::read_to_string(SessionFile::Port.path_in(socket_dir, session))
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok());
    if let Some(port) = live_port {
        if let Ok(addr) = format!("127.0.0.1:{}", port).parse() {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_ok() {
                return Err("Failed to bind TCP: Address already in use".to_string());
            }
        }
    }

    // Try the hash-derived port first; if it is blocked (e.g. Windows Hyper-V
    // excluded port range), fall back to an OS-assigned ephemeral port.
    let preferred_port = get_port_for_session(session);
    match TcpListener::bind(format!("127.0.0.1:{}", preferred_port)).await {
        Ok(l) => Ok(l),
        Err(_) => TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind TCP: {}", e)),
    }
}

/// Stores the security settings again once the daemon is reachable. A
/// `close --all` that swept the file between this daemon reading it and
/// becoming visible (pid and socket) would otherwise leave a contained
/// session with nothing stored.
fn repair_stored_security(store: &dyn Store, security: &SecurityView) {
    if *security != SecurityView::default() {
        let _ = store.save(security);
    }
}

fn remaining_idle_timeout(activity: &IdleActivity, timeout_ms: u64) -> Option<Duration> {
    Duration::from_millis(timeout_ms).checked_sub(activity.elapsed())
}

/// Arms the idle timer from the timeout in effect now and the last activity.
/// A session setting can change the timeout while the daemon runs, so the
/// timer is never re-armed from a value read earlier.
fn arm_idle_sleep(activity: &IdleActivity) -> Option<std::pin::Pin<Box<tokio::time::Sleep>>> {
    let timeout = activity.timeout()?;
    let remaining = remaining_idle_timeout(activity, timeout.ms).unwrap_or_default();
    Some(Box::pin(tokio::time::sleep(remaining)))
}

/// Minimum ms between periodic session autosaves while the browser is open.
/// Defaults to 30s; 0 disables periodic autosave (save-on-close still runs).
fn autosave_interval_ms_from_env() -> u64 {
    env::var("AGENT_BROWSER_AUTOSAVE_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(30_000)
}

#[cfg(unix)]
async fn run_socket_server(
    listener: tokio::net::UnixListener,
    session: &str,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_activity: Arc<IdleActivity>,
    autosave_interval_ms: u64,
    startup: Startup,
) -> Result<(), String> {
    // Auto-shutdown the daemon after this many ms of inactivity (no commands
    // or dashboard input received). Applies a default when
    // AGENT_BROWSER_IDLE_TIMEOUT_MS is unset; an explicit 0 disables idle
    // shutdown entirely.
    let idle_timeout = startup.settings.idle_timeout();
    let security = startup.settings.security();
    let store = startup.store.clone();
    idle_activity.set_timeout(idle_timeout);

    repair_stored_security(store.as_ref(), &security);

    let state = DaemonState::new_with_stream(
        startup.settings,
        startup.store,
        stream_client,
        stream_server,
        idle_activity.clone(),
    );
    serve_connections(
        listener,
        session,
        state,
        idle_activity,
        autosave_interval_ms,
    )
    .await
}

#[cfg(unix)]
async fn serve_connections(
    listener: tokio::net::UnixListener,
    session: &str,
    state: DaemonState,
    idle_activity: Arc<IdleActivity>,
    autosave_interval_ms: u64,
) -> Result<(), String> {
    // Listen before accepting any command that might launch a browser.
    let mut child_exit = signal::unix::signal(signal::unix::SignalKind::child())
        .map_err(|e| format!("Failed to listen for browser exits: {e}"))?;
    // If another branch wins the race with SIGTERM, a fresh subscription
    // would miss the signal already delivered to the original receiver.
    let mut shutdown = std::pin::pin!(shutdown_signal());
    let idle_timeout_ms = idle_activity.timeout().map(|t| t.ms);
    let maintenance_wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let maintenance = tokio::spawn(browser_maintenance(
        state.clone(),
        maintenance_wake.clone(),
        autosave_interval_ms,
    ));

    // Lets handle_connection end the daemon loop after a "close" command,
    // instead of calling process::exit() which skips destructors and can
    // leave Chrome processes orphaned (issue #1113).
    let close = Arc::new(CloseHandshake::default());
    let mut connections = JoinSet::new();
    let mut closed_by_command = false;
    let browser_changed = Arc::new(Notify::new());
    let mut disconnect_wait = Box::pin(wait_for_disconnected_attachment(&state, &browser_changed));

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);
    let mut idle_lock: Option<IdleLock> = None;

    loop {
        let idle_timeout = idle_activity.timeout();
        let idle_timeout_ms = idle_timeout.map(|t| t.ms);
        tokio::select! {
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => {
                        connections.spawn(handle_connection(
                            stream,
                            state.clone(),
                            idle_activity.clone(),
                            close.clone(),
                            browser_changed.clone(),
                        ));
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            Some(()) = child_exit.recv() => {
                maintenance_wake.notify_one();
            }
            mut s = &mut disconnect_wait => {
                // Keep the state locked until queued commands can no longer run.
                close.drain_on_disconnect(listener, &mut connections).await;
                shutdown_backends(&mut s).await;
                maintenance.abort();
                let _ = maintenance.await;
                return Ok(());
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() && idle_lock.is_none() => {
                // Wait for the state lock in its own branch so a command
                // holding it does not stop the loop accepting connections.
                idle_lock = Some(Box::pin(state.clone().lock_owned()));
            }
            s = async { idle_lock.as_mut().expect("idle lock armed").await }, if idle_lock.is_some() => {
                idle_lock = None;
                let mut s = s;
                let idle_timeout = idle_activity.timeout();
                let Some(timeout_ms) = idle_timeout.map(|t| t.ms) else {
                    idle_sleep_pin = None;
                    continue;
                };
                // The timer may have expired while a command held the state
                // lock. Command completion refreshes the shared activity
                // clock before releasing that lock, so re-check it here.
                if let Some(remaining) =
                    remaining_idle_timeout(&idle_activity, timeout_ms)
                {
                    idle_sleep_pin = Some(Box::pin(tokio::time::sleep(remaining)));
                    continue;
                }
                // The default timeout is a leak backstop, not a lifecycle
                // policy: never pull a headed, WebDriver, or attached browser
                // out from under a human. Re-arm and keep waiting instead.
                if idle_timeout.is_some_and(|t| t.is_default)
                    && s.blocks_default_idle_shutdown()
                {
                    idle_sleep_pin =
                        Some(Box::pin(tokio::time::sleep(Duration::from_millis(timeout_ms))));
                    continue;
                }
                if idle_timeout.is_some_and(|t| t.is_default) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Idle for {}m with no commands or dashboard input; saving configured restore state and shutting down (AGENT_BROWSER_IDLE_TIMEOUT_MS=0 disables)",
                        DEFAULT_IDLE_TIMEOUT_MS / 60_000
                    );
                }
                let _ = auto_save_restore_state(&mut s).await;
                shutdown_backends(&mut s).await;
                break;
            }
            _ = idle_activity.notified() => {
                idle_sleep_pin = arm_idle_sleep(&idle_activity);
                continue;
            }
            _ = close.requested.notified() => {
                // "close" command was handled; browser already closed by
                // handle_close(). Break to run cleanup and exit gracefully
                // so destructors fire.
                closed_by_command = true;
                break;
            }
            _ = &mut shutdown => {
                // Release any place the disconnect watcher has in the lock queue.
                drop(disconnect_wait);
                // An armed idle lock already holds a place in the lock queue;
                // await it rather than queueing behind it.
                let mut s = match idle_lock.take() {
                    Some(idle_lock) => idle_lock.await,
                    None => state.clone().lock_owned().await,
                };
                let _ = auto_save_restore_state(&mut s).await;
                shutdown_backends(&mut s).await;
                break;
            }
        }
    }

    maintenance.abort();
    let _ = maintenance.await;
    if closed_by_command {
        close.finish(listener, session).await;
    }

    Ok(())
}

#[cfg(windows)]
async fn run_socket_server(
    listener: tokio::net::TcpListener,
    session: &str,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_activity: Arc<IdleActivity>,
    autosave_interval_ms: u64,
    startup: Startup,
) -> Result<(), String> {
    // Auto-shutdown the daemon after this many ms of inactivity (no commands
    // or dashboard input received). Applies a default when
    // AGENT_BROWSER_IDLE_TIMEOUT_MS is unset; an explicit 0 disables idle
    // shutdown entirely.
    let idle_timeout = startup.settings.idle_timeout();
    let security = startup.settings.security();
    let store = startup.store.clone();
    idle_activity.set_timeout(idle_timeout);
    let idle_timeout_ms = idle_timeout.map(|t| t.ms);

    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {}", e))?
        .port();

    let port_path = SessionFile::Port.path_in(&get_daemon_socket_dir(), session);
    let _ = fs::write(&port_path, actual_port.to_string());
    repair_stored_security(store.as_ref(), &security);

    let state = DaemonState::new_with_stream(
        startup.settings,
        startup.store,
        stream_client,
        stream_server,
        idle_activity.clone(),
    );
    let maintenance_wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let maintenance = tokio::spawn(browser_maintenance(
        state.clone(),
        maintenance_wake,
        autosave_interval_ms,
    ));

    let close = Arc::new(CloseHandshake::default());
    let mut closed_by_command = false;
    let browser_changed = Arc::new(Notify::new());
    let mut disconnect_wait = Box::pin(wait_for_disconnected_attachment(&state, &browser_changed));

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);
    let mut idle_lock: Option<IdleLock> = None;

    loop {
        let idle_timeout = idle_activity.timeout();
        let idle_timeout_ms = idle_timeout.map(|t| t.ms);
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => {
                        let state = state.clone();
                        let idle_activity = idle_activity.clone();
                        let close = close.clone();
                        let browser_changed = browser_changed.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, state, idle_activity, close, browser_changed).await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            mut s = &mut disconnect_wait => {
                shutdown_backends(&mut s).await;
                break;
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() && idle_lock.is_none() => {
                // Wait for the state lock in its own branch so a command
                // holding it does not stop the loop accepting connections.
                idle_lock = Some(Box::pin(state.clone().lock_owned()));
            }
            s = async { idle_lock.as_mut().expect("idle lock armed").await }, if idle_lock.is_some() => {
                idle_lock = None;
                let mut s = s;
                let idle_timeout = idle_activity.timeout();
                let Some(timeout_ms) = idle_timeout.map(|t| t.ms) else {
                    idle_sleep_pin = None;
                    continue;
                };
                if let Some(remaining) =
                    remaining_idle_timeout(&idle_activity, timeout_ms)
                {
                    idle_sleep_pin = Some(Box::pin(tokio::time::sleep(remaining)));
                    continue;
                }
                // The default timeout is a leak backstop, not a lifecycle
                // policy: never pull a headed, WebDriver, or attached browser
                // out from under a human. Re-arm and keep waiting instead.
                if idle_timeout.is_some_and(|t| t.is_default)
                    && s.blocks_default_idle_shutdown()
                {
                    idle_sleep_pin =
                        Some(Box::pin(tokio::time::sleep(Duration::from_millis(timeout_ms))));
                    continue;
                }
                if idle_timeout.is_some_and(|t| t.is_default) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Idle for {}m with no commands or dashboard input; saving configured restore state and shutting down (AGENT_BROWSER_IDLE_TIMEOUT_MS=0 disables)",
                        DEFAULT_IDLE_TIMEOUT_MS / 60_000
                    );
                }
                let _ = auto_save_restore_state(&mut s).await;
                shutdown_backends(&mut s).await;
                break;
            }
            _ = idle_activity.notified() => {
                idle_sleep_pin = arm_idle_sleep(&idle_activity);
                continue;
            }
            _ = close.requested.notified() => {
                closed_by_command = true;
                break;
            }
            _ = shutdown_signal() => {
                // Release any place the disconnect watcher has in the lock queue.
                drop(disconnect_wait);
                // An armed idle lock already holds a place in the lock queue;
                // await it rather than queueing behind it.
                let mut s = match idle_lock.take() {
                    Some(idle_lock) => idle_lock.await,
                    None => state.clone().lock_owned().await,
                };
                let _ = auto_save_restore_state(&mut s).await;
                shutdown_backends(&mut s).await;
                break;
            }
        }
    }

    maintenance.abort();
    let _ = maintenance.await;
    if closed_by_command {
        close.finish(listener, session).await;
    }

    Ok(())
}

/// With the command lock held, reclaim any batch maintenance is finishing
/// before it can be aborted. No retry owner remains after daemon shutdown.
async fn shutdown_backends(state: &mut DaemonState) {
    let _ = close_all_browser_backends(state).await;
    state.pending_teardown.join_workers().await;
    let pending = state.pending_teardown.take();
    if !pending.is_empty() {
        // Each process destructor performs its terminal kill and leader reap.
        let _ = tokio::task::spawn_blocking(move || drop(pending)).await;
    }
}

type IdleLock = std::pin::Pin<
    Box<dyn std::future::Future<Output = tokio::sync::OwnedMutexGuard<DaemonState>> + Send>,
>;

async fn wait_for_disconnected_attachment<'a>(
    state: &'a Mutex<DaemonState>,
    browser_changed: &Notify,
) -> MutexGuard<'a, DaemonState> {
    loop {
        // Register before reading the browser so a concurrent attach cannot be missed.
        let notified = browser_changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let closed = {
            let guard = state.lock().await;
            guard.external_browser().map(|mgr| mgr.disconnect_signal())
        };
        let Some(mut closed) = closed else {
            notified.await;
            continue;
        };
        tokio::select! {
            result = closed.wait_for(|&closed| closed) => {
                if result.is_err() {
                    continue;
                }
            }
            _ = notified => continue,
        }

        // A command may have replaced the browser. Check the current transport
        // under the lock and keep it through shutdown.
        let guard = state.lock().await;
        if guard
            .external_browser()
            .is_some_and(|mgr| !mgr.client.is_transport_open())
        {
            return guard;
        }
    }
}

/// Wait for work without polling or blocking the accept loop. While a command
/// holds the lock, one pending pass absorbs all reader and command wakeups.
async fn browser_maintenance(
    state: Arc<Mutex<DaemonState>>,
    wake: Arc<Notify>,
    autosave_interval_ms: u64,
) {
    let mut active_deadline = None;
    let mut retry_after = None;
    // The queue owns the blocking worker through shutdown. Only its receipt
    // lives here, so an old group cannot stall a replacement's event drain.
    let mut retry = std::pin::pin!(futures_util::future::Fuse::terminated());
    loop {
        let deadline = [active_deadline, retry_after].into_iter().flatten().min();
        tokio::select! {
            _ = wake.notified() => {}
            _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {}
            _ = &mut retry => {
                let next = Instant::now() + Duration::from_millis(100);
                if !state.lock().await.pending_teardown.is_empty() {
                    retry_after = Some(next);
                }
                continue;
            }
        }
        let mut state = state.lock().await;
        // Fold in wakeups that arrived while waiting for the lock. The channels
        // still hold their events; wakeups during the drain queue another pass.
        let _ = wake.notified().now_or_never();
        active_deadline = maintain_active_browser(&mut state, autosave_interval_ms).await;
        if retry.is_terminated() && retry_after.is_none_or(|at| at <= Instant::now()) {
            retry_after = None;
            if !state.pending_teardown.is_empty() {
                retry.set(state.pending_teardown.start_retry().fuse());
            }
        }
    }
}

async fn maintain_active_browser(
    state: &mut DaemonState,
    autosave_interval_ms: u64,
) -> Option<Instant> {
    // Only reap children this daemon owns. A closed CDP transport alone says
    // nothing about whether its process exited.
    let process_state = state
        .browser
        .as_mut()
        .map(|mgr| mgr.process_state())
        .or_else(|| state.bidi.as_mut().map(|ff| ff.process_state()))
        .or_else(|| state.webdriver.as_mut().map(|wb| wb.process_state()))
        .unwrap_or(ProcessState::Running);
    let draining_deadline = match process_state {
        ProcessState::Exited => {
            let _ = close_all_browser_backends(state).await;
            return None;
        }
        // Orphaned helpers report to init, not to our SIGCHLD listener.
        ProcessState::Draining => Some(Instant::now() + Duration::from_millis(100)),
        ProcessState::Running => None,
    };
    if state.browser.is_none() && state.bidi.is_none() {
        return draining_deadline;
    }

    // Drain dialogs before checking the deadline, so a save never runs
    // against a renderer blocked on a newly opened dialog.
    let drain_failed = if let Err(error) = state.drain_cdp_events_background().await {
        let _ = writeln!(
            std::io::stderr(),
            "Failed to apply browser network controls: {}",
            error
        );
        true
    } else {
        maybe_autosave_restore_state(state, autosave_interval_ms).await;
        state.sync_firefox_live().await;
        false
    };

    let autosave = next_autosave_deadline(state, autosave_interval_ms);
    // Only a ready pointer release needs a retry timer. An unsupported data
    // collector can wait for the next command or browser event to try again.
    let retry = Instant::now() + Duration::from_millis(100);
    let autosave = if drain_failed {
        autosave.map(|due| due.max(retry))
    } else {
        autosave
    };
    [
        autosave,
        draining_deadline,
        state.bidi_release_pending().then_some(retry),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Orders a `close` between the connection that handled it and the accept
/// loop: the loop stops listening first and only then is the reply sent, so a
/// command issued right after `close` returns is refused and starts a fresh
/// daemon instead of reaching this exiting one (issue #2134).
#[derive(Default)]
struct CloseHandshake {
    requested: Notify,
    listener_closed: Notify,
    replied: Notify,
    disconnected: tokio::sync::watch::Sender<bool>,
}

impl CloseHandshake {
    const REPLY_TIMEOUT: Duration = Duration::from_secs(1);

    /// Let completed commands deliver their replies, but don't wait forever for
    /// a client that stopped reading. Idle and queued connections exit at once.
    async fn drain_on_disconnect<L>(&self, listener: L, connections: &mut JoinSet<()>) {
        // A concurrent close may already be waiting for permission to reply.
        drop(listener);
        self.listener_closed.notify_one();
        self.disconnected.send_replace(true);
        let drain = async { while connections.join_next().await.is_some() {} };
        if tokio::time::timeout(Self::REPLY_TIMEOUT, drain)
            .await
            .is_err()
        {
            connections.shutdown().await;
        }
    }

    /// Removes the session's files before the reply is sent, so a `close` that
    /// returns leaves nothing of the session behind: no record a later command
    /// could take for a live daemon, and no slot held against the next start.
    async fn finish<L>(&self, listener: L, session: &str) {
        drop(listener);
        let socket_dir = get_daemon_socket_dir();
        if owns_session(&socket_dir, session, process::id()) {
            remove_daemon_files(&socket_dir, session);
        }
        self.listener_closed.notify_one();
        let _ = tokio::time::timeout(Self::REPLY_TIMEOUT, self.replied.notified()).await;
    }
}

async fn handle_connection<S>(
    stream: S,
    state: std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_activity: Arc<IdleActivity>,
    close: Arc<CloseHandshake>,
    browser_changed: Arc<Notify>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    let mut disconnect = close.disconnected.subscribe();
    let disconnected = disconnect.wait_for(|&closed| closed);
    tokio::pin!(disconnected);

    loop {
        line.clear();
        let read = tokio::select! {
            _ = &mut disconnected => return,
            read = buf_reader.read_line(&mut line) => read,
        };
        match read {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                if looks_like_http(trimmed) {
                    break;
                }

                let cmd: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err = serde_json::json!({
                            "success": false,
                            "error": format!("Invalid JSON: {}", e),
                        });
                        let mut resp = serde_json::to_string(&err).unwrap_or_default();
                        resp.push('\n');
                        let _ = writer.write_all(resp.as_bytes()).await;
                        continue;
                    }
                };

                idle_activity.mark();

                let action = cmd
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();

                let response = {
                    let mut s = tokio::select! {
                        _ = &mut disconnected => return,
                        s = state.lock() => s,
                    };
                    let response = execute_command(&cmd, &mut s).await;
                    // Reply delivery cannot re-lock state while disconnect drains it.
                    if response.get("code").and_then(Value::as_str) == Some("page_wedged") {
                        if let Some(id) = response.get("id").and_then(Value::as_str) {
                            s.wedge_report_delivered(id);
                        }
                    }
                    // Refresh while the state lock is still held. An idle
                    // timer waiting on this command will observe the updated
                    // clock as soon as it acquires the lock.
                    idle_activity.mark();
                    response
                };

                browser_changed.notify_waiters();

                let closing = close_completed_response(&action, &response);
                if closing {
                    close.requested.notify_one();
                    close.listener_closed.notified().await;
                }
                let mut resp = serde_json::to_string(&response).unwrap_or_default();
                resp.push('\n');
                let written = writer.write_all(resp.as_bytes()).await.is_ok();
                if closing {
                    let _ = writer.flush().await;
                    close.replied.notify_one();
                    return;
                }
                if !written {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn looks_like_http(line: &str) -> bool {
    let prefixes = [
        "GET ", "POST ", "PUT ", "DELETE ", "PATCH ", "HEAD ", "OPTIONS ", "CONNECT ", "TRACE ",
    ];
    prefixes.iter().any(|p| line.starts_with(p))
}

fn close_completed_response(action: &str, response: &Value) -> bool {
    let result = match action {
        "close" | INTERNAL_DAEMON_SHUTDOWN_ACTION => response,
        "confirm" if response["success"] == true && response["data"]["action"] == "close" => {
            &response["data"]["result"]
        }
        _ => return false,
    };
    result["success"] == true && result["data"]["closed"] == true
}

fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        let mut sigint = match signal::unix::signal(signal::unix::SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGINT handler: {}", e);
                process::exit(1);
            }
        };
        let mut sigterm = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Failed to install SIGTERM handler: {}",
                    e
                );
                process::exit(1);
            }
        };
        let mut sighup = match signal::unix::signal(signal::unix::SignalKind::hangup()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGHUP handler: {}", e);
                process::exit(1);
            }
        };

        async move {
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
                _ = sighup.recv() => {}
            }
        }
    }

    #[cfg(windows)]
    async {
        if let Err(e) = signal::ctrl_c().await {
            let _ = writeln!(std::io::stderr(), "Failed to install Ctrl+C handler: {}", e);
            process::exit(1);
        }
    }
}

fn get_daemon_socket_dir() -> PathBuf {
    crate::connection::get_socket_dir()
}

#[cfg(windows)]
fn get_port_for_session(session: &str) -> u16 {
    crate::connection::get_port_for_session(session)
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;
    use crate::native::{actions::tests::mock_cdp, browser::BrowserManager};
    use crate::session_settings::{resolve_idle_timeout, IdleTimeout, MemStore};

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
            // SAFETY: fstat initializes stat on success; the descriptor is only queried.
            let device = unsafe {
                assert_eq!(libc::fstat(libc::STDERR_FILENO, stat.as_mut_ptr()), 0);
                stat.assume_init().st_rdev as u64
            };
            assert_eq!(device, fs::metadata("/dev/null").unwrap().rdev());
            runtime.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                redirect_fd(fs::File::create(path).unwrap(), libc::STDERR_FILENO).unwrap();
                let addr = listener.local_addr().unwrap();
                tokio::time::timeout(Duration::from_secs(3), async {
                    tokio::try_join!(listener.accept(), tokio::net::TcpStream::connect(addr))
                        .unwrap();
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
            let mut delivered =
                signal::unix::signal(signal::unix::SignalKind::terminate()).unwrap();
            let dir = tempfile::tempdir().unwrap();
            // select! randomizes its starting branch. Make activity and a
            // delivered SIGTERM ready together, exercising both orders.
            for round in 0..32 {
                let listener =
                    tokio::net::UnixListener::bind(dir.path().join(round.to_string())).unwrap();
                let activity = Arc::new(IdleActivity::new());
                let mut server = std::pin::pin!(serve_connections(
                    listener,
                    "test",
                    maintenance_state(),
                    activity.clone(),
                    0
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
            .err()
            .expect("second bind must lose to the live daemon");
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
        use tokio::io::AsyncReadExt;
        use tokio::net::{UnixListener, UnixStream};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attached.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut state = maintenance_state();
        let browser = external_browser().await;
        let transport = browser.client.clone();
        state.browser = Some(browser);
        let server = serve_connections(
            listener,
            "attached",
            state,
            Arc::new(IdleActivity::new()),
            0,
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
        use tokio::io::AsyncReadExt;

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
            close.drain_on_disconnect((), &mut connections),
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
                let (firefox, events, _) =
                    crate::native::bidi::session::tests::fake_session().await;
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
        let activity = Arc::new(IdleActivity::new());
        activity.set_timeout(Some(IdleTimeout {
            ms: 150,
            is_default: false,
        }));
        let server = serve_connections(listener, "idle", state, activity, 0);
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
        let source = include_str!("daemon.rs");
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
}
