use super::super::*;

socket_test! {
    #[cfg(unix)]
    fn socket_directory_prefers_the_override_then_runtime_then_home() {
        use crate::test_utils::EnvGuard;

        let base = get_socket_dir();
        let explicit = base.join("explicit");
        let runtime = base.join("runtime");
        let home = base.join("home");
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
            "HOME",
        ]);
        guard.set("HOME", home.to_str().unwrap());
        guard.set("XDG_RUNTIME_DIR", runtime.to_str().unwrap());
        guard.set("AGENT_BROWSER_SOCKET_DIR", explicit.to_str().unwrap());
        assert_eq!(get_socket_dir(), explicit);

        guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        assert_eq!(get_socket_dir(), runtime.join("agent-browser"));
        guard.set("AGENT_BROWSER_NAMESPACE", "Worktree: One");
        assert_eq!(
            get_socket_dir(),
            runtime.join("agent-browser/namespaces/worktree-one/run")
        );

        guard.remove("AGENT_BROWSER_NAMESPACE");
        guard.remove("AGENT_BROWSER_SOCKET_DIR");
        for runtime in [Some(""), None] {
            if let Some(runtime) = runtime {
                guard.set("XDG_RUNTIME_DIR", runtime);
            } else {
                guard.remove("XDG_RUNTIME_DIR");
            }
            assert_eq!(get_socket_dir(), home.join(".agent-browser"));
        }
    }
}

#[test]
fn spawn_lock_serializes_only_the_same_session() {
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let first = SpawnLock::acquire_in(dir.path(), "same").unwrap();

    let (other_tx, other_rx) = mpsc::channel();
    let (acquired_tx, acquired_rx) = mpsc::channel();
    let path = dir.path().to_path_buf();
    let waiter = thread::spawn(move || {
        let other = SpawnLock::acquire_in(&path, "other");
        other_tx.send(other.is_ok()).unwrap();
        let lock = SpawnLock::acquire_in(&path, "same");
        acquired_tx.send(lock.is_ok()).unwrap();
    });
    let other = other_rx.recv_timeout(Duration::from_secs(2));
    let while_held = acquired_rx.recv_timeout(Duration::from_millis(100));
    drop(first);
    assert_eq!(other, Ok(true));
    assert_eq!(while_held, Err(mpsc::RecvTimeoutError::Timeout));
    assert_eq!(acquired_rx.recv_timeout(Duration::from_secs(2)), Ok(true));
    waiter.join().unwrap();
}

#[cfg(unix)]
#[test]
fn spawn_lock_files_are_owner_only_even_when_reused() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let reused = SessionFile::Lock.path_in(dir.path(), "reused");
    fs::write(&reused, "").unwrap();
    fs::set_permissions(reused, fs::Permissions::from_mode(0o644)).unwrap();

    for session in ["new", "reused"] {
        let _lock = SpawnLock::acquire_in(dir.path(), session).unwrap();
        let mode = fs::metadata(SessionFile::Lock.path_in(dir.path(), session))
            .unwrap()
            .permissions()
            .mode();
        let mode = mode & 0o777;
        if session == "reused" {
            assert_eq!(mode, 0o600);
        } else {
            assert_eq!(mode & 0o077, 0, "new lock mode is {mode:o}");
        }
    }
}

#[cfg(unix)]
#[test]
fn spawn_lock_refuses_symlinks_without_touching_their_targets() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("unrelated");
    fs::write(&existing, "unchanged").unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
    let missing = dir.path().join("not-yet");

    for (session, target) in [("existing", &existing), ("dangling", &missing)] {
        let link = SessionFile::Lock.path_in(dir.path(), session);
        symlink(target, link).unwrap();
        let Err(error) = SpawnLock::acquire_in(dir.path(), session) else {
            panic!("followed {session} symlink");
        };
        assert!(error.contains("symbolic link"), "{error}");
    }
    assert_eq!(fs::read_to_string(&existing).unwrap(), "unchanged");
    let mode = fs::metadata(existing).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
    assert!(!missing.exists());
}
