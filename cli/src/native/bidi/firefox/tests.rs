use super::*;

fn ok() -> LaunchOptions {
    LaunchOptions::default()
}

fn err_of(o: &LaunchOptions) -> String {
    validate_firefox_options(o, &Connection::Local).unwrap_err()
}

fn write_bin(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, "").unwrap();
}

#[test]
fn validate_firefox_options_accepts_supported_options() {
    assert!(validate_firefox_options(&ok(), &Connection::Local).is_ok());

    let mut replayed = ok();
    replayed.user_agent = Some("custom".into());
    replayed.color_scheme = Some("dark".into());
    assert!(validate_firefox_options(&replayed, &Connection::Local).is_ok());
}

#[test]
fn validate_firefox_options_rejects_unsupported_options_and_blames_attach() {
    let cases: Vec<(LaunchOptions, &str)> = vec![
        (
            LaunchOptions {
                extensions: Some(vec!["x".into()]),
                ..ok()
            },
            "--extension",
        ),
        (
            LaunchOptions {
                profile: Some("p".into()),
                ..ok()
            },
            "--profile",
        ),
        (
            LaunchOptions {
                args: vec!["--a".into()],
                ..ok()
            },
            "--args",
        ),
        (
            LaunchOptions {
                allow_file_access: true,
                ..ok()
            },
            "--allow-file-access",
        ),
        (
            LaunchOptions {
                webgpu: true,
                ..ok()
            },
            "--webgpu",
        ),
        (
            LaunchOptions {
                ca_cert: Some("c".into()),
                ..ok()
            },
            "--ca-cert",
        ),
        (
            LaunchOptions {
                proxy: Some("https://proxy:443".into()),
                ..ok()
            },
            "https:// proxy is not supported",
        ),
    ];
    for (options, expected) in cases {
        let error = err_of(&options);
        assert!(error.contains(expected), "{error}");
    }

    let auto_connect = validate_firefox_options(&ok(), &Connection::AutoConnect).unwrap_err();
    assert!(
        auto_connect.contains("--auto-connect") && auto_connect.contains("--engine firefox"),
        "{auto_connect}"
    );
    let provider =
        validate_firefox_options(&ok(), &Connection::Provider("browserbase".into())).unwrap_err();
    assert!(provider.contains("--provider"), "{provider}");

    let profile = LaunchOptions {
        profile: Some("p".into()),
        ..ok()
    };
    assert_eq!(
        validate_firefox_options(&profile, &Connection::Cdp("9333".into())).unwrap_err(),
        "--profile is not supported when attaching to Firefox"
    );
    assert_eq!(
        validate_firefox_options(&profile, &Connection::Local).unwrap_err(),
        "--profile is not supported with --engine firefox"
    );
}

#[test]
fn validate_rejects_launch_extras() {
    assert!(validate_firefox_settings(&["foo".into()], &[], &[])
        .unwrap_err()
        .contains("--enable"));
    assert!(validate_firefox_settings(&[], &["x.js".into()], &[])
        .unwrap_err()
        .contains("--init-script"));
    assert!(validate_firefox_settings(&[], &[], &[]).is_ok());
}

#[test]
fn parses_bidi_url_and_ignores_noise() {
    assert_eq!(
        parse_bidi_url("WebDriver BiDi listening on ws://127.0.0.1:53123").as_deref(),
        Some("ws://127.0.0.1:53123")
    );
    assert_eq!(parse_bidi_url("console.warn: something ws://x"), None);
    assert_eq!(
        parse_bidi_url("WebDriver BiDi listening on ws://[::1]:9\r").as_deref(),
        Some("ws://[::1]:9")
    );
}

#[test]
fn user_js_toggles_smooth_scrolling_and_webrtc_prefs() {
    let default_js = user_js(&ok());
    assert!(default_js.contains("general.smoothScroll\", false"));
    assert!(!default_js.contains("peerconnection"));

    let smooth = LaunchOptions {
        smooth_scrolling: true,
        ..ok()
    };
    assert!(!user_js(&smooth).contains("general.smoothScroll"));

    let restricted = LaunchOptions {
        restrict_webrtc: true,
        ..ok()
    };
    assert!(user_js(&restricted).contains("media.peerconnection.enabled\", false"));
}

#[test]
fn version_gate() {
    let e = check_firefox_version("149.0").unwrap_err();
    assert!(e.contains("149.0") && e.contains(DOWNLOAD_LINK), "{e}");
    assert!(check_firefox_version("150.0").is_ok());
    assert!(check_firefox_version("158.0.1").is_ok());
    assert!(check_firefox_version("garbage").is_err());
}

#[test]
fn firefox_capabilities_accept_firefox_zen_and_unnamed_gecko() {
    // Zen reports its own release version, so its Gecko build decides.
    for caps in [
        serde_json::json!({
            "browserName": "zen",
            "browserVersion": "1.15.9b",
            "userAgent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:160.0) Gecko/20100101 Firefox/160.0",
        }),
        serde_json::json!({
            "browserName": "Zen Browser",
            "browserVersion": "1.15.9b",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.0 Zen/1.15.9b",
        }),
        serde_json::json!({ "browserName": "firefox", "browserVersion": "160.0" }),
        serde_json::json!({
            "browserVersion": "160.0",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.0",
        }),
    ] {
        assert!(check_firefox_capabilities(&caps).is_ok(), "{caps}");
    }
}

#[test]
fn firefox_capabilities_reject_other_browsers_unnamed_and_bad_gecko_evidence() {
    let chrome = serde_json::json!({
        "browserName": "chrome",
        "browserVersion": "158.0.1",
        "userAgent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.1 Safari/537.36",
    });
    let error = check_firefox_capabilities(&chrome).unwrap_err();
    assert!(error.contains("chrome"), "{error}");
    assert!(
        !error.contains("158"),
        "a name mismatch must not read as a version failure: {error}"
    );

    for name in ["chromium", "msedge", "safari", "ladybird"] {
        let caps = serde_json::json!({"browserName": name, "browserVersion": "160.0"});
        assert!(check_firefox_capabilities(&caps).is_err(), "{name}");
    }

    let cases: [(Value, &[&str]); 8] = [
        (
            serde_json::json!({"browserName": "", "browserVersion": "160.0"}),
            &["reports no name"],
        ),
        (
            serde_json::json!({
                "browserName": "zen",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:149.0) Gecko/20100101 Firefox/149.0 Zen/1.0",
            }),
            &["Gecko 149", DOWNLOAD_LINK],
        ),
        (
            serde_json::json!({ "browserName": "zen", "userAgent": "Zen/1.15.9b" }),
            &["did not report a Gecko version"],
        ),
        (
            serde_json::json!({
                "browserName": "zen",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:16x.0) Gecko/20100101 Firefox/160.0",
            }),
            &["malformed Gecko version"],
        ),
        (
            serde_json::json!({
                "browserName": "zen",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/120.0",
            }),
            &["malformed Gecko version"],
        ),
        (
            serde_json::json!({
                "browserName": "zen",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0junk) Gecko/20100101 Firefox/160.0junk",
            }),
            &["malformed Gecko version"],
        ),
        (
            serde_json::json!({
                "browserName": "zen",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.9",
            }),
            &["malformed Gecko version"],
        ),
        (
            serde_json::json!({
                "browserName": "firefox",
                "browserVersion": "149.0",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.0 Zen/1.15.9b",
            }),
            &["Firefox 149.0"],
        ),
    ];
    for (caps, expected) in cases {
        let error = check_firefox_capabilities(&caps).unwrap_err();
        for &needle in expected {
            assert!(error.contains(needle), "{caps}: {error}");
        }
    }
}

#[test]
fn find_prefers_explicit_and_rejects_snap() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("firefox");
    write_bin(&bin);
    let on_path = find_firefox_with(None, Some(dir.path().into()), &[], &[]).unwrap();
    assert_eq!(on_path, bin);

    let other = dir.path().join("other");
    write_bin(&other);
    let got = find_firefox_with(other.to_str(), Some(dir.path().into()), &[], &[]).unwrap();
    assert_eq!(got, other);

    let e = find_firefox_with(Some("/snap/bin/firefox"), None, &[], &[]).unwrap_err();
    assert!(e.contains("Snap") && e.contains(DOWNLOAD_LINK), "{e}");
    assert!(find_firefox_with(None, None, &[], &[])
        .unwrap_err()
        .contains(DOWNLOAD_LINK));
}

#[test]
fn zen_install_paths_only_fall_back_behind_firefox() {
    let dir = tempfile::tempdir().unwrap();
    let path_dir = dir.path().join("path");
    let firefox_fixed = dir.path().join("fixed/firefox");
    let zen_fixed = dir.path().join("zen-fixed/zen");
    let zen_on_path = path_dir.join("zen");
    let firefox_on_path = path_dir.join("firefox");
    let zen_beta = path_dir.join("zen-beta");

    write_bin(&firefox_fixed);
    write_bin(&zen_fixed);
    let fixed = [firefox_fixed.to_str().unwrap()];
    assert_eq!(
        find_firefox_with(None, None, &fixed, std::slice::from_ref(&zen_fixed)).unwrap(),
        firefox_fixed,
        "a standard Firefox install still wins over a Zen GUI install"
    );

    std::fs::remove_file(&firefox_fixed).unwrap();
    assert_eq!(
        find_firefox_with(None, None, &fixed, std::slice::from_ref(&zen_fixed)).unwrap(),
        zen_fixed,
        "Zen's GUI install location is found without --executable-path"
    );

    write_bin(&zen_on_path);
    assert_eq!(
        find_firefox_with(
            None,
            Some(path_dir.clone().into()),
            &fixed,
            std::slice::from_ref(&zen_fixed)
        )
        .unwrap(),
        zen_on_path,
        "PATH order comes before fixed Zen locations"
    );

    write_bin(&firefox_on_path);
    assert_eq!(
        find_firefox_with(None, Some(path_dir.clone().into()), &[], &[]).unwrap(),
        firefox_on_path,
        "an installed Firefox on PATH still wins over Zen"
    );

    std::fs::remove_file(&zen_on_path).unwrap();
    write_bin(&zen_beta);
    assert_eq!(
        find_firefox_with(None, Some(path_dir.clone().into()), &[], &[]).unwrap(),
        firefox_on_path
    );
    std::fs::remove_file(&firefox_on_path).unwrap();
    assert_eq!(
        find_firefox_with(None, Some(path_dir.clone().into()), &[], &[]).unwrap(),
        zen_beta,
        "zen-beta is the last PATH fallback"
    );
    assert!(
        find_firefox_with(Some("/nonexistent/zen"), Some(path_dir.into()), &[], &[]).is_err(),
        "an explicit executable never falls back to Zen"
    );
}

#[cfg(unix)]
fn fake(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("fake-firefox");
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[cfg(unix)]
#[test]
fn launch_parses_url_and_drop_removes_profile() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake(
        dir.path(),
        "echo noise >&2\necho 'WebDriver BiDi listening on ws://127.0.0.1:4242' >&2\nexec sleep 30",
    );
    let p = FirefoxProcess::launch(&bin, &ok(), Duration::from_secs(10)).unwrap();
    assert_eq!(p.bidi_url, "ws://127.0.0.1:4242");
    let profile = p.profile_dir.clone();
    assert!(profile.join("user.js").exists());
    assert!(profile
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("agent-browser-firefox-"));
    drop(p);
    assert!(!profile.exists());
}

#[cfg(unix)]
#[test]
fn deadline_kills_child_removes_profile_and_reports_tail() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("profile-path");
    let body = format!(
        "echo 'boom on stderr' >&2\nprev=\nfor a in \"$@\"; do [ \"$prev\" = -profile ] && echo \"$a\" > '{}'; prev=\"$a\"; done\nexec sleep 30",
        log.display()
    );
    let bin = fake(dir.path(), &body);
    let e = FirefoxProcess::launch(&bin, &ok(), Duration::from_millis(800))
        .err()
        .unwrap();
    assert!(e.contains("boom on stderr"), "{e}");
    let profile = std::fs::read_to_string(&log).unwrap();
    assert!(!Path::new(profile.trim()).exists());
}

#[cfg(unix)]
#[test]
fn early_exit_fails_fast_with_tail() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake(dir.path(), "echo 'bad profile' >&2\nexit 3");
    let start = Instant::now();
    let e = FirefoxProcess::launch(&bin, &ok(), Duration::from_secs(20))
        .err()
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(e.contains("bad profile"), "{e}");
}

#[cfg(target_os = "macos")]
#[test]
fn firefox_teardown_preserves_the_group_until_retry_succeeds() {
    use crate::native::browser_process::leader_exited;

    let (mut process, mut helper) = FirefoxProcess::draining_for_test();
    let id = process.child.id();
    let first = process.kill();
    let second = process.kill();
    let reserved = leader_exited(id);
    helper.wait().unwrap();
    assert!(first.unwrap_err().contains("browser process group"));
    assert!(second.unwrap_err().contains("browser process group"));
    assert!(reserved.unwrap());
    process.kill().unwrap();
    assert_eq!(
        leader_exited(id).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn firefox_drop_attempts_terminal_group_cleanup_once() {
    const CHILD: &str = "AGENT_BROWSER_TEST_FIREFOX_DROP";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--nocapture",
                "--exact",
                "native::bidi::firefox::tests::firefox_drop_attempts_terminal_group_cleanup_once",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.matches("browser process group").count(),
            1,
            "{stderr}"
        );
        return;
    }
    let (process, mut helper) = FirefoxProcess::draining_for_test();
    let id = process.child.id();
    let profile = process.profile_dir.clone();
    drop(process);
    helper.wait().unwrap();
    assert!(!profile.exists());
    assert_eq!(
        crate::native::browser_process::leader_exited(id)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn firefox_failed_cleanup_includes_the_stderr_tail() {
    let (mut process, mut helper) = FirefoxProcess::draining_for_test();
    let error = process.failed_start("startup failed");
    drop(process);
    helper.wait().unwrap();
    assert!(error.contains("startup failed"), "{error}");
    assert!(error.contains("browser process group"), "{error}");
    assert!(error.contains("startup-error"), "{error}");
}

#[cfg(unix)]
#[test]
#[ignore = "requires FIREFOX_BIN"]
fn real_firefox_smoke() {
    let bin = std::env::var("FIREFOX_BIN").expect("FIREFOX_BIN");
    let p = FirefoxProcess::launch(Path::new(&bin), &ok(), Duration::from_secs(30)).unwrap();
    assert!(p.bidi_url.starts_with("ws://127.0.0.1:"), "{}", p.bidi_url);
    let profile = p.profile_dir.clone();
    drop(p);
    assert!(!profile.exists());
}
