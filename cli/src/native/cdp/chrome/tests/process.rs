use super::super::*;
use super::test_deadline;

#[test]
fn a_stopped_chrome_is_not_an_exited_leader() {
    let child = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = process_group_id(child.id()).unwrap();
    let mut process = ChromeProcess::for_test_in_group(child, Some(pgid));
    // SAFETY: `pgid` is this test child's own process group leader PID (> 0).
    let kill_rc = unsafe { libc::kill(pgid, libc::SIGSTOP) };
    assert_eq!(kill_rc, 0);
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: `process.id()` is this test's unreaped child and `info` is a
    // valid writable `siginfo_t` buffer; `WNOWAIT` leaves the status pending.
    let wait_rc = unsafe {
        libc::waitid(
            libc::P_PID,
            process.id(),
            info.as_mut_ptr(),
            libc::WSTOPPED | libc::WNOWAIT,
        )
    };
    assert_eq!(wait_rc, 0);
    assert!(!process.has_exited());
    assert_eq!(process.group, Some(pgid));
    process.kill_and_wait().unwrap();
}

pub(crate) fn exited_chrome_with_unreaped_helper() -> (ChromeProcess, Child) {
    let child = Command::new("cat")
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = process_group_id(child.id()).unwrap();
    let mut process = ChromeProcess::for_test_in_group(child, Some(pgid));
    let helper = Command::new("true").process_group(pgid).spawn().unwrap();
    drop(process.child.stdin.take());
    let deadline = test_deadline();
    while !leader_exited(process.id()).unwrap() || !leader_exited(helper.id()).unwrap() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    (process, helper)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn forced_chrome_close_returns_the_failed_group_for_retry() {
    use crate::native::browser::{kill_shared_process, BrowserProcess};

    let (chrome, mut helper) = exited_chrome_with_unreaped_helper();
    let id = chrome.id();
    let started = std::time::Instant::now();
    let (leftover, result) = kill_shared_process(BrowserProcess::Chrome(chrome), |process| {
        process.wait_or_kill(Duration::from_secs(5))
    })
    .await;
    helper.wait().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "EPERM consumed the grace period"
    );
    let error = result.expect_err("forced close must report an unconfirmed group");
    assert!(error.contains("browser process group"), "{error}");
    let mut process = leftover.expect("failed close must preserve the process handle");
    assert!(leader_exited(id).unwrap());
    process.wait_or_kill(Duration::ZERO).unwrap();
    assert!(process.has_exited());
}

#[test]
fn polling_chrome_checks_an_unreaped_helper() {
    let (mut process, mut helper) = exited_chrome_with_unreaped_helper();
    #[cfg(target_os = "macos")]
    let pgid = process_group_id(process.id()).unwrap();
    // Darwin rejects SIGKILL with EPERM while both zombies still belong
    // to the group. Linux accepts it and can confirm the helper is dead.
    for _ in 0..2 {
        assert_eq!(process.has_exited(), cfg!(target_os = "linux"));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(process.group, Some(pgid));
            assert!(leader_exited(process.id()).unwrap());
        }
    }
    helper.wait().unwrap();
    process.kill_and_wait().unwrap();
    assert!(process.has_exited());
}

#[test]
fn kill_and_wait_retires_the_group_of_an_exited_leader() {
    check_group_teardown(true);
}

#[test]
fn kill_and_wait_kills_the_whole_process_group() {
    check_group_teardown(false);
}

fn check_group_teardown(exit_leader_first: bool) {
    use std::os::unix::process::ExitStatusExt;

    // Both processes are our children. Keep the leader alive until the
    // helper has joined, then reap the helper ourselves instead of relying
    // on the container's PID 1 to reap an orphan.
    let leader = Command::new("cat")
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = process_group_id(leader.id()).unwrap();
    let mut process = ChromeProcess::for_test_in_group(leader, Some(pgid));
    let mut helper = Command::new("sleep")
        .arg("60")
        .process_group(pgid)
        .spawn()
        .unwrap();
    if exit_leader_first {
        drop(process.child.stdin.take());
        let deadline = test_deadline();
        while !leader_exited(process.id()).unwrap() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(helper.try_wait().unwrap().is_none());
    std::thread::scope(|scope| {
        let reaper = scope.spawn(|| helper.wait().unwrap());
        process.kill_and_wait().expect("the process tree must die");
        assert_eq!(reaper.join().unwrap().signal(), Some(libc::SIGKILL));
        // SAFETY: Signal zero checks only for members of the test group.
        assert_eq!(unsafe { libc::kill(-pgid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    });
    assert!(
        process.group.is_none(),
        "Drop could signal a recycled group"
    );
    assert_eq!(process.child.wait().unwrap().success(), exit_leader_first);
}

#[test]
fn lifetime_pipe_survives_exec_and_closes_with_its_owner() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "printf ready >&4 && ! read -r line <&3"]);
    let (daemon_end, reserved_pipe_fds) = install_lifetime_pipe(&mut cmd).unwrap();
    let mut child = cmd.spawn().unwrap();
    drop(reserved_pipe_fds);
    drop(cmd);
    let mut socket = UnixStream::from(daemon_end);
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut ready = [0; 5];
    socket.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"ready");
    assert!(child.try_wait().unwrap().is_none());
    let mut chrome = ChromeProcess::for_test(child);
    chrome.lifetime_pipe = Some(socket.into());
    chrome.wait_or_kill(Duration::from_secs(2)).unwrap();
    assert!(chrome.lifetime_pipe.is_none());
    assert!(chrome.child.wait().unwrap().success());
}

#[test]
fn lifetime_pipe_retries_when_a_wrapper_closes_the_descriptors() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("chrome");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
exec 3<&- 4>&-
for arg do
case "$arg" in
    --remote-debugging-pipe*)
        echo 'Remote debugging pipe file descriptors are not open.' >&2
        touch "$0.attempted"
        exit 1 ;;
esac
done
test -f "$0.attempted"
echo 'DevTools listening on ws://127.0.0.1:9222/devtools/browser/wrapper' >&2
exec sleep 60
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let options = LaunchOptions {
        args: vec!["--remote-debugging-pipe=foo".into()],
        ..Default::default()
    };
    let chrome = try_launch_chrome(&executable, &options, Duration::from_secs(3)).unwrap();
    assert!(chrome.lifetime_pipe.is_none());
    assert!(!chrome
        .launch_args()
        .iter()
        .any(|arg| arg.starts_with("--remote-debugging-pipe")));
    assert!(chrome.ws_url.ends_with("/wrapper"));
}
