//! Security settings outlive the daemon and go away with `close`.
//!
//! `read` starts a daemon without a browser, so these run without Chrome. The
//! daemon is started with the settings in its environment, as the CLI does for
//! `--allowed-domains`, and stores them at boot.
#![cfg(unix)]

use super::{isolated_cli, request_shutdown, shutdown_daemons, OwnedChild};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SESSION: &str = "sec";

struct Session {
    tmp: TempDir,
}

impl Session {
    fn new() -> Self {
        Self {
            tmp: tempfile::tempdir_in("/tmp").unwrap(),
        }
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("sockets")
    }

    fn settings(&self) -> PathBuf {
        self.dir().join(format!("{SESSION}.settings"))
    }

    fn write(&self, contents: &str) {
        fs::write(self.settings(), contents).unwrap();
        fs::set_permissions(self.settings(), fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn command(&self) -> Command {
        let mut cmd = isolated_cli(self.tmp.path(), &self.dir());
        cmd.args(["--session", SESSION]);
        cmd
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command().arg("--json").args(args).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
            panic!(
                "args={args:?} stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    /// Any command that reaches the daemon without a browser.
    fn touch(&self, flags: &[&str]) -> Output {
        self.touch_in(self.tmp.path(), flags)
    }

    /// Like `touch`, from another working directory.
    fn touch_in(&self, cwd: &std::path::Path, flags: &[&str]) -> Output {
        self.command()
            .current_dir(cwd)
            .arg("--json")
            .args(flags)
            .args(["read", "http://127.0.0.1:1/", "--timeout", "1000"])
            .output()
            .unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.dir().join(format!("{SESSION}.sock"))
    }

    /// Start crash fixtures as owned children, never signal a daemon by its
    /// on-disk PID record.
    fn spawn_daemon(&self, settings: &[(&str, &str)]) -> OwnedChild {
        let mut daemon = OwnedChild::spawn(
            self.command()
                .env("AGENT_BROWSER_DAEMON", "1")
                .env("AGENT_BROWSER_SESSION", SESSION)
                .envs(settings.iter().copied()),
        );
        daemon.wait_for_socket(&self.socket(), Duration::from_secs(15));
        daemon
    }

    fn pid(&self) -> u32 {
        fs::read_to_string(self.dir().join(format!("{SESSION}.pid")))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Fails unless the daemon is gone within the 5s the CLI allows a
    /// graceful daemon shutdown.
    fn wait_for_daemon_exit(&self) {
        let pid = self.dir().join(format!("{SESSION}.pid"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid.exists(), "the daemon is still running");
    }
}

const BLOCKED: &str = "not in the allowed domains list";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

impl Drop for Session {
    fn drop(&mut self) {
        shutdown_daemons(&self.dir());
    }
}

#[test]
fn stored_settings_survive_a_killed_daemon_until_close() {
    let session = Session::new();
    let mut daemon = session.spawn_daemon(&[("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com")]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    assert!(stored.contains("example.com"), "{stored}");
    assert_eq!(
        fs::metadata(session.settings())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let pid = session.pid();
    daemon.crash();
    let after_kill = session.touch(&[]);
    assert_ne!(session.pid(), pid, "the daemon was replaced");
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    assert!(text(&after_kill).contains(BLOCKED), "{}", text(&after_kill));

    assert_eq!(session.run(&["close"])["success"], true);
    assert!(!session.settings().exists());
    let after_close = session.touch(&[]);
    assert!(
        !text(&after_close).contains(BLOCKED),
        "{}",
        text(&after_close)
    );
}

#[test]
fn a_file_the_daemon_refuses_is_named_and_cleared_by_close() {
    let session = Session::new();
    fs::create_dir_all(session.dir()).unwrap();
    session.write("{not json");

    let out = session.touch(&[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("sec.settings"), "{text}");
    assert!(text.contains("agent-browser --session sec close"), "{text}");
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), "{not json");

    assert_eq!(session.run(&["close"])["success"], true);
    assert!(!session.settings().exists());
    let after = session.touch(&[]);
    assert!(!String::from_utf8_lossy(&after.stderr).contains("sec.settings"));
}

#[test]
fn a_file_readable_by_others_stops_the_daemon() {
    let session = Session::new();
    fs::create_dir_all(session.dir()).unwrap();
    session.write("{}");
    fs::set_permissions(session.settings(), fs::Permissions::from_mode(0o644)).unwrap();

    let out = session.touch(&[]);
    let text = text(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("0644"), "{text}");
}

#[test]
fn close_all_clears_the_stored_settings() {
    let session = Session::new();
    session.touch(&["--allowed-domains", "example.com"]);
    assert!(session.settings().exists());

    let out = session.output(&["close", "--all"]);

    assert!(out.status.success(), "{out:?}");
    assert!(!session.settings().exists());
}

#[test]
fn batch_close_clears_the_stored_settings() {
    let session = Session::new();
    session.touch(&["--allowed-domains", "example.com"]);
    assert!(session.settings().exists());

    session.run(&["batch", "close"]);

    assert!(!session.settings().exists());
}

#[test]
fn close_clears_a_file_when_no_daemon_is_running() {
    let session = Session::new();
    fs::create_dir_all(session.dir()).unwrap();
    session.write("{}");

    session.run(&["close"]);

    assert!(!session.settings().exists());
}

#[test]
fn close_on_an_idle_session_starts_no_daemon() {
    let session = Session::new();

    let out = session.output(&["close"]);

    assert!(out.status.success(), "{out:?}");
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(
        response["data"]["closed"], false,
        "an idle session reports that nothing was running: {response}"
    );
}

#[test]
fn a_close_with_an_action_policy_does_not_take_the_no_daemon_shortcut() {
    let session = Session::new();
    let policy = session.tmp.path().join("deny-close.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    assert!(
        !session.settings().exists(),
        "nothing stored would enforce the policy"
    );

    let out = session.output(&["--action-policy", policy.to_str().unwrap(), "close"]);

    let out_text = text(&out);
    assert!(!out.status.success(), "{out_text}");
    assert!(out_text.contains("denied by policy"), "{out_text}");
    assert!(
        !out_text.contains("\"closed\":false"),
        "the close was answered without a daemon: {out_text}"
    );
}

#[test]
fn a_close_with_confirmation_rules_does_not_take_the_no_daemon_shortcut() {
    let session = Session::new();
    assert!(!session.settings().exists());

    let out = session.output(&["--confirm-actions", "close", "close"]);

    let response: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(
        response["data"]["confirmation_required"], true,
        "a daemon must park the close for confirmation: {response}"
    );
    let id = response["data"]["confirmation_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!id.is_empty(), "{response}");
    assert!(
        response["data"].get("closed").is_none(),
        "the close was answered without a daemon: {response}"
    );

    // The parked close is the daemon's, so confirming it ends the session.
    let confirmed = session.run(&["confirm", &id]);
    assert_eq!(confirmed["success"], true, "{confirmed}");
}

#[test]
fn a_cli_driven_restart_keeps_the_settings_and_the_filter() {
    let session = Session::new();
    session.touch(&["--allowed-domains", "example.com"]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    let pid = session.pid();

    // A changed daemon option makes the CLI stop the daemon and start another.
    let out = session.touch(&["--debug"]);

    assert_ne!(session.pid(), pid, "the daemon was restarted");
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    assert!(text(&out).contains(BLOCKED), "{}", text(&out));
}

#[test]
fn a_version_restart_keeps_the_settings_and_the_filter() {
    let session = Session::new();
    session.touch(&["--allowed-domains", "example.com"]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    let pid = session.pid();
    fs::write(session.dir().join(format!("{SESSION}.version")), "0.0.0").unwrap();

    let out = session.touch(&[]);

    assert_ne!(session.pid(), pid, "the daemon was restarted");
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    assert!(text(&out).contains(BLOCKED), "{}", text(&out));
}

#[test]
fn a_direct_or_batch_close_that_policy_denies_keeps_the_settings() {
    let session = Session::new();
    let policy = session.tmp.path().join("policy.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    session.touch(&[
        "--allowed-domains",
        "example.com",
        "--action-policy",
        policy.to_str().unwrap(),
    ]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    for args in [&["close"][..], &["batch", "close"][..]] {
        let out = session.output(args);
        let error = text(&out);
        assert!(!out.status.success(), "{args:?}: {error}");
        assert!(error.contains("denied by policy"), "{args:?}: {error}");
        assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    }
}

#[test]
fn a_close_parked_for_confirmation_keeps_the_settings() {
    let session = Session::new();
    session.touch(&[
        "--allowed-domains",
        "example.com",
        "--confirm-actions",
        "close",
    ]);
    assert!(session.settings().exists());

    let response = session.run(&["close"]);
    assert_eq!(
        response["data"]["confirmation_required"], true,
        "{response}"
    );
    assert!(session.settings().exists(), "a parked close clears nothing");
}

#[test]
fn a_batch_stopped_before_its_close_keeps_the_settings() {
    let session = Session::new();
    session.touch(&["--allowed-domains", "example.com"]);

    let out = session.output(&[
        "batch",
        "--bail",
        "read http://127.0.0.1:1/ --timeout 1000",
        "close",
    ]);

    assert!(!out.status.success(), "{}", text(&out));
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert!(
        rows[0]["error"].as_str().unwrap().contains(BLOCKED),
        "{rows}"
    );
    assert!(session.settings().exists(), "the close never ran");
}

#[test]
fn a_relative_policy_path_is_stored_absolute_and_keeps_its_directory() {
    let session = Session::new();
    let (a, b) = (session.tmp.path().join("a"), session.tmp.path().join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    fs::write(a.join("policy.json"), r#"{"default":"deny"}"#).unwrap();
    fs::write(b.join("policy.json"), "{}").unwrap();

    let before = session.touch_in(&a, &["--action-policy", "policy.json"]);
    assert!(
        text(&before).contains("denied by policy"),
        "{}",
        text(&before)
    );
    let expected = a.canonicalize().unwrap().join("policy.json");
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(session.settings()).unwrap()).unwrap();
    assert_eq!(stored["actionPolicy"], expected.to_str().unwrap());

    // The CLI sets the relative path. Restart its detached daemon as an owned
    // child so the next CLI starts from b after an actual crash.
    let reply = request_shutdown(&session.socket()).unwrap();
    assert_eq!(reply["data"]["closed"], true, "{reply}");
    session.spawn_daemon(&[]).crash();
    let after = session.touch_in(&b, &[]);
    assert!(
        text(&after).contains("denied by policy"),
        "{}",
        text(&after)
    );
}

#[test]
fn close_all_reports_and_clears_valid_and_corrupt_settings_of_dead_sessions() {
    let session = Session::new();
    session
        .spawn_daemon(&[("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com")])
        .crash();
    assert!(session.settings().exists());
    let refused = session.dir().join("refused.settings");
    fs::write(&refused, "{not json").unwrap();
    fs::set_permissions(&refused, fs::Permissions::from_mode(0o600)).unwrap();

    let out = session.output(&["close", "--all"]);

    assert!(out.status.success(), "{}", text(&out));
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(response["data"]["closed"], 2, "{response}");
    let sessions = response["data"]["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|name| name == SESSION), "{response}");
    assert!(sessions.iter().any(|name| name == "refused"), "{response}");
    assert!(!session.settings().exists());
    assert!(!refused.exists());
    session.wait_for_daemon_exit();
}

#[test]
fn close_all_does_not_clear_or_report_a_close_that_was_parked_or_denied() {
    let session = Session::new();
    let deny = session.tmp.path().join("deny.json");
    fs::write(&deny, r#"{"deny":["close"]}"#).unwrap();
    let parked_file = session.dir().join("parked.settings");
    let denied_file = session.dir().join("denied.settings");
    let run = |name: &str, extra: &[&str]| {
        let mut args = vec!["--session", name, "--allowed-domains", "example.com"];
        args.extend_from_slice(extra);
        args.extend(["read", "http://127.0.0.1:1/", "--timeout", "1000"]);
        session.command().args(&args).output().unwrap();
    };
    run("parked", &["--confirm-actions", "close"]);
    run("denied", &["--action-policy", deny.to_str().unwrap()]);
    assert!(parked_file.exists() && denied_file.exists());

    let human = session.command().args(["close", "--all"]).output().unwrap();
    let json = session.run(&["close", "--all"]);

    let human_text = text(&human);
    assert!(!human.status.success(), "{human_text}");
    assert!(
        human_text.contains("waiting for confirmation"),
        "{human_text}"
    );
    assert!(human_text.contains("denied by policy"), "{human_text}");
    assert!(!human_text.contains("Closed session"), "{human_text}");
    assert_eq!(json["data"]["closed"], 0, "{json}");
    assert_eq!(json["success"], false, "{json}");
    assert!(parked_file.exists(), "a parked close clears nothing");
    assert!(denied_file.exists(), "a denied close clears nothing");
}

#[test]
fn close_with_a_dead_daemon_is_still_governed_by_the_stored_policy() {
    let session = Session::new();
    let policy = session.tmp.path().join("policy.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    let mut daemon = session.spawn_daemon(&[
        ("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com"),
        ("AGENT_BROWSER_ACTION_POLICY", policy.to_str().unwrap()),
    ]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    daemon.crash();

    let out = session.output(&["close"]);

    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("denied by policy"), "{}", text(&out));
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    let after = session.touch(&[]);
    assert!(text(&after).contains(BLOCKED), "{}", text(&after));
}

#[test]
fn close_clears_a_corrupt_file_when_the_daemon_is_dead() {
    let session = Session::new();
    session
        .spawn_daemon(&[("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com")])
        .crash();
    session.write("{not json");

    let out = session.output(&["close"]);

    assert!(out.status.success(), "{}", text(&out));
    assert!(!session.settings().exists());
}

#[test]
fn close_all_on_a_dead_session_is_governed_by_its_stored_policy() {
    let session = Session::new();
    let policy = session.tmp.path().join("policy.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    let mut daemon = session.spawn_daemon(&[
        ("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com"),
        ("AGENT_BROWSER_ACTION_POLICY", policy.to_str().unwrap()),
    ]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    daemon.crash();

    let out = session.output(&["close", "--all"]);

    assert!(!out.status.success(), "{}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["data"]["closed"], 0, "{json}");
    assert_eq!(json["data"]["failed"][0]["session"], "sec", "{json}");
    assert!(
        json["data"]["failed"][0]["error"]
            .as_str()
            .unwrap()
            .contains("denied by policy"),
        "{json}"
    );
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    // The daemon started only for the close is stopped again.
    session.wait_for_daemon_exit();
}

#[test]
fn close_all_on_a_dead_session_waiting_for_confirmation_leaves_no_daemon() {
    let session = Session::new();
    let mut daemon = session.spawn_daemon(&[("AGENT_BROWSER_CONFIRM_ACTIONS", "close")]);
    let stored = fs::read_to_string(session.settings()).unwrap();
    daemon.crash();

    let out = session.output(&["close", "--all"]);

    assert!(!out.status.success(), "{}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["data"]["failed"][0]["error"]
            .as_str()
            .unwrap()
            .contains("needs confirmation"),
        "{json}"
    );
    assert_eq!(fs::read_to_string(session.settings()).unwrap(), stored);
    session.wait_for_daemon_exit();

    // The advice works: `close` parks a confirmation, `confirm` closes.
    let parked = session.run(&["close"]);
    let id = parked["data"]["confirmation_id"].as_str().unwrap();
    let confirmed = session.run(&["confirm", id]);
    assert_eq!(
        confirmed["data"]["result"]["data"]["closed"], true,
        "{confirmed}"
    );
    assert!(!session.settings().exists());
}

#[test]
fn close_clears_an_empty_directory_in_place_of_the_settings_file() {
    let session = Session::new();
    fs::create_dir_all(session.settings()).unwrap();

    let out = session.output(&["close"]);

    assert!(out.status.success(), "{}", text(&out));
    assert!(!session.settings().exists());
}

#[test]
fn close_all_clears_the_attach_record_of_an_idle_session() {
    let session = Session::new();
    fs::create_dir_all(session.dir()).unwrap();
    let attach = session.dir().join(format!("{SESSION}.attach"));
    fs::write(&attach, r#"{"via":"cdp"}"#).unwrap();

    let out = session.output(&["close", "--all"]);

    assert!(out.status.success(), "{}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["data"]["sessions"][0], "sec", "{json}");
    assert_eq!(json["data"]["closed"], 1, "{json}");
    assert!(!attach.exists(), "the attach record outlived the session");
}
