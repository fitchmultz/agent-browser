//! Per-session files in the socket directory.
//!
//! Every file a session keeps next to its socket is declared here once,
//! together with whether it only describes a running daemon. Cleanup derives
//! its list from that, so a new file is removed by every cleanup path as soon
//! as it is declared.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::connection::get_socket_dir;

/// Age threshold for pruning orphaned `.lock` and `.target` sidecar files when
/// no matching `.pid`/`.sock`/`.port` exists.
pub const ORPHAN_SIDECAR_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// A file stored in the socket directory as `<session>.<extension>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFile {
    /// Unix domain socket the daemon listens on (Unix only).
    Socket,
    /// TCP port the daemon listens on (Windows only).
    Port,
    /// Daemon pid. Also tells which daemon owns the other files.
    Pid,
    /// Version of the running daemon.
    Version,
    /// Fingerprint of the options the daemon was started with.
    Config,
    /// Port of the stream server.
    Stream,
    /// Browser engine, read by dashboard discovery.
    Engine,
    /// Browser provider, read by dashboard discovery.
    Provider,
    /// Loaded extensions, read by dashboard discovery.
    Extensions,
    /// Tab binding. Survives daemon restarts on purpose (see `tab_binding`).
    Target,
    /// How the session attached to a browser it does not launch. Survives
    /// daemon restarts until `close` (see `attach_record`).
    Attach,
    /// Security settings (allowed domains, action policy, confirm actions).
    /// Survives daemon restarts until `close` (see `session_settings::store`).
    Settings,
    /// Debug log written when `AGENT_BROWSER_DEBUG` is set.
    Log,
    /// Held while a command starts, restarts or replaces the session's daemon.
    /// Never removed: unlinking a lock file lets a second holder in.
    /// Owner-only (0600) on Unix.
    Lock,
}

impl SessionFile {
    /// Every session file. Keep in sync when adding a variant.
    pub const ALL: &'static [SessionFile] = &[
        SessionFile::Socket,
        SessionFile::Port,
        SessionFile::Pid,
        SessionFile::Version,
        SessionFile::Config,
        SessionFile::Stream,
        SessionFile::Engine,
        SessionFile::Provider,
        SessionFile::Extensions,
        SessionFile::Target,
        SessionFile::Attach,
        SessionFile::Settings,
        SessionFile::Log,
        SessionFile::Lock,
    ];

    pub fn extension(self) -> &'static str {
        match self {
            SessionFile::Socket => "sock",
            SessionFile::Port => "port",
            SessionFile::Pid => "pid",
            SessionFile::Version => "version",
            SessionFile::Config => "config",
            SessionFile::Stream => "stream",
            SessionFile::Engine => "engine",
            SessionFile::Provider => "provider",
            SessionFile::Extensions => "extensions",
            SessionFile::Target => "target",
            SessionFile::Attach => "attach",
            SessionFile::Settings => "settings",
            SessionFile::Log => "log",
            SessionFile::Lock => "lock",
        }
    }

    /// Whether the file only describes a running daemon and is removed with it.
    pub fn is_daemon_file(self) -> bool {
        match self {
            SessionFile::Socket
            | SessionFile::Port
            | SessionFile::Pid
            | SessionFile::Version
            | SessionFile::Config
            | SessionFile::Stream
            | SessionFile::Engine
            | SessionFile::Provider
            | SessionFile::Extensions => true,
            SessionFile::Target
            | SessionFile::Attach
            | SessionFile::Settings
            | SessionFile::Log
            | SessionFile::Lock => false,
        }
    }

    /// Path of this file for `session` in the socket directory.
    pub fn path(self, session: &str) -> PathBuf {
        self.path_in(&get_socket_dir(), session)
    }

    /// Path of this file for `session` in `dir`.
    pub fn path_in(self, dir: &Path, session: &str) -> PathBuf {
        dir.join(format!("{}.{}", session, self.extension()))
    }
}

/// Remove every daemon file of `session` in `dir`.
pub fn remove_daemon_files(dir: &Path, session: &str) {
    for file in SessionFile::ALL.iter().filter(|f| f.is_daemon_file()) {
        let _ = fs::remove_file(file.path_in(dir, session));
    }
}

/// Remove ephemeral session sidecars (`.target`, `.attach`) after an explicit
/// `close` or idle shutdown ends the session. Kept separate from
/// [`remove_daemon_files`] so daemon restarts/upgrades preserve them.
pub fn remove_closed_session_files(dir: &Path, session: &str) {
    for file in [SessionFile::Target, SessionFile::Attach] {
        let _ = fs::remove_file(file.path_in(dir, session));
    }
}

fn has_active_daemon_marker(dir: &Path, session: &str) -> bool {
    SessionFile::Pid.path_in(dir, session).exists()
        || SessionFile::Socket.path_in(dir, session).exists()
        || SessionFile::Port.path_in(dir, session).exists()
}

fn open_existing_no_follow_rw(path: &Path) -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(file)
}

/// Prune orphaned `<session>.lock` and `<session>.target` files in `dir` that
/// are older than `max_age`, have no matching `.pid`/`.sock`/`.port`, and pass
/// a non-blocking exclusive `flock` (`File::try_lock`) so an active or starting
/// session is never disturbed.
pub fn prune_orphaned_sidecars(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    let mut lock_sessions: Vec<(String, PathBuf)> = Vec::new();
    let mut target_sessions: Vec<(String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let (session, is_lock) = if let Some(s) = name_str.strip_suffix(".lock") {
            (s, true)
        } else if let Some(s) = name_str.strip_suffix(".target") {
            (s, false)
        } else {
            continue;
        };
        if session.is_empty() {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = modified.elapsed() else {
            continue;
        };
        if age < max_age {
            continue;
        }
        if has_active_daemon_marker(dir, session) {
            continue;
        }
        if is_lock {
            lock_sessions.push((session.to_string(), path));
        } else {
            target_sessions.push((session.to_string(), path));
        }
    }

    // Prune orphaned `.target` files first while their companion `.lock` (if
    // any) can still be try-locked to prevent racing with a starting daemon.
    for (session, target_path) in target_sessions {
        let lock_path = SessionFile::Lock.path_in(dir, &session);
        let _lock_guard = if lock_path.exists() {
            let Some(lock_file) = open_existing_no_follow_rw(&lock_path) else {
                continue;
            };
            if lock_file.try_lock().is_err() {
                continue;
            }
            Some(lock_file)
        } else {
            None
        };
        if !has_active_daemon_marker(dir, &session) {
            let _ = fs::remove_file(&target_path);
        }
    }

    for (session, lock_path) in lock_sessions {
        let Some(lock_file) = open_existing_no_follow_rw(&lock_path) else {
            continue;
        };
        if lock_file.try_lock().is_err() {
            continue;
        }
        if !has_active_daemon_marker(dir, &session) {
            let _ = fs::remove_file(&lock_path);
        }
    }
}

/// Whether `<session>.pid` in `dir` holds `pid`.
pub fn owns_session(dir: &Path, session: &str, pid: u32) -> bool {
    fs::read_to_string(SessionFile::Pid.path_in(dir, session))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        == Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_all_files(dir: &Path, session: &str) {
        for file in SessionFile::ALL {
            fs::write(file.path_in(dir, session), "x").unwrap();
        }
    }

    #[test]
    fn test_all_has_unique_extensions() {
        let mut extensions: Vec<_> = SessionFile::ALL.iter().map(|f| f.extension()).collect();
        extensions.sort_unstable();
        extensions.dedup();
        assert_eq!(extensions.len(), SessionFile::ALL.len());
    }

    #[test]
    fn test_remove_daemon_files_keeps_persistent_files() {
        let dir = tempfile::tempdir().unwrap();
        write_all_files(dir.path(), "s");
        remove_daemon_files(dir.path(), "s");
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["s.attach", "s.lock", "s.log", "s.settings", "s.target"]
        );
        assert_eq!(
            fs::read_to_string(SessionFile::Target.path_in(dir.path(), "s")).unwrap(),
            "x"
        );
    }

    #[test]
    fn test_settings_file_is_persistent_and_named_after_session() {
        assert!(!SessionFile::Settings.is_daemon_file());
        let dir = Path::new("/d");
        assert_eq!(
            SessionFile::Settings.path_in(dir, "work"),
            Path::new("/d/work.settings")
        );
    }

    #[test]
    fn test_remove_daemon_files_leaves_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        write_all_files(dir.path(), "other");
        remove_daemon_files(dir.path(), "s");
        for file in SessionFile::ALL {
            assert!(file.path_in(dir.path(), "other").exists());
        }
    }

    #[test]
    fn test_owns_session_when_pid_matches() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(SessionFile::Pid.path_in(dir.path(), "s"), "4242").unwrap();
        assert!(owns_session(dir.path(), "s", 4242));
    }

    #[test]
    fn test_owns_session_false_for_newer_daemon() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(SessionFile::Pid.path_in(dir.path(), "s"), "5151\n").unwrap();
        assert!(!owns_session(dir.path(), "s", 4242));
    }

    #[test]
    fn test_owns_session_false_without_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!owns_session(dir.path(), "s", 4242));
    }

    #[test]
    fn test_remove_closed_session_files_removes_target_and_attach_only() {
        let dir = tempfile::tempdir().unwrap();
        write_all_files(dir.path(), "s");
        write_all_files(dir.path(), "other");

        remove_closed_session_files(dir.path(), "s");

        assert!(!SessionFile::Target.path_in(dir.path(), "s").exists());
        assert!(!SessionFile::Attach.path_in(dir.path(), "s").exists());
        assert!(SessionFile::Lock.path_in(dir.path(), "s").exists());
        assert!(SessionFile::Settings.path_in(dir.path(), "s").exists());
        assert!(SessionFile::Target.path_in(dir.path(), "other").exists());
        assert!(SessionFile::Attach.path_in(dir.path(), "other").exists());
    }

    fn backdate_file(path: &Path, age: Duration) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        let target_time = std::time::SystemTime::now() - age;
        file.set_modified(target_time).unwrap();
    }

    #[test]
    fn test_prune_orphaned_sidecars_respects_age_markers_and_flock() {
        let dir = tempfile::tempdir().unwrap();
        let old_age = ORPHAN_SIDECAR_MAX_AGE + Duration::from_secs(3600);

        // 1. Old orphan with no .pid/.sock and unlocked -> pruned.
        let orphan_lock = SessionFile::Lock.path_in(dir.path(), "orphan");
        let orphan_target = SessionFile::Target.path_in(dir.path(), "orphan");
        fs::write(&orphan_lock, "").unwrap();
        fs::write(&orphan_target, "{}").unwrap();
        backdate_file(&orphan_lock, old_age);
        backdate_file(&orphan_target, old_age);

        // 2. Fresh orphan (< 24h) -> kept.
        let fresh_lock = SessionFile::Lock.path_in(dir.path(), "fresh");
        let fresh_target = SessionFile::Target.path_in(dir.path(), "fresh");
        fs::write(&fresh_lock, "").unwrap();
        fs::write(&fresh_target, "{}").unwrap();

        // 3. Old session with live .pid marker -> kept.
        let active_lock = SessionFile::Lock.path_in(dir.path(), "active");
        let active_target = SessionFile::Target.path_in(dir.path(), "active");
        let active_pid = SessionFile::Pid.path_in(dir.path(), "active");
        fs::write(&active_lock, "").unwrap();
        fs::write(&active_target, "{}").unwrap();
        fs::write(&active_pid, "12345").unwrap();
        backdate_file(&active_lock, old_age);
        backdate_file(&active_target, old_age);

        // 4. Old orphan whose .lock is actively held via flock -> both .lock and .target kept.
        let held_lock = SessionFile::Lock.path_in(dir.path(), "held");
        let held_target = SessionFile::Target.path_in(dir.path(), "held");
        fs::write(&held_lock, "").unwrap();
        fs::write(&held_target, "{}").unwrap();
        backdate_file(&held_lock, old_age);
        backdate_file(&held_target, old_age);
        let held_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&held_lock)
            .unwrap();
        held_file.lock().unwrap();

        prune_orphaned_sidecars(dir.path(), ORPHAN_SIDECAR_MAX_AGE);

        assert!(!orphan_lock.exists(), "old orphan .lock must be pruned");
        assert!(!orphan_target.exists(), "old orphan .target must be pruned");
        assert!(fresh_lock.exists(), "fresh .lock must be kept");
        assert!(fresh_target.exists(), "fresh .target must be kept");
        assert!(active_lock.exists(), "active session .lock must be kept");
        assert!(
            active_target.exists(),
            "active session .target must be kept"
        );
        assert!(held_lock.exists(), "locked .lock must not be pruned");
        assert!(
            held_target.exists(),
            "target paired with locked .lock must not be pruned"
        );

        drop(held_file);
    }
}
