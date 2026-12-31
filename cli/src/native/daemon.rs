use futures_util::{future::FusedFuture, FutureExt};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::Duration;

use tokio::signal;
use tokio::sync::{Mutex, MutexGuard, Notify};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::actions::{
    auto_save_restore_state, close_all_browser_backends, maybe_autosave_restore_state,
    next_autosave_deadline, DaemonState,
};
use super::bidi::network::AbortOnDrop;
use super::browser_process::ProcessState;
use super::state;
use super::stream::{IdleActivity, StreamServer};
use crate::admission;
use crate::connection::{publication_lock_name, SpawnLock};
use crate::session_files::{owns_session, remove_daemon_files, SessionFile};
use crate::session_settings::{FsStore, Running, SecurityView, Store, DEFAULT_IDLE_TIMEOUT_MS};
use crate::validation::{is_valid_session_name, session_name_error};

mod connection;
use connection::{handle_connection, report_connection_result, CloseHandshake};

#[cfg(unix)]
type DaemonListener = tokio::net::UnixListener;
#[cfg(windows)]
type DaemonListener = tokio::net::TcpListener;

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
        let result = if fd == target {
            // SAFETY: file owns fd. Clear FD_CLOEXEC without replacing it.
            unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }
        } else {
            // SAFETY: file owns fd. The caller selects the replacement descriptor.
            unsafe { libc::dup2(fd, target) }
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

struct DaemonExit(String);

/// Cleans up unpublished startup metadata or the running session's files, but
/// never removes files a replacement daemon has already taken over.
struct DaemonFiles<'a> {
    dir: &'a Path,
    session: &'a str,
    #[cfg(unix)]
    pending_socket: Option<PathBuf>,
    wrote_pid: bool,
    published: bool,
}

impl DaemonFiles<'_> {
    fn lock_publication(dir: &Path, session: &str) -> Result<SpawnLock, String> {
        SpawnLock::acquire_in(dir, &publication_lock_name(session))
    }

    fn remove_owned_files(&mut self) -> Result<SpawnLock, String> {
        let publication = Self::lock_publication(self.dir, self.session)?;
        if self.wrote_pid && owns_session(self.dir, self.session, process::id()) {
            remove_daemon_files(self.dir, self.session);
        }
        self.wrote_pid = false;
        Ok(publication)
    }
}

impl Drop for DaemonFiles<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(path) = &self.pending_socket {
            let _ = fs::remove_file(path);
        }
        if self.published {
            if self.wrote_pid {
                drop(self.remove_owned_files());
            }
        } else if self.wrote_pid {
            // Startup still holds the publication lock. A failed write can
            // leave a partial PID, so ownership cannot rely on parsing it.
            for file in [
                SessionFile::Pid,
                SessionFile::Version,
                SessionFile::Exempt,
                SessionFile::Port,
            ] {
                let _ = fs::remove_file(file.path_in(self.dir, self.session));
            }
        }
    }
}

pub async fn run_daemon(session: &str) {
    if let Err(DaemonExit(message)) = run_daemon_inner(session).await {
        let _ = writeln!(std::io::stderr(), "{message}");
        process::exit(1);
    }
}

async fn run_daemon_inner(session: &str) -> Result<(), DaemonExit> {
    if !is_valid_session_name(session) {
        return Err(DaemonExit(session_name_error(session)));
    }

    let socket_dir = get_daemon_socket_dir();
    fs::create_dir_all(&socket_dir).map_err(|error| {
        DaemonExit(format!("Failed to create daemon socket directory: {error}"))
    })?;

    // A stored security setting that cannot be used must stop the start with a
    // message the parent can show, so this runs before stderr goes away.
    super::network::check_allowed_domains_env().map_err(DaemonExit)?;
    let store: Arc<dyn Store> = Arc::new(FsStore::new(&socket_dir, session));
    let socket_path = SessionFile::Socket.path_in(&socket_dir, session);

    // Declared before the file guard so it also protects rollback on startup
    // errors. A replacement cannot bind or publish while teardown unlinks.
    let startup_lock = DaemonFiles::lock_publication(&socket_dir, session).map_err(DaemonExit)?;
    // A daemon that loses the bind to a live one must leave its files alone.
    let listener = bind_listener(&socket_dir, &socket_path, session)
        .await
        .map_err(DaemonExit)?;
    let admission_guard;
    let mut files = DaemonFiles {
        dir: &socket_dir,
        session,
        #[cfg(unix)]
        pending_socket: Some(pending_socket_path(&socket_path)),
        wrote_pid: false,
        published: false,
    };

    // Keep the directory-wide admission reservation until the session is
    // visible. A refused start does not write pid, version, or settings.
    admission_guard = admission::limit_from_env()
        .map(|limit| admission::admit(&socket_dir, session, limit))
        .transpose()
        .map_err(DaemonExit)?;
    let settings =
        Running::boot(store.as_ref(), session).map_err(|error| DaemonExit(error.to_string()))?;
    let signals = DaemonSignals::install().map_err(DaemonExit)?;

    let pid = process::id().to_string();
    let write_session_file = |file: SessionFile, value: &str| {
        fs::write(file.path_in(&socket_dir, session), value).map_err(|error| {
            DaemonExit(format!(
                "Failed to write daemon .{} file: {error}",
                file.extension()
            ))
        })
    };
    files.wrote_pid = true;
    write_session_file(SessionFile::Pid, &pid)?;
    write_session_file(SessionFile::Version, env!("CARGO_PKG_VERSION"))?;
    // A daemon started by `close` runs without the ceiling. The marker lets
    // later commands apply the ceiling instead of keeping it uncapped.
    if env::var(admission::CLOSE_EXEMPT_ENV).is_ok() {
        write_session_file(SessionFile::Exempt, &pid)?;
    }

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

    for file in [
        SessionFile::Stream,
        SessionFile::Engine,
        SessionFile::Provider,
        SessionFile::Extensions,
    ] {
        let _ = fs::remove_file(file.path_in(&socket_dir, session));
    }

    // Publish only after the metadata and signal handlers are ready.
    #[cfg(unix)]
    {
        publish_listener(&socket_path).map_err(DaemonExit)?;
        files.pending_socket = None;
    }
    #[cfg(windows)]
    {
        let port = listener
            .local_addr()
            .map_err(|error| DaemonExit(format!("Failed to get local address: {error}")))?
            .port();
        write_session_file(SessionFile::Port, &port.to_string())?;
    }
    files.published = true;
    drop(admission_guard);
    drop(startup_lock);

    if let Ok(days_str) = env::var("AGENT_BROWSER_STATE_EXPIRE_DAYS") {
        if let Ok(days) = days_str.parse::<u64>() {
            if days > 0 {
                let _ = state::state_clean(days);
            }
        }
    }

    run_socket_server(listener, &mut files, Startup { settings, store }, signals)
        .await
        .map_err(|error| DaemonExit(format!("Daemon error: {error}")))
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
        use std::io::ErrorKind;
        match tokio::net::UnixStream::connect(socket_path).await {
            Ok(_) => return Err("Failed to bind socket: Address already in use".to_string()),
            Err(error) => match error.kind() {
                ErrorKind::ConnectionRefused | ErrorKind::NotFound => {
                    let _ = fs::remove_file(socket_path);
                }
                // A full accept queue can make a nonblocking connect fail.
                ErrorKind::WouldBlock => {
                    return Err("Failed to bind socket: Address already in use".to_string());
                }
                _ => return Err(format!("Failed to inspect existing socket: {error}")),
            },
        }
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

async fn run_socket_server(
    listener: DaemonListener,
    files: &mut DaemonFiles<'_>,
    startup: Startup,
    signals: DaemonSignals,
) -> Result<(), String> {
    let idle_activity = Arc::new(IdleActivity::new());
    let preferred_port = env::var("AGENT_BROWSER_STREAM_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let (stream_server, stream_client) = match StreamServer::start_without_client(
        preferred_port,
        files.session.to_string(),
        true,
        idle_activity.clone(),
    )
    .await
    {
        Ok((server, client)) => {
            let path = SessionFile::Stream.path_in(files.dir, files.session);
            if let Err(error) = fs::write(path, server.port().to_string()) {
                let _ = writeln!(std::io::stderr(), "Failed to write .stream file: {error}");
            }
            (Some(Arc::new(server)), Some(client))
        }
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "Stream server failed to start: {error}");
            (None, None)
        }
    };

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
        files,
        state,
        idle_activity,
        autosave_interval_ms_from_env(),
        signals,
    )
    .await
}

async fn serve_connections(
    listener: DaemonListener,
    files: &mut DaemonFiles<'_>,
    state: DaemonState,
    idle_activity: Arc<IdleActivity>,
    autosave_interval_ms: u64,
    mut signals: DaemonSignals,
) -> Result<(), String> {
    // Keep the original receivers for the whole loop: re-subscribing could
    // miss a shutdown signal delivered when another select branch won.
    let mut shutdown = std::pin::pin!(signals.shutdown.recv());
    let idle_timeout_ms = idle_activity.timeout().map(|t| t.ms);
    let maintenance_wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let mut maintenance = AbortOnDrop(tokio::spawn(browser_maintenance(
        state.clone(),
        maintenance_wake.clone(),
        autosave_interval_ms,
    )));

    // Lets handle_connection end the daemon loop after a "close" command,
    // instead of calling process::exit() which skips destructors and can
    // leave Chrome processes orphaned (issue #1113).
    let close = Arc::new(CloseHandshake::default());
    let mut connections = JoinSet::new();
    let browser_changed = Arc::new(Notify::new());
    let mut disconnect_wait = Box::pin(wait_for_disconnected_attachment(&state, &browser_changed));

    let mut idle_sleep_pin =
        idle_timeout_ms.map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
    let mut idle_lock: Option<IdleLock> = None;

    let result = loop {
        let idle_timeout = idle_activity.timeout();
        let idle_timeout_ms = idle_timeout.map(|t| t.ms);
        tokio::select! {
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                report_connection_result(result);
            }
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
            Some(()) = async {
                #[cfg(unix)]
                return signals.child_exit.recv().await;
                #[cfg(windows)]
                std::future::pending::<Option<()>>().await
            } => {
                maintenance_wake.notify_one();
            }
            mut s = &mut disconnect_wait => {
                // Keep the state locked until queued commands can no longer run.
                let result = close.finish(listener, files, &mut connections).await;
                shutdown_backends(&mut s).await;
                break result;
            }
            _ = wait_until_ready(idle_sleep_pin.as_mut()), if idle_timeout_ms.is_some() && idle_lock.is_none() => {
                // Wait for the state lock in its own branch so a command
                // holding it does not stop the loop accepting connections.
                idle_lock = Some(Box::pin(state.clone().lock_owned()));
            }
            s = wait_until_ready(idle_lock.as_mut()) => {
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
                let result = close.finish(listener, files, &mut connections).await;
                let _ = auto_save_restore_state(&mut s).await;
                shutdown_backends(&mut s).await;
                break result;
            }
            _ = idle_activity.notified() => {
                idle_sleep_pin = arm_idle_sleep(&idle_activity);
                continue;
            }
            _ = close.wait_requested() => {
                drop(disconnect_wait);
                drop(idle_lock);
                let result = close.finish(listener, files, &mut connections).await;
                shutdown_backends(&mut *state.lock().await).await;
                break result;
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
                let result = close.finish(listener, files, &mut connections).await;
                let _ = auto_save_restore_state(&mut s).await;
                shutdown_backends(&mut s).await;
                break result;
            }
        }
    };

    maintenance.0.abort();
    if let Err(error) = (&mut maintenance.0).await {
        if !error.is_cancelled() {
            let _ = writeln!(
                std::io::stderr(),
                "Browser maintenance task failed: {error}"
            );
        }
    }
    // Do not publish a replacement until the retiring daemon finishes
    // autosaving, releasing the browser, and joining maintenance.
    result.map(drop)
}

async fn wait_until_ready<F: std::future::Future>(future: Option<F>) -> F::Output {
    match future {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

/// With the command lock held, reclaim any batch maintenance is finishing
/// before it can be aborted. No retry owner remains after daemon shutdown.
async fn shutdown_backends(state: &mut DaemonState) {
    if let Some(server) = state.stream_server.take() {
        server.shutdown().await;
    }
    close_backends(state).await;
    state.pending_teardown.join_workers().await;
    let pending = state.pending_teardown.take();
    if !pending.is_empty() {
        // Each process destructor performs its terminal kill and leader reap.
        if let Err(error) = tokio::task::spawn_blocking(move || drop(pending)).await {
            let _ = writeln!(std::io::stderr(), "Browser teardown task failed: {error}");
        }
    }
}

async fn close_backends(state: &mut DaemonState) {
    if let Err(error) = close_all_browser_backends(state).await {
        let _ = writeln!(
            std::io::stderr(),
            "Failed to close browser backends: {error}"
        );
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
            _ = wait_until_ready(deadline.map(tokio::time::sleep_until)) => {}
            result = &mut retry => {
                if let Err(error) = result {
                    let _ = writeln!(std::io::stderr(), "Browser teardown retry failed: {error}");
                }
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
            close_backends(state).await;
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

struct DaemonSignals {
    shutdown: ShutdownSignals,
    #[cfg(unix)]
    child_exit: signal::unix::Signal,
}

#[cfg(unix)]
struct ShutdownSignals {
    interrupt: signal::unix::Signal,
    terminate: signal::unix::Signal,
    hangup: signal::unix::Signal,
}

#[cfg(windows)]
type ShutdownSignals = signal::windows::CtrlC;

impl DaemonSignals {
    fn install() -> Result<Self, String> {
        #[cfg(unix)]
        {
            use signal::unix::{signal, SignalKind};
            let listen = |kind, name| {
                signal(kind).map_err(|error| format!("Failed to install {name} handler: {error}"))
            };
            Ok(Self {
                shutdown: ShutdownSignals {
                    interrupt: listen(SignalKind::interrupt(), "SIGINT")?,
                    terminate: listen(SignalKind::terminate(), "SIGTERM")?,
                    hangup: listen(SignalKind::hangup(), "SIGHUP")?,
                },
                child_exit: listen(SignalKind::child(), "SIGCHLD")?,
            })
        }
        #[cfg(windows)]
        {
            let shutdown = signal::windows::ctrl_c()
                .map_err(|error| format!("Failed to install Ctrl+C handler: {error}"))?;
            Ok(Self { shutdown })
        }
    }
}

#[cfg(unix)]
impl ShutdownSignals {
    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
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
mod tests;
