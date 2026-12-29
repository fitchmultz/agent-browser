//! Spawning a browser process the daemon owns: its port, its output, and
//! stopping its whole process tree.

use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::native::actions::{ProcessGuard, TeardownQueue};
use crate::native::error_code;

pub(crate) const MAX_ATTEMPTS: usize = 3;

const OUTPUT_BYTES: usize = 8 * 1024;
const READ_CHUNK: usize = 4 * 1024;
const EOF_TIMEOUT: Duration = Duration::from_millis(500);
const EOF_POLL: Duration = Duration::from_millis(5);

/// Why an owned browser process did not become ready. Only a port another
/// process claimed first is worth another attempt.
#[derive(Debug)]
pub(crate) enum LaunchFailure {
    BindConflict(String),
    Fatal(String),
}

impl LaunchFailure {
    pub(crate) fn is_bind_conflict(&self) -> bool {
        matches!(self, Self::BindConflict(_))
    }

    pub(crate) fn into_message(self) -> String {
        match self {
            Self::BindConflict(message) | Self::Fatal(message) => message,
        }
    }
}

/// Asks the OS for a free loopback port. The port is unreserved as soon as this
/// returns, so a launch retries instead of trusting the answer.
pub(crate) fn allocate_port() -> Result<u16, String> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|error| format!("Failed to find a free local port: {error}"))
}

/// Whether a child reported that its port is already taken, on Unix or Windows.
pub(crate) fn is_bind_conflict(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "address already in use",
        "eaddrinuse",
        "only one usage of each socket address",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Launches on the requested port, or on a fresh port per attempt, until one
/// attempt succeeds. Losing the port is the only failure worth retrying.
pub(crate) async fn launch_with_fresh_port<T, F, Fut>(
    requested: Option<u16>,
    mut launch: F,
) -> Result<(T, u16), String>
where
    F: FnMut(u16) -> Fut,
    Fut: std::future::Future<Output = Result<T, LaunchFailure>>,
{
    let requested = requested.filter(|port| *port > 0);
    let attempts = if requested.is_some() { 1 } else { MAX_ATTEMPTS };
    let mut last_error = String::new();
    for _ in 0..attempts {
        let port = match requested {
            Some(port) => port,
            None => allocate_port()?,
        };
        match launch(port).await {
            Ok(value) => return Ok((value, port)),
            Err(failure) => {
                let retry = requested.is_none() && failure.is_bind_conflict();
                last_error = failure.into_message();
                if !retry {
                    return Err(last_error);
                }
            }
        }
    }
    Err(last_error)
}

/// The failure for a child that could not be started at all.
pub(crate) fn spawn_failure(label: &str, path: &Path, error: std::io::Error) -> LaunchFailure {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            LaunchFailure::Fatal(error_code::engine_not_installed(label, path))
        }
        _ => LaunchFailure::Fatal(format!(
            "driver_failed_to_start: Failed to launch {label} at {}: {error}",
            path.display()
        )),
    }
}

/// A cancelled probe returns the child to maintenance rather than running
/// synchronous group teardown on the runtime worker dropping the future.
pub(crate) struct StartingChild<'a> {
    child: ProcessGuard<'a, GroupChild>,
    output: ChildOutput,
}

impl<'a> StartingChild<'a> {
    pub(crate) fn new(mut child: GroupChild, pending: &'a TeardownQueue) -> Self {
        let output = ChildOutput::capture(&mut child);
        Self {
            child: ProcessGuard::new(child, pending),
            output,
        }
    }

    pub(crate) fn child(&mut self) -> &mut GroupChild {
        self.child.get()
    }

    pub(crate) fn ready(self) -> GroupChild {
        self.child.ready()
    }

    pub(crate) async fn failed(self, message: String, competing_listener: bool) -> LaunchFailure {
        let message = self.child.failed(message).await;
        self.output.wait_for_eof().await;
        let message = format!("{message}{}", self.output.detail());
        if self.output.is_bind_conflict() || competing_listener {
            LaunchFailure::BindConflict(message)
        } else {
            LaunchFailure::Fatal(message)
        }
    }
}

/// A spawned group leader has PGID == PID. Negating 1 would broadcast to
/// every process we can signal rather than target a group.
#[cfg(unix)]
pub(crate) fn process_group_id(pid: u32) -> Option<i32> {
    crate::connection::positive_pid(pid).filter(|pid| *pid > 1)
}

/// Observe a child exit without releasing the PID that reserves its group.
#[cfg(unix)]
pub(crate) fn leader_exited(id: u32) -> std::io::Result<bool> {
    // SAFETY: siginfo_t is plain C data. P_PID selects only our child, and
    // waitid writes the status into the supplied buffer without reaping.
    unsafe {
        let mut info = std::mem::zeroed();
        loop {
            if libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
            {
                // Darwin can report CLD_STOPPED even with only WEXITED.
                return Ok(info.si_pid() != 0
                    && matches!(
                        info.si_code,
                        libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
                    ));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn only_zombie_leader(pgid: i32) -> bool {
    // Darwin returns EPERM for a group containing only an unreaped zombie.
    // Two slots suffice to distinguish that case from a surviving helper.
    if !matches!(leader_exited(pgid as u32), Ok(true)) {
        return false;
    }
    let mut members = [0i32; 2];
    // SAFETY: The size is in bytes and the buffer holds two pid_t values.
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as i32,
        )
    };
    count == 1 && members[0] == pgid
}

#[cfg(unix)]
fn signal_group(pgid: i32) -> std::io::Result<()> {
    // A surviving helper can mask a premature reap by keeping the group
    // alive. Check the leader itself at the point of signalling.
    #[cfg(test)]
    assert_ne!(
        leader_exited(pgid as u32)
            .err()
            .and_then(|e| e.raw_os_error()),
        Some(libc::ECHILD),
        "group leader was already reaped"
    );
    // SAFETY: Callers own the unreaped group leader, and -pgid is less than -1.
    if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM) && only_zombie_leader(pgid) {
        return Ok(());
    }
    Err(error)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessState {
    Running,
    Draining,
    Exited,
}

impl ProcessState {
    pub(crate) fn from_wait(result: std::io::Result<Option<ExitStatus>>) -> Self {
        match result {
            Ok(None) => Self::Running,
            Ok(Some(_)) => Self::Exited,
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => Self::Exited,
            // A failed group signal or inspection must not strand an
            // unreaped leader just because no further SIGCHLD is due.
            Err(_) => Self::Draining,
        }
    }
}

#[cfg(unix)]
pub(crate) fn try_wait_group(
    child: &mut Child,
    group: &mut Option<i32>,
) -> std::io::Result<Option<ExitStatus>> {
    poll_group(child, group, signal_group)
}

#[cfg(unix)]
fn poll_group(
    child: &mut Child,
    group: &mut Option<i32>,
    on_leader_exit: impl FnOnce(i32) -> std::io::Result<()>,
) -> std::io::Result<Option<ExitStatus>> {
    if let Some(pgid) = *group {
        match leader_exited(child.id()) {
            Ok(false) => return Ok(None),
            Err(error) => {
                if error.raw_os_error() == Some(libc::ECHILD) {
                    *group = None;
                }
                return Err(error);
            }
            Ok(true) => on_leader_exit(pgid)?,
        }
        if !group_exited(pgid)? {
            // None means the leader is still running. Its helpers are not
            // our children, so their exit may never wake the daemon.
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        *group = None;
    }
    child.try_wait()
}

/// Hold the unreaped leader as a reservation for the PGID. A successful
/// group signal can still miss individual helpers, so a retry must be able
/// to signal the same group until we know none of them are alive.
#[cfg(unix)]
pub(crate) fn kill_group_and_wait(
    child: &mut Child,
    group: &mut Option<i32>,
) -> Result<(), String> {
    if let Some(pgid) = *group {
        signal_group(pgid)
            .map_err(|error| format!("could not signal the browser process group: {error}"))?;
    }
    finish_group_teardown(child, group)
}

#[cfg(unix)]
fn finish_group_teardown(child: &mut Child, group: &mut Option<i32>) -> Result<(), String> {
    if let Err(error) = child.kill() {
        if error.kind() != std::io::ErrorKind::InvalidInput {
            return Err(format!("could not kill the browser process: {error}"));
        }
    }
    if let Some(pgid) = *group {
        wait_for_process_group_exit(pgid)?;
        *group = None;
    }
    child
        .wait()
        .map(|_| ())
        .map_err(|error| format!("could not reap the browser process: {error}"))
}

/// How long the browser's process group has to empty after SIGKILL, and how
/// often it is checked while it does.
#[cfg(unix)]
const GROUP_EXIT_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(unix)]
const GROUP_EXIT_POLL: Duration = Duration::from_millis(25);

#[cfg(any(target_os = "linux", target_os = "android", test))]
#[derive(Debug, PartialEq)]
struct LinuxProcessStat {
    ppid: u32,
    pgrp: u32,
    dead: bool,
}

/// /proc/pid/stat fields 3-5 and 20. The parenthesized command can contain spaces,
/// closing parentheses and non-UTF-8 bytes. Only the suffix is ASCII.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn linux_process_stat(stat: &[u8]) -> Option<LinuxProcessStat> {
    let end = stat.iter().rposition(|&byte| byte == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    let state = fields.next()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgrp = fields.next()?.parse().ok()?;
    let threads: u32 = fields.nth(14)?.parse().ok()?;
    Some(LinuxProcessStat {
        ppid,
        pgrp,
        // A zombie with no remaining workers holds no execution resources,
        // even if a container's PID 1 never reaps it.
        dead: matches!(state, "Z" | "X") && threads <= 1,
    })
}

#[cfg(all(test, unix))]
pub(crate) fn process_exited_or_zombie(pid: u32) -> bool {
    if !crate::connection::is_pid_alive(pid) {
        return true;
    }
    // In a container without an init, signal zero can find an adopted
    // helper indefinitely after its last thread exits.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return std::fs::read(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| linux_process_stat(&stat))
        .is_some_and(|stat| stat.dead);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    false
}

#[cfg(any(target_os = "linux", target_os = "android", all(test, unix)))]
fn linux_can_skip_pid(
    error: std::io::Error,
    unrelated_uid: impl FnOnce() -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    match error.raw_os_error() {
        Some(libc::ESRCH | libc::ENOENT) => Ok(true),
        // A confirmed member or a same-UID candidate may still be running.
        // hidepid can also hide the directory metadata of unrelated users.
        Some(libc::EACCES | libc::EPERM) => match unrelated_uid() {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::ESRCH | libc::EACCES | libc::EPERM)
                ) =>
            {
                Ok(true)
            }
            other => other,
        },
        _ => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn only_zombies_in_group(pgid: i32) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    // A container's PID 1 may never reap adopted helpers. Signal zero still
    // finds them, so require positive evidence of a zombie and no live member.
    let mut found = false;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        // Avoid opening unrelated (possibly private) stat files. Recheck the
        // group in stat in case the PID changed hands between the two calls.
        // SAFETY: getpgid only queries the process identified by this PID.
        let group = unsafe { libc::getpgid(pid) };
        if group == -1 {
            if !linux_can_skip_pid(std::io::Error::last_os_error(), || {
                // SAFETY: geteuid has no arguments or preconditions.
                Ok(entry.metadata()?.uid() != unsafe { libc::geteuid() })
            })? {
                return Ok(false);
            }
            continue;
        }
        if group != pgid {
            continue;
        }
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) => {
                if linux_can_skip_pid(error, || Ok(false))? {
                    continue;
                }
                return Ok(false);
            }
        };
        let stat = linux_process_stat(&stat)
            .ok_or_else(|| std::io::Error::other("invalid /proc process stat"))?;
        if stat.pgrp == pgid as u32 {
            if !stat.dead {
                return Ok(false);
            }
            found = true;
        }
    }
    Ok(found)
}

#[cfg(unix)]
fn group_exited(pgid: i32) -> std::io::Result<bool> {
    #[cfg(target_os = "macos")]
    if only_zombie_leader(pgid) {
        return Ok(true);
    }
    // SAFETY: Signal zero only checks for remaining members of this group.
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        return only_zombies_in_group(pgid);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return Ok(false);
    }
    let error = std::io::Error::last_os_error();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if error.raw_os_error() == Some(libc::EPERM) {
        return Ok(false);
    }
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(true)
    } else {
        Err(error)
    }
}

/// Wait until no live members remain, without reaping the leader.
/// Retry uncertain results, including EPERM during macOS reaping, until the bound.
#[cfg(unix)]
fn wait_for_process_group_exit(pgid: i32) -> Result<(), String> {
    let deadline = std::time::Instant::now() + GROUP_EXIT_TIMEOUT;
    loop {
        match group_exited(pgid) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "the browser process group {pgid} still has live members after {GROUP_EXIT_TIMEOUT:?}"
                    ));
                }
            }
            Err(error) => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "could not confirm the browser process group {pgid} exited: {error}"
                    ));
                }
            }
        }
        std::thread::sleep(GROUP_EXIT_POLL);
    }
}

/// Keep the raw child private: every path that reaps it must also retire
/// permission to signal the group, even during startup or cancellation.
#[derive(Debug)]
pub(crate) struct GroupChild {
    child: Child,
    pub(crate) stderr: Option<ChildStderr>,
    #[cfg(unix)]
    group: Option<i32>,
}

impl GroupChild {
    #[cfg(all(test, unix))]
    pub(crate) fn exited_with_helper(helper: &mut Command) -> (Self, Child) {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;

        let mut leader = Self::spawn(
            Command::new("sh")
                .args(["-c", "echo startup-error >&2; exec cat"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let helper = helper.process_group(leader.group.unwrap()).spawn().unwrap();
        drop(leader.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !leader_exited(leader.id()).unwrap() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        (leader, helper)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn exited_with_zombie() -> (Self, Child) {
        let (leader, helper) = Self::exited_with_helper(&mut Command::new("true"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !leader_exited(helper.id()).unwrap() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        (leader, helper)
    }

    pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Command::spawn propagates a failed setpgid to the parent.
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        Ok(Self {
            #[cfg(unix)]
            group: process_group_id(child.id()),
            stderr: child.stderr.take(),
            child,
        })
    }

    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        return try_wait_group(&mut self.child, &mut self.group);
        #[cfg(not(unix))]
        self.child.try_wait()
    }

    /// Appium sessions can outlive the server. Observe the group draining
    /// without stopping those sessions when the server exits on its own.
    pub(crate) fn observe_group(&mut self) -> ProcessState {
        #[cfg(unix)]
        let result = poll_group(&mut self.child, &mut self.group, |_| Ok(()));
        #[cfg(not(unix))]
        let result = self.child.try_wait();
        ProcessState::from_wait(result)
    }

    /// Commands can stop waiting for an exited server without reaping the
    /// leader that still reserves its helpers' process group.
    pub(crate) fn leader_has_exited(&mut self) -> bool {
        #[cfg(unix)]
        if self.group.is_some() {
            return matches!(leader_exited(self.child.id()), Ok(true));
        }
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    pub(crate) fn kill_tree(&mut self) -> Result<(), String> {
        #[cfg(unix)]
        return kill_group_and_wait(&mut self.child, &mut self.group);
        #[cfg(not(unix))]
        {
            if let Err(error) = self.child.kill() {
                if error.kind() != std::io::ErrorKind::InvalidInput {
                    return Err(format!("could not kill the browser process: {error}"));
                }
            }
            self.child
                .wait()
                .map(|_| ())
                .map_err(|error| format!("could not reap the browser process: {error}"))
        }
    }

    /// Final teardown when no caller can take the process back. Keep the
    /// group reserved until just before reaping the leader, including when
    /// group cleanup fails and only the direct child can be stopped.
    pub(crate) fn finish_tree(&mut self) -> Result<(), String> {
        #[cfg(unix)]
        {
            let result = kill_group_and_wait(&mut self.child, &mut self.group);
            if result.is_err() && self.child.kill().is_ok() {
                // Drop must never signal a group whose ID could be reused.
                self.group = None;
                let _ = self.child.wait();
            }
            result
        }
        #[cfg(not(unix))]
        self.kill_tree()
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        if let Err(error) = self.finish_tree() {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "Failed to stop browser process tree: {error}"
            );
        }
    }
}

/// The last bytes a child wrote to each pipe, bounded so a chatty browser cannot
/// grow the daemon's memory.
pub(crate) struct ChildOutput {
    stdout: Bytes,
    stderr: Bytes,
    readers: Arc<AtomicUsize>,
    expected_readers: usize,
}

impl ChildOutput {
    /// Starts reading both pipes of `child`, so a full pipe cannot block it.
    pub(crate) fn capture(child: &mut GroupChild) -> Self {
        let stdout = Bytes::default();
        let stderr = Bytes::default();
        let readers = Arc::new(AtomicUsize::new(0));
        let mut expected_readers = 0;
        if let Some(pipe) = child.child.stdout.take() {
            spawn_reader(pipe, stdout.clone(), readers.clone());
            expected_readers += 1;
        }
        if let Some(pipe) = child.stderr.take() {
            spawn_reader(pipe, stderr.clone(), readers.clone());
            expected_readers += 1;
        }
        Self {
            stdout,
            stderr,
            readers,
            expected_readers,
        }
    }

    /// Whether the child itself reported a port it could not bind.
    pub(crate) fn is_bind_conflict(&self) -> bool {
        is_bind_conflict(&self.text())
    }

    /// Everything the child wrote, decoded lossily so invalid bytes still show.
    pub(crate) fn text(&self) -> String {
        format!("{}\n{}", self.stdout.text(), self.stderr.text())
    }

    /// The child's output for a failure message, when it wrote anything.
    pub(crate) fn detail(&self) -> String {
        let text = self.text();
        let text = text.trim();
        if text.is_empty() {
            String::new()
        } else {
            format!("\n{text}")
        }
    }

    /// Waits for both pipes to reach end of file, so the output is complete.
    pub(crate) async fn wait_for_eof(&self) {
        let deadline = Instant::now() + EOF_TIMEOUT;
        while self.readers.load(Ordering::SeqCst) < self.expected_readers
            && Instant::now() < deadline
        {
            tokio::time::sleep(EOF_POLL).await;
        }
    }
}

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Bytes {
    fn push(&self, chunk: &[u8]) {
        let mut guard = self.0.lock().expect("output buffer poisoned");
        guard.extend_from_slice(chunk);
        let excess = guard.len().saturating_sub(OUTPUT_BYTES);
        if excess > 0 {
            guard.drain(..excess);
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("output buffer poisoned")).into_owned()
    }
}

fn spawn_reader(pipe: impl Read + Send + 'static, tail: Bytes, done: Arc<AtomicUsize>) {
    std::thread::spawn(move || {
        read_bounded(pipe, &tail);
        done.fetch_add(1, Ordering::SeqCst);
    });
}

fn read_bounded(mut pipe: impl Read, tail: &Bytes) {
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => tail.push(&chunk[..read]),
        }
    }
}

/// Whether a listening TCP port belongs to the spawned child process tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortOwnership {
    Owned,
    OtherProcess,
    Unknown,
}

/// Checks whether `child_pid` (or its process group) owns the listening TCP
/// socket on `port`, so a competing server cannot be mistaken for our child.
pub(crate) async fn listening_port_ownership(child_pid: u32, port: u16) -> PortOwnership {
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(move || linux_port_ownership(child_pid, port))
            .await
            .unwrap_or(PortOwnership::Unknown)
    }
    #[cfg(target_os = "macos")]
    {
        macos_port_ownership(child_pid, port).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (child_pid, port);
        PortOwnership::Unknown
    }
}

#[cfg(target_os = "linux")]
fn linux_port_ownership(child_pid: u32, port: u16) -> PortOwnership {
    let mut inodes = std::collections::HashSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(content) = std::fs::read_to_string(table) else {
            continue;
        };
        for line in content.lines().skip(1) {
            let mut cols = line.split_whitespace();
            let Some(local) = cols.nth(1) else {
                continue;
            };
            let Some(state) = cols.nth(1) else {
                continue;
            };
            if state != "0A" {
                continue;
            }
            let Some((_, port_hex)) = local.rsplit_once(':') else {
                continue;
            };
            if u16::from_str_radix(port_hex, 16).ok() != Some(port) {
                continue;
            }
            if let Some(inode) = cols.nth(5).filter(|inode| *inode != "0") {
                inodes.insert(format!("socket:[{inode}]"));
            }
        }
    }
    if inodes.is_empty() {
        return PortOwnership::Unknown;
    }

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return PortOwnership::Unknown;
    };
    let mut saw_other = false;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let owns_inode = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .ok()
                .and_then(|target| target.into_os_string().into_string().ok())
                .is_some_and(|target| inodes.contains(&target))
        });
        if !owns_inode {
            continue;
        }
        if pid == child_pid || linux_pid_in_tree(pid, child_pid) {
            return PortOwnership::Owned;
        }
        saw_other = true;
    }
    if saw_other {
        PortOwnership::OtherProcess
    } else {
        PortOwnership::Unknown
    }
}

#[cfg(target_os = "linux")]
fn linux_pid_in_tree(pid: u32, root_pid: u32) -> bool {
    let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
        return false;
    };
    linux_process_stat(&stat).is_some_and(|stat| stat.ppid == root_pid || stat.pgrp == root_pid)
}

#[cfg(target_os = "macos")]
async fn macos_port_ownership(child_pid: u32, port: u16) -> PortOwnership {
    let Ok(output) = tokio::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-F", "pg"])
        .stdin(std::process::Stdio::null())
        .output()
        .await
    else {
        return PortOwnership::Unknown;
    };
    if !output.status.success() {
        return PortOwnership::Unknown;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut saw_any = false;
    for line in text.lines() {
        if let Some(pid) = line.strip_prefix('p').and_then(|v| v.parse::<u32>().ok()) {
            saw_any = true;
            if pid == child_pid {
                return PortOwnership::Owned;
            }
        } else if let Some(pgid) = line.strip_prefix('g').and_then(|v| v.parse::<u32>().ok()) {
            if pgid == child_pid {
                return PortOwnership::Owned;
            }
        }
    }
    if saw_any {
        PortOwnership::OtherProcess
    } else {
        PortOwnership::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn linux_stat_reads_state_and_group_after_the_last_parenthesis() {
        assert_eq!(
            linux_process_stat(b"88 (a ) S 1 2 (b)) Z 12 73 40 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0"),
            Some(LinuxProcessStat {
                ppid: 12,
                pgrp: 73,
                dead: true
            })
        );
        for (state, threads, dead) in [
            ("X", 1, true),
            ("Z", 2, false),
            ("X", 3, false),
            ("S", 1, false),
        ] {
            let mut stat = b"99 (a\xff b) ".to_vec();
            stat.extend(format!("{state} 3 4 5 0 0 0 0 0 0 0 0 0 0 0 20 0 {threads} 0").bytes());
            assert_eq!(
                linux_process_stat(&stat),
                Some(LinuxProcessStat {
                    ppid: 3,
                    pgrp: 4,
                    dead
                })
            );
        }
        assert_eq!(linux_process_stat(b"99 (short) Z 3 4"), None);
        assert_eq!(linux_process_stat(b"99 (short) S 3"), None);
    }

    #[cfg(unix)]
    #[test]
    fn linux_group_scan_skips_private_and_vanished_pids_only() {
        let error = std::io::Error::from_raw_os_error;
        for code in [libc::EACCES, libc::EPERM] {
            assert!(!linux_can_skip_pid(error(code), || Ok(false)).unwrap());
            assert!(linux_can_skip_pid(error(code), || Ok(true)).unwrap());
            assert!(linux_can_skip_pid(error(code), || Err(error(libc::ENOENT))).unwrap());
            assert!(linux_can_skip_pid(error(code), || Err(error(code))).unwrap());
        }
        assert!(linux_can_skip_pid(error(libc::ESRCH), || unreachable!()).unwrap());
        let error = linux_can_skip_pid(error(libc::EIO), || unreachable!()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[cfg(unix)]
    #[test]
    fn polling_an_exited_leader_stops_helpers_before_retiring_the_group() {
        use std::os::unix::process::ExitStatusExt;

        let (mut leader, mut helper) =
            GroupChild::exited_with_helper(Command::new("sleep").arg("30"));
        let pgid = process_group_id(leader.id()).unwrap();
        #[cfg(target_os = "macos")]
        assert!(
            !only_zombie_leader(pgid),
            "a helper still belongs to the group"
        );
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert!(!group_exited(pgid).unwrap(), "the helper is still alive");
        assert!(helper.try_wait().unwrap().is_none());
        if matches!(leader.try_wait(), Ok(Some(_))) {
            // Linux can confirm the helper is dead before we reap it.
            assert!(leader_exited(helper.id()).unwrap());
            assert!(leader.group.is_none());
        } else {
            assert_eq!(leader.group, Some(pgid));
            assert!(leader_exited(leader.id()).unwrap());
        }
        assert_eq!(helper.wait().unwrap().signal(), Some(libc::SIGKILL));
        leader.kill_tree().unwrap();
        assert!(leader.group.is_none());
        assert!(leader.try_wait().unwrap().unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn partial_group_signal_preserves_the_leader_for_retry() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let mut leader = GroupChild::spawn(Command::new("cat").stdin(Stdio::piped())).unwrap();
        let pgid = process_group_id(leader.id()).unwrap();
        let mut helper = Command::new("sleep")
            .arg("10")
            .process_group(pgid)
            .spawn()
            .unwrap();

        // Enter the post-signal path with the helper still alive, as when
        // SIGKILL was delivered only to the leader.
        let result = finish_group_teardown(&mut leader.child, &mut leader.group);
        let retained = leader_exited(leader.id());
        let group = leader.group;
        std::thread::scope(|scope| {
            let reaper = scope.spawn(|| helper.wait().unwrap());
            leader.kill_tree().unwrap();
            assert_eq!(reaper.join().unwrap().signal(), Some(libc::SIGKILL));
        });
        assert!(result.unwrap_err().contains("browser process group"));
        assert!(retained.unwrap(), "the leader was reaped before retry");
        assert_eq!(group, Some(pgid));
        assert!(leader.group.is_none());
        assert_eq!(
            leader.try_wait().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_tree_checks_for_surviving_helpers_before_retiring_the_group() {
        use std::os::unix::process::CommandExt;

        let mut leader = GroupChild::spawn(Command::new("cat").stdin(Stdio::piped())).unwrap();
        let pgid = process_group_id(leader.id()).unwrap();
        let mut helper = Command::new("true").process_group(pgid).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !leader_exited(helper.id()).unwrap() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!group_exited(pgid).unwrap(), "the leader is still alive");
        drop(leader.child.stdin.take());
        while !leader_exited(leader.id()).unwrap() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        let result = leader.kill_tree();
        if cfg!(any(target_os = "linux", target_os = "android")) {
            result.expect("an unreaped zombie must not block teardown");
            assert!(leader.group.is_none());
        } else {
            let error = result.unwrap_err();
            assert!(error.contains("browser process group"), "{error}");
            #[cfg(target_os = "macos")]
            {
                assert!(error.contains("could not signal"), "{error}");
                assert_eq!(leader.group, Some(pgid));
                assert!(leader_exited(leader.id()).unwrap());
            }
            assert!(!matches!(leader.try_wait(), Ok(Some(_))));
        }
        helper.wait().unwrap();
        leader.kill_tree().unwrap();
        assert!(leader.group.is_none());
        assert!(leader.try_wait().unwrap().unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn group_ids_cannot_form_broadcast_targets() {
        for pid in [0, 1, i32::MAX as u32 + 1, u32::MAX] {
            assert_eq!(process_group_id(pid), None);
        }
        assert_eq!(process_group_id(2), Some(2));
        assert_eq!(process_group_id(i32::MAX as u32), Some(i32::MAX));
    }

    #[cfg(unix)]
    async fn wait_for_exit(child: &mut GroupChild) {
        while child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn allocate_port_returns_an_unprivileged_port() {
        for _ in 0..8 {
            assert!(allocate_port().unwrap() >= 1024);
        }
    }

    #[test]
    fn address_in_use_messages_are_conflicts() {
        for text in [
            "Unable to start the server: Address already in use",
            "listen tcp 127.0.0.1:9222: bind: address already in use",
            "EADDRINUSE",
            "Only one usage of each socket address (protocol/network address/port) is normally permitted",
        ] {
            assert!(is_bind_conflict(text), "{text}");
        }
    }

    #[test]
    fn other_failures_are_not_conflicts() {
        for text in [
            "",
            "No such file or directory",
            "failed to bind",
            "cannot bind to 0.0.0.0",
            "Permission denied",
        ] {
            assert!(!is_bind_conflict(text), "{text}");
        }
    }

    #[tokio::test]
    async fn a_second_attempt_uses_a_port_the_first_one_released() {
        let mut held = None;
        let mut ports = Vec::new();
        let (value, port) = launch_with_fresh_port(None, |port| {
            ports.push(port);
            if ports.len() == 1 {
                held = TcpListener::bind(("127.0.0.1", port)).ok();
                return std::future::ready(Err(LaunchFailure::BindConflict(
                    "address already in use".to_string(),
                )));
            }
            std::future::ready(Ok(port))
        })
        .await
        .unwrap();

        assert_eq!(ports.len(), 2);
        assert_eq!(port, ports[1]);
        assert_ne!(ports[0], ports[1]);
        assert_eq!(value, ports[1]);
        drop(held);
    }

    #[tokio::test]
    async fn a_requested_port_is_never_replaced() {
        let mut ports = Vec::new();
        let error = launch_with_fresh_port::<(), _, _>(Some(9222), |port| {
            ports.push(port);
            std::future::ready(Err(LaunchFailure::BindConflict(
                "address already in use".to_string(),
            )))
        })
        .await
        .unwrap_err();

        assert_eq!(ports, vec![9222]);
        assert_eq!(error, "address already in use");
    }

    #[tokio::test]
    async fn a_fatal_failure_stops_at_the_first_attempt() {
        let mut attempts = 0;
        let error = launch_with_fresh_port::<(), _, _>(None, |_port| {
            attempts += 1;
            std::future::ready(Err(LaunchFailure::Fatal("no display".to_string())))
        })
        .await
        .unwrap_err();

        assert_eq!(attempts, 1);
        assert_eq!(error, "no display");
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_standalone_close_reaps_before_returning() {
        fn check() {
            let child = GroupChild::spawn(Command::new("sleep").arg("30")).unwrap();
            let id = child.id();
            drop(ProcessGuard::new(child, None));
            assert_eq!(
                leader_exited(id).unwrap_err().raw_os_error(),
                Some(libc::ECHILD)
            );
        }

        check();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async { check() });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async { tokio::spawn(async { check() }).await.unwrap() });
        tokio::task::LocalSet::new().block_on(&runtime, async { check() });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn final_teardown_retires_the_group_before_reaping_on_error() {
        let (mut child, mut helper) = GroupChild::exited_with_zombie();
        let result = child.finish_tree();
        helper.wait().unwrap();
        assert!(result.unwrap_err().contains("browser process group"));
        assert!(child.group.is_none());
        assert_eq!(
            leader_exited(child.id()).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_cleanup_waits_for_the_blocking_pool() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let (release, wait) = tokio::sync::oneshot::channel::<()>();
                let (ready, started) = tokio::sync::oneshot::channel();
                let occupied = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap();
                    let _ = wait.blocking_recv();
                });
                started.await.unwrap();
                let child = GroupChild::spawn(Command::new("sleep").arg("30")).unwrap();
                let id = child.id();
                let pending = TeardownQueue::default();
                let mut failure =
                    Box::pin(StartingChild::new(child, &pending).failed("startup".into(), false));
                let pending = futures_util::poll!(&mut failure).is_pending();
                let alive = crate::connection::is_pid_alive(id);
                release.send(()).unwrap();
                occupied.await.unwrap();
                assert!(pending && alive, "startup blocked the runtime worker");
                failure.await;
                assert!(!crate::connection::is_pid_alive(id));
            });
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn standalone_startup_failure_reports_cleanup_error() {
        let (child, mut helper) = GroupChild::exited_with_zombie();
        let id = child.id();
        let failure = ProcessGuard::new(child, None)
            .failed("startup".into())
            .await;
        helper.wait().unwrap();
        assert!(failure.starts_with("startup; "), "{failure}");
        assert!(failure.contains("browser process group"), "{failure}");
        assert_eq!(
            leader_exited(id).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn startup_failure_retains_output_on_cleanup_error() {
        let (child, mut helper) = GroupChild::exited_with_zombie();
        let mut pending = TeardownQueue::default();
        let failure = StartingChild::new(child, &pending)
            .failed("startup".into(), true)
            .await;
        helper.wait().unwrap();
        assert_eq!(pending.len(), 1);
        pending.retry().await.unwrap();
        assert!(failure.is_bind_conflict());
        let message = failure.into_message();
        assert!(message.contains("startup-error"), "{message}");
        assert!(message.contains("browser process group"), "{message}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_with_no_output_is_a_fatal_exit() {
        let child = GroupChild::spawn(
            Command::new("/bin/sh")
                .args(["-c", "exit 1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let failure = StartingChild::new(child, &TeardownQueue::default())
            .failed("Lightpanda exited before it was ready".to_string(), false)
            .await;

        assert!(!failure.is_bind_conflict());
        assert_eq!(
            failure.into_message(),
            "Lightpanda exited before it was ready"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_lost_its_port_is_a_conflict() {
        let mut child = GroupChild::spawn(
            Command::new("/bin/sh")
                .args(["-c", "echo 'Address already in use' >&2; exit 1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        wait_for_exit(&mut child).await;

        let failure = StartingChild::new(child, &TeardownQueue::default())
            .failed("Safari exited".to_string(), false)
            .await;

        assert!(failure.is_bind_conflict());
        assert!(failure.into_message().contains("Address already in use"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn captured_output_keeps_only_the_last_bytes() {
        let oversized = "x".repeat(OUTPUT_BYTES * 2);
        let mut child = GroupChild::spawn(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!("printf '{}'; printf 'tail-marker'", oversized),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let output = ChildOutput::capture(&mut child);
        wait_for_exit(&mut child).await;
        output.wait_for_eof().await;

        let text = output.text();

        assert!(text.len() <= OUTPUT_BYTES + 1, "{}", text.len());
        assert!(text.contains("tail-marker"));
    }
}
