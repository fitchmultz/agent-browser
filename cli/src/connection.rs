use crate::session_files::{owns_session, remove_daemon_files, SessionFile};
use crate::validation::sanitize_session_component;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(windows)]
use windows_sys::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

pub(crate) const INTERNAL_DAEMON_SHUTDOWN_ACTION: &str = "__agent_browser_internal_shutdown";

#[derive(Serialize)]
#[allow(dead_code)]
pub struct Request {
    pub id: String,
    pub action: String,
    #[serde(flatten)]
    pub extra: Value,
}

#[derive(Deserialize, Serialize, Default)]
pub struct Response {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
    /// Machine-readable error code for select failures (e.g. `tab_gone`
    /// when a pinned session's bound tab no longer exists).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Step number under which a `--capture flow` session recorded the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<Value>,
}

#[allow(dead_code)]
pub enum Connection {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.read(buf),
            Connection::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.write(buf),
            Connection::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.flush(),
            Connection::Tcp(s) => s.flush(),
        }
    }
}

impl Connection {
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_read_timeout(dur),
            Connection::Tcp(s) => s.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_write_timeout(dur),
            Connection::Tcp(s) => s.set_write_timeout(dur),
        }
    }
}

/// Get the base directory for socket/pid files.
/// Priority: AGENT_BROWSER_SOCKET_DIR > XDG_RUNTIME_DIR > ~/.agent-browser > tmpdir
pub fn get_socket_dir() -> PathBuf {
    // 1. Explicit override (ignore empty string)
    let base = if let Ok(dir) = env::var("AGENT_BROWSER_SOCKET_DIR") {
        if !dir.is_empty() {
            PathBuf::from(dir)
        } else if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
            if !runtime_dir.is_empty() {
                PathBuf::from(runtime_dir).join("agent-browser")
            } else if let Some(home) = std::env::home_dir() {
                home.join(".agent-browser")
            } else {
                env::temp_dir().join("agent-browser")
            }
        } else if let Some(home) = std::env::home_dir() {
            home.join(".agent-browser")
        } else {
            env::temp_dir().join("agent-browser")
        }
    } else if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            PathBuf::from(runtime_dir).join("agent-browser")
        } else if let Some(home) = std::env::home_dir() {
            home.join(".agent-browser")
        } else {
            env::temp_dir().join("agent-browser")
        }
    } else if let Some(home) = std::env::home_dir() {
        home.join(".agent-browser")
    } else {
        env::temp_dir().join("agent-browser")
    };

    if let Ok(namespace) = env::var("AGENT_BROWSER_NAMESPACE") {
        let namespace = sanitize_session_component(&namespace);
        if !namespace.is_empty() {
            return base.join("namespaces").join(namespace).join("run");
        }
    }

    base
}

#[cfg(unix)]
fn get_socket_path(session: &str) -> PathBuf {
    SessionFile::Socket.path(session)
}

fn get_pid_path(session: &str) -> PathBuf {
    SessionFile::Pid.path(session)
}

fn get_version_path(session: &str) -> PathBuf {
    SessionFile::Version.path(session)
}

fn get_config_path(session: &str) -> PathBuf {
    SessionFile::Config.path(session)
}

/// Cleanup callers such as doctor can race with a new daemon publishing.
pub fn cleanup_stale_files(session: &str) {
    let dir = get_socket_dir();
    if let Some(_publication) = try_lock_session(&dir, &publication_lock_name(session)) {
        if session_endpoint_stale(session) {
            remove_daemon_files(&dir, session);
        }
    }
}

/// Only positive, representable IDs target a single process in kill(2).
pub(crate) fn positive_pid(pid: u32) -> Option<i32> {
    i32::try_from(pid).ok().filter(|pid| *pid > 0)
}

/// Returns whether a process with the given PID is currently alive.
///
/// On unix, EPERM (process exists but we can't signal it) counts as alive
/// so we don't mis-clean a live daemon owned by a different uid. Only ESRCH
/// ("no such process") is treated as dead.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Some(pid) = positive_pid(pid) else {
            return false;
        };
        // SAFETY: signal zero probes only the validated process ID.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    unsafe {
        // An exited process can still be opened while any handle to it is
        // open, so check that it has not exited.
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle == 0 {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code == windows_sys::Win32::Foundation::STILL_ACTIVE as u32
    }
}

/// Returns true only when the process image name starts with "agent-browser" (case-insensitive), and false when it cannot be determined.
/// Another agent-browser process that reuses the PID still passes.
pub fn is_agent_browser_process(pid: u32) -> bool {
    check_agent_browser_process(pid).unwrap_or(false)
}

fn check_agent_browser_process(pid: u32) -> std::io::Result<bool> {
    process_image_matches(pid, |name| {
        name.to_ascii_lowercase().starts_with("agent-browser")
    })
}

pub(crate) fn process_image_matches(
    pid: u32,
    matches: impl FnOnce(&str) -> bool,
) -> std::io::Result<bool> {
    let path: Option<String>;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        path = Some(
            fs::read_link(format!("/proc/{pid}/exe"))?
                .to_string_lossy()
                .into_owned(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        let Some(pid) = positive_pid(pid) else {
            return Ok(false);
        };
        let mut buf = vec![0u8; 4096];
        let buf_len = u32::try_from(buf.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "proc_pidpath buffer size exceeds u32::MAX",
            )
        })?;
        // SAFETY: `buf` is a live writable buffer of `buf_len` bytes and `pid` is positive.
        let n =
            unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast::<libc::c_void>(), buf_len) };
        if n <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        let Some(bytes) = usize::try_from(n)
            .ok()
            .filter(|&len| len <= buf.len())
            .and_then(|len| buf.get(..len))
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "proc_pidpath returned out-of-bounds length",
            ));
        };
        path = Some(String::from_utf8_lossy(bytes).into_owned());
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
        path = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                None
            } else {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
                CloseHandle(handle);
                if ok != 0 {
                    Some(String::from_utf16_lossy(&buf[..len as usize]))
                } else {
                    None
                }
            }
        };
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )))]
    {
        let _ = pid;
        path = None;
    }
    let path = path.ok_or(std::io::ErrorKind::Unsupported)?;
    Ok(path.rsplit(['/', '\\']).next().is_some_and(matches))
}

/// A currently-running daemon session discovered by [`walk_daemons`].
#[derive(Debug, Clone)]
pub struct ActiveSession {
    pub name: String,
    pub pid: u32,
    /// Contents of the session's `.version` file if present and non-empty.
    pub version: Option<String>,
}

/// Why a session's sidecar files were cleaned up during a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanReason {
    /// The `.pid` file referenced a process that no longer exists.
    ProcessGone,
    /// The `.pid` file could not be parsed as a PID.
    UnreadablePidFile,
    /// A `.sock` file had no corresponding `.pid` file (unix only).
    OrphanedSocket,
    /// The `dashboard.pid` referenced a process that no longer exists.
    DashboardGone,
}

/// A session whose sidecar files were removed as a side effect of a walk.
#[derive(Debug, Clone)]
pub struct CleanedSession {
    pub name: String,
    pub reason: CleanReason,
}

/// Information about the standalone dashboard process, if any.
#[derive(Debug, Clone, Copy)]
pub struct DashboardInfo {
    pub pid: u32,
    pub alive: bool,
}

/// Snapshot of daemon state under [`get_socket_dir()`] after a walk. Stale
/// sidecar files are cleaned up as a side effect and recorded in `cleaned`.
#[derive(Debug, Default)]
pub struct DaemonInventory {
    pub sessions: Vec<ActiveSession>,
    pub cleaned: Vec<CleanedSession>,
    pub dashboard: Option<DashboardInfo>,
}

/// Read the session's `.version` sidecar if present and non-empty.
pub fn read_session_version(session: &str) -> Option<String> {
    let path = SessionFile::Version.path(session);
    fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Walk the socket directory and classify each `.pid` / `.sock` entry.
///
/// - Live daemons go into `sessions` with their `.version` file contents.
/// - Stale entries are rechecked under the session's locks before cleanup.
/// - `dashboard.pid` lands in `dashboard` with liveness info; if the
///   process is gone, the pid file is removed and a `DashboardGone` entry
///   is added to `cleaned`.
///
/// If the socket directory doesn't exist, returns an empty inventory with
/// no side effects.
pub fn walk_daemons() -> DaemonInventory {
    walk_daemons_with(check_agent_browser_process)
}

/// A full listen backlog, inaccessible socket, or other inconclusive probe
/// is not evidence that a session can be unlinked. Never block list on it.
#[cfg(unix)]
pub(crate) fn session_endpoint_stale(session: &str) -> bool {
    let path = get_socket_path(session);
    // The daemon publishes its PID before renaming the bound socket. Probe
    // the pending path first so a concurrent rename can't hide both paths.
    socket_stale(crate::native::daemon::pending_socket_path(&path)) && socket_stale(path)
}

#[cfg(unix)]
fn socket_stale(path: PathBuf) -> bool {
    if matches!(path.try_exists(), Ok(false)) {
        return true;
    }
    let probe = socket2::SockAddr::unix(path).and_then(|address| {
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.connect(&address)
    });
    probe.is_err_and(|error| {
        matches!(
            error.raw_os_error(),
            Some(libc::ENOENT | libc::ECONNREFUSED | libc::ENOTSOCK)
        )
    })
}

#[cfg(windows)]
pub(crate) fn session_endpoint_stale(session: &str) -> bool {
    // The daemon writes its PID before publishing the port.
    resolve_port(session).is_some_and(loopback_endpoint_stale)
}

fn loopback_endpoint_stale(port: u16) -> bool {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&address, Duration::from_millis(50))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
}

fn clean_stale_record(dir: &Path, session: &str, unchanged: impl FnOnce() -> bool) -> bool {
    let Some(_spawn) = try_lock_session(dir, session) else {
        return false;
    };
    let Some(_publication) = try_lock_session(dir, &publication_lock_name(session)) else {
        return false;
    };
    if !unchanged() || !session_endpoint_stale(session) {
        return false;
    }
    remove_daemon_files(dir, session);
    true
}

fn walk_daemons_with(check_image: impl Fn(u32) -> std::io::Result<bool>) -> DaemonInventory {
    // A renamed or inaccessible executable can still be a live daemon.
    // Probe the endpoint for inventory, never to authorize signals.
    let needs_probe = |pid| !matches!(check_image(pid), Ok(true));
    let socket_dir = get_socket_dir();
    let mut inventory = DaemonInventory::default();

    let entries = match fs::read_dir(&socket_dir) {
        Ok(e) => e,
        Err(_) => return inventory,
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();

        if name == "dashboard.pid" {
            if let Ok(s) = fs::read_to_string(entry.path()) {
                if let Ok(pid) = s.trim().parse::<u32>() {
                    let alive = is_pid_alive(pid)
                        && !(needs_probe(pid)
                            && crate::read_dashboard_config()
                                .is_some_and(|config| loopback_endpoint_stale(config.port)));
                    inventory.dashboard = Some(DashboardInfo { pid, alive });
                    if !alive {
                        let _ = fs::remove_file(entry.path());
                        let _ = fs::remove_file(socket_dir.join("dashboard.config"));
                        inventory.cleaned.push(CleanedSession {
                            name: "dashboard".to_string(),
                            reason: CleanReason::DashboardGone,
                        });
                    }
                }
            }
            continue;
        }

        let session_name = match name.strip_suffix(".pid") {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };

        let path = entry.path();
        let read_pid = || fs::read_to_string(&path).ok()?.trim().parse::<u32>().ok();
        let pid = match read_pid() {
            Some(p) => p,
            None => {
                if clean_stale_record(&socket_dir, &session_name, || read_pid().is_none()) {
                    inventory.cleaned.push(CleanedSession {
                        name: session_name,
                        reason: CleanReason::UnreadablePidFile,
                    });
                }
                continue;
            }
        };

        if (!is_pid_alive(pid) || needs_probe(pid)) && session_endpoint_stale(&session_name) {
            if clean_stale_record(&socket_dir, &session_name, || read_pid() == Some(pid)) {
                inventory.cleaned.push(CleanedSession {
                    name: session_name,
                    reason: CleanReason::ProcessGone,
                });
            }
            continue;
        }

        let version = read_session_version(&session_name);
        inventory.sessions.push(ActiveSession {
            name: session_name,
            pid,
            version,
        });
    }

    // Orphaned .sock files without a corresponding .pid (unix only).
    #[cfg(unix)]
    if let Ok(entries) = fs::read_dir(&socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(session_name) = name.strip_suffix(".sock") {
                if session_name.is_empty() {
                    continue;
                }
                let pid_path = SessionFile::Pid.path_in(&socket_dir, session_name);
                let no_pid = || matches!(pid_path.try_exists(), Ok(false));
                if no_pid()
                    && session_endpoint_stale(session_name)
                    && clean_stale_record(&socket_dir, session_name, no_pid)
                {
                    inventory.cleaned.push(CleanedSession {
                        name: session_name.to_string(),
                        reason: CleanReason::OrphanedSocket,
                    });
                }
            }
        }
    }

    inventory
}

#[cfg(windows)]
fn get_port_path(session: &str) -> PathBuf {
    SessionFile::Port.path(session)
}

#[cfg(windows)]
fn port_identity_for_session(session: &str) -> String {
    if let Ok(namespace) = env::var("AGENT_BROWSER_NAMESPACE") {
        let namespace = sanitize_session_component(&namespace);
        if !namespace.is_empty() {
            return format!("{}:{}", namespace, session);
        }
    }
    session.to_string()
}

#[cfg(windows)]
pub fn get_port_for_session(session: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in port_identity_for_session(session).chars() {
        hash = ((hash << 5).wrapping_sub(hash)).wrapping_add(c as i32);
    }
    // Correct logic: first take absolute modulo, then cast to u16
    // Using unsigned_abs() to safely handle i32::MIN
    49152 + ((hash.unsigned_abs() as u32 % 16383) as u16)
}

/// Read the actual daemon port from the `.port` file written by the daemon.
/// There is no hash-derived fallback: the hash ignores the socket directory,
/// so before this session's daemon writes its file that port can belong to
/// another daemon with the same session name.
#[cfg(windows)]
pub fn resolve_port(session: &str) -> Option<u16> {
    fs::read_to_string(get_port_path(session))
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
}

pub fn daemon_ready(session: &str) -> bool {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path).is_ok()
    }
    #[cfg(windows)]
    {
        resolve_port(session).is_some_and(|port| {
            TcpStream::connect_timeout(
                &format!("127.0.0.1:{}", port).parse().unwrap(),
                Duration::from_millis(50),
            )
            .is_ok()
        })
    }
}

/// Result of ensure_daemon indicating whether a new daemon was started
pub struct DaemonResult {
    /// True if we connected to an existing daemon, false if we started a new one
    pub already_running: bool,
    /// True if an existing daemon was intentionally restarted to satisfy
    /// current daemon-only configuration.
    pub restarted: bool,
}

/// Options forwarded to the daemon process as environment variables.
/// Note: `confirm_interactive` is intentionally absent -- it is a CLI-side
/// UX concern (prompting the user on stdin) and not a daemon configuration.
/// The daemon only needs `confirm_actions` to gate action categories.
pub struct DaemonOptions<'a> {
    pub headed: bool,
    pub debug: bool,
    pub executable_path: Option<&'a str>,
    pub extensions: &'a [String],
    pub init_scripts: &'a [String],
    pub enable: &'a [String],
    pub args: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub proxy: Option<&'a str>,
    pub proxy_bypass: Option<&'a str>,
    pub proxy_username: Option<&'a str>,
    pub proxy_password: Option<&'a str>,
    pub ignore_https_errors: bool,
    pub allow_file_access: bool,
    pub hide_scrollbars: bool,
    pub webgpu: bool,
    pub smooth_scrolling: bool,
    pub profile: Option<&'a str>,
    pub state: Option<&'a str>,
    pub device: Option<&'a str>,
    pub session_name: Option<&'a str>,
    pub restore_save: Option<&'a str>,
    pub restore_check_url: Option<&'a str>,
    pub restore_check_text: Option<&'a str>,
    pub restore_check_fn: Option<&'a str>,
    pub download_path: Option<&'a str>,
    pub allowed_domains: Option<&'a [String]>,
    pub action_policy: Option<&'a str>,
    pub confirm_actions: Option<&'a str>,
    pub engine: Option<&'a str>,
    pub pin_tab: bool,
    pub idle_timeout: Option<&'a str>,
    pub default_timeout: Option<u64>,
    pub background: Option<bool>,
    pub no_auto_dialog: bool,
    pub plugins: Option<&'a str>,
    /// Ceiling on live session daemons in the socket directory. `None` and
    /// `Some(0)` both mean unlimited. Never part of the daemon config
    /// fingerprint: changing the ceiling must not restart a running daemon.
    pub max_sessions: Option<usize>,
    /// Whether this start answers a `close`, which the ceiling never refuses
    /// because refusing it would block the cleanup that frees a slot. The
    /// daemon records the exemption, so a later command for the session
    /// applies the ceiling again instead of using an uncapped daemon forever.
    pub close_exempt: bool,
}

impl DaemonOptions<'static> {
    /// No option set: what a daemon started only to close its session needs.
    pub fn bare() -> Self {
        DaemonOptions {
            headed: false,
            debug: false,
            executable_path: None,
            extensions: &[],
            init_scripts: &[],
            enable: &[],
            args: None,
            user_agent: None,
            proxy: None,
            proxy_bypass: None,
            proxy_username: None,
            proxy_password: None,
            ignore_https_errors: false,
            allow_file_access: false,
            hide_scrollbars: true,
            webgpu: false,
            smooth_scrolling: false,
            profile: None,
            state: None,
            device: None,
            session_name: None,
            restore_save: None,
            restore_check_url: None,
            restore_check_text: None,
            restore_check_fn: None,
            download_path: None,
            allowed_domains: None,
            action_policy: None,
            confirm_actions: None,
            engine: None,
            pin_tab: false,
            idle_timeout: None,
            default_timeout: None,
            background: None,
            no_auto_dialog: false,
            plugins: None,
            max_sessions: None,
            // A daemon started only to close its session is exempt from the
            // ceiling, and it records that exemption while it runs.
            close_exempt: true,
        }
    }
}

/// Write one resolved boolean option into the daemon's environment. When the
/// option is false the variable is removed rather than set to `0`: some of
/// these variables (notably `AGENT_BROWSER_DEBUG`) are read for presence
/// alone, and an explicit `--<flag> false` must also override a value the CLI
/// inherited from its own environment.
fn set_daemon_flag_env(cmd: &mut Command, name: &str, enabled: bool) {
    if enabled {
        cmd.env(name, "1");
    } else {
        cmd.env_remove(name);
    }
}

fn apply_daemon_env(cmd: &mut Command, session: &str, opts: &DaemonOptions) {
    cmd.env("AGENT_BROWSER_DAEMON", "1")
        .env("AGENT_BROWSER_SESSION", session);

    set_daemon_flag_env(cmd, "AGENT_BROWSER_HEADED", opts.headed);
    set_daemon_flag_env(cmd, "AGENT_BROWSER_DEBUG", opts.debug);
    if let Some(path) = opts.executable_path {
        cmd.env("AGENT_BROWSER_EXECUTABLE_PATH", path);
    }
    if !opts.extensions.is_empty() {
        cmd.env("AGENT_BROWSER_EXTENSIONS", opts.extensions.join(","));
    }
    if !opts.init_scripts.is_empty() {
        cmd.env("AGENT_BROWSER_INIT_SCRIPTS", opts.init_scripts.join(","));
    }
    if !opts.enable.is_empty() {
        cmd.env("AGENT_BROWSER_ENABLE", opts.enable.join(","));
    }
    if let Some(a) = opts.args {
        cmd.env("AGENT_BROWSER_ARGS", a);
    }
    if let Some(ua) = opts.user_agent {
        cmd.env("AGENT_BROWSER_USER_AGENT", ua);
    }
    if let Some(p) = opts.proxy {
        cmd.env("AGENT_BROWSER_PROXY", p);
        for (name, value) in [
            ("AGENT_BROWSER_PROXY_USERNAME", opts.proxy_username),
            ("AGENT_BROWSER_PROXY_PASSWORD", opts.proxy_password),
        ] {
            if let Some(value) = value {
                cmd.env(name, value);
            } else {
                cmd.env_remove(name);
            }
        }
    }
    if let Some(pb) = opts.proxy_bypass {
        cmd.env("AGENT_BROWSER_PROXY_BYPASS", pb);
    }
    set_daemon_flag_env(
        cmd,
        "AGENT_BROWSER_IGNORE_HTTPS_ERRORS",
        opts.ignore_https_errors,
    );
    set_daemon_flag_env(
        cmd,
        "AGENT_BROWSER_ALLOW_FILE_ACCESS",
        opts.allow_file_access,
    );
    cmd.env(
        "AGENT_BROWSER_HIDE_SCROLLBARS",
        if opts.hide_scrollbars { "1" } else { "0" },
    );
    set_daemon_flag_env(cmd, "AGENT_BROWSER_WEBGPU", opts.webgpu);
    set_daemon_flag_env(cmd, "AGENT_BROWSER_SMOOTH_SCROLLING", opts.smooth_scrolling);
    if let Some(prof) = opts.profile {
        cmd.env("AGENT_BROWSER_PROFILE", prof);
    }
    if let Some(st) = opts.state {
        cmd.env("AGENT_BROWSER_STATE", st);
    }
    if let Some(d) = opts.device {
        cmd.env("AGENT_BROWSER_IOS_DEVICE", d);
    }
    if let Some(sn) = opts.session_name {
        cmd.env("AGENT_BROWSER_SESSION_NAME", sn);
    }
    if let Some(policy) = opts.restore_save {
        cmd.env("AGENT_BROWSER_RESTORE_SAVE", policy);
    }
    if let Some(check) = opts.restore_check_url {
        cmd.env("AGENT_BROWSER_RESTORE_CHECK_URL", check);
    }
    if let Some(check) = opts.restore_check_text {
        cmd.env("AGENT_BROWSER_RESTORE_CHECK_TEXT", check);
    }
    if let Some(check) = opts.restore_check_fn {
        cmd.env("AGENT_BROWSER_RESTORE_CHECK_FN", check);
    }
    if let Some(dp) = opts.download_path {
        cmd.env("AGENT_BROWSER_DOWNLOAD_PATH", dp);
    }
    if let Some(ad) = opts.allowed_domains {
        cmd.env("AGENT_BROWSER_ALLOWED_DOMAINS", ad.join(","));
    } else if crate::native::network::check_allowed_domains_env().is_err() {
        // Only a command that cannot run a browser gets this far with an
        // unusable list (the others stop earlier); the daemon it starts would
        // refuse to boot on it.
        cmd.env_remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    }
    if let Some(ap) = opts.action_policy {
        cmd.env("AGENT_BROWSER_ACTION_POLICY", ap);
    }
    if let Some(ca) = opts.confirm_actions {
        cmd.env("AGENT_BROWSER_CONFIRM_ACTIONS", ca);
    }
    if let Some(engine) = opts.engine {
        cmd.env("AGENT_BROWSER_ENGINE", engine);
    }
    set_daemon_flag_env(cmd, "AGENT_BROWSER_PIN_TAB", opts.pin_tab);
    if let Some(idle) = opts.idle_timeout {
        cmd.env("AGENT_BROWSER_IDLE_TIMEOUT_MS", idle);
    }
    if let Some(timeout) = opts.default_timeout {
        cmd.env("AGENT_BROWSER_DEFAULT_TIMEOUT", timeout.to_string());
    }
    if let Some(background) = opts.background {
        cmd.env("AGENT_BROWSER_BACKGROUND", background.to_string());
    }
    set_daemon_flag_env(cmd, "AGENT_BROWSER_NO_AUTO_DIALOG", opts.no_auto_dialog);
    if let Some(plugins) = opts.plugins {
        cmd.env("AGENT_BROWSER_PLUGINS", plugins);
    }
    // The resolved ceiling is authoritative: a flag or config value must
    // replace whatever the shell, MCP server, or config discovery passed down.
    cmd.env_remove(crate::admission::MAX_SESSIONS_ENV);
    if let Some(limit) = opts.max_sessions.filter(|limit| *limit > 0) {
        cmd.env(crate::admission::MAX_SESSIONS_ENV, limit.to_string());
    }
    // A daemon started to answer a `close` runs without the ceiling and records
    // that, so a later command for the session applies the ceiling again.
    cmd.env_remove(crate::admission::CLOSE_EXEMPT_ENV);
    if opts.close_exempt {
        cmd.env(crate::admission::CLOSE_EXEMPT_ENV, "1");
    }
}

fn daemon_config_fingerprint(opts: &DaemonOptions) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    opts.debug.hash(&mut hasher);
    opts.action_policy.hash(&mut hasher);
    opts.confirm_actions.hash(&mut hasher);
    opts.idle_timeout.hash(&mut hasher);
    opts.default_timeout.hash(&mut hasher);
    opts.no_auto_dialog.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Daemon-owned options as written to `<session>.config`. The daemon reads
/// these from env at startup, so changing one requires a restart.
fn daemon_config_json(opts: &DaemonOptions) -> String {
    json!({
        "debug": opts.debug,
        "action_policy": opts.action_policy,
        "confirm_actions": opts.confirm_actions,
        "idle_timeout": opts.idle_timeout,
        "default_timeout": opts.default_timeout,
        "no_auto_dialog": opts.no_auto_dialog,
    })
    .to_string()
}

/// Whether the running daemon's stored config satisfies this invocation.
/// Only `debug` needs a restart: it redirects the daemon's stderr at startup.
/// Every other option is a session setting the daemon applies in place when
/// the command carries it.
fn daemon_config_compatible(stored: &str, opts: &DaemonOptions) -> bool {
    let Ok(stored) = serde_json::from_str::<Value>(stored) else {
        // Config from an older CLI is a bare hash: compare it exactly.
        return stored.trim() == daemon_config_fingerprint(opts);
    };
    stored.get("debug") == Some(&Value::Bool(opts.debug))
}

/// Default timeout the session's running daemon was started with, so a
/// command that omits it waits on the client as long as the daemon does.
pub fn running_daemon_default_timeout(session: &str) -> Option<u64> {
    let stored = fs::read_to_string(get_config_path(session)).ok()?;
    serde_json::from_str::<Value>(&stored)
        .ok()?
        .get("default_timeout")?
        .as_u64()
}

/// Records a default timeout changed while the daemon runs, so a command that
/// omits the flag waits on the client as long as the daemon now does. `None`
/// removes it. A missing or legacy config is left alone.
pub fn record_daemon_default_timeout(session: &str, timeout: Option<u64>) {
    let path = get_config_path(session);
    let Ok(stored) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(Value::Object(mut config)) = serde_json::from_str::<Value>(&stored) else {
        return;
    };
    match timeout {
        Some(ms) => config.insert("default_timeout".to_string(), json!(ms)),
        None => config.remove("default_timeout"),
    };
    let _ = fs::write(&path, Value::Object(config).to_string());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonConfigStatus {
    Matches,
    Missing,
    Different,
}

fn daemon_config_status(session: &str, opts: &DaemonOptions) -> DaemonConfigStatus {
    match fs::read_to_string(get_config_path(session)) {
        Ok(stored) if daemon_config_compatible(&stored, opts) => DaemonConfigStatus::Matches,
        Ok(_) => DaemonConfigStatus::Different,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DaemonConfigStatus::Missing,
        Err(_) => DaemonConfigStatus::Different,
    }
}

fn daemon_config_matches(session: &str, opts: &DaemonOptions) -> bool {
    daemon_config_status(session, opts) == DaemonConfigStatus::Matches
}

fn write_daemon_config(session: &str, opts: &DaemonOptions) {
    let _ = fs::write(get_config_path(session), daemon_config_json(opts));
}

fn daemon_pid_matches(session: &str, expected_pid: u32) -> bool {
    fs::read_to_string(get_pid_path(session))
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        == Some(expected_pid)
}

fn ready_spawned_daemon_result(
    session: &str,
    opts: &DaemonOptions,
    spawned_pid: Option<u32>,
    restarted: bool,
) -> Option<DaemonResult> {
    if spawned_pid.is_some_and(|pid| daemon_pid_matches(session, pid)) {
        write_daemon_config(session, opts);
        return Some(DaemonResult {
            already_running: false,
            restarted,
        });
    }

    if daemon_config_matches(session, opts) {
        return Some(DaemonResult {
            already_running: true,
            restarted,
        });
    }

    None
}

fn ready_existing_daemon_result(
    session: &str,
    opts: &DaemonOptions,
    timeout: Duration,
) -> Option<DaemonResult> {
    match daemon_config_status(session, opts) {
        DaemonConfigStatus::Matches => Some(DaemonResult {
            already_running: true,
            restarted: false,
        }),
        DaemonConfigStatus::Missing => {
            if wait_for_matching_ready_daemon(session, opts, timeout) {
                Some(DaemonResult {
                    already_running: true,
                    restarted: false,
                })
            } else {
                None
            }
        }
        DaemonConfigStatus::Different => None,
    }
}

fn wait_for_matching_ready_daemon(session: &str, opts: &DaemonOptions, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if daemon_config_matches(session, opts) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    daemon_config_matches(session, opts)
}

fn concurrent_daemon_config_error(session: &str) -> String {
    format!(
        "A daemon for session '{}' started concurrently with different daemon configuration. Retry the command so agent-browser can restart it with the requested configuration.",
        session
    )
}

/// Check if the running daemon's version matches this CLI binary.
/// Returns false when the version file is missing — an unversioned daemon
/// is most likely a stale leftover from before version tracking was added
/// (or from the Node.js era), and silently reusing it is the exact bug
/// this check exists to prevent. The one-time cost of an unnecessary
/// restart on the first upgrade is preferable to silent failures.
fn daemon_version_matches(session: &str) -> bool {
    let version_path = get_version_path(session);
    match fs::read_to_string(&version_path) {
        Ok(v) => v.trim() == env!("CARGO_PKG_VERSION"),
        Err(_) => false,
    }
}

/// Fall back to a signal for older or unresponsive daemons in this PID namespace.
fn kill_stale_daemon(session: &str) -> Result<(), String> {
    let pid_path = get_pid_path(session);
    if let Ok(pid_str) = fs::read_to_string(&pid_path) {
        if let Some(pid) = pid_str
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|p| is_agent_browser_process(*p))
        {
            #[cfg(unix)]
            terminate_stale_daemon(pid)
                .map_err(|err| format!("Failed to stop daemon for session '{session}': {err}"))?;
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                thread::sleep(Duration::from_millis(500));
            }
        }
    }

    // No locally identifiable daemon may mean a different PID namespace.
    // A signal is not proof that the listener has stopped.
    #[cfg(unix)]
    if !session_endpoint_stale(session) {
        return Err(format!(
            "Session '{session}' is still listening. Close it before restarting."
        ));
    }
    cleanup_stale_files(session);
    Ok(())
}

#[cfg(unix)]
fn terminate_stale_daemon(id: u32) -> std::io::Result<()> {
    let Some(pid) = positive_pid(id) else {
        return Ok(());
    };
    // SAFETY: All signals here target only the validated daemon PID.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        let err = std::io::Error::last_os_error();
        return signal_result(err);
    }
    // Wait up to 1s for graceful shutdown, then force-kill
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(100));
        // SAFETY: Signal zero checks only the validated positive PID.
        if unsafe { libc::kill(pid, 0) } != 0 {
            let err = std::io::Error::last_os_error();
            return signal_result(err);
        }
    }
    // The PID may have changed hands during the grace period.
    let still_daemon = match check_agent_browser_process(id) {
        Ok(matches) => matches,
        Err(err) if matches!(err.raw_os_error(), Some(libc::ESRCH | libc::ENOENT)) => false,
        Err(err) => return Err(err),
    };
    if still_daemon {
        // SAFETY: The positive PID still identifies an agent-browser image.
        if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
            let err = std::io::Error::last_os_error();
            return signal_result(err);
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(unix)]
fn signal_result(err: std::io::Error) -> std::io::Result<()> {
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

pub(crate) fn wait_for_daemon_exit(session: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if session_endpoint_stale(session) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    session_endpoint_stale(session)
}

fn request_graceful_daemon_shutdown(session: &str) -> bool {
    let close_cmd = json!({
        "id": "restart-close",
        "action": INTERNAL_DAEMON_SHUTDOWN_ACTION
    });

    match send_command(close_cmd, session) {
        Ok(resp) if resp.success => wait_for_daemon_exit(session, Duration::from_secs(5)),
        _ => false,
    }
}

fn stop_existing_daemon_for_restart(session: &str) -> Result<(), String> {
    if !request_graceful_daemon_shutdown(session) {
        kill_stale_daemon(session)?;
    }
    Ok(())
}

/// Stops a session's daemon without a `close`, so the session's stored
/// settings stay, the same way a restart stops it.
pub fn stop_daemon(session: &str) {
    if let Err(error) = stop_existing_daemon_for_restart(session) {
        eprintln!("{error}");
    }
}

/// Marks this process's stdout and stderr non-inheritable so a detached child cannot hold a reader's pipes open.
#[cfg(windows)]
pub(crate) fn prevent_stdio_handle_inheritance() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};

    for handle in [
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !handle.is_null() {
            unsafe { SetHandleInformation(handle as HANDLE, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

/// Exclusive hold on a session's `.lock` file, released when dropped or when
/// the process exits. The file is opened close-on-exec, so a spawned daemon
/// does not keep the lock. On Unix the file is owner-only (0600).
pub(crate) struct SpawnLock {
    _file: fs::File,
}

impl SpawnLock {
    pub(crate) fn acquire(session: &str) -> Result<Self, String> {
        let socket_dir = get_socket_dir();
        fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("Failed to create socket directory: {}", e))?;
        Self::acquire_in(&socket_dir, session)
    }

    pub(crate) fn acquire_in(dir: &Path, session: &str) -> Result<Self, String> {
        let path = SessionFile::Lock.path_in(dir, session);
        let file = open_lock_file(&path)?;
        file.lock()
            .map_err(|e| format!("Failed to lock session {}: {}", session, e))?;
        Ok(Self { _file: file })
    }
}

/// Takes a session's spawn lock only if nothing else holds it. Used by
/// admission reclamation, which must never wait for a command. The lock is
/// released when the returned file is dropped.
pub(crate) fn try_lock_session(dir: &Path, session: &str) -> Option<fs::File> {
    let file = open_lock_file(&SessionFile::Lock.path_in(dir, session)).ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

pub(crate) fn publication_lock_name(session: &str) -> String {
    // The caller may hold the spawn lock while waiting for the daemon.
    // A valid session name cannot contain a dot.
    format!("{session}.daemon")
}

/// Opens the lock file without following a symlink. On Unix the file must be
/// a regular file owned by the current user; a wider mode left by an earlier
/// version is narrowed to 0600 through the open descriptor. `O_NONBLOCK` keeps
/// a FIFO planted at the path from hanging the open before the check runs.
pub(crate) fn open_lock_file(path: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| {
        #[cfg(unix)]
        {
            if e.raw_os_error() == Some(libc::ELOOP) {
                return format!(
                    "Refusing session lock {}: it is a symbolic link",
                    path.display()
                );
            }
            // A FIFO with no reader fails the non-blocking open with ENXIO
            // before the metadata check below can run.
            if e.raw_os_error() == Some(libc::ENXIO)
                && fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file())
            {
                return format!(
                    "Refusing session lock {}: it is not a regular file",
                    path.display()
                );
            }
        }
        format!("Failed to open session lock {}: {}", path.display(), e)
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let meta = file
            .metadata()
            .map_err(|e| format!("Failed to inspect session lock {}: {}", path.display(), e))?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file() {
            return Err(format!(
                "Refusing session lock {}: it is not a regular file",
                path.display()
            ));
        }
        if meta.uid() != euid {
            return Err(format!(
                "Refusing session lock {}: it is owned by uid {}, not the current user",
                path.display(),
                meta.uid()
            ));
        }
        if meta.mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| {
                    format!("Failed to restrict session lock {}: {}", path.display(), e)
                })?;
        }
    }
    Ok(file)
}

/// Close in place only if no daemon or stored settings require a response.
/// Hold both locks across cleanup so a publisher can't lose its binding or
/// attach record. An empty session needs no cleanup or publication lock.
pub fn close_without_daemon<F>(session: &str, cleanup: F) -> Result<bool, String>
where
    F: FnOnce(),
{
    let _lock = SpawnLock::acquire(session)?;
    let dir = get_socket_dir();
    if SessionFile::ALL.iter().all(|file| {
        *file == SessionFile::Lock || matches!(file.path_in(&dir, session).try_exists(), Ok(false))
    }) && session_endpoint_stale(session)
    {
        return Ok(true);
    }
    let _publication = SpawnLock::acquire_in(&dir, &publication_lock_name(session))?;
    if daemon_ready(session) {
        return Ok(false);
    }
    // Starting a replacement would discard an unreachable daemon's files.
    if !session_endpoint_stale(session)
        || crate::admission::recorded_daemon_is_running(&dir, session)
    {
        return Err(format!(
            "The daemon for session '{session}' is running but its socket is unreachable"
        ));
    }
    if crate::session_settings::has_stored(session) {
        return Ok(false);
    }
    remove_daemon_files(&dir, session);
    cleanup();
    Ok(true)
}

fn startup_backoff_delay(attempt: usize, remaining: Duration) -> Duration {
    const STARTUP_BACKOFF_MS: &[u64] = &[5, 10, 20, 40, 100];
    let delay_ms = STARTUP_BACKOFF_MS
        .get(attempt)
        .copied()
        .unwrap_or(*STARTUP_BACKOFF_MS.last().unwrap_or(&100));
    Duration::from_millis(delay_ms).min(remaining)
}

/// Returns a ready daemon for the session, starting one if needed. Callers for
/// the same session take turns, so one that arrives while another is starting
/// the daemon attaches to it.
pub fn ensure_daemon(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    let _lock = SpawnLock::acquire(session)?;
    ensure_daemon_locked(session, opts)
}

/// The longest prefix of `text` at most `max` bytes long, cut at a char
/// boundary so the result can always be printed.
fn bounded_message(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Refuses to stop a running daemon for a restart that would exceed the
/// ceiling, so a refused replacement leaves the running session alone. The
/// check is advisory and lock-free; the daemon-side check stays authoritative.
fn check_session_limit_before_restart(session: &str, opts: &DaemonOptions) -> Result<(), String> {
    let Some(limit) = opts.max_sessions.filter(|limit| *limit > 0) else {
        return Ok(());
    };
    let live = crate::admission::live_sessions(&get_socket_dir(), session);
    if live.len() >= limit {
        return Err(format!(
            "{}\nThe running session '{}' was left as is; it needs a restart to apply the requested settings.",
            crate::admission::session_limit_message(limit, &live),
            session
        ));
    }
    Ok(())
}

/// Holds a session's slot for a whole restart.
///
/// Written before the running daemon is stopped and removed once the
/// replacement is visible (or the restart gives up). Admission counts a marked
/// session whose lock is held, so a concurrent start of another session cannot
/// take the slot while this session has no daemon to count.
struct RestartMarker {
    path: PathBuf,
}

impl RestartMarker {
    fn reserve(session: &str) -> Self {
        let path = SessionFile::Restart.path_in(&get_socket_dir(), session);
        let _ = fs::write(&path, std::process::id().to_string());
        Self { path }
    }
}

impl Drop for RestartMarker {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Applies the ceiling to a session whose daemon was started by an exempt
/// `close`: the command is refused when the session no longer fits, or the
/// exemption is cleared because it does. Either way the daemon it can reach
/// stops being an uncapped one for good.
fn claim_close_exemption(session: &str, opts: &DaemonOptions) -> Result<(), String> {
    if opts.close_exempt {
        return Ok(());
    }
    let Some(limit) = opts.max_sessions.filter(|limit| *limit > 0) else {
        return Ok(());
    };
    let socket_dir = get_socket_dir();
    let marker = SessionFile::Exempt.path_in(&socket_dir, session);
    if !marker.exists() {
        return Ok(());
    }
    // The count decides, so it runs under the admission lock a starting daemon
    // takes: a slot that is free here is still free when this command starts.
    let guard = crate::admission::lock_admission(&socket_dir)?;
    let live = crate::admission::live_sessions(&socket_dir, session);
    if live.len() >= limit {
        return Err(crate::admission::session_limit_message(limit, &live));
    }
    let _ = fs::remove_file(&marker);
    drop(guard);
    Ok(())
}

fn ensure_daemon_locked(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    claim_close_exemption(session, opts)?;

    // Set once this call stops a running daemon to replace it. The marker in it
    // reserves the session's slot until this function returns, so a concurrent
    // start of another session cannot take the slot while this session has no
    // daemon to count.
    let mut replacement: Option<RestartMarker> = None;

    // Socket connectivity is the sole liveness check — no PID check — so
    // callers in a different PID namespace (e.g. unshare) can still reuse
    // an existing daemon they can reach over the socket.
    //
    // No settle-sleep here: this runs on every CLI invocation, so a fixed
    // delay would tax every command (a 150ms sleep used to dominate warm
    // command latency). The rare race where the daemon exits right after
    // this check is handled at request time: callers respawn via
    // ensure_daemon when the request fails with daemon_unreachable().
    if daemon_ready(session) {
        // Check version: if the running daemon is from a different CLI
        // version (e.g. after an upgrade), kill it and start a fresh one.
        let version_mismatch = !daemon_version_matches(session);
        if !version_mismatch {
            // A changed daemon option needs a replacement as well.
            if let Some(result) =
                ready_existing_daemon_result(session, opts, Duration::from_secs(1))
            {
                return Ok(result);
            }
        }
        // Reserve the slot before the advisory check and the stop, so the
        // whole window from here until this function returns counts this
        // session. A refused check drops the marker again.
        replacement = Some(RestartMarker::reserve(session));
        check_session_limit_before_restart(session, opts)?;
        if version_mismatch {
            eprintln!(
                "{} Daemon version mismatch detected, restarting...",
                crate::color::warning_indicator()
            );
        }
        stop_existing_daemon_for_restart(session)?;
    }
    let restarted = replacement.is_some();

    // Clean up any stale socket/pid files before starting fresh
    cleanup_stale_files(session);

    // Ensure socket directory exists
    let socket_dir = get_socket_dir();
    if !socket_dir.exists() {
        fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("Failed to create socket directory: {}", e))?;
    }

    // Pre-flight check: Validate socket path length (Unix limit is 104 bytes including null terminator)
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        let path_len = socket_path.as_os_str().len();
        if path_len > 103 {
            return Err(format!(
                "Session name '{}' is too long. Socket path would be {} bytes (max 103).\n\
                 Use a shorter session name or set AGENT_BROWSER_SOCKET_DIR to a shorter path.",
                session, path_len
            ));
        }
    }

    // Pre-flight check: Verify socket directory is writable
    {
        let test_file = socket_dir.join(".write_test");
        match fs::write(&test_file, b"") {
            Ok(_) => {
                let _ = fs::remove_file(&test_file);
            }
            Err(e) => {
                return Err(format!(
                    "Socket directory '{}' is not writable: {}",
                    socket_dir.display(),
                    e
                ));
            }
        }
    }

    let exe_path = env::current_exe().map_err(|e| e.to_string())?;
    let exe_path = exe_path.canonicalize().unwrap_or(exe_path);

    #[allow(unused_assignments)]
    let mut daemon_child: Option<std::process::Child> = None;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut cmd = Command::new(&exe_path);
        cmd.env("AGENT_BROWSER_DAEMON", "1");
        apply_daemon_env(&mut cmd, session, opts);

        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        daemon_child = Some(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        prevent_stdio_handle_inheritance();

        let mut cmd = Command::new(&exe_path);
        cmd.env("AGENT_BROWSER_DAEMON", "1");
        apply_daemon_env(&mut cmd, session, opts);

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const DETACHED_PROCESS: u32 = 0x00000008;

        daemon_child = Some(
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    let spawned_pid = daemon_child.as_ref().map(|child| child.id());

    const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut attempt = 0usize;

    loop {
        if daemon_ready(session) {
            if let Some(result) = ready_spawned_daemon_result(session, opts, spawned_pid, restarted)
            {
                return Ok(result);
            }
            if wait_for_matching_ready_daemon(session, opts, Duration::from_secs(1)) {
                return Ok(DaemonResult {
                    already_running: true,
                    restarted,
                });
            }
            return Err(concurrent_daemon_config_error(session));
        }

        // Detect early daemon exit and surface the real error from stderr
        if let Some(ref mut child) = daemon_child {
            if let Ok(Some(_)) = child.try_wait() {
                let mut stderr_output = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut stderr_output);
                }
                let stderr_trimmed = stderr_output.trim();

                // If the daemon failed because another instance won the bind
                // race ("Address already in use"), check whether that winner is
                // now accepting connections and piggyback on it.
                if stderr_trimmed.contains("Address already in use")
                    || stderr_trimmed.contains("Failed to bind")
                {
                    thread::sleep(Duration::from_millis(200));
                    if daemon_ready(session) {
                        if wait_for_matching_ready_daemon(session, opts, Duration::from_secs(1)) {
                            return Ok(DaemonResult {
                                already_running: true,
                                restarted,
                            });
                        }
                        return Err(concurrent_daemon_config_error(session));
                    }
                }

                // An admission refusal is a complete, machine-recognizable
                // message. Report it whole: truncating it or wrapping it as a
                // startup failure would hide the cause and the way out.
                if crate::admission::is_admission_timeout(stderr_trimmed) {
                    let mut message = bounded_message(stderr_trimmed, 4096).to_string();
                    // The old daemon is already gone by now, so say so: the
                    // retry this asks for starts the replacement.
                    if restarted {
                        message.push_str(&format!(
                            "\nThe previous daemon for session '{}' was already stopped for this restart.",
                            session
                        ));
                    }
                    return Err(message);
                }
                if crate::admission::is_session_limit(stderr_trimmed) {
                    return Err(bounded_message(stderr_trimmed, 4096).to_string());
                }

                if !stderr_trimmed.is_empty() {
                    let msg = bounded_message(stderr_trimmed, 500);
                    return Err(format!("Daemon process exited during startup:\n{}", msg));
                }
                return Err(
                    "Daemon process exited during startup with no error output. \
                     Re-run with --debug for more details."
                        .to_string(),
                );
            }
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let delay = startup_backoff_delay(attempt, deadline.saturating_duration_since(now));
        attempt = attempt.saturating_add(1);
        thread::sleep(delay);
    }

    // The daemon never became reachable; do not leave it running unattended.
    if let Some(mut child) = daemon_child {
        let _ = child.kill();
        let _ = child.wait();
        if spawned_pid.is_some_and(|pid| owns_session(&socket_dir, session, pid)) {
            remove_daemon_files(&socket_dir, session);
        }
    }

    #[cfg(unix)]
    let endpoint_info = format!("socket: {}", SessionFile::Socket.path(session).display());
    #[cfg(windows)]
    let endpoint_info = match resolve_port(session) {
        Some(port) => format!("port: 127.0.0.1:{}", port),
        None => format!("no port file in {}", get_socket_dir().display()),
    };

    Err(format!("Daemon failed to start ({})", endpoint_info))
}

fn connect(session: &str) -> Result<Connection, String> {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path)
            .map(Connection::Unix)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
    #[cfg(windows)]
    {
        let port = resolve_port(session)
            .ok_or_else(|| "Failed to connect: daemon has not written its port".to_string())?;
        TcpStream::connect(format!("127.0.0.1:{}", port))
            .map(Connection::Tcp)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
}

/// Failure of a single request attempt, split by whether the daemon may have
/// received the request.
#[derive(Debug)]
enum SendError {
    /// Connecting failed, or the write failed before any byte was accepted.
    NotSent(String),
    /// At least part of the request was written, then the write, the read, or
    /// response parsing failed. The daemon may already have executed it.
    OutcomeUnknown(String),
}

/// Actions that only read state, so re-sending one after a lost response
/// cannot change the page. Anything not listed is treated as mutating.
const READ_ONLY_ACTIONS: &[&str] = &[
    "url",
    "title",
    "snapshot",
    "gettext",
    "getattribute",
    "isvisible",
    "isenabled",
    "ischecked",
    "boundingbox",
    "innerhtml",
    "inputvalue",
    "count",
    "styles",
    "cookies_get",
    "storage_get",
    "tab_list",
    "cdp_url",
    "stream_status",
];

fn is_read_only(cmd: &Value) -> bool {
    cmd.get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| READ_ONLY_ACTIONS.contains(&action))
}

pub fn send_command(cmd: Value, session: &str) -> Result<Response, String> {
    send_with_retry(is_read_only(&cmd), || send_command_once(&cmd, session))
}

/// Retry transient errors (EAGAIN/EWOULDBLOCK/connection issues). Once a
/// request was written, only read-only actions are re-sent; a mutating one
/// (click, fill, eval, navigation) could otherwise run twice, so it fails with
/// code `outcome_unknown` instead.
fn send_with_retry(
    read_only: bool,
    mut send_once: impl FnMut() -> Result<Response, SendError>,
) -> Result<Response, String> {
    const MAX_RETRIES: u32 = 5;
    const RETRY_DELAY_MS: u64 = 200;

    let mut last_error = String::new();

    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(RETRY_DELAY_MS * (attempt as u64)));
        }

        let e = match send_once() {
            Ok(response) => return Ok(response),
            Err(SendError::OutcomeUnknown(e)) if !read_only => {
                return Ok(Response {
                    success: false,
                    error: Some(format!(
                        "{} (the command reached the daemon but no response came back; \
                         it may or may not have run, so it was not retried)",
                        e
                    )),
                    code: Some("outcome_unknown".to_string()),
                    ..Default::default()
                });
            }
            Err(SendError::OutcomeUnknown(e)) | Err(SendError::NotSent(e)) => e,
        };
        if !is_transient_error(&e) {
            return Err(e);
        }
        last_error = e;
    }

    Err(format!(
        "{} (after {} retries - daemon may be busy or unresponsive)",
        last_error, MAX_RETRIES
    ))
}

/// Check if an error is transient and worth retrying against the SAME daemon.
/// Transient errors include:
/// - EAGAIN/EWOULDBLOCK (os error 35 on macOS, 11 on Linux)
/// - EOF errors (daemon closed connection before responding)
/// - Connection reset/broken pipe (daemon crashed or restarting)
///
/// Connection refused / missing socket are NOT transient: no daemon is
/// listening, so backing off cannot help. Callers use daemon_unreachable()
/// to respawn via ensure_daemon and retry once instead.
fn is_transient_error(error: &str) -> bool {
    has_os_error(error, 35) // EAGAIN on macOS
        || has_os_error(error, 11) // EAGAIN on Linux
        || error.contains("WouldBlock")
        || error.contains("Resource temporarily unavailable")
        || error.contains("EOF")
        || error.contains("line 1 column 0") // Empty JSON response
        || error.contains("Connection reset")
        || error.contains("Broken pipe")
        || has_os_error(error, 54) // Connection reset by peer (macOS)
        || has_os_error(error, 104) // Connection reset by peer (Linux)
        || has_os_error(error, 10054) // Connection reset by peer (Windows)
}

/// True when the error means no daemon is listening on the session socket
/// (exited or never started), as opposed to a live-but-busy daemon. The
/// remedy is a respawn through ensure_daemon, not a retry.
pub fn daemon_unreachable(error: &str) -> bool {
    error.contains("Failed to connect")
        || has_os_error(error, 2) // No such file or directory (socket gone)
        || has_os_error(error, 61) // Connection refused (macOS)
        || has_os_error(error, 111) // Connection refused (Linux)
        || has_os_error(error, 10061) // Connection refused (Windows)
}

/// Exact `(os error N)` match. Bare substring checks like "os error 11"
/// also matched "os error 111" (connection refused on Linux), which made
/// EAGAIN handling swallow refused connections.
fn has_os_error(error: &str, code: u32) -> bool {
    error.contains(&format!("(os error {})", code))
}

/// Covers the version probe and IPC overhead that follow a cold-starting action.
pub(crate) const COLD_START_MARGIN: Duration = Duration::from_secs(5);

/// Whether the daemon can start a browser while handling `action`. `confirm`
/// replays a parked command, so it can launch even though its own spec cannot.
fn cold_starts_browser(action: &str) -> bool {
    action == "confirm"
        || crate::native::command_spec::spec(action).is_some_and(|spec| spec.launches)
}

/// Socket read timeout for one request. Ordinary commands get a 30s floor.
/// Commands carrying an operation timeout (the wait family, which
/// parse_command stamps with AGENT_BROWSER_DEFAULT_TIMEOUT when no explicit
/// --timeout is given) get that timeout plus margin, so the daemon can report
/// a proper operation timeout instead of the client dying with EAGAIN at 30s
/// and a mutating command failing with outcome_unknown while it still runs.
///
/// A command that can cold-start a browser also waits out the daemon's bounded
/// Chrome startup and its navigation budget, which run in the same request.
///
/// The env var is deliberately NOT consulted here. Reading it would apply a
/// long wait budget to every command, so a genuinely hung daemon on a simple
/// `url`/`title`/`snapshot` call would take the full budget to surface
/// instead of 30s. Only commands that actually carry a `timeout` field get
/// the extended budget, and that field is set client-side per invocation,
/// avoiding the daemon's spawn-time env snapshot drifting from the client.
pub(crate) fn read_timeout_for(cmd: &Value, session: &str) -> Duration {
    let action = cmd
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut op_ms = cmd.get("timeout").and_then(|v| v.as_u64()).unwrap_or(0);
    if action == "mousemove" {
        op_ms = op_ms.max(cmd.get("duration").and_then(Value::as_u64).unwrap_or(0));
    }
    let mut budget = Duration::from_millis(op_ms.saturating_add(10_000).max(30_000));
    if cold_starts_browser(action) {
        budget = budget.max(cold_start_budget(cmd, session, op_ms));
    }
    if cmd.get("observe").and_then(Value::as_bool) == Some(true) {
        // The observation takes its own bounded snapshot after the action, so
        // the client waits for it and receives the daemon's structured
        // `data.observation.error` instead of dying on this read deadline.
        // The settle step waits for the requests the action started before the
        // snapshot runs, so both budgets ride on top of the command's own.
        return budget
            + crate::native::observe::OBSERVE_TIMEOUT
            + crate::native::observe::NETWORK_SETTLE_CAP
            + Duration::from_secs(1);
    }
    budget
}

/// Client budget for a command that can cold-start a browser: the daemon's
/// bounded launch plus the command's own timeout or navigation budgets.
fn cold_start_budget(cmd: &Value, session: &str, op_ms: u64) -> Duration {
    let load_wait_ms = wire_default_timeout(cmd)
        .or_else(|| running_daemon_default_timeout(session))
        .unwrap_or(crate::session_settings::DEFAULT_TIMEOUT_MS);
    let navigations = if cmd.get("action").and_then(Value::as_str) == Some("diff_url") {
        2
    } else {
        1
    };
    let work_ms = op_ms.max(load_wait_ms.saturating_mul(navigations));
    crate::native::cdp::chrome::CHROME_STARTUP_BUDGET
        + Duration::from_millis(work_ms)
        + COLD_START_MARGIN
}

/// The load wait this invocation set, so the first command for a session waits
/// as long as the daemon it is about to start will.
fn wire_default_timeout(cmd: &Value) -> Option<u64> {
    let key = crate::session_settings::spec(crate::session_settings::Key::DefaultTimeout).name;
    cmd.get("settings")
        .and_then(|settings| settings.get(key))
        .and_then(Value::as_u64)
}

fn send_command_once(cmd: &Value, session: &str) -> Result<Response, SendError> {
    let mut json_str = serde_json::to_string(cmd).map_err(|e| SendError::NotSent(e.to_string()))?;
    json_str.push('\n');

    let stream = connect(session).map_err(SendError::NotSent)?;

    stream
        .set_read_timeout(Some(read_timeout_for(cmd, session)))
        .ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();

    exchange(stream, json_str.as_bytes())
}

/// Write one request line and read one response line. Unlike write_all, the
/// write loop tracks whether any byte was accepted, which decides whether a
/// failure is safe to retry.
fn exchange<S: Read + Write>(mut stream: S, request: &[u8]) -> Result<Response, SendError> {
    let mut written = 0;
    while written < request.len() {
        let err = match stream.write(&request[written..]) {
            Ok(0) => std::io::Error::from(std::io::ErrorKind::WriteZero),
            Ok(n) => {
                written += n;
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => e,
        };
        let msg = format!("Failed to send: {}", err);
        return Err(if written == 0 {
            SendError::NotSent(msg)
        } else {
            SendError::OutcomeUnknown(msg)
        });
    }

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .map_err(|e| SendError::OutcomeUnknown(format!("Failed to read: {}", e)))?;

    serde_json::from_str(&response_line)
        .map_err(|e| SendError::OutcomeUnknown(format!("Invalid response: {}", e)))
}

#[cfg(test)]
mod tests;
