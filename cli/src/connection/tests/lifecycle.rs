use super::super::*;
use crate::native::attach_record::{self, AttachVia};
use std::os::unix::net::UnixListener;

#[test]
fn pid_probes_reject_group_and_broadcast_targets() {
    assert!(is_pid_alive(std::process::id()));
    let max_pid = i32::MAX.cast_unsigned();
    assert_eq!(positive_pid(1), Some(1));
    assert_eq!(positive_pid(max_pid), Some(i32::MAX));
    for pid in [0, max_pid + 1, u32::MAX] {
        assert_eq!(positive_pid(pid), None, "PID {pid}");
        assert!(!is_pid_alive(pid), "PID {pid}");
        assert!(!is_agent_browser_process(pid), "PID {pid}");
    }
}

#[test]
fn stale_daemon_does_not_force_kill_a_changed_image() {
    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    // Exercise the fallback after SIGTERM against a child with a different
    // image, as when the original daemon's PID has been reused.
    let mut child = ChildGuard(
        Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; echo ready; exec sleep 30"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    assert!(!is_agent_browser_process(child.0.id()));
    terminate_stale_daemon(child.0.id()).unwrap();
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "sent SIGKILL to the replacement image"
    );
}

socket_test! {
    fn walk_daemons_keeps_live_endpoints_and_cleans_stale_ones() {
        let pid = std::process::id();
        assert!(!is_agent_browser_process(pid));
        for session in ["renamed", "refused", "missing", "publishing"] {
            fs::write(get_pid_path(session), pid.to_string()).unwrap();
        }
        fs::write(get_version_path("renamed"), "1.2.3").unwrap();
        let _renamed = UnixListener::bind(get_socket_path("renamed")).unwrap();
        let _orphan = UnixListener::bind(get_socket_path("orphan")).unwrap();
        let _starting = UnixListener::bind(get_socket_path("starting")).unwrap();
        fs::write(get_pid_path("starting"), "").unwrap();
        let publishing = get_socket_path("publishing");
        let _pending =
            UnixListener::bind(crate::native::daemon::pending_socket_path(&publishing)).unwrap();
        drop(UnixListener::bind(get_socket_path("refused")).unwrap());
        for session in ["gone", "foreign", "replacing"] {
            fs::write(get_pid_path(session), u32::MAX.to_string()).unwrap();
        }
        let _foreign = UnixListener::bind(get_socket_path("foreign")).unwrap();
        let _publication = SpawnLock::acquire(&publication_lock_name("replacing")).unwrap();

        let inventory = walk_daemons();
        let mut names: Vec<_> = inventory.sessions.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["foreign", "publishing", "renamed"]);
        let renamed = inventory.sessions.iter().find(|s| s.name == "renamed").unwrap();
        assert_eq!(renamed.version.as_deref(), Some("1.2.3"));

        assert!(kill_stale_daemon("foreign").is_err());
        for session in ["foreign", "publishing", "renamed", "replacing", "starting"] {
            assert!(get_pid_path(session).exists(), "{session}");
        }
        for session in ["foreign", "renamed", "orphan", "starting"] {
            assert!(daemon_ready(session), "{session}");
        }
        assert_eq!(inventory.cleaned.len(), 3);
        for session in ["refused", "missing", "gone"] {
            assert!(!get_pid_path(session).exists(), "{session}");
            assert!(!get_socket_path(session).exists(), "{session}");
        }
    }
}

socket_test! {
    fn walk_daemons_probes_live_and_stale_endpoints_for_unknown_images() {
        let pid = std::process::id().to_string();
        for session in ["private", "missing", "dashboard"] {
            fs::write(get_pid_path(session), &pid).unwrap();
        }
        let private = UnixListener::bind(get_socket_path("private")).unwrap();
        let dashboard = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let dashboard_config = get_config_path("dashboard");
        fs::write(
            &dashboard_config,
            json!({
                "port": dashboard.local_addr().unwrap().port(),
                "allowed_origins": []
            })
            .to_string(),
        )
        .unwrap();

        let unknown = |_| Err(std::io::ErrorKind::PermissionDenied.into());
        let inventory = walk_daemons_with(unknown);
        assert_eq!(inventory.sessions.len(), 1);
        assert_eq!(inventory.sessions[0].name, "private");
        assert!(inventory.dashboard.unwrap().alive);
        assert!(!get_pid_path("missing").exists());

        drop(private);
        let inventory = walk_daemons_with(unknown);
        assert!(inventory.sessions.is_empty());
        assert!(inventory.dashboard.unwrap().alive);
        assert!(!get_pid_path("private").exists());
        assert!(!get_socket_path("private").exists());

        drop(dashboard);
        let inventory = walk_daemons_with(unknown);
        assert!(!inventory.dashboard.unwrap().alive);
        assert!(!get_pid_path("dashboard").exists());
        assert!(!dashboard_config.exists());
    }
}

socket_test! {
    image = "agent-browser-test";
    fn walk_daemons_only_lists_current_namespace() {
        use crate::test_utils::EnvGuard;

        let base = get_socket_dir();
        let pid = std::process::id();
        assert!(is_agent_browser_process(pid));
        for (namespace, session) in [("one", "current"), ("two", "other")] {
            let dir = base.join("namespaces").join(namespace).join("run");
            fs::create_dir_all(&dir).unwrap();
            fs::write(SessionFile::Pid.path_in(&dir, session), pid.to_string()).unwrap();
        }

        let guard = EnvGuard::new(&["AGENT_BROWSER_NAMESPACE"]);
        for (namespace, expected) in [("one", "current"), ("two", "other")] {
            guard.set("AGENT_BROWSER_NAMESPACE", namespace);
            let inventory = walk_daemons();
            assert_eq!(inventory.sessions.len(), 1);
            assert_eq!(inventory.sessions[0].name, expected);
            assert!(inventory.cleaned.is_empty());
        }
    }
}

socket_test! {
    fn daemon_reuse_requires_a_matching_version_and_cleans_its_stale_record() {
        let session = "version";
        let path = get_version_path(session);
        assert!(!daemon_version_matches(session), "unversioned daemons are stale");
        for (version, matches) in [(env!("CARGO_PKG_VERSION"), true), ("0.0.0-old", false)] {
            fs::write(&path, version).unwrap();
            assert_eq!(daemon_version_matches(session), matches, "{version}");
        }
        cleanup_stale_files(session);
        assert!(!path.exists());
    }
}

socket_test! {
    fn close_without_a_daemon_cleans_up_only_when_no_daemon_needs_to_answer() {
        let session = "idle";
        attach_record::save(session, &AttachVia::Cdp).unwrap();
        let cleanup = || {
            let dir = get_socket_dir();
            assert!(try_lock_session(&dir, session).is_none(), "spawn lock");
            assert!(
                try_lock_session(&dir, &publication_lock_name(session)).is_none(),
                "publication lock"
            );
            attach_record::clear(session);
        };

        let settings = SessionFile::Settings.path(session);
        fs::write(&settings, "{}").unwrap();
        assert_eq!(close_without_daemon(session, cleanup), Ok(false));
        fs::remove_file(settings).unwrap();

        let path = get_socket_path(session);
        let pending = crate::native::daemon::pending_socket_path(&path);
        let listener = UnixListener::bind(&pending).unwrap();
        assert!(close_without_daemon(session, cleanup).is_err());
        fs::rename(pending, path).unwrap();
        assert_eq!(close_without_daemon(session, cleanup), Ok(false));
        assert_eq!(attach_record::load(session).unwrap(), Some(AttachVia::Cdp));

        drop(listener);
        assert_eq!(close_without_daemon(session, cleanup), Ok(true));
        assert_eq!(attach_record::load(session).unwrap(), None);
    }
}
