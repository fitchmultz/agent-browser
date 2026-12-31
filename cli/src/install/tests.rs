use super::*;
use crate::native::test_wire::{spawn_scripted_http, HttpReply};

#[test]
fn chrome_dir_names_sort_newest_numeric_version_first() {
    let mut dirs = [
        "chrome-99.0.4844.51",
        "chrome-158.0.8127.91",
        "chrome-unknown",
        "chrome-158.0.8127",
        "chrome-100.0.4896.60",
        "chrome-",
        "chrome-158.0.8127.107",
    ];
    dirs.sort_by(|a, b| compare_chrome_dir_names(OsStr::new(a), OsStr::new(b)));
    assert_eq!(
        dirs,
        [
            "chrome-158.0.8127.107",
            "chrome-158.0.8127.91",
            "chrome-158.0.8127",
            "chrome-100.0.4896.60",
            "chrome-99.0.4844.51",
            "chrome-unknown",
            "chrome-",
        ]
    );
}

#[test]
fn validate_macos_version_checks_minimum_and_rejects_malformed_versions() {
    assert!(validate_macos_version("12.7.6")
        .unwrap_err()
        .contains("13 or newer"));
    for version in ["13.0.0", "26.1"] {
        assert!(validate_macos_version(version).is_ok(), "{version}");
    }
    for malformed in ["", "15.", ".4", "15.4.1.2", "not.a.version"] {
        assert!(validate_macos_version(malformed)
            .unwrap_err()
            .contains("Could not parse macOS version"));
    }
}

#[test]
fn resolve_apt_deps_selects_available_package_names() {
    for has_t64 in [true, false] {
        let deps = resolve_apt_deps_with(|pkg| {
            has_t64 && matches!(pkg, "libasound2t64" | "libgtk-3-0t64")
        });
        for (base, t64) in [
            ("libasound2", "libasound2t64"),
            ("libgtk-3-0", "libgtk-3-0t64"),
        ] {
            assert_eq!(deps.contains(&base), !has_t64, "{base}");
            assert_eq!(deps.contains(&t64), has_t64, "{t64}");
        }
        assert!(deps.contains(&"libnss3"));
        assert!(deps.contains(&"libnss3-tools"));
    }
}

#[test]
fn rpm_dependencies_include_certutil() {
    assert!(dnf_dependencies().contains(&"nss-tools"));
    assert!(yum_dependencies().contains(&"nss-tools"));
}

#[test]
fn dependency_install_command_selects_privilege_method() {
    let command = privileged_command_with(true, false, "apt-get").unwrap();
    assert_eq!(command.get_program(), "apt-get");
    assert_eq!(command.get_args().count(), 0);

    let command = privileged_command_with(false, true, "dnf").unwrap();
    assert_eq!(command.get_program(), "sudo");
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["dnf"]);

    let error = privileged_command_with(false, false, "apt-get").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("root privileges or sudo"));
}

#[test]
fn install_status_result_distinguishes_failed_exit_and_spawn_failure() {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let err = install_status_result(Ok(ExitStatus::from_raw(1 << 8))).unwrap_err();
        assert!(err.contains("dependency install command failed"));
    }
    let err = install_status_result(Err(io::Error::new(io::ErrorKind::NotFound, "missing sudo")))
        .unwrap_err();
    assert!(err.contains("could not run install command"));
}

#[tokio::test]
async fn download_bytes_sends_user_agent_and_returns_body() {
    let server = spawn_scripted_http([HttpReply::json("fake-zip-content")]).await;
    let url = format!("http://127.0.0.1:{}/test.zip", server.port);
    assert_eq!(download_bytes(&url).await.unwrap(), b"fake-zip-content");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("user-agent"),
        Some(concat!("agent-browser/", env!("CARGO_PKG_VERSION")))
    );
}

#[tokio::test]
async fn download_bytes_does_not_retry_client_errors() {
    let server = spawn_scripted_http([HttpReply::status("404 Not Found", "")]).await;
    let url = format!("http://127.0.0.1:{}/test.zip", server.port);
    assert!(download_bytes(&url).await.unwrap_err().contains("HTTP 404"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn download_bytes_recovers_from_server_errors() {
    let server = spawn_scripted_http([
        HttpReply::status("500 Internal Server Error", ""),
        HttpReply::status("500 Internal Server Error", ""),
        HttpReply::json("ok-data"),
    ])
    .await;
    let url = format!("http://127.0.0.1:{}/test.zip", server.port);
    assert_eq!(download_bytes(&url).await.unwrap(), b"ok-data");
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn download_bytes_gives_up_after_max_retries() {
    let server =
        spawn_scripted_http((0..3).map(|_| HttpReply::status("500 Internal Server Error", "")))
            .await;
    let url = format!("http://127.0.0.1:{}/test.zip", server.port);
    assert!(download_bytes(&url).await.unwrap_err().contains("HTTP 500"));
    assert_eq!(server.requests().len(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn download_bytes_connection_refused_includes_details() {
    // Reserve the port without listening so another test cannot claim it.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}/test.zip", socket.local_addr().unwrap());
    let err = download_bytes(&url).await.unwrap_err();
    let os_marker = format!("(os error {})", libc::ECONNREFUSED);
    assert!(err.contains(&os_marker), "{err}");
}

#[test]
fn check_install_platform_selects_chrome_download_key() {
    for (os, arch, key) in [
        ("macos", "aarch64", "mac-arm64"),
        ("linux", "x86_64", "linux64"),
        ("linux", "aarch64", "linux-arm64"),
    ] {
        assert_eq!(check_install_platform(os, arch).unwrap(), key);
    }
    assert!(check_install_platform("linux", "riscv64")
        .unwrap_err()
        .contains("linux/riscv64"));
}

#[test]
fn linux_chrome_binary_in_dir_finds_arm64_x64_and_flat_layouts() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(linux_chrome_binary_in_dir(dir.path()), None);

    for rel in [
        "chrome",
        "chrome-linux64/chrome",
        "chrome-linux-arm64/chrome",
    ] {
        let bin = dir.path().join(rel);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"").unwrap();
        assert_eq!(linux_chrome_binary_in_dir(dir.path()), Some(bin.clone()));
        fs::remove_file(bin).unwrap();
    }
}
