//! Persistent session to tab binding.
//!
//! Each daemon session can be bound to a single CDP target (tab). The binding
//! is written to `{session}.target` in the daemon socket directory as a small
//! JSON document and, unlike the other per-session files (`.pid`, `.sock`,
//! `.stream`, ...), it intentionally survives daemon restarts. On the next
//! attach over CDP the daemon re-selects the bound target by `targetId`
//! instead of adopting whatever tab happens to be first in
//! `Target.getTargets` (the most recently active one, which in a shared
//! browser is usually another session's tab).
//!
//! The `pinned` field makes `--pin-tab` sticky for the session: once a
//! session is created with `--pin-tab`, subsequent commands and daemon
//! restarts keep the strict semantics without repeating the flag. Because a
//! lost or corrupt binding silently drops that safety boundary, writes are
//! atomic (temp file + rename), owner-only, and fsynced, and both `save` and
//! `load` report failures instead of swallowing them.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

/// A persisted session to tab binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabBinding {
    /// CDP target id of the bound tab. Stable across daemon restarts (unlike
    /// `t<N>` ids, which are per-daemon counters).
    #[serde(rename = "targetId")]
    pub target_id: String,
    /// Last known URL of the bound tab, used for actionable error messages
    /// when the tab is gone. Sanitized before persistence: credentials,
    /// query, and fragment are stripped (see [`sanitize_url`]).
    #[serde(default)]
    pub url: String,
    /// Whether strict pin-tab semantics are enabled for this session.
    #[serde(default)]
    pub pinned: bool,
}

/// Path of the binding file for a session: `{socket_dir}/{session}.target`.
pub fn binding_path(session: &str) -> PathBuf {
    crate::session_files::SessionFile::Target.path(session)
}

/// Reduce a URL to safe diagnostic information before it is persisted or
/// included in a `tab_gone` error. HTTP and HTTPS retain their origin and
/// path while credentials, query parameters, and fragments are stripped.
/// `about:blank` is retained exactly. Other schemes and malformed URLs are
/// dropped because their opaque payloads may contain secrets.
pub fn sanitize_url(raw: &str) -> String {
    if raw == "about:blank" {
        return raw.to_string();
    }

    match url::Url::parse(raw) {
        Ok(mut parsed) if matches!(parsed.scheme(), "http" | "https") => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        _ => String::new(),
    }
}

/// Load the persisted binding for a session. `Ok(None)` means no binding
/// exists; `Err` means a binding file is present but unreadable or corrupt.
/// Callers must not treat `Err` as a first-time session: a corrupt file may
/// have carried `pinned: true`, and silently dropping it would remove the
/// strict isolation boundary.
pub fn load(session: &str) -> Result<Option<TabBinding>, String> {
    let path = binding_path(session);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "cannot read tab binding file {}: {}",
                path.display(),
                e
            ))
        }
    };
    match serde_json::from_str(&raw) {
        Ok(binding) => Ok(Some(binding)),
        Err(e) => Err(format!(
            "corrupt tab binding file {}: {}",
            path.display(),
            e
        )),
    }
}

/// Persist the binding for a session (write-on-change is the caller's
/// responsibility). The write is atomic: the JSON is serialized first, then
/// written to an owner-only temp file in the same directory, fsynced, and
/// renamed over the destination, so a crash never leaves a truncated or
/// half-written binding. Errors are returned so callers can retry on the
/// next command instead of silently losing the binding.
pub fn save(session: &str, binding: &TabBinding) -> Result<(), String> {
    let path = binding_path(session);
    let mut safe_binding = binding.clone();
    safe_binding.url = sanitize_url(&safe_binding.url);
    let raw = serde_json::to_string(&safe_binding)
        .map_err(|e| format!("cannot serialize tab binding: {}", e))?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create socket dir {}: {}", dir.display(), e))?;
    }
    let tmp = path.with_extension(format!("target.tmp.{}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("cannot create tab binding file {}: {}", tmp.display(), e))?;
        file.write_all(raw.as_bytes())
            .map_err(|e| format!("cannot write tab binding file {}: {}", tmp.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("cannot sync tab binding file {}: {}", tmp.display(), e))?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|e| {
            format!(
                "cannot rename tab binding file {} to {}: {}",
                tmp.display(),
                path.display(),
                e
            )
        })
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

/// Name of another live session that holds a `--pin-tab` pin on `target_id`.
///
/// Read-only scan of `{socket_dir}/*.target`. A pin counts only while the
/// owning session's daemon is alive (`<session>.pid` parses and the process
/// exists), so pins left behind by a dead daemon do not lock the tab.
pub fn pinned_owner(target_id: &str, own_session: &str) -> Option<String> {
    let dir = crate::connection::get_socket_dir();
    let mut owners: Vec<String> = fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".target").map(str::to_string)
        })
        .filter(|session| session != own_session)
        .filter(|session| {
            matches!(
                load(session),
                Ok(Some(b)) if b.pinned && b.target_id.eq_ignore_ascii_case(target_id)
            )
        })
        .filter(|session| {
            fs::read_to_string(dir.join(format!("{}.pid", session)))
                .ok()
                .and_then(|raw| raw.trim().parse::<u32>().ok())
                .is_some_and(crate::connection::is_pid_alive)
        })
        .collect();
    owners.sort();
    owners.into_iter().next()
}

/// Release the pin on a session's binding while keeping its target and URL,
/// so other sessions may take the tab once the owner has explicitly closed.
/// Returns the updated binding when a pin was released.
pub fn release_pin(session: &str) -> Result<Option<TabBinding>, String> {
    match load(session)? {
        Some(mut binding) if binding.pinned => {
            binding.pinned = false;
            save(session, &binding)?;
            Ok(Some(binding))
        }
        _ => Ok(None),
    }
}

/// Remove the persisted binding for a session.
pub fn clear(session: &str) {
    let _ = fs::remove_file(binding_path(session));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, path::Path, process::Command};

    fn with_socket_dir(test: &str, f: impl FnOnce(&Path)) {
        const CHILD_DIR: &str = "AGENT_BROWSER_TEST_TAB_BINDING_DIR";
        if let Some(dir) = env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            assert_eq!(crate::connection::get_socket_dir(), dir);
            f(&dir);
            return;
        }

        // Set the directory in a child so concurrent daemon tests never see it.
        let dir = tempfile::tempdir().unwrap();
        let socket_dir = dir.path().join("run");
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::{test}");
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .env("AGENT_BROWSER_SOCKET_DIR", &socket_dir)
            .env(CHILD_DIR, &socket_dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name}:\n{stdout}\n{stderr}"
        );
    }

    #[test]
    fn bindings_are_private_and_persist_per_session() {
        with_socket_dir("bindings_are_private_and_persist_per_session", |dir| {
            let a = TabBinding {
                target_id: "AAAA".into(),
                url: "https://example.com/checkout".into(),
                pinned: false,
            };
            let mut b = TabBinding {
                target_id: "BBBB".into(),
                url: "data:text/html,persisted-secret".into(),
                pinned: true,
            };
            assert_eq!(load("a"), Ok(None));
            save("a", &a).unwrap();
            save("b", &b).unwrap();
            b.url.clear();

            assert_eq!(load("a"), Ok(Some(a)));
            assert!(!fs::read_to_string(binding_path("b"))
                .unwrap()
                .contains("persisted-secret"));
            let mut files: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            files.sort();
            assert_eq!(
                files,
                ["a.target", "b.target"].map(std::ffi::OsString::from)
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(binding_path("b"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600);
            }

            clear("a");
            assert_eq!(load("a"), Ok(None));
            assert_eq!(load("b"), Ok(Some(b)));
        });
    }

    #[test]
    fn corrupt_bindings_are_rejected_without_rewriting() {
        with_socket_dir("corrupt_bindings_are_rejected_without_rewriting", |dir| {
            fs::create_dir(dir).unwrap();
            let path = binding_path("bad");
            for raw in ["not json", r#"{"targetId":"AAAA","pin"#] {
                fs::write(&path, raw).unwrap();
                let err = load("bad").unwrap_err();
                assert!(err.contains("corrupt"), "unexpected error: {err}");
                assert!(release_pin("bad").is_err());
                assert_eq!(fs::read_to_string(&path).unwrap(), raw);
            }
        });
    }

    #[test]
    fn save_reports_unusable_socket_directory() {
        with_socket_dir("save_reports_unusable_socket_directory", |dir| {
            // A regular file cannot be used as a directory, even as root.
            fs::write(dir, "not a directory").unwrap();
            let binding = TabBinding {
                target_id: "AAAA".into(),
                url: String::new(),
                pinned: true,
            };
            assert!(save("blocked", &binding).is_err());
        });
    }

    #[test]
    fn sanitize_url_strips_sensitive_components() {
        for (raw, expected) in [
            (
                "http://user:secret@example.com:8443/reset?token=abc123#code=xyz",
                "http://example.com:8443/reset",
            ),
            (
                "https://example.com/checkout",
                "https://example.com/checkout",
            ),
            ("about:blank", "about:blank"),
            ("ABOUT:blank", ""),
            ("about:blank#secret", ""),
            ("about:config", ""),
            ("data:text/html,secret", ""),
            ("blob:https://example.com/secret", ""),
            ("javascript:secret()", ""),
            ("file:///tmp/secret", ""),
            ("not a url", ""),
        ] {
            assert_eq!(sanitize_url(raw), expected, "{raw}");
        }
    }

    #[test]
    fn only_live_pins_on_matching_targets_lock_other_sessions() {
        with_socket_dir(
            "only_live_pins_on_matching_targets_lock_other_sessions",
            |dir| {
                let mut binding = TabBinding {
                    target_id: "TARGET".into(),
                    url: "https://example.com/checkout".into(),
                    pinned: true,
                };
                let pid_file = dir.join("a.pid");
                save("a", &binding).unwrap();
                assert_eq!(pinned_owner("TARGET", "b"), None);

                let mut child = Command::new("true").spawn().unwrap();
                let dead_pid = child.id();
                child.wait().unwrap();
                fs::write(&pid_file, dead_pid.to_string()).unwrap();
                assert_eq!(pinned_owner("TARGET", "b"), None);

                fs::write(&pid_file, std::process::id().to_string()).unwrap();
                assert_eq!(pinned_owner("target", "b").as_deref(), Some("a"));
                assert_eq!(pinned_owner("OTHER", "b"), None);
                assert_eq!(pinned_owner("TARGET", "a"), None);

                binding.pinned = false;
                assert_eq!(release_pin("a"), Ok(Some(binding.clone())));
                assert_eq!(load("a"), Ok(Some(binding)));
                assert_eq!(pinned_owner("TARGET", "b"), None);
                assert_eq!(release_pin("a"), Ok(None));
                assert_eq!(release_pin("missing"), Ok(None));
            },
        );
    }
}
