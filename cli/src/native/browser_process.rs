//! Spawning a browser process the daemon owns: its port, its output, and
//! stopping its whole process tree.

use std::io::{self, PipeReader, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd as PipeHandle};
#[cfg(windows)]
use std::os::windows::io::OwnedHandle as PipeHandle;
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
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
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: The status buffer is writable. P_PID selects only this
        // child, and WNOWAIT observes its status without reaping it.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            // SAFETY: siginfo_t is valid when zeroed, and waitid succeeded.
            let info = unsafe { info.assume_init() };
            // Darwin can report CLD_STOPPED even with only WEXITED.
            let exited = matches!(
                info.si_code,
                libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
            );
            // SAFETY: A CLD_* exit status from waitid carries a child PID.
            return Ok(exited && unsafe { info.si_pid() } != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "macos")]
fn only_zombie_leader(pgid: i32) -> bool {
    // Darwin returns EPERM for a group containing only an unreaped zombie.
    // Two slots suffice to distinguish that case from a surviving helper.
    let Ok(leader_pid) = u32::try_from(pgid) else {
        return false;
    };
    if !matches!(leader_exited(leader_pid), Ok(true)) {
        return false;
    }
    let mut members = [0i32; 2];
    let Ok(size) = i32::try_from(std::mem::size_of_val(&members)) else {
        return false;
    };
    // SAFETY: The size is in bytes and the buffer holds two pid_t values.
    let count = unsafe { libc::proc_listpgrppids(pgid, members.as_mut_ptr().cast(), size) };
    count == 1 && members.first() == Some(&pgid)
}

#[cfg(unix)]
fn signal_group(pgid: i32) -> std::io::Result<()> {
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
    let mut fields = std::str::from_utf8(stat.get(end + 1..)?)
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
    let expected_pgrp = u32::try_from(pgid).map_err(std::io::Error::other)?;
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
        if stat.pgrp == expected_pgrp {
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
    output_readers: Option<Arc<OutputReaders>>,
    #[cfg(unix)]
    group: Option<i32>,
}

impl GroupChild {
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
            output_readers: None,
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
            let Err(mut error) = kill_group_and_wait(&mut self.child, &mut self.group) else {
                return Ok(());
            };
            match self.child.kill() {
                Ok(()) => {
                    // Drop must never signal a group whose ID could be reused.
                    self.group = None;
                    if let Err(reap) = self.child.wait() {
                        error.push_str(&format!("; could not reap the browser process: {reap}"));
                    }
                }
                Err(kill) => {
                    error.push_str(&format!("; could not kill the browser process: {kill}"));
                }
            }
            Err(error)
        }
        #[cfg(not(unix))]
        self.kill_tree()
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        if let Err(error) = self.finish_tree() {
            let _ = writeln!(
                std::io::stderr(),
                "Failed to stop browser process tree: {error}"
            );
        }
        drop(self.output_readers.take());
    }
}

/// The last bytes a child wrote to each pipe, bounded so a chatty browser cannot
/// grow the daemon's memory.
pub(crate) struct ChildOutput {
    stdout: Bytes,
    stderr: Bytes,
    readers: Arc<OutputReaders>,
}

impl ChildOutput {
    /// Starts reading both pipes of `child`, so a full pipe cannot block it.
    pub(crate) fn capture(child: &mut GroupChild) -> Self {
        let stdout = Bytes::default();
        let stderr = Bytes::default();
        let pipes = [
            (child.child.stdout.take().map(PipeHandle::from), &stdout),
            (child.stderr.take().map(PipeHandle::from), &stderr),
        ];
        let readers = match OutputReaders::start(pipes) {
            Ok(readers) => Arc::new(readers),
            Err(error) => {
                let message = format!("Failed to capture browser output: {error}");
                let _ = writeln!(io::stderr(), "{message}");
                // The daemon can redirect stderr. Keep this failure in the
                // startup diagnostic even when neither reader could start.
                stderr.push(message.as_bytes());
                Arc::new(OutputReaders::default())
            }
        };
        // Keep draining after startup even when the caller no longer needs
        // diagnostics. A full pipe can stall a running browser.
        if !readers.join_finished() {
            child.output_readers = Some(readers.clone());
        }
        Self {
            stdout,
            stderr,
            readers,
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
        while !self.readers.join_finished() && Instant::now() < deadline {
            tokio::time::sleep(EOF_POLL).await;
        }
    }
}

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Bytes {
    fn push(&self, chunk: &[u8]) {
        let mut guard = self.0.lock().expect("browser output buffer poisoned");
        guard.extend_from_slice(chunk);
        let excess = guard.len().saturating_sub(OUTPUT_BYTES);
        if excess > 0 {
            guard.drain(..excess);
        }
    }

    fn text(&self) -> String {
        let guard = self.0.lock().expect("browser output buffer poisoned");
        String::from_utf8_lossy(&guard).into_owned()
    }
}

#[derive(Debug, Default)]
struct OutputReaders {
    handles: Mutex<Vec<JoinHandle<()>>>,
    #[cfg(unix)]
    cancel: Option<io::PipeWriter>,
}

impl OutputReaders {
    fn start(pipes: [(Option<PipeHandle>, &Bytes); 2]) -> io::Result<Self> {
        if pipes.iter().all(|(pipe, _)| pipe.is_none()) {
            return Ok(Self::default());
        }
        #[cfg(unix)]
        let (wake, cancel) = io::pipe()?;
        #[cfg(unix)]
        let wake = Arc::new(wake);
        let mut readers = Self {
            handles: Mutex::default(),
            #[cfg(unix)]
            cancel: Some(cancel),
        };
        let handles = readers.handles.get_mut().expect("new reader list poisoned");
        for (pipe, tail) in pipes {
            if let Some(pipe) = pipe {
                handles.push(spawn_reader(
                    PipeReader::from(pipe),
                    tail.clone(),
                    #[cfg(unix)]
                    wake.clone(),
                )?);
            }
        }
        Ok(readers)
    }

    fn join_finished(&self) -> bool {
        let mut handles = self.handles.lock().expect("browser reader list poisoned");
        for handle in handles.extract_if(.., |handle| handle.is_finished()) {
            join_reader(handle);
        }
        handles.is_empty()
    }
}

impl Drop for OutputReaders {
    fn drop(&mut self) {
        // Closing the cancellation pipe wakes both readers even when an
        // escaped helper still holds the browser's output pipes open.
        #[cfg(unix)]
        drop(self.cancel.take());
        // Even during unwinding, every handle left in the vector still
        // belongs to us. Drain those handles without resuming normal use.
        let handles = self.handles.get_mut().unwrap_or_else(|poisoned| {
            let _ = writeln!(io::stderr(), "Browser reader list poisoned during shutdown");
            poisoned.into_inner()
        });
        for handle in handles.drain(..) {
            #[cfg(not(unix))]
            if !handle.is_finished() {
                continue;
            }
            join_reader(handle);
        }
    }
}

fn join_reader(handle: JoinHandle<()>) {
    if handle.join().is_err() {
        let _ = writeln!(io::stderr(), "Browser output reader panicked");
    }
}

fn spawn_reader(
    pipe: PipeReader,
    tail: Bytes,
    #[cfg(unix)] wake: Arc<PipeReader>,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().spawn(move || {
        read_bounded(
            pipe,
            &tail,
            #[cfg(unix)]
            &wake,
        );
    })
}

#[cfg(unix)]
fn pipe_ready(pipe: &PipeReader, wake: &PipeReader) -> bool {
    let mut fds = [
        libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: Both descriptors remain open and fds has two writable entries.
        let polled = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if polled > 0 {
            let [_, cancel] = fds;
            return cancel.revents == 0;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

fn read_bounded(mut pipe: PipeReader, tail: &Bytes, #[cfg(unix)] wake: &PipeReader) {
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        // The browser only owns the write end, so nothing can consume data
        // between poll reporting readability and this reader's read.
        #[cfg(unix)]
        if !pipe_ready(&pipe, wake) {
            break;
        }
        match pipe.read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let Some(bytes) = chunk.get(..read) else {
                    break;
                };
                tail.push(bytes);
            }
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
        match tokio::task::spawn_blocking(move || linux_port_ownership(child_pid, port)).await {
            Ok(ownership) => ownership,
            Err(error) => {
                let _ = writeln!(io::stderr(), "Browser port ownership check failed: {error}");
                PortOwnership::Unknown
            }
        }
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
        .kill_on_drop(true)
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
mod tests;
