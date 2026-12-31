#![cfg(unix)]

use super::{isolated_cli, shutdown_daemons, OwnedChild};
use serde_json::Value;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

const TIMEOUT: Duration = Duration::from_secs(15);

struct Harness {
    tmp: TempDir,
}

impl Harness {
    fn new() -> Self {
        // Keep the path short: Unix socket paths are limited to ~104 bytes.
        let tmp = Builder::new().prefix("ab-acq").tempdir_in("/tmp").unwrap();
        fs::create_dir_all(tmp.path().join("s")).unwrap();
        Self { tmp }
    }

    fn sockets(&self) -> PathBuf {
        self.tmp.path().join("s")
    }

    fn file(&self, session: &str, ext: &str) -> PathBuf {
        self.sockets().join(format!("{session}.{ext}"))
    }

    fn command(&self, session: &str) -> Command {
        let mut cmd = isolated_cli(self.tmp.path(), &self.sockets());
        cmd.env("AGENT_BROWSER_SESSION", session)
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0");
        cmd
    }

    fn spawn_daemon(&self, session: &str) -> OwnedChild {
        OwnedChild::spawn(self.command(session).env("AGENT_BROWSER_DAEMON", "1"))
    }

    fn close_session(&self, session: &str) {
        let out = self
            .command(session)
            .args(["--json", "close"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let payload = parse_json(&out);
        assert!(
            out.status.success(),
            "close failed for {session}: {payload}"
        );
        assert_eq!(payload["success"], true, "{session}: {payload}");
        assert_eq!(payload["data"]["closed"], true, "{session}: {payload}");
        let pid = self.file(session, "pid");
        let sock = self.file(session, "sock");
        wait_for(|| !pid.exists() && UnixStream::connect(&sock).is_err());
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        shutdown_daemons(&self.sockets());
    }
}

fn wait_for(cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < TIMEOUT, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(20));
    }
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout was not JSON: {error}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// A daemon that loses the bind to a live one exits and leaves that daemon's
/// pid and socket in place.
#[test]
fn second_daemon_for_a_session_leaves_the_first_one_alone() {
    let harness = Harness::new();
    let sock = harness.file("acq", "sock");
    let pid_file = harness.file("acq", "pid");

    let mut first = harness.spawn_daemon("acq");
    first.wait_for_socket(&sock, TIMEOUT);
    let first_pid = first.0.id().to_string();
    assert_eq!(fs::read_to_string(&pid_file).unwrap().trim(), first_pid);

    let mut second = harness.spawn_daemon("acq");
    let start = Instant::now();
    let status = loop {
        if let Some(status) = second.0.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() > TIMEOUT {
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };

    assert!(
        status.is_some_and(|s| !s.success()),
        "second daemon must exit instead of taking over the session"
    );
    assert_eq!(
        fs::read_to_string(&pid_file).unwrap().trim(),
        first_pid,
        "second daemon overwrote the pid file"
    );
    assert!(
        UnixStream::connect(&sock).is_ok(),
        "first daemon lost its socket"
    );
    assert!(
        first.0.try_wait().unwrap().is_none(),
        "first daemon must keep running"
    );
}

/// Two commands that start the same session at once both end up on one daemon,
/// both uncapped and under a ceiling of one where same-session racers piggyback.
#[test]
fn concurrent_first_commands_share_one_daemon() {
    let harness = Harness::new();

    for (prefix, max_sessions) in [("race", None), ("cap", Some("1"))] {
        for round in 0..16 {
            let session = format!("{prefix}{round}");
            let run = || {
                let mut cmd = harness.command(&session);
                if let Some(cap) = max_sessions {
                    cmd.env("AGENT_BROWSER_MAX_SESSIONS", cap);
                }
                cmd.args(["--json", "stream", "status"])
                    .stdin(Stdio::null())
                    .output()
            };
            let outputs = thread::scope(|scope| {
                let first = scope.spawn(run);
                let second = run();
                [first.join().unwrap(), second]
            });

            let ports = outputs.map(|out| {
                let out = out.unwrap();
                let payload = parse_json(&out);
                assert!(out.status.success(), "{session}: command failed: {payload}");
                assert_eq!(payload["success"], true, "{session}: {payload}");
                assert_eq!(payload["data"]["enabled"], true, "{session}: {payload}");
                payload["data"]["port"]
                    .as_u64()
                    .filter(|&port| port > 0)
                    .unwrap_or_else(|| panic!("{session}: missing stream port: {payload}"))
            });

            assert_eq!(
                ports[0], ports[1],
                "{session}: concurrent first commands hit different daemons"
            );
            let stream_port: u64 = fs::read_to_string(harness.file(&session, "stream"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(
                ports[0], stream_port,
                "{session}: response port did not match daemon stream file"
            );
            let pid: u32 = fs::read_to_string(harness.file(&session, "pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(pid > 0, "{session}: invalid daemon pid");
            assert!(
                UnixStream::connect(harness.file(&session, "sock")).is_ok(),
                "{session}: daemon socket is not listening"
            );
            let pid_files = fs::read_dir(harness.sockets())
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".pid"))
                .count();
            assert_eq!(pid_files, 1, "{session}: expected one daemon pid file");

            harness.close_session(&session);
        }
    }
}
