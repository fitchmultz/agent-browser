#![cfg(unix)]

use super::{isolated_cli, request_shutdown, OwnedChild};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

const SESSION: &str = "sf";
const TIMEOUT: Duration = Duration::from_secs(15);

struct Daemon {
    child: OwnedChild,
    dir: TempDir,
}

impl Daemon {
    fn start() -> Self {
        // Keep the path short: Unix socket paths are limited to ~104 bytes.
        let dir = Builder::new().prefix("ab-sf").tempdir_in("/tmp").unwrap();
        let mut child = OwnedChild::spawn(
            isolated_cli(dir.path(), dir.path())
                .env("AGENT_BROWSER_DAEMON", "1")
                .env("AGENT_BROWSER_SESSION", SESSION)
                .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0"),
        );
        child.wait_for_socket(&dir.path().join(format!("{SESSION}.sock")), TIMEOUT);
        Self { child, dir }
    }

    fn path(&self, ext: &str) -> PathBuf {
        self.dir.path().join(format!("{SESSION}.{ext}"))
    }

    fn close(&self) -> serde_json::Value {
        let output = isolated_cli(self.dir.path(), self.dir.path())
            .args(["--session", SESSION, "--json", "close"])
            .output()
            .unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn request_shutdown(&self) {
        let reply = request_shutdown(&self.path("sock")).unwrap();
        assert_eq!(reply["data"]["closed"], true, "{reply}");
    }

    fn wait_for_exit(&mut self) {
        let start = Instant::now();
        while self.child.0.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < TIMEOUT, "daemon did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn close_removes_runtime_files_after_a_daemon_is_killed() {
    let mut d = Daemon::start();
    d.child.crash();
    for ext in ["config", "engine", "stream"] {
        fs::write(d.path(ext), "stale").unwrap();
    }

    let reply = d.close();
    assert_eq!(reply["data"]["closed"], false, "{reply}");
    for ext in ["sock", "pid", "version", "config", "engine", "stream"] {
        assert!(!d.path(ext).exists(), "{ext} should be removed");
    }
    assert!(d.path("lock").exists());
}

#[test]
fn close_without_daemon_cleans_up_a_pid_reused_by_an_unrelated_process() {
    let mut d = Daemon::start();
    d.child.crash();
    d.child = OwnedChild::spawn(Command::new("sleep").arg("30"));
    fs::write(d.path("pid"), d.child.0.id().to_string()).unwrap();
    for ext in ["attach", "target"] {
        fs::write(d.path(ext), "stale").unwrap();
    }
    let reply = d.close();
    assert_eq!(reply["data"]["closed"], false, "{reply}");
    assert!(d.child.0.try_wait().unwrap().is_none());
    for ext in ["pid", "sock", "attach", "target"] {
        assert!(!d.path(ext).exists(), "{ext} should be removed");
    }
    assert!(d.path("lock").exists());
}

#[test]
fn close_preserves_files_when_a_live_daemon_is_unreachable() {
    let d = Daemon::start();
    fs::remove_file(d.path("sock")).unwrap();
    fs::write(d.path("target"), "binding").unwrap();

    let reply = d.close();
    assert_eq!(reply["success"], false, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("socket is unreachable"),
        "{reply}"
    );
    assert_eq!(read(&d.path("pid")), d.child.0.id().to_string());
    assert_eq!(read(&d.path("target")), "binding");
}

#[test]
fn test_daemon_shutdown_removes_daemon_files_and_keeps_persistent_ones() {
    let mut d = Daemon::start();
    for ext in ["config", "engine", "provider", "extensions"] {
        fs::write(d.path(ext), format!("dummy-{ext}")).unwrap();
    }
    fs::write(d.path("target"), "target-content").unwrap();
    fs::write(d.path("log"), "log-content").unwrap();

    d.request_shutdown();
    d.wait_for_exit();

    for ext in [
        "sock",
        "pid",
        "version",
        "config",
        "stream",
        "engine",
        "provider",
        "extensions",
    ] {
        assert!(!d.path(ext).exists(), "{ext} should be removed");
    }
    assert_eq!(read(&d.path("target")), "target-content");
    assert_eq!(read(&d.path("log")), "log-content");
}

#[test]
fn test_daemon_shutdown_keeps_files_of_replacement_daemon() {
    let mut d = Daemon::start();
    fs::write(d.path("pid"), "999999").unwrap();
    fs::write(d.path("config"), "replacement-config").unwrap();
    fs::write(d.path("engine"), "replacement-engine").unwrap();
    fs::write(d.path("version"), "replacement-version").unwrap();

    d.request_shutdown();
    d.wait_for_exit();

    assert_eq!(read(&d.path("pid")), "999999");
    assert_eq!(read(&d.path("config")), "replacement-config");
    assert_eq!(read(&d.path("engine")), "replacement-engine");
    assert_eq!(read(&d.path("version")), "replacement-version");
    assert!(
        d.path("sock").exists(),
        "replacement socket path should remain"
    );
}

#[test]
fn test_daemon_refuses_connections_once_close_replied() {
    let mut d = Daemon::start();
    // Guard against a false pass: the socket must accept connections before close.
    UnixStream::connect(d.path("sock")).expect("socket should accept before close");

    d.request_shutdown();
    // No sleep: the listener must already be gone once the close reply was read.
    let result = UnixStream::connect(d.path("sock"));
    assert!(
        result.is_err(),
        "socket still accepted a connection after the close reply"
    );
    d.wait_for_exit();
}
