use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

#[cfg(not(windows))]
pub(crate) use crate::native::browser_process::GroupChild as Child;
use crate::native::browser_process::ProcessState;
use crate::native::cdp::chrome::LaunchOptions;
#[cfg(windows)]
pub(crate) use crate::native::cdp::windows_process::Child;
use crate::session_settings::Connection;

const DOWNLOAD_LINK: &str = "https://www.mozilla.org/firefox/new/";
const MIN_MAJOR: u32 = 150;
const STDERR_TAIL_LINES: usize = 40;
const BIDI_PREFIX: &str = "WebDriver BiDi listening on ";
const FIXED_PATHS: &[&str] = &[
    "/Applications/Firefox.app/Contents/MacOS/firefox",
    r"C:\Program Files\Mozilla Firefox\firefox.exe",
    "/usr/lib/firefox/firefox",
    "/opt/firefox/firefox",
];

/// An owned Firefox child, its temp profile and its stderr tail. Dropping it
/// kills the process tree and deletes the profile.
pub struct FirefoxProcess {
    child: Child,
    pub bidi_url: String,
    pub profile_dir: PathBuf,
    tail: Arc<Mutex<VecDeque<String>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    finished: bool,
}

/// Rejects options a Firefox session cannot honour, for the connection it would use.
pub fn validate_firefox_options(
    options: &LaunchOptions,
    connection: &Connection,
) -> Result<(), String> {
    let attached = matches!(connection, Connection::Cdp(_));
    let unsupported = |flag: &str| {
        Err(if attached {
            format!("{flag} is not supported when attaching to Firefox")
        } else {
            format!("{flag} is not supported with --engine firefox")
        })
    };
    if matches!(connection, Connection::AutoConnect) {
        return unsupported("--auto-connect");
    }
    if matches!(connection, Connection::Provider(_)) {
        return unsupported("--provider");
    }
    if options.extensions.as_ref().is_some_and(|e| !e.is_empty()) {
        return unsupported("--extension");
    }
    if options.profile.is_some() {
        return unsupported("--profile");
    }
    if !options.args.is_empty() {
        return unsupported("--args");
    }
    if options.allow_file_access {
        return unsupported("--allow-file-access");
    }
    if options.webgpu {
        return unsupported("--webgpu");
    }
    if options.ca_cert.is_some() {
        return unsupported("--ca-cert");
    }
    if let Some(proxy) = options.proxy.as_deref() {
        super::session::proxy_capability(proxy, None)?;
    }
    Ok(())
}

/// Rejects launch features, init scripts and launch-mutator plugins, which Firefox does not apply.
pub fn validate_firefox_settings(
    enable_features: &[String],
    init_scripts: &[String],
    plugins: &[crate::plugins::PluginConfig],
) -> Result<(), String> {
    let unsupported = |flag: &str| Err(format!("{flag} is not supported with --engine firefox"));
    if !enable_features.is_empty() {
        return unsupported("--enable");
    }
    if !init_scripts.is_empty() {
        return unsupported("--init-script");
    }
    if !crate::plugins::resolved_plugins_with_capability(
        plugins,
        crate::plugins::CAPABILITY_LAUNCH_MUTATE,
    )
    .is_empty()
    {
        return unsupported("launch-mutator plugins");
    }
    Ok(())
}

/// Locates Firefox: `explicit`, then `AGENT_BROWSER_EXECUTABLE_PATH`, `PATH`, then standard install paths.
/// Zen Browser, a Gecko fork, is only a fallback: an installed Firefox still
/// wins, and an explicit executable is never treated as a fallback.
pub fn find_firefox(explicit: Option<&str>) -> Result<PathBuf, String> {
    let env = std::env::var("AGENT_BROWSER_EXECUTABLE_PATH").ok();
    let explicit = explicit.or(env.as_deref()).filter(|p| !p.is_empty());
    find_firefox_with(
        explicit,
        std::env::var_os("PATH"),
        FIXED_PATHS,
        &zen_fixed_paths(),
    )
}

fn find_firefox_with(
    explicit: Option<&str>,
    path: Option<OsString>,
    fixed: &[&str],
    zen_fixed: &[PathBuf],
) -> Result<PathBuf, String> {
    let exe = if cfg!(windows) {
        "firefox.exe"
    } else {
        "firefox"
    };
    let found = match explicit {
        Some(p) if Path::new(p).is_file() || is_snap(Path::new(p)) => PathBuf::from(p),
        Some(p) => {
            return Err(format!("engine_not_installed: Firefox executable not found at {p}"))
        }
        None => path
            .iter()
            .flat_map(std::env::split_paths)
            .map(|d| d.join(exe))
            .chain(fixed.iter().map(PathBuf::from))
            .find(|p| p.is_file())
            .or_else(|| zen_executable(path, zen_fixed))
            .ok_or_else(|| {
                format!("engine_not_installed: Firefox not found. Install Firefox {MIN_MAJOR}+ from {DOWNLOAD_LINK} or pass --executable-path")
            })?,
    };
    if is_snap(&found) {
        return Err(format!(
            "engine_unsupported_version: Snap-packaged Firefox cannot use temporary profiles. Install the Mozilla tarball from {DOWNLOAD_LINK} and pass --executable-path"
        ));
    }
    Ok(found)
}

/// A Zen Browser install: PATH first, then its standard GUI locations.
fn zen_executable(path: Option<OsString>, fixed: &[PathBuf]) -> Option<PathBuf> {
    path.iter()
        .flat_map(std::env::split_paths)
        .find_map(|dir| zen_on_path(&dir))
        .or_else(|| fixed.iter().find(|p| p.is_file()).cloned())
}

/// Where GUI installers put Zen Browser on each platform.
fn zen_fixed_paths() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut paths: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let mut apps = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::var_os("HOME") {
            apps.push(PathBuf::from(home).join("Applications"));
        }
        for app in apps {
            paths.push(app.join("Zen Browser.app/Contents/MacOS/zen"));
            paths.push(app.join("Zen.app/Contents/MacOS/zen"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        paths.extend(
            [
                "/usr/bin/zen-browser",
                "/usr/bin/zen",
                "/opt/zen/zen",
                "/var/lib/flatpak/exports/bin/app.zen_browser.zen",
            ]
            .map(PathBuf::from),
        );
    }
    #[cfg(windows)]
    {
        paths.push(PathBuf::from(r"C:\Program Files\Zen Browser\zen.exe"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths.push(PathBuf::from(local).join(r"Zen Browser\zen.exe"));
        }
    }
    paths
}

/// A Zen Browser install next to the PATH entries Firefox was looked up in.
fn zen_on_path(dir: &Path) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["zen.exe", "zen-beta.exe"]
    } else {
        &["zen", "zen-beta"]
    };
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

fn is_snap(p: &Path) -> bool {
    let snap = |p: &Path| p.starts_with("/snap") || p.file_name().is_some_and(|n| n == "snap");
    snap(p) || std::fs::canonicalize(p).is_ok_and(|c| snap(&c))
}

/// Extracts the URL from a `WebDriver BiDi listening on ws://...` stderr line.
pub fn parse_bidi_url(line: &str) -> Option<String> {
    let url = line.trim().strip_prefix(BIDI_PREFIX)?.trim();
    url.starts_with("ws://").then(|| url.to_string())
}

/// Fails unless `version` (the BiDi `browserVersion`) is Firefox 150 or newer.
pub fn check_firefox_version(version: &str) -> Result<(), String> {
    match version
        .split('.')
        .next()
        .and_then(|m| m.parse::<u32>().ok())
    {
        Some(m) if m >= MIN_MAJOR => Ok(()),
        _ => Err(firefox_version_error(version)),
    }
}

fn firefox_version_error(version: &str) -> String {
    format!(
        "engine_unsupported_version: Firefox {version} is not supported, need {MIN_MAJOR} or newer. Download it from {DOWNLOAD_LINK}"
    )
}

fn gecko_version_error(reported: u32) -> String {
    format!(
        "engine_unsupported_version: Zen Browser (Gecko {reported}) is not supported, need Gecko {MIN_MAJOR} or newer. Download Firefox from {DOWNLOAD_LINK}"
    )
}

fn gecko_version_missing_error() -> String {
    format!(
        "engine_unsupported_version: Zen Browser did not report a Gecko version, need Gecko {MIN_MAJOR} or newer. Download Firefox from {DOWNLOAD_LINK}"
    )
}

fn gecko_version_malformed_error() -> String {
    format!(
        "engine_unsupported_version: Zen Browser reported a malformed Gecko version, need Gecko {MIN_MAJOR} or newer. Download Firefox from {DOWNLOAD_LINK}"
    )
}

/// Fails unless the `session.new` capabilities describe a supported Gecko
/// browser.
///
/// A reported `browserName` must name Firefox or Zen Browser; any other name is rejected before
/// the version is read, so a Chrome build reporting a high version cannot pass for Firefox.
/// Firefox is gated on `browserVersion`. Zen Browser reports its own release version there, so a
/// recognized Zen build is gated on the Gecko version in its user agent instead (#2793). Zen is
/// recognized only through `browserName`: a user agent is page data and never relabels Firefox as
/// Zen. A missing or empty name falls back to browsers whose user agent names Firefox or Gecko;
/// missing, malformed or conflicting Gecko evidence fails closed.
pub fn check_firefox_capabilities(capabilities: &Value) -> Result<(), String> {
    let browser_name = capabilities
        .get("browserName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !browser_name.is_empty() {
        if is_zen_name(browser_name) {
            return check_zen_capabilities(capabilities);
        }
        if !browser_name.eq_ignore_ascii_case("firefox") {
            return Err(unsupported_browser_error(browser_name));
        }
        return check_firefox_version(
            capabilities
                .get("browserVersion")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
    }
    let user_agent = capabilities
        .get("userAgent")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !names_gecko(user_agent) {
        return Err(unnamed_browser_error());
    }
    check_firefox_version(
        capabilities
            .get("browserVersion")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
}

fn unsupported_browser_error(browser_name: &str) -> String {
    format!(
        "engine_unsupported_version: The Firefox engine only supports Firefox and Zen Browser, but the browser reports {browser_name}. Use --engine chrome or attach a Firefox build from {DOWNLOAD_LINK}"
    )
}

fn unnamed_browser_error() -> String {
    format!(
        "engine_unsupported_version: The Firefox engine only supports Firefox and Zen Browser, but this browser reports no name and its user agent does not identify Firefox or Gecko. Use --engine chrome or attach a Firefox build from {DOWNLOAD_LINK}"
    )
}

/// Whether a user agent explicitly names Firefox or Gecko, the only fallback when a browser
/// reports no name.
fn names_gecko(user_agent: &str) -> bool {
    user_agent.contains("Firefox/") || (user_agent.contains("Gecko/") && user_agent.contains("rv:"))
}

fn check_zen_capabilities(capabilities: &Value) -> Result<(), String> {
    let user_agent = capabilities
        .get("userAgent")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match gecko_version_from_ua(user_agent) {
        Ok(major) if major >= MIN_MAJOR => Ok(()),
        Ok(major) => Err(gecko_version_error(major)),
        Err(GeckoEvidence::Missing) => Err(gecko_version_missing_error()),
        Err(GeckoEvidence::Malformed) => Err(gecko_version_malformed_error()),
    }
}

/// Zen Browser identifies itself through `browserName`. The user agent never
/// decides this: a spoofed UA must not turn Firefox into Zen.
fn is_zen_name(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("zen") || name.trim().eq_ignore_ascii_case("zen browser")
}

/// Why a user agent did not yield a Gecko version.
enum GeckoEvidence {
    Missing,
    Malformed,
}

/// The Gecko major version from a user agent.
///
/// `rv:` names the Gecko version and `Firefox/` its Firefox build. Every marker
/// present must carry a full `major.minor` of ASCII digits, and all of them must
/// match exactly: a malformed `rv:` is evidence of tampering, not a reason to
/// trust `Firefox/`.
fn gecko_version_from_ua(user_agent: &str) -> Result<u32, GeckoEvidence> {
    let rv = ua_version(user_agent, "rv:")?;
    let firefox = ua_version(user_agent, "Firefox/")?;
    match (rv, firefox) {
        (Some(rv), Some(firefox)) if rv != firefox => Err(GeckoEvidence::Malformed),
        (Some((major, _)), _) => Ok(major),
        (None, Some((major, _))) => Ok(major),
        (None, None) => Err(GeckoEvidence::Missing),
    }
}

/// The `(major, minor)` of a `marker<major>.<minor>` token: `Ok(None)` when the
/// marker is absent, `Err` when it appears without a full numeric version.
fn ua_version(user_agent: &str, marker: &str) -> Result<Option<(u32, u32)>, GeckoEvidence> {
    fn digits(part: &str) -> bool {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())
    }

    let mut seen: Option<(u32, u32)> = None;
    for rest in user_agent.split(marker).skip(1) {
        let token = rest
            .split(|c: char| c.is_ascii_whitespace() || c == ';' || c == ')')
            .next()
            .unwrap_or_default();
        let Some((major, minor)) = token.split_once('.') else {
            return Err(GeckoEvidence::Malformed);
        };
        if !digits(major) || !digits(minor) {
            return Err(GeckoEvidence::Malformed);
        }
        let parsed = (
            major.parse::<u32>().map_err(|_| GeckoEvidence::Malformed)?,
            minor.parse::<u32>().map_err(|_| GeckoEvidence::Malformed)?,
        );
        if seen.is_some_and(|previous| previous != parsed) {
            return Err(GeckoEvidence::Malformed);
        }
        seen = Some(parsed);
    }
    Ok(seen)
}

/// The prefs of an owned profile. `dom.confirm_repost` lets `reload` resend a POST the way Chrome
/// does; without it Firefox asks to resend through a prompt WebDriver BiDi does not report.
fn user_js(options: &LaunchOptions) -> String {
    let mut js = String::from(
        "user_pref(\"dom.confirm_repost.testing.always_accept\", true);\n\
         user_pref(\"dom.w3c_touch_events.enabled\", 1);\n\
         user_pref(\"browser.download.useDownloadDir\", true);\n\
         user_pref(\"browser.download.always_ask_before_handling_new_types\", false);\n\
         user_pref(\"browser.download.manager.showWhenStarting\", false);\n\
         user_pref(\"permissions.default.geo\", 2);\n\
         user_pref(\"permissions.default.desktop-notification\", 2);\n\
         user_pref(\"permissions.default.camera\", 2);\n\
         user_pref(\"permissions.default.microphone\", 2);\n",
    );
    if !options.smooth_scrolling {
        js.push_str("user_pref(\"general.smoothScroll\", false);\n");
    }
    if options.restrict_webrtc {
        js.push_str("user_pref(\"media.peerconnection.enabled\", false);\n");
    }
    if let Some(dir) = options.download_path.as_deref() {
        let dir = serde_json::to_string(dir).unwrap_or_default();
        js.push_str(&format!(
            "user_pref(\"browser.download.folderList\", 2);\nuser_pref(\"browser.download.dir\", {dir});\n"
        ));
    }
    js
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// The headless choice and platform flags that keep the process tied to its child handle.
pub(crate) fn base_args(headless: bool) -> Vec<String> {
    let mut args = Vec::new();
    if headless {
        args.push("--headless".into());
    }
    if cfg!(target_os = "macos") {
        args.push("--foreground".into());
    }
    if cfg!(windows) {
        args.push("--wait-for-browser".into());
    }
    args
}

fn prepare(path: &Path, profile_dir: &Path, options: &LaunchOptions) -> Result<Child, String> {
    std::fs::write(profile_dir.join("user.js"), user_js(options))
        .map_err(|e| format!("Failed to write Firefox profile: {e}"))?;
    let mut args = base_args(options.headless);
    args.extend(["--remote-debugging-port", "0"].map(String::from));
    args.extend([
        "-profile".into(),
        profile_dir.to_string_lossy().into_owned(),
    ]);
    args.extend(["-no-remote".into(), "about:blank".into()]);
    spawn(path, &args, options.headless)
}

impl FirefoxProcess {
    #[cfg(test)]
    #[cfg(target_os = "macos")]
    pub(crate) fn draining_for_test() -> (Self, std::process::Child) {
        let (mut child, helper) = Child::exited_with_zombie();
        let mut tail = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut tail)
            .unwrap();
        let process = Self {
            child,
            bidi_url: String::new(),
            profile_dir: tempfile::tempdir().unwrap().keep(),
            tail: Arc::new(Mutex::new(VecDeque::from([tail]))),
            reader: None,
            finished: false,
        };
        (process, helper)
    }

    /// Spawns Firefox with a fresh temp profile and waits for the BiDi URL until `timeout`.
    pub fn launch(path: &Path, options: &LaunchOptions, timeout: Duration) -> Result<Self, String> {
        let id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let profile_dir = std::env::temp_dir().join(format!("agent-browser-firefox-{id}"));
        create_private_dir(&profile_dir).map_err(|e| {
            format!("driver_failed_to_start: Failed to create Firefox profile dir: {e}")
        })?;
        let mut child = prepare(path, &profile_dir, options)
            .map_err(|e| crate::native::error_code::ensure_code(e, "driver_failed_to_start"))
            .inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&profile_dir);
            })?;
        let stderr: Option<Box<dyn Read + Send>> = child.stderr.take().map(|s| Box::new(s) as _);
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, rx) = mpsc::channel();
        let reader = stderr.map(|s| {
            let tail = tail.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(s).split(b'\n').map_while(Result::ok) {
                    let line = String::from_utf8_lossy(&line);
                    if let Some(url) = parse_bidi_url(&line) {
                        let _ = tx.send(url);
                    }
                    let mut t = tail.lock().unwrap();
                    if t.len() == STDERR_TAIL_LINES {
                        t.pop_front();
                    }
                    t.push_back(line.trim_end_matches('\r').to_string());
                }
            })
        });
        let mut p = FirefoxProcess {
            child,
            bidi_url: String::new(),
            profile_dir,
            tail,
            reader,
            finished: false,
        };
        let deadline = Instant::now() + timeout;
        let failure = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(url) => {
                    p.bidi_url = url;
                    return Ok(p);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break "Firefox exited before it was ready"
                }
                Err(mpsc::RecvTimeoutError::Timeout)
                    if p.process_state() == ProcessState::Exited =>
                {
                    break "Firefox exited before it was ready"
                }
                Err(_) if Instant::now() >= deadline => {
                    break "Timed out waiting for Firefox to start"
                }
                Err(_) => {}
            }
        };
        Err(p.failed_start(failure))
    }

    pub(crate) fn finish_process(&mut self) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        #[cfg(unix)]
        return self.child.finish_tree();
        #[cfg(not(unix))]
        self.kill()
    }

    fn failed_start(&mut self, failure: &str) -> String {
        let cleanup = match self.finish_process() {
            Ok(()) => {
                if let Some(r) = self.reader.take() {
                    let _ = r.join();
                }
                String::new()
            }
            // A surviving helper could still hold stderr open.
            Err(error) => format!("; {error}"),
        };
        format!(
            "driver_failed_to_start: {failure}{cleanup}\nstderr:\n{}",
            self.stderr_tail()
        )
    }

    pub(crate) fn process_state(&mut self) -> ProcessState {
        ProcessState::from_wait(self.child.try_wait())
    }

    /// Kills the process tree.
    pub fn kill(&mut self) -> Result<(), String> {
        kill_tree(&mut self.child)
    }

    /// Last lines Firefox wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        let t = self.tail.lock().unwrap();
        t.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

impl Drop for FirefoxProcess {
    fn drop(&mut self) {
        if let Err(error) = self.finish_process() {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "Failed to stop Firefox: {error}");
        }
        remove_private_dir(&self.profile_dir);
    }
}

pub(crate) fn remove_private_dir(dir: &Path) {
    for _ in 0..3 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Kills a Firefox process tree and reaps it.
pub(crate) fn kill_tree(child: &mut Child) -> Result<(), String> {
    #[cfg(unix)]
    return child.kill_tree();
    #[cfg(not(unix))]
    {
        child.kill().map_err(|error| error.to_string())?;
        child.wait().map(|_| ()).map_err(|error| error.to_string())
    }
}

fn spawn_error(path: &Path, error: std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            crate::native::error_code::engine_not_installed("Firefox", path)
        }
        _ => format!("driver_failed_to_start: Failed to launch Firefox at {path:?}: {error}"),
    }
}

#[cfg(windows)]
pub(crate) fn spawn(path: &Path, args: &[String], headless: bool) -> Result<Child, String> {
    Child::spawn(path, args, headless).map_err(|e| spawn_error(path, e))
}

#[cfg(not(windows))]
pub(crate) fn spawn(path: &Path, args: &[String], _headless: bool) -> Result<Child, String> {
    let mut cmd = std::process::Command::new(path);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    Child::spawn(&mut cmd).map_err(|e| spawn_error(path, e))
}

#[cfg(test)]
mod tests;
