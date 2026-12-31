use super::super::*;

#[cfg(unix)]
#[test]
fn test_stderr_drained_after_port_readiness() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("chrome");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
for arg do
case "$arg" in --user-data-dir=*) profile="${arg#*=}" ;; esac
done
printf '9222\n/devtools/browser/stderr-test\n' > "$profile/DevToolsActivePort"
for round in 1 2; do
while [ ! -f "$profile/request-$round" ]; do sleep 0.01; done
printf '\377' >&2
head -c 2097152 /dev/zero >&2
touch "$profile/drained-$round"
done
exec sleep 60
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let options = LaunchOptions {
        headless: true,
        restrict_webrtc: true,
        ..Default::default()
    };
    let mut chrome = try_launch_chrome(&executable, &options, CHROME_STARTUP_ATTEMPTS[0]).unwrap();
    let profile = chrome.temp_user_data_dir.clone().unwrap();
    assert!(has_confined_webrtc(chrome.launch_args()));
    assert_eq!(
        chrome.ws_url,
        "ws://127.0.0.1:9222/devtools/browser/stderr-test"
    );
    for round in 1..=2 {
        std::fs::write(profile.join(format!("request-{round}")), b"").unwrap();
        let drained = profile.join(format!("drained-{round}"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !drained.exists() && std::time::Instant::now() < deadline {
            assert!(
                !chrome.has_exited(),
                "writer exited before completing stderr"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            drained.exists(),
            "stderr burst {round} blocked after readiness"
        );
        assert!(!chrome.has_exited());
    }
    drop(chrome);
    assert!(!profile.exists());
}

/// A Chrome that never publishes an endpoint must be reported at the
/// deadline and killed, instead of blocking forever on a silent pipe.
#[cfg(unix)]
#[test]
fn test_silent_chrome_start_stops_at_the_deadline() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("chrome");
    let pid_file = fixture.path().join("pid");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
for arg do
case "$arg" in --test-pid-file=*) pid_file="${arg#*=}" ;; esac
done
echo $$ > "$pid_file"
exec sleep 60
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let options = LaunchOptions {
        headless: true,
        args: vec![format!("--test-pid-file={}", pid_file.display())],
        ..Default::default()
    };

    let start = std::time::Instant::now();
    let error = try_launch_chrome(&executable, &options, Duration::from_millis(600))
        .err()
        .expect("a silent Chrome is not ready");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "launch should stop at its deadline, took {elapsed:?}"
    );
    assert!(
        error.contains("Timeout waiting for the Chrome DevTools endpoint"),
        "unexpected error: {error}"
    );
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("silent Chrome records its pid")
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 0);
    // SAFETY: A positive PID from our fixture and signal zero only query existence.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "a launch that timed out left Chrome {pid} running");
}

/// Reporting a failed launch must not wait on a reader that never finishes.
#[test]
fn stderr_tail_collection_is_bounded_without_a_reader() {
    let tail = Arc::new(Mutex::new(VecDeque::from(["first".to_string()])));
    let (tx, rx) = mpsc::channel::<String>();

    let start = std::time::Instant::now();
    let lines = collect_stderr_tail(&rx, &tail, Duration::from_millis(100));

    assert_eq!(lines, vec!["first".to_string()]);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "the diagnostic wait must not block, took {:?}",
        start.elapsed()
    );
    drop(tx);
}

/// Chrome that floods stderr before announcing its endpoint must still be
/// read: the pipe is drained from the moment the process starts.
#[cfg(unix)]
#[test]
fn test_stderr_flood_before_readiness_does_not_deadlock() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("chrome");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
round=0
while [ "$round" -lt 4 ]; do
head -c 32768 /dev/zero | tr '\0' 'x' >&2
printf '\n' >&2
round=$((round + 1))
done
printf 'DevTools listening on ws://127.0.0.1:9222/devtools/browser/flood\n' >&2
exec sleep 60
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let options = LaunchOptions {
        headless: true,
        ..Default::default()
    };

    let start = std::time::Instant::now();
    let chrome = try_launch_chrome(&executable, &options, Duration::from_secs(8)).unwrap();
    let elapsed = start.elapsed();

    assert_eq!(chrome.ws_url, "ws://127.0.0.1:9222/devtools/browser/flood");
    assert!(
        elapsed < Duration::from_secs(8),
        "stderr flood blocked the launch, took {elapsed:?}"
    );
    drop(chrome);
}

fn prepared_nss_home() -> PreparedNssHome {
    let path = tempfile::tempdir().unwrap().keep();
    PreparedNssHome {
        inner: Arc::new(PreparedNssHomeInner { path }),
    }
}

#[test]
fn test_resolve_prepared_nss_home_without_ca_returns_none() {
    assert!(resolve_prepared_nss_home(&LaunchOptions::default())
        .unwrap()
        .is_none());
}

#[test]
fn test_resolve_prepared_nss_home_reuses_prepared_home() {
    let prepared = prepared_nss_home();
    let expected_path = prepared.path().to_path_buf();
    let options = LaunchOptions {
        prepared_nss_home: Some(prepared),
        ca_cert: Some("/path/that/must/not/be/read".to_string()),
        ..Default::default()
    };

    let resolved = resolve_prepared_nss_home(&options).unwrap().unwrap();
    assert_eq!(resolved.path(), expected_path);
}

#[test]
fn test_resolve_prepared_nss_home_surfaces_ca_load_error() {
    let missing = std::env::temp_dir()
        .join(format!("missing-ca-{}", uuid::Uuid::new_v4()))
        .display()
        .to_string();
    let options = LaunchOptions {
        ca_cert: Some(missing),
        ..Default::default()
    };

    let result = resolve_prepared_nss_home(&options);
    assert!(matches!(
        result,
        Err(error) if error.contains("Failed to read CA certificate")
    ));
}

#[test]
fn test_chrome_launch_error_no_stderr() {
    let msg = chrome_launch_error("Chrome exited", &[], Some(Path::new("/nonexistent/chrome")));
    assert!(msg.contains("no stderr output"));
    assert!(msg.contains("Hint:"));
    assert!(msg.contains("--no-sandbox"));
}

#[test]
fn test_chrome_launch_error_with_sandbox_hint() {
    let lines = vec![
        "some log line".to_string(),
        "Failed to move to new namespace: sandbox error".to_string(),
    ];
    let msg = chrome_launch_error(
        "Chrome exited",
        &lines,
        Some(Path::new("/nonexistent/chrome")),
    );
    assert!(msg.contains("sandbox error"));
    assert!(msg.contains("Hint:"));
    assert!(msg.contains("--no-sandbox"));
}

#[test]
fn test_chrome_launch_error_generic() {
    let lines = vec!["info line".to_string(), "another info line".to_string()];
    let msg = chrome_launch_error(
        "Chrome exited",
        &lines,
        Some(Path::new("/nonexistent/chrome")),
    );
    assert!(msg.contains("last 2 lines"));
}

fn extra_hint() -> Option<String> {
    Some("EXTRA".to_string())
}

#[test]
fn test_launch_error_sandbox_hint_before_no_sandbox() {
    for lines in [vec![], vec!["FATAL: No usable sandbox!".to_string()]] {
        let msg = format_chrome_launch_error("Chrome exited", &lines, extra_hint);
        let extra = msg.find("Hint: EXTRA").expect("extra hint should be shown");
        let fallback = msg
            .find("--no-sandbox")
            .expect("fallback hint should be shown");
        assert!(extra < fallback);
    }
}

#[test]
fn test_launch_error_sandbox_hint_skipped_for_unrelated_errors() {
    let not_called = || -> Option<String> { panic!("hint should not be computed") };
    let generic = vec!["info line".to_string()];
    let msg = format_chrome_launch_error("Chrome exited", &generic, not_called);
    assert!(!msg.contains("Hint:"));

    let other_error = vec!["ERROR: permission denied opening file".to_string()];
    let msg = format_chrome_launch_error("Chrome exited", &other_error, not_called);
    assert!(!msg.contains("Hint:"));
}

#[test]
fn test_launch_error_without_sandbox_hint_keeps_fallback() {
    let lines = vec!["sandbox error".to_string()];
    let msg = format_chrome_launch_error("Chrome exited", &lines, || None);
    assert_eq!(msg.matches("Hint:").count(), 1);
    assert!(msg.contains("--no-sandbox"));
}

#[test]
fn test_apparmor_hint_names_system_chrome() {
    let hint =
        apparmor_sandbox_hint_for(true, true, || Some(PathBuf::from("/usr/bin/google-chrome")))
            .expect("hint should apply");
    assert!(hint.contains("apparmor_restrict_unprivileged_userns"));
    assert!(hint.contains("likely"));
    assert!(hint.contains("--executable-path /usr/bin/google-chrome"));
    assert!(hint.contains("AGENT_BROWSER_EXECUTABLE_PATH"));
}

#[test]
fn test_apparmor_hint_generic_without_system_chrome() {
    let hint = apparmor_sandbox_hint_for(true, true, || None).expect("hint should apply");
    assert!(hint.contains("Install Google Chrome"));
    assert!(hint.contains("--executable-path"));
    assert!(hint.contains("AGENT_BROWSER_EXECUTABLE_PATH"));
}

#[test]
fn test_apparmor_hint_needs_restriction_and_downloaded_chrome() {
    let not_called = || -> Option<PathBuf> { panic!("lookup should not run") };
    assert!(apparmor_sandbox_hint_for(false, true, not_called).is_none());
    assert!(apparmor_sandbox_hint_for(true, false, not_called).is_none());
    assert!(apparmor_sandbox_hint_for(false, false, not_called).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn test_write_xauth_file_wildcard_cookie_record() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("first");
    write_xauth_file(&path).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "authority file must be private");

    let bytes = std::fs::read(&path).unwrap();
    // family=FamilyWild, empty address, empty number
    assert_eq!(&bytes[..6], &[0xff, 0xff, 0, 0, 0, 0]);
    // name length + MIT-MAGIC-COOKIE-1
    assert_eq!(&bytes[6..8], &18u16.to_be_bytes());
    assert_eq!(&bytes[8..26], b"MIT-MAGIC-COOKIE-1");
    // 16-byte cookie
    assert_eq!(&bytes[26..28], &16u16.to_be_bytes());
    assert_eq!(bytes.len(), 28 + 16);

    // A second write must produce a different cookie.
    let path2 = dir.path().join("second");
    write_xauth_file(&path2).unwrap();
    assert_ne!(std::fs::read(&path2).unwrap()[28..], bytes[28..]);
}
