use crate::color;
use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command, ExitStatus, Stdio};

const LAST_KNOWN_GOOD_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

pub fn get_browsers_dir() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".agent-browser")
        .join("browsers")
}

pub fn find_installed_chrome() -> Option<PathBuf> {
    let browsers_dir = get_browsers_dir();
    let debug = std::env::var("AGENT_BROWSER_DEBUG").is_ok();

    if debug {
        let _ = writeln!(
            io::stderr(),
            "[chrome-search] home_dir={:?} browsers_dir={}",
            std::env::home_dir(),
            browsers_dir.display()
        );
    }

    if !browsers_dir.exists() {
        if debug {
            let _ = writeln!(io::stderr(), "[chrome-search] browsers_dir does not exist");
        }
        return None;
    }

    let entries = match fs::read_dir(&browsers_dir) {
        Ok(entries) => entries,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "Warning: cannot read Chrome cache directory {}: {}",
                browsers_dir.display(),
                e
            );
            return None;
        }
    };

    let mut versions: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let matches = e
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("chrome-"));
            if debug {
                let _ = writeln!(
                    io::stderr(),
                    "[chrome-search] entry {:?} matches={}",
                    e.file_name(),
                    matches
                );
            }
            matches
        })
        .collect();

    versions.sort_by(|a, b| compare_chrome_dir_names(&a.file_name(), &b.file_name()));

    for entry in versions {
        let dir = entry.path();
        if let Some(bin) = chrome_binary_in_dir(&dir) {
            let exists = bin.exists();
            if debug {
                let _ = writeln!(
                    io::stderr(),
                    "[chrome-search] candidate {} exists={}",
                    bin.display(),
                    exists
                );
            }
            if exists {
                return Some(bin);
            }
        } else if debug {
            let _ = writeln!(
                io::stderr(),
                "[chrome-search] no binary found in {}",
                dir.display()
            );
        }
    }

    if debug {
        let _ = writeln!(io::stderr(), "[chrome-search] no installed Chrome found");
    }
    None
}

/// Splits a `chrome-<version>` cache directory name into its numeric version
/// segments, or `None` when the name is not a dotted Chrome version.
fn chrome_version_segments(name: &OsStr) -> Option<Vec<u64>> {
    name.to_str()?
        .strip_prefix("chrome-")?
        .split('.')
        .map(|segment| segment.parse::<u64>().ok())
        .collect()
}

/// Orders installed Chrome cache directories newest build first, so the first
/// entry that holds a Chrome binary is the build to launch.
///
/// The version segments compare as numbers, one segment at a time, so
/// `chrome-158.0.8127.107` ranks above `chrome-158.0.8127.91` and
/// `chrome-100.0.4896.60` above `chrome-99.0.4844.51`. Comparing the directory
/// names as text gets both backwards, because `9` sorts above `1`. A name that
/// is not a dotted version sorts after every version, in reverse text order as
/// before.
fn compare_chrome_dir_names(a: &OsStr, b: &OsStr) -> Ordering {
    match (chrome_version_segments(a), chrome_version_segments(b)) {
        (Some(a_segments), Some(b_segments)) => b_segments.cmp(&a_segments).then_with(|| b.cmp(a)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => b.cmp(a),
    }
}

fn chrome_binary_in_dir(dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let app =
            dir.join("Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing");
        if app.exists() {
            return Some(app);
        }
        let inner = dir.join("chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing");
        if inner.exists() {
            return Some(inner);
        }
        let inner_x64 = dir.join(
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        );
        if inner_x64.exists() {
            return Some(inner_x64);
        }
        None
    }

    #[cfg(target_os = "linux")]
    {
        linux_chrome_binary_in_dir(dir)
    }

    #[cfg(target_os = "windows")]
    {
        let bin = dir.join("chrome.exe");
        if bin.exists() {
            return Some(bin);
        }
        let inner = dir.join("chrome-win64/chrome.exe");
        if inner.exists() {
            return Some(inner);
        }
        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_chrome_binary_in_dir(dir: &Path) -> Option<PathBuf> {
    for rel in [
        "chrome",
        "chrome-linux64/chrome",
        "chrome-linux-arm64/chrome",
    ] {
        let candidate = dir.join(rel);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

fn platform_key_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("mac-arm64"),
        ("macos", "x86_64") => Some("mac-x64"),
        ("linux", "x86_64") => Some("linux64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("windows", "x86_64") => Some("win64"),
        _ => None,
    }
}

fn check_install_platform(os: &str, arch: &str) -> Result<&'static str, String> {
    platform_key_for(os, arch).ok_or_else(|| {
        format!(
            "Chrome for Testing does not provide builds for {}/{}.",
            os, arch
        )
    })
}

fn platform_key() -> &'static str {
    platform_key_for(std::env::consts::OS, std::env::consts::ARCH)
        .expect("Unsupported platform for Chrome for Testing download")
}

#[cfg(any(target_os = "macos", test))]
fn validate_macos_version(version: &str) -> Result<(), String> {
    let parts = version.split('.').collect::<Vec<_>>();
    let parts = parts
        .iter()
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(());
            }
            part.parse::<u32>().map_err(|_| ())
        })
        .collect::<Result<Vec<_>, _>>()
        .ok()
        .filter(|parts| matches!(parts.len(), 2 | 3))
        .ok_or_else(|| {
            format!(
                "Could not parse macOS version `{}`. Expected a numeric version such as 13.0.0.",
                version
            )
        })?;

    if parts[0] < 13 {
        return Err(format!(
            "Chrome installation requires macOS 13 or newer; detected macOS {}. Update macOS or install Chrome manually from https://www.google.com/chrome/.",
            version
        ));
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn check_macos_version() -> Result<(), String> {
    let output = Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .map_err(|e| {
            format!(
                "Could not run `sw_vers -productVersion`: {}. Ensure macOS system utilities are available.",
                e
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", stderr.trim())
        };
        return Err(format!(
            "`sw_vers -productVersion` failed with {}{}. Ensure it succeeds to detect the macOS version.",
            output.status, detail
        ));
    }

    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    if version.is_empty() {
        return Err(
            "`sw_vers -productVersion` returned no version. Ensure it prints a version such as 13.0.0."
                .to_string(),
        );
    }

    validate_macos_version(version)
}

async fn fetch_download_url() -> Result<(String, String), String> {
    #[cfg(target_os = "macos")]
    check_macos_version()?;

    let client = http_client()?;
    let resp = client
        .get(LAST_KNOWN_GOOD_URL)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch version info: {}", format_reqwest_error(&e)))?;

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse version info: {}", e))?;

    let channel = body
        .get("channels")
        .and_then(|c| c.get("Stable"))
        .ok_or("No Stable channel found in version info")?;

    let version = channel
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or("No version string found")?
        .to_string();

    let platform = platform_key();

    let url = channel
        .get("downloads")
        .and_then(|d| d.get("chrome"))
        .and_then(|c| c.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|entry| {
                if entry.get("platform")?.as_str()? == platform {
                    Some(entry.get("url")?.as_str()?.to_string())
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| format!("No download URL found for platform: {}", platform))?;

    Ok((version, url))
}

fn format_reqwest_error(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        msg.push_str(&format!(": {}", cause));
        source = std::error::Error::source(cause);
    }
    msg
}

fn http_client() -> Result<reqwest::Client, String> {
    crate::tls::apply_to_reqwest(reqwest::Client::builder(), &crate::tls::process_options())?
        .user_agent(format!("agent-browser/{}", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(120))
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", format_reqwest_error(&e)))
}

async fn download_bytes(url: &str) -> Result<Vec<u8>, String> {
    let client = http_client()?;
    let max_retries = 3;
    let mut last_err = String::new();

    for attempt in 0..max_retries {
        if attempt > 0 {
            eprintln!(
                "  Retrying download (attempt {}/{})",
                attempt + 1,
                max_retries
            );
            tokio::time::sleep(std::time::Duration::from_secs(1 << attempt)).await;
        }

        let resp = match client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("Download failed: {}", format_reqwest_error(&e));
                if e.is_connect() || e.is_timeout() {
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = resp.status();
        if !status.is_success() {
            last_err = format!(
                "Download failed: server returned HTTP {} for {}",
                status, url
            );
            if status.is_server_error() {
                continue;
            }
            return Err(last_err);
        }

        let total = resp.content_length();
        let mut bytes = Vec::new();
        let mut stream = resp;
        let mut downloaded: u64 = 0;
        let mut last_pct: u64 = 0;

        let mut chunk_err = None;
        loop {
            let chunk = stream
                .chunk()
                .await
                .map_err(|e| format!("Download error: {}", format_reqwest_error(&e)));
            match chunk {
                Ok(Some(data)) => {
                    downloaded += data.len() as u64;
                    bytes.extend_from_slice(&data);

                    if let Some(total) = total {
                        let pct = (downloaded * 100) / total;
                        if pct >= last_pct + 5 {
                            last_pct = pct;
                            let mb = downloaded as f64 / 1_048_576.0;
                            let total_mb = total as f64 / 1_048_576.0;
                            eprint!("\r  {:.0}/{:.0} MB ({pct}%)", mb, total_mb);
                            let _ = io::stderr().flush();
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    chunk_err = Some(e);
                    break;
                }
            }
        }

        eprintln!();

        if let Some(e) = chunk_err {
            last_err = e;
            continue;
        }

        return Ok(bytes);
    }

    Err(last_err)
}

fn extract_zip(bytes: Vec<u8>, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("Failed to create directory: {}", e))?;

    let cursor = io::Cursor::new(bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|e| format!("Failed to read zip archive: {}", e))?;

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry: {}", e))?;

        let enclosed = match file.enclosed_name() {
            Some(name) => name.to_owned(),
            None => continue,
        };
        let raw_name = enclosed.to_string_lossy().to_string();
        // Strip the top-level "chrome-<platform>/" directory from zip entries.
        // On Windows, enclosed_name() normalizes paths to backslashes, so we
        // must split on either separator.
        let rel_path = raw_name
            .strip_prefix("chrome-")
            .and_then(|s| s.find(['/', '\\']).map(|i| &s[i + 1..]))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or(raw_name.clone());

        if rel_path.is_empty() {
            continue;
        }

        let out_path = dest.join(&rel_path);

        // Defense-in-depth: ensure the resolved path is inside dest
        if !out_path.starts_with(dest) {
            continue;
        }

        if file.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed to create dir {}: {}", out_path.display(), e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("Failed to create parent dir {}: {}", parent.display(), e)
                })?;
            }
            let mut out_file = fs::File::create(&out_path)
                .map_err(|e| format!("Failed to create file {}: {}", out_path.display(), e))?;
            io::copy(&mut file, &mut out_file)
                .map_err(|e| format!("Failed to write {}: {}", out_path.display(), e))?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some(mode) = file.unix_mode() {
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }

    Ok(())
}

pub fn run_install(with_deps: bool) {
    if let Err(msg) = check_install_platform(std::env::consts::OS, std::env::consts::ARCH) {
        eprintln!("{} {}", color::error_indicator(), msg);
        exit(1);
    }

    let is_linux = cfg!(target_os = "linux");

    if is_linux {
        if with_deps {
            install_linux_deps();
        } else {
            println!(
                "{} Linux detected. If browser fails to launch, run:",
                color::warning_indicator()
            );
            println!("  agent-browser install --with-deps");
            println!();
        }
    }

    println!("{}", color::cyan("Installing Chrome..."));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!(
                "{} Failed to create runtime: {}",
                color::error_indicator(),
                e
            );
            exit(1);
        });

    let (version, url) = match rt.block_on(fetch_download_url()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{} {}", color::error_indicator(), e);
            exit(1);
        }
    };

    let dest = get_browsers_dir().join(format!("chrome-{}", version));

    if let Some(bin) = chrome_binary_in_dir(&dest) {
        if bin.exists() {
            println!(
                "{} Chrome {} is already installed",
                color::success_indicator(),
                version
            );
            return;
        }
    }

    println!("  Downloading Chrome {} for {}", version, platform_key());
    println!("  {}", url);

    let bytes = match rt.block_on(download_bytes(&url)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{} {}", color::error_indicator(), e);
            exit(1);
        }
    };

    match extract_zip(bytes, &dest) {
        Ok(()) => {
            println!(
                "{} Chrome {} installed successfully",
                color::success_indicator(),
                version
            );
            println!("  Location: {}", dest.display());

            if is_linux && !with_deps {
                println!();
                println!(
                    "{} If you see \"shared library\" errors when running, use:",
                    color::yellow("Note:")
                );
                println!("  agent-browser install --with-deps");
            }
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&dest);
            eprintln!("{} {}", color::error_indicator(), e);
            exit(1);
        }
    }
}

fn install_status_result(status: io::Result<ExitStatus>) -> Result<(), String> {
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!(
            "dependency install command failed with exit code {}",
            s.code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        )),
        Err(e) => Err(format!("could not run install command: {}", e)),
    }
}

fn report_install_status(status: io::Result<ExitStatus>) {
    match install_status_result(status) {
        Ok(()) => {
            println!(
                "{} System dependencies installed",
                color::success_indicator()
            )
        }
        Err(e) => {
            eprintln!(
                "{} Failed to install system dependencies: {}",
                color::error_indicator(),
                e
            );
            eprintln!("  Install the missing packages manually or retry with a supported package manager.");
            exit(1);
        }
    }
}

fn apt_dependency_specs() -> Vec<(&'static str, Option<&'static str>)> {
    vec![
        ("libxcb-shm0", None),
        ("libx11-xcb1", None),
        ("libx11-6", None),
        ("libxcb1", None),
        ("libxext6", None),
        ("libxrandr2", None),
        ("libxcomposite1", None),
        ("libxcursor1", None),
        ("libxdamage1", None),
        ("libxfixes3", None),
        ("libxi6", None),
        ("libgtk-3-0", Some("libgtk-3-0t64")),
        ("libpangocairo-1.0-0", Some("libpangocairo-1.0-0t64")),
        ("libpango-1.0-0", Some("libpango-1.0-0t64")),
        ("libatk1.0-0", Some("libatk1.0-0t64")),
        ("libcairo-gobject2", Some("libcairo-gobject2t64")),
        ("libcairo2", Some("libcairo2t64")),
        ("libgdk-pixbuf-2.0-0", Some("libgdk-pixbuf-2.0-0t64")),
        ("libxrender1", None),
        ("libasound2", Some("libasound2t64")),
        ("libfreetype6", None),
        ("libfontconfig1", None),
        ("libdbus-1-3", Some("libdbus-1-3t64")),
        ("libnss3", None),
        ("libnss3-tools", None),
        ("libnspr4", None),
        ("libatk-bridge2.0-0", Some("libatk-bridge2.0-0t64")),
        ("libdrm2", None),
        ("libxkbcommon0", None),
        ("libatspi2.0-0", Some("libatspi2.0-0t64")),
        ("libcups2", Some("libcups2t64")),
        ("libxshmfence1", None),
        ("libgbm1", None),
        // Fonts: without actual font files, pages render with missing glyphs
        // (tofu). This is especially visible for CJK and emoji characters.
        ("fonts-noto-color-emoji", None),
        ("fonts-noto-cjk", None),
        ("fonts-freefont-ttf", None),
    ]
}

fn resolve_apt_deps_with<F>(mut package_exists: F) -> Vec<&'static str>
where
    F: FnMut(&str) -> bool,
{
    apt_dependency_specs()
        .into_iter()
        .map(|(base, t64_variant)| {
            if let Some(t64) = t64_variant {
                if package_exists(t64) {
                    return t64;
                }
            }
            base
        })
        .collect()
}

fn resolve_apt_deps() -> Vec<&'static str> {
    resolve_apt_deps_with(package_exists_apt)
}

fn dnf_dependencies() -> Vec<&'static str> {
    vec![
        "nss",
        "nss-tools",
        "nspr",
        "atk",
        "at-spi2-atk",
        "cups-libs",
        "libdrm",
        "libXcomposite",
        "libXdamage",
        "libXrandr",
        "mesa-libgbm",
        "pango",
        "alsa-lib",
        "libxkbcommon",
        "libxcb",
        "libX11-xcb",
        "libX11",
        "libXext",
        "libXcursor",
        "libXfixes",
        "libXi",
        "gtk3",
        "cairo-gobject",
        "google-noto-cjk-fonts",
        "google-noto-emoji-color-fonts",
        "liberation-fonts",
    ]
}

fn yum_dependencies() -> Vec<&'static str> {
    vec![
        "nss",
        "nss-tools",
        "nspr",
        "atk",
        "at-spi2-atk",
        "cups-libs",
        "libdrm",
        "libXcomposite",
        "libXdamage",
        "libXrandr",
        "mesa-libgbm",
        "pango",
        "alsa-lib",
        "libxkbcommon",
        "google-noto-cjk-fonts",
        "liberation-fonts",
    ]
}

fn install_linux_deps() {
    println!("{}", color::cyan("Installing system dependencies..."));

    let (pkg_mgr, deps) = if which_exists("apt-get") {
        // Run apt-get update before resolving t64 package variants. Fresh
        // sandbox images may have no local package index yet, which would
        // make apt-cache miss packages that are actually available.
        println!("Running: {}apt-get update", privilege_prefix());
        let update_status =
            privileged_command("apt-get").and_then(|mut command| command.arg("update").status());

        match update_status {
            Ok(s) if !s.success() => {
                eprintln!(
                    "{} apt-get update failed. Continuing with existing package lists.",
                    color::warning_indicator()
                );
            }
            Err(e) => {
                eprintln!(
                    "{} Could not run apt-get update: {}",
                    color::warning_indicator(),
                    e
                );
            }
            _ => {}
        }

        // On Ubuntu 24.04+, many libraries were renamed with a t64 suffix as
        // part of the 64-bit time_t transition. Using the old names can cause
        // apt to propose removing packages or fail on images where only the
        // t64 package exists.
        ("apt-get", resolve_apt_deps())
    } else if which_exists("dnf") {
        ("dnf", dnf_dependencies())
    } else if which_exists("yum") {
        ("yum", yum_dependencies())
    } else {
        eprintln!(
            "{} No supported package manager found (apt-get, dnf, or yum)",
            color::error_indicator()
        );
        exit(1);
    };

    if pkg_mgr == "apt-get" {
        // Simulate the install first to detect if apt would remove any
        // packages. This prevents the catastrophic scenario where installing
        // these libraries triggers removal of hundreds of system packages
        // due to dependency conflicts (e.g. on Ubuntu 24.04 with the
        // t64 transition).
        println!("Checking for conflicts...");
        let sim_output = privileged_command("apt-get")
            .and_then(|mut command| command.args(["install", "--simulate"]).args(&deps).output());

        match sim_output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let combined = format!("{}\n{}", stdout, stderr);

                if !output.status.success() {
                    eprintln!(
                        "{} Aborting: apt could not install the required browser dependencies.",
                        color::error_indicator()
                    );
                    if !stdout.trim().is_empty() {
                        eprintln!("{}", stdout.trim());
                    }
                    if !stderr.trim().is_empty() {
                        eprintln!("{}", stderr.trim());
                    }
                    eprintln!();
                    eprintln!("  To install dependencies manually, run:");
                    eprintln!(
                        "    {}apt-get install {}",
                        privilege_prefix(),
                        deps.join(" ")
                    );
                    exit(1);
                }

                // Count packages that would be removed
                let removals: Vec<&str> = combined
                    .lines()
                    .filter(|line| line.starts_with("Remv "))
                    .collect();

                if !removals.is_empty() {
                    eprintln!(
                        "{} Aborting: apt would remove {} package(s) to install these dependencies.",
                        color::error_indicator(),
                        removals.len()
                    );
                    eprintln!(
                        "  This usually means some package names have changed on your system"
                    );
                    eprintln!("  (e.g. Ubuntu 24.04 renamed libraries with a t64 suffix).");
                    eprintln!();
                    eprintln!("  Packages that would be removed:");
                    for line in removals.iter().take(20) {
                        eprintln!("    {}", line);
                    }
                    if removals.len() > 20 {
                        eprintln!("    ... and {} more", removals.len() - 20);
                    }
                    eprintln!();
                    eprintln!("  To install dependencies manually, run:");
                    eprintln!(
                        "    {}apt-get install {}",
                        privilege_prefix(),
                        deps.join(" ")
                    );
                    eprintln!();
                    eprintln!("  Review the apt output carefully before confirming.");
                    exit(1);
                }
            }
            Err(e) => {
                eprintln!(
                    "{} Could not simulate install ({}). Proceeding with caution.",
                    color::warning_indicator(),
                    e
                );
            }
        }

        // Safe to proceed: no removals detected
        let install_cmd = format!(
            "{}apt-get install -y {}",
            privilege_prefix(),
            deps.join(" ")
        );
        println!("Running: {}", install_cmd);
        let status = privileged_command("apt-get")
            .and_then(|mut command| command.args(["install", "-y"]).args(&deps).status());

        report_install_status(status);
    } else {
        // dnf / yum path — these package managers do not remove packages
        // during install, so the simulate-first guard is not needed.
        let install_cmd = format!(
            "{}{} install -y {}",
            privilege_prefix(),
            pkg_mgr,
            deps.join(" ")
        );
        println!("Running: {}", install_cmd);
        let status = privileged_command(pkg_mgr)
            .and_then(|mut command| command.args(["install", "-y"]).args(&deps).status());

        report_install_status(status);
    }
}

fn privilege_prefix() -> &'static str {
    if is_root() {
        ""
    } else {
        "sudo "
    }
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn privileged_command(pkg_mgr: &str) -> io::Result<Command> {
    let running_as_root = is_root();
    privileged_command_with(
        running_as_root,
        running_as_root || which_exists("sudo"),
        pkg_mgr,
    )
}

fn privileged_command_with(is_root: bool, has_sudo: bool, pkg_mgr: &str) -> io::Result<Command> {
    if is_root {
        return Ok(Command::new(pkg_mgr));
    }
    if has_sudo {
        let mut command = Command::new("sudo");
        command.arg(pkg_mgr);
        return Ok(command);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "installing system dependencies requires root privileges or sudo",
    ))
}

fn which_exists(cmd: &str) -> bool {
    #[cfg(unix)]
    {
        Command::new("which")
            .arg(cmd)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        Command::new("where")
            .arg(cmd)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

fn package_exists_apt(pkg: &str) -> bool {
    Command::new("apt-cache")
        .arg("show")
        .arg(pkg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests;
