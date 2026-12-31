use serde_json::json;

use crate::connection::Response;

use super::strings;

#[test]
fn daemon_exit_does_not_wait_for_a_blocking_task_that_never_finishes() {
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        rt.block_on(async {
            // Stands in for a Chrome child's `wait()` or a CDP websocket
            // send that never completes on the daemon's exit path.
            tokio::task::spawn_blocking(|| std::thread::sleep(std::time::Duration::from_secs(600)));
        });
        crate::shutdown_daemon_runtime(rt);
        let _ = finished_tx.send(());
    });

    // Without the bounded shutdown the runtime is dropped here instead,
    // which waits for the blocking task forever and never signals.
    let bound = crate::DAEMON_SHUTDOWN_TIMEOUT + std::time::Duration::from_secs(10);
    assert!(
        finished_rx.recv_timeout(bound).is_ok(),
        "the daemon exit waited for a blocking task that never finishes"
    );
}

#[test]
fn build_daemon_runtime_caps_worker_threads() {
    let rt = crate::try_build_daemon_runtime("daemon").expect("Failed to create tokio runtime");
    assert_eq!(rt.metrics().num_workers(), crate::DAEMON_WORKER_THREADS);
}

#[cfg(unix)]
#[test]
fn relative_state_paths_keep_parent_components() {
    let cwd = std::path::Path::new("/tmp/caller");
    // `..` stays in the path the daemon receives: the kernel resolves it
    // after following `link`, so dropping it here would name another file.
    assert_eq!(
        crate::joined_state_path(cwd, std::path::Path::new("link/../target.json")),
        "/tmp/caller/link/../target.json"
    );
    assert_eq!(
        crate::joined_state_path(cwd, std::path::Path::new("state.json")),
        "/tmp/caller/state.json"
    );
}

#[cfg(unix)]
#[test]
fn unanswered_close_preserves_publishing_and_replaced_sessions() {
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let env =
        crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
    env.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    env.remove("AGENT_BROWSER_NAMESPACE");
    let pid = u32::MAX;
    let record = dir.path().join("live.pid");
    let settings = dir.path().join("live.settings");
    let attach = dir.path().join("live.attach");
    std::fs::write(&record, pid.to_string()).unwrap();
    std::fs::write(&settings, "{}").unwrap();
    std::fs::write(&attach, "{}").unwrap();
    let pending = UnixListener::bind(dir.path().join("live.tmp")).unwrap();
    assert!(crate::finish_unanswered_close("live", pid).is_err());
    drop(pending);
    std::fs::write(&record, std::process::id().to_string()).unwrap();
    assert!(crate::finish_unanswered_close("live", pid).is_err());
    assert_eq!(
        std::fs::read_to_string(record).unwrap(),
        std::process::id().to_string()
    );
    assert_eq!(std::fs::read_to_string(settings).unwrap(), "{}");
    assert_eq!(std::fs::read_to_string(attach).unwrap(), "{}");
}

#[test]
fn close_all_requested_ignores_marker_after_end_of_options() {
    let cases = [
        ("close --all", true),
        ("quit --all", true),
        ("exit --all", true),
        ("close -- --all", false),
        ("quit -- --all", false),
        ("exit -- --all", false),
        ("close --all -- --all", true),
    ];

    for (command, expected) in cases {
        let cleaned = crate::flags::clean_args(
            &command
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        );
        assert_eq!(crate::close_all_requested(&cleaned), expected, "{command}");
    }
}

#[test]
fn close_daemon_should_stop_only_for_a_finished_close() {
    let response = |success: bool, data: serde_json::Value, error: Option<&str>| Response {
        success,
        data: Some(data),
        error: error.map(str::to_string),
        ..Default::default()
    };
    let parked = response(
        true,
        json!({"confirmation_required": true, "confirmation_id": "c1", "action": "close"}),
        None,
    );
    let denied = response(
        false,
        json!({"closed": false}),
        Some("Action 'close' denied by policy"),
    );
    let closed = response(true, json!({"closed": true}), None);

    assert!(
        !crate::close_daemon_should_stop(true, &parked),
        "a parked close needs its daemon to answer `confirm`"
    );
    assert!(crate::close_daemon_should_stop(true, &denied));
    assert!(!crate::close_daemon_should_stop(true, &closed));
    assert!(!crate::close_daemon_should_stop(false, &denied));
}

#[test]
fn dashboard_config_comparison_rejects_unknown_or_changed_settings() {
    let requested = crate::DashboardConfig::new(
        4848,
        crate::native::stream::normalize_dashboard_allowed_origins(Some(
            "https://second.example.com, https://dashboard.example.com",
        ))
        .unwrap(),
    )
    .unwrap();
    let equivalent = crate::DashboardConfig::new(
        4848,
        crate::native::stream::normalize_dashboard_allowed_origins(Some(
            "https://dashboard.example.com,https://second.example.com",
        ))
        .unwrap(),
    )
    .unwrap();
    let changed = crate::DashboardConfig::new(
        4849,
        crate::native::stream::normalize_dashboard_allowed_origins(Some(
            "https://dashboard.example.com",
        ))
        .unwrap(),
    )
    .unwrap();

    assert_eq!(
        crate::dashboard_config_issue(Some(&equivalent), &requested),
        None
    );
    assert!(crate::dashboard_config_issue(Some(&changed), &requested).is_some());
    assert!(crate::dashboard_config_issue(None, &requested).is_some());
}

#[test]
fn dashboard_parser_accepts_valid_and_rejects_invalid_options() {
    let valid = strings(&[
        "start",
        "--port",
        "8080",
        "--allowed-origins",
        "https://dashboard.example.com",
    ]);
    assert_eq!(
        crate::parse_dashboard_command(&valid),
        Ok(crate::DashboardCommand::Start {
            port: 8080,
            allowed_origins: Some("https://dashboard.example.com".to_string()),
        })
    );

    let invalid_cases: &[&[&str]] = &[
        &["--bogus"],
        &["start", "--allowed-origin", "https://dashboard.example.com"],
        &["start", "--port", "nope"],
        &["start", "--port", "0"],
        &["start", "--port"],
        &["start", "--allowed-origins"],
        &["stop", "--port", "4848"],
    ];
    for &raw in invalid_cases {
        let args = strings(raw);
        assert!(
            crate::parse_dashboard_command(&args).is_err(),
            "unexpectedly accepted {args:?}"
        );
    }
}

#[test]
fn resolve_session_id_scope_accepts_cwd_and_rejects_unknown() {
    let (scope, path) = crate::resolve_session_id_scope("cwd").unwrap();

    assert_eq!(scope, "cwd");
    assert!(path.is_absolute());
    assert!(crate::resolve_session_id_scope("branch").is_err());
}

#[test]
fn confirmation_prompt_from_response_finds_nested_confirm_result() {
    let resp = Response {
        success: true,
        data: Some(json!({
            "confirmed": true,
            "action": "navigate",
            "result": {
                "id": "original-command",
                "success": true,
                "data": {
                    "confirmation_required": true,
                    "confirmation_id": "original-command",
                    "action": "plugin:stealth:launch.mutate"
                }
            }
        })),
        ..Default::default()
    };

    let prompt = crate::confirmation_prompt_from_response(&resp).unwrap();

    assert_eq!(prompt.action, "plugin:stealth:launch.mutate");
    assert_eq!(prompt.description, "plugin:stealth:launch.mutate");
    assert_eq!(prompt.confirmation_id, "original-command");
}
