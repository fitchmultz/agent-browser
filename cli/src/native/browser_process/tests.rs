use super::*;
use std::process::Stdio;

#[cfg(unix)]
impl GroupChild {
    pub(crate) fn exited_with_helper(helper: &mut Command) -> (Self, Child) {
        use std::os::unix::process::CommandExt;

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

    pub(crate) fn exited_with_zombie() -> (Self, Child) {
        let (leader, helper) = Self::exited_with_helper(&mut Command::new("true"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !leader_exited(helper.id()).unwrap() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        (leader, helper)
    }
}

#[test]
fn linux_stat_reads_state_and_group_after_the_last_parenthesis() {
    for (state, threads, dead) in [
        ("Z", 1, true),
        ("X", 1, true),
        ("Z", 2, false),
        ("S", 1, false),
    ] {
        let mut stat = b"99 (a ) S 1 2 (b\xff)) ".to_vec();
        stat.extend(format!("{state} 3 4 5 0 0 0 0 0 0 0 0 0 0 0 20 0 {threads} 0").bytes());
        assert_eq!(
            linux_process_stat(&stat),
            Some(LinuxProcessStat {
                ppid: 3,
                pgrp: 4,
                dead
            }),
            "state={state}, threads={threads}"
        );
    }
    assert_eq!(linux_process_stat(b"99 (short) Z 3 4"), None);
    assert_eq!(linux_process_stat(b"99 (short) S 3"), None);
}

#[cfg(unix)]
#[test]
fn linux_group_scan_skips_private_and_vanished_pids_only() {
    let error = std::io::Error::from_raw_os_error;
    for (code, uid_lookup, skip) in [
        (libc::EACCES, Ok(false), false),
        (libc::EPERM, Ok(true), true),
        (libc::EACCES, Err(error(libc::ENOENT)), true),
        (libc::EPERM, Err(error(libc::EACCES)), true),
        (libc::ESRCH, Ok(false), true),
    ] {
        assert_eq!(
            linux_can_skip_pid(error(code), || uid_lookup).unwrap(),
            skip
        );
    }
    let error = linux_can_skip_pid(error(libc::EIO), || Ok(true)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
}

#[cfg(unix)]
#[test]
fn polling_an_exited_leader_stops_helpers_before_retiring_the_group() {
    use std::os::unix::process::ExitStatusExt;

    let (mut leader, mut helper) = GroupChild::exited_with_helper(Command::new("sleep").arg("30"));
    let pgid = process_group_id(leader.id()).unwrap();
    #[cfg(target_os = "macos")]
    assert!(
        !only_zombie_leader(pgid),
        "a helper still belongs to the group"
    );
    #[cfg(any(target_os = "linux", target_os = "android"))]
    assert!(!group_exited(pgid).unwrap(), "the helper is still alive");
    assert!(helper.try_wait().unwrap().is_none());
    let pid = leader.id();
    let result = poll_group(&mut leader.child, &mut leader.group, |group| {
        assert!(
            leader_exited(pid).unwrap(),
            "group signal needs an unreaped leader"
        );
        signal_group(group)
    });
    if matches!(result, Ok(Some(_))) {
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
    let (mut leader, mut helper) = GroupChild::exited_with_zombie();
    #[cfg(target_os = "macos")]
    let pgid = process_group_id(leader.id()).unwrap();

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
    tokio::time::timeout(Duration::from_secs(5), async {
        while child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("child did not exit");
}

#[test]
fn bind_conflicts_require_an_address_in_use_diagnostic() {
    for (text, conflict) in [
        ("Unable to start the server: Address already in use", true),
        ("EADDRINUSE", true),
        ("Only one usage of each socket address (protocol/network address/port) is normally permitted", true),
        ("failed to bind: Permission denied", false),
        ("No such file or directory", false),
    ] {
        assert_eq!(is_bind_conflict(text), conflict, "{text}");
    }
}

#[tokio::test]
async fn port_conflict_retries_with_a_fresh_port() {
    let mut competing_listener = None;
    let (listener, port) = launch_with_fresh_port(None, |port| {
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        if competing_listener.is_none() {
            competing_listener = Some(listener);
            std::future::ready(Err(LaunchFailure::BindConflict(
                "address already in use".to_string(),
            )))
        } else {
            std::future::ready(Ok(listener))
        }
    })
    .await
    .unwrap();

    assert_eq!(listener.local_addr().unwrap().port(), port);
    assert_ne!(
        competing_listener.unwrap().local_addr().unwrap().port(),
        port
    );
}

#[tokio::test]
async fn requested_ports_and_fatal_failures_are_not_retried() {
    for (requested, message, failure) in [
        (
            Some(9222),
            "address already in use",
            LaunchFailure::BindConflict as fn(String) -> LaunchFailure,
        ),
        (None, "no display", LaunchFailure::Fatal),
    ] {
        let mut ports = Vec::new();
        let error = launch_with_fresh_port::<(), _, _>(requested, |port| {
            ports.push(port);
            std::future::ready(Err(failure(message.to_owned())))
        })
        .await
        .unwrap_err();
        assert_eq!(ports.len(), 1, "{message}");
        if let Some(requested) = requested {
            assert_eq!(ports[0], requested);
        }
        assert_eq!(error, message);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_standalone_close_reaps_before_returning() {
    let child = GroupChild::spawn(Command::new("sleep").arg("30")).unwrap();
    let id = child.id();
    drop(ProcessGuard::new(child, None));
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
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
async fn startup_exit_classifies_captured_child_output() {
    for (script, conflict, expected) in [
        ("exit 1", false, "browser exited before it was ready"),
        (
            "echo 'Address already in use' >&2; exit 1",
            true,
            "browser exited before it was ready\nAddress already in use",
        ),
    ] {
        let child = GroupChild::spawn(
            Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(Stdio::null())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let pending = TeardownQueue::default();
        let mut startup = StartingChild::new(child, &pending);
        wait_for_exit(startup.child()).await;
        let failure = startup
            .failed("browser exited before it was ready".into(), false)
            .await;

        assert_eq!(failure.is_bind_conflict(), conflict, "{script}");
        assert_eq!(failure.into_message(), expected);
    }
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
    let tail = text.trim_end();
    assert_eq!(tail.len(), OUTPUT_BYTES);
    assert!(tail.ends_with("tail-marker"));
}

#[cfg(unix)]
#[test]
fn output_reader_teardown_joins_even_if_the_writer_stays_open() {
    let (pipe, writer) = io::pipe().unwrap();
    let tail = Bytes::default();
    let readers = OutputReaders::start([(Some(pipe.into()), &tail), (None, &tail)]).unwrap();
    assert!(!readers.join_finished());

    let (done, finished) = std::sync::mpsc::channel();
    let teardown = std::thread::spawn(move || {
        drop(readers);
        done.send(()).unwrap();
    });
    let joined_before_eof = finished.recv_timeout(Duration::from_secs(2));
    drop(writer);
    teardown.join().unwrap();
    assert!(joined_before_eof.is_ok());
}
