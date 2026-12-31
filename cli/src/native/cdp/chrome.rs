#[cfg(windows)]
use super::windows_process::Child;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use super::discovery::discover_cdp_url;
use crate::ca_bundle::CaBundle;
#[cfg(all(test, unix))]
use crate::native::browser_process::leader_exited;
use crate::native::browser_process::ProcessState;
#[cfg(unix)]
use crate::native::browser_process::{kill_group_and_wait, process_group_id, try_wait_group};
use crate::native::error_code;

pub struct ChromeProcess {
    child: Child,
    pub ws_url: String,
    temp_user_data_dir: Option<PathBuf>,
    temp_nss_home: Option<PreparedNssHome>,
    /// On Unix, the process group ID used to kill the entire Chrome process tree.
    #[cfg(unix)]
    group: Option<i32>,
    /// Chrome exits on EOF here, even when the daemon dies without running Drop.
    #[cfg(unix)]
    lifetime_pipe: Option<OwnedFd>,
    /// Final argv passed to Chrome (including launch mutators), checked by
    /// `poppy join` so raw TLS/proxy switches cannot bypass its refusals.
    launch_args: Vec<String>,
    /// Private Xvfb server auto-started for headed mode on displayless Linux
    /// hosts. Dropped (and killed) after the Chrome tree is torn down.
    #[cfg(target_os = "linux")]
    xvfb: Option<XvfbServer>,
}

struct PreparedNssHomeInner {
    path: PathBuf,
}

impl Drop for PreparedNssHomeInner {
    fn drop(&mut self) {
        for attempt in 0..3 {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => break,
                Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Warning: failed to clean up temporary CA trust store {}: {}",
                        self.path.display(),
                        e
                    );
                }
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct PreparedNssHome {
    inner: Arc<PreparedNssHomeInner>,
}

impl PreparedNssHome {
    fn path(&self) -> &Path {
        &self.inner.path
    }
}

impl ChromeProcess {
    /// Builds a handle around a child the test started itself, so tests can check
    /// that a failed join kills and reaps a real process.
    #[cfg(all(test, unix))]
    pub fn for_test(child: Child) -> Self {
        Self::for_test_in_group(child, None)
    }

    pub fn launch_args(&self) -> &[String] {
        &self.launch_args
    }

    /// The child's PID, so a test can assert a command kept the same browser.
    #[cfg(test)]
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    #[cfg(all(test, not(unix)))]
    pub fn for_test(child: Child) -> Self {
        Self {
            child,
            ws_url: String::new(),
            temp_user_data_dir: None,
            temp_nss_home: None,
            launch_args: Vec::new(),
            #[cfg(target_os = "linux")]
            xvfb: None,
        }
    }

    /// Test handle that also owns a process group, so a test can check the whole
    /// tree dies.
    #[cfg(test)]
    #[cfg(unix)]
    fn for_test_in_group(child: Child, pgid: Option<i32>) -> Self {
        if pgid.is_some() {
            assert_eq!(pgid, process_group_id(child.id()));
        }
        Self {
            child,
            ws_url: String::new(),
            temp_user_data_dir: None,
            temp_nss_home: None,
            group: pgid,
            lifetime_pipe: None,
            launch_args: Vec::new(),
            #[cfg(target_os = "linux")]
            xvfb: None,
        }
    }

    /// Kills the Chrome process tree and waits for it to exit, so it is reaped
    /// before this returns. Returns an error when any part of the tree cannot be
    /// confirmed gone, and leaves `self` usable so the caller can keep the handle
    /// and try again.
    pub fn kill_and_wait(&mut self) -> Result<(), String> {
        #[cfg(unix)]
        drop(self.lifetime_pipe.take());
        #[cfg(unix)]
        return kill_group_and_wait(&mut self.child, &mut self.group);
        #[cfg(not(unix))]
        {
            let mut errors = Vec::new();
            if let Err(error) = self.child.kill() {
                if error.kind() != std::io::ErrorKind::InvalidInput {
                    errors.push(format!("could not kill the browser process: {error}"));
                }
            }
            if let Err(error) = self.child.wait() {
                errors.push(format!("could not reap the browser process: {error}"));
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }
    }

    /// Returns the OS process ID of the Chrome child process.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        #[cfg(unix)]
        return try_wait_group(&mut self.child, &mut self.group);
        #[cfg(not(unix))]
        self.child.try_wait()
    }

    pub(crate) fn process_state(&mut self) -> ProcessState {
        ProcessState::from_wait(self.try_wait())
    }

    #[cfg(test)]
    pub fn has_exited(&mut self) -> bool {
        self.process_state() == ProcessState::Exited
    }

    /// Wait for Chrome to exit on its own (after Browser.close CDP command),
    /// then force and verify group teardown if the timeout expires.
    /// This allows Chrome to flush cookies and other state to the user-data-dir.
    pub fn wait_or_kill(&mut self, timeout: Duration) -> Result<(), String> {
        #[cfg(unix)]
        drop(self.lifetime_pipe.take());
        let start = std::time::Instant::now();
        let poll_interval = Duration::from_millis(50);

        while start.elapsed() < timeout {
            match self.process_state() {
                ProcessState::Exited => return Ok(()),
                ProcessState::Running => std::thread::sleep(poll_interval),
                ProcessState::Draining => break,
            }
        }

        self.kill_and_wait()
    }
}

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        if let Err(error) = self.kill_and_wait() {
            let _ = writeln!(std::io::stderr(), "Failed to stop Chrome: {error}");
            // No caller remains to retry. Clear the group reservation before
            // reaping so the released PID can never be signalled as a PGID.
            if self.child.kill().is_ok() {
                #[cfg(unix)]
                {
                    self.group = None;
                }
                if let Err(wait_error) = self.child.wait() {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Failed to reap Chrome child after kill fallback: {wait_error}"
                    );
                }
            }
        }
        if let Some(ref dir) = self.temp_user_data_dir {
            for attempt in 0..3 {
                match std::fs::remove_dir_all(dir) {
                    Ok(()) => break,
                    Err(_) if attempt < 2 => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => {
                        // Use write! instead of eprintln! to avoid panicking
                        // if the daemon's stderr pipe is broken (parent dropped it).
                        let _ = writeln!(
                            std::io::stderr(),
                            "Warning: failed to clean up temp profile {}: {}",
                            dir.display(),
                            e
                        );
                    }
                }
            }
        }
    }
}

/// A private Xvfb virtual display owned by one Chrome process.
///
/// Headed Chrome on Linux needs an X display, and some workloads need headed
/// mode on hosts that have none: headless Chrome cannot composite WebGPU
/// canvas presentation into screenshots (upstream limitation), so WebGPU
/// capture requires a real or virtual display. When headed mode is requested,
/// no DISPLAY is set, and Xvfb is installed, launch spawns a private server
/// instead of failing. Opt out with AGENT_BROWSER_NO_XVFB=1.
///
/// The server requires MIT-MAGIC-COOKIE-1 authentication (`-auth`): without
/// authorization records an X server allows any local user to connect, which
/// on a shared host would let other accounts observe the browser and inject
/// input. Only the paired Chrome process receives the cookie via XAUTHORITY.
#[cfg(target_os = "linux")]
struct XvfbServer {
    child: Child,
    display: String,
    auth_file: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for XvfbServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.auth_file);
    }
}

/// Write an .Xauthority file containing one FamilyWild MIT-MAGIC-COOKIE-1
/// record with a random cookie, created 0600.
///
/// FamilyWild (0xffff, empty address and display number) matches any display,
/// which sidesteps a chicken-and-egg with `-displayfd`: the display number is
/// only known after the server starts, but the auth file must exist before.
/// The server side is unaffected -- X servers compare only the cookie bytes
/// for MIT-MAGIC-COOKIE-1 -- and client libraries (libXau/libxcb) accept
/// FamilyWild entries for any display.
#[cfg(target_os = "linux")]
fn write_xauth_file(path: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    // Uuid v4 carries 122 random bits in 16 bytes.
    let cookie = uuid::Uuid::new_v4();
    let name = b"MIT-MAGIC-COOKIE-1";

    // .Xauthority records are sequences of big-endian u16-length-prefixed
    // fields: family, address, display number, auth name, auth data.
    let mut buf: Vec<u8> = Vec::with_capacity(10 + name.len() + 16);
    buf.extend_from_slice(&0xffffu16.to_be_bytes()); // FamilyWild
    buf.extend_from_slice(&0u16.to_be_bytes()); // address: empty
    buf.extend_from_slice(&0u16.to_be_bytes()); // display number: empty
    buf.extend_from_slice(&(name.len() as u16).to_be_bytes());
    buf.extend_from_slice(name);
    buf.extend_from_slice(&16u16.to_be_bytes());
    buf.extend_from_slice(cookie.as_bytes());

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&buf)
}

#[cfg(target_os = "linux")]
/// True when the launch will effectively run headed and therefore needs a
/// display. This must track `build_chrome_args`: extensions suppress
/// `--headless=new` (content scripts are not injected headless), so a
/// nominally headless launch with extensions is headed in practice.
fn xvfb_applicable(options: &LaunchOptions) -> bool {
    !options.effectively_headless()
}

#[cfg(target_os = "linux")]
fn maybe_start_xvfb(options: &LaunchOptions) -> Option<XvfbServer> {
    if !xvfb_applicable(options) {
        return None;
    }
    if std::env::var("DISPLAY")
        .map(|d| !d.is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    if options.no_xvfb {
        return None;
    }

    let (w, h) = options.viewport_size.unwrap_or((1280, 720));

    // Private MIT-MAGIC-COOKIE-1 authority file; passed to the server via
    // -auth and to the paired Chrome via XAUTHORITY. Removed on Drop.
    let auth_file =
        std::env::temp_dir().join(format!("agent-browser-xauth-{}", uuid::Uuid::new_v4()));
    if write_xauth_file(&auth_file).is_err() {
        return None;
    }
    let cleanup_auth = |path: &Path| {
        let _ = std::fs::remove_file(path);
    };

    // Let Xvfb allocate the display itself with -displayfd: the server binds
    // the first free display atomically and writes its number to the given
    // fd. Probing /tmp/.X11-unix for free numbers is racy -- two concurrent
    // sessions could adopt the same display, and closing one would kill the
    // display under the other session's Chrome.
    use std::io::Read;
    use std::os::unix::io::FromRawFd;

    let mut fds = [0i32; 2];
    // SAFETY: plain pipe(2); both ends are wrapped in File below so they are
    // closed on every path out of this function.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        cleanup_auth(&auth_file);
        return None;
    }
    // SAFETY: fds are fresh from pipe(2) and owned exclusively here.
    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let mut child = match Command::new("Xvfb")
        .args([
            "-displayfd",
            &fds[1].to_string(),
            "-screen",
            "0",
            &format!("{}x{}x24", w, h),
            "-nolisten",
            "tcp",
            "-auth",
            &auth_file.display().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        // Xvfb not installed (or not executable): headed launch proceeds
        // without a display and surfaces Chrome's own error.
        Err(_) => {
            cleanup_auth(&auth_file);
            return None;
        }
    };
    // Drop the parent's copy of the write end so the read below sees EOF as
    // soon as Xvfb exits without reporting a display.
    drop(write_end);

    // SAFETY: read_end owns fds[0]; make it non-blocking so a wedged Xvfb
    // cannot stall the launch past the deadline.
    unsafe {
        let flags = libc::fcntl(fds[0], libc::F_GETFL);
        libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let mut chunk = [0u8; 16];
        match read_end.read(&mut chunk) {
            // EOF: Xvfb exited without binding a display.
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    match String::from_utf8_lossy(&buf[..pos]).trim().parse::<u32>() {
                        Ok(num) => {
                            return Some(XvfbServer {
                                child,
                                display: format!(":{}", num),
                                auth_file,
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    cleanup_auth(&auth_file);
    None
}

#[derive(Clone)]
pub struct LaunchOptions {
    pub headless: bool,
    pub executable_path: Option<String>,
    /// Chrome proxy address; trailing slashes are removed except for scheme delimiters.
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
    pub proxy_username: Option<String>,
    pub proxy_password: Option<String>,
    pub profile: Option<String>,
    pub args: Vec<String>,
    pub allow_file_access: bool,
    pub extensions: Option<Vec<String>>,
    pub storage_state: Option<String>,
    pub user_agent: Option<String>,
    pub ignore_https_errors: bool,
    pub ca_cert: Option<String>,
    pub(crate) ca_bundle: Option<CaBundle>,
    pub(crate) ca_cert_digest: Option<[u8; 32]>,
    pub(crate) prepared_nss_home: Option<PreparedNssHome>,
    pub color_scheme: Option<String>,
    pub download_path: Option<String>,
    /// Hide native scrollbars in headless Chromium screenshots by launching
    /// Chrome with `--hide-scrollbars`.
    pub hide_scrollbars: bool,
    /// Keep native smooth scrolling enabled instead of launching with
    /// `--disable-smooth-scrolling` (or `general.smoothScroll = false` on Firefox).
    pub smooth_scrolling: bool,
    /// Initial viewport dimensions used for `--window-size` so the content
    /// area matches the desired viewport from the start.
    pub viewport_size: Option<(u32, u32)>,
    /// When true, omit `--password-store=basic` and `--use-mock-keychain` so
    /// Chrome uses the real system keychain. Set automatically when launching
    /// with a copied Chrome profile.
    pub use_real_keychain: bool,
    /// Enable WebGPU in environments where Chrome does not expose it by
    /// default (headless, GPU-less containers, blocklisted GPUs). On Linux
    /// this routes WebGPU through SwiftShader's software Vulkan with software
    /// compositing so it works without a GPU or display.
    pub webgpu: bool,
    /// Enable Chrome's experimental WebMCP implementation for agent-browser
    /// managed sessions. Enabled by default and disabled with `--no-webmcp`.
    pub webmcp: bool,
    /// Disable automatic Xvfb for headed launches on displayless Linux
    /// hosts (AGENT_BROWSER_NO_XVFB). Carried as a launch option so the
    /// CLI's current environment wins over the env a long-lived daemon was
    /// spawned with.
    pub no_xvfb: bool,
    /// Restrict WebRTC to proxied transports so direct UDP cannot bypass the
    /// HTTP domain filter. Enabled automatically with `--allowed-domains`.
    pub restrict_webrtc: bool,
}

impl LaunchOptions {
    /// Whether Chrome will actually run headless after applying launch rules.
    ///
    /// Extensions force headed mode because Chrome does not inject their
    /// content scripts under `--headless=new`.
    pub(crate) fn effectively_headless(&self) -> bool {
        self.headless
            && !self
                .extensions
                .as_ref()
                .is_some_and(|exts| !exts.is_empty())
    }
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            headless: true,
            executable_path: None,
            proxy: None,
            proxy_bypass: None,
            proxy_username: None,
            proxy_password: None,
            profile: None,
            args: Vec::new(),
            allow_file_access: false,
            extensions: None,
            storage_state: None,
            user_agent: None,
            ignore_https_errors: false,
            ca_cert: None,
            ca_bundle: None,
            ca_cert_digest: None,
            prepared_nss_home: None,
            color_scheme: None,
            download_path: None,
            hide_scrollbars: true,
            smooth_scrolling: false,
            viewport_size: None,
            use_real_keychain: false,
            webgpu: false,
            webmcp: true,
            no_xvfb: false,
            restrict_webrtc: false,
        }
    }
}

struct ChromeArgs {
    args: Vec<String>,
    user_data_dir: PathBuf,
    temp_user_data_dir: Option<PathBuf>,
}

fn build_chrome_args(options: &LaunchOptions) -> Result<ChromeArgs, String> {
    build_chrome_args_in(options, is_inside_macos_sandbox())
}

/// Builds the launch argv with the macOS sandbox state passed in, so the
/// sandbox switch can be asserted on every platform.
fn build_chrome_args_in(
    options: &LaunchOptions,
    inside_macos_sandbox: bool,
) -> Result<ChromeArgs, String> {
    // Chrome only honors the last --enable-features switch on the command
    // line, so every feature must be collected into a single flag.
    let mut enable_features: Vec<String> = vec![
        "NetworkService".to_string(),
        "NetworkServiceInProcess".to_string(),
    ];
    if options.webmcp {
        enable_features.push("WebMCP".to_string());
        enable_features.push("WebMCPTesting".to_string());
        enable_features.push("DevToolsWebMCPSupport".to_string());
    }
    if options.webgpu && cfg!(target_os = "linux") {
        enable_features.push("Vulkan".to_string());
    }

    // User-supplied --enable-features values are merged into that single
    // flag too: appending them as a second switch would silently clobber
    // the preset's features (e.g. drop the WebGPU preset's Vulkan). To turn
    // a preset feature off, pass --disable-features=<name>, which Chrome
    // resolves as disabled.
    let mut user_args: Vec<String> = Vec::new();
    for arg in &options.args {
        if let Some(values) = arg.strip_prefix("--enable-features=") {
            for feature in values.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                if !enable_features.iter().any(|f| f == feature) {
                    enable_features.push(feature.to_string());
                }
            }
        } else {
            user_args.push(arg.clone());
        }
    }

    let mut args = vec![
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-component-update".to_string(),
        "--disable-default-apps".to_string(),
        "--disable-hang-monitor".to_string(),
        "--disable-popup-blocking".to_string(),
        "--disable-prompt-on-repost".to_string(),
        "--disable-sync".to_string(),
        "--disable-features=Translate".to_string(),
        format!("--enable-features={}", enable_features.join(",")),
        "--metrics-recording-only".to_string(),
    ];

    if !options.smooth_scrolling {
        args.push("--disable-smooth-scrolling".to_string());
    }

    if options.webgpu {
        // WebGPU is not exposed in headless or GPU-blocklisted environments
        // unless explicitly enabled.
        args.push("--enable-unsafe-webgpu".to_string());
        if cfg!(target_os = "linux") {
            // Route WebGPU through SwiftShader's software Vulkan and disable
            // Vulkan surface presentation (software compositing). This
            // combination produces real pixels in GPU-less containers and CI;
            // hardware-Vulkan users can override via --args (later switches
            // win). macOS and Windows use the hardware Metal/D3D backends.
            args.push("--use-angle=vulkan".to_string());
            args.push("--use-vulkan=swiftshader".to_string());
            args.push("--use-webgpu-adapter=swiftshader".to_string());
            args.push("--disable-vulkan-surface".to_string());
        }
    }

    if !options.use_real_keychain {
        args.push("--password-store=basic".to_string());
        args.push("--use-mock-keychain".to_string());
    }

    let effectively_headless = options.effectively_headless();

    // Extensions require headed mode in native Chrome (content scripts are not
    // injected in headless mode).  Skip --headless when extensions are loaded.
    if effectively_headless {
        args.push("--headless=new".to_string());
        args.push("--mute-audio".to_string());
        // Linux paints native scrollbars into viewport screenshots unless
        // Chrome is launched with this flag. `--hide-scrollbars` is
        // presence-based, so agent-browser exposes --hide-scrollbars false
        // as the public opt-out instead of forwarding a fake inverse switch.
        if options.hide_scrollbars {
            args.push("--hide-scrollbars".to_string());
        }
        // Enable SwiftShader software rendering in headless mode.  This
        // prevents silent crashes in environments where GPU drivers are
        // missing or restricted (VMs, containers, some cloud machines)
        // while preserving WebGL support.  Playwright uses the same flag.
        args.push("--enable-unsafe-swiftshader".to_string());
    }

    if let Some(ref proxy) = options.proxy {
        let trimmed = proxy.trim_end_matches('/');
        let server = if trimmed.is_empty() || proxy.ends_with("://") {
            proxy.as_str()
        } else {
            trimmed
        };
        args.push(format!("--proxy-server={}", server));
    }

    if let Some(ref bypass) = options.proxy_bypass {
        args.push(format!("--proxy-bypass-list={}", bypass));
    }

    let (user_data_dir, temp_user_data_dir) = if let Some(ref profile) = options.profile {
        let expanded = expand_tilde(profile);
        let dir = PathBuf::from(&expanded);
        args.push(format!("--user-data-dir={}", expanded));
        (dir, None)
    } else {
        let dir =
            std::env::temp_dir().join(format!("agent-browser-chrome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create temp profile dir: {}", e))?;
        args.push(format!("--user-data-dir={}", dir.display()));
        (dir.clone(), Some(dir))
    };

    if options.ignore_https_errors {
        args.push("--ignore-certificate-errors".to_string());
    }

    if options.allow_file_access {
        args.push("--allow-file-access-from-files".to_string());
        args.push("--allow-file-access".to_string());
    }

    if let Some(ref exts) = options.extensions {
        if !exts.is_empty() {
            let ext_list = exts.join(",");
            args.push(format!("--load-extension={}", ext_list));
            args.push(format!("--disable-extensions-except={}", ext_list));
        }
    }

    let has_window_size = options
        .args
        .iter()
        .any(|a| a.starts_with("--start-maximized") || a.starts_with("--window-size="));

    if !has_window_size && effectively_headless {
        let (w, h) = options.viewport_size.unwrap_or((1280, 720));
        args.push(format!("--window-size={},{}", w, h));
    }

    args.extend(user_args);

    if options.restrict_webrtc {
        // Domain-restricted sessions must not leak through native WebRTC.
        // Ordinary sessions retain their policy choice; Poppy admission checks
        // for an explicit safe launch policy before allowing a join.
        args.retain(|arg| webrtc_policy_value(arg).is_none());
        let policy_index = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.insert(
            policy_index,
            "--webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
        );
    }

    if should_disable_sandbox_in(&args, inside_macos_sandbox) {
        // A bare `--` ends the switches Chrome parses, so the flag has to land
        // before it to take effect.
        let index = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.insert(index, "--no-sandbox".to_string());
        log_no_sandbox_added(inside_macos_sandbox);
    }

    if should_disable_dev_shm(&args) {
        args.push("--disable-dev-shm-usage".to_string());
    }

    Ok(ChromeArgs {
        args,
        user_data_dir,
        temp_user_data_dir,
    })
}

/// Chromium accepts both single- and double-dash switches. A bare policy
/// switch has an empty value and must not count as confinement.
fn webrtc_policy_value(arg: &str) -> Option<&str> {
    let switch = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
    #[cfg(windows)]
    let switch = switch.or_else(|| arg.strip_prefix('/'));
    let switch = switch?;
    let (name, value) = switch.split_once('=').unwrap_or((switch, ""));
    (name == "webrtc-ip-handling-policy").then_some(value)
}

/// Confirms confinement from the final argv of an owned Chrome, not from
/// mutable session settings or profile preferences. Conflicting policies fail
/// closed. Switches after the end-of-options marker cannot establish safety.
pub(crate) fn has_confined_webrtc(args: &[String]) -> bool {
    let mut policies = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .filter_map(|arg| webrtc_policy_value(arg));
    policies.next() == Some("disable_non_proxied_udp")
        && policies.all(|value| value == "disable_non_proxied_udp")
}

#[cfg(target_os = "linux")]
pub(crate) fn prepare_nss_home(ca_cert: &CaBundle) -> Result<PreparedNssHome, String> {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let home = std::env::temp_dir().join(format!("agent-browser-nss-{}", uuid::Uuid::new_v4()));
    let pki_dir = home.join(".local/share/pki");
    let db_dir = pki_dir.join("nssdb");

    let result = (|| {
        std::fs::create_dir_all(&db_dir)
            .map_err(|e| format!("Failed to create temporary CA trust store: {e}"))?;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed to secure temporary CA trust store: {e}"))?;
        symlink(".local/share/pki", home.join(".pki"))
            .map_err(|e| format!("Failed to configure temporary CA trust store: {e}"))?;

        let db = format!("sql:{}", db_dir.display());
        run_certutil(
            &["-N", "--empty-password", "-d", &db],
            "initialize the NSS database",
        )?;

        for (index, cert) in ca_cert.certificates().iter().enumerate() {
            let cert_path = home.join(format!("ca-{index}.der"));
            std::fs::write(&cert_path, cert.as_ref())
                .map_err(|e| format!("Failed to stage CA certificate for import: {e}"))?;
            std::fs::set_permissions(&cert_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("Failed to secure staged CA certificate: {e}"))?;
            let nickname = format!("agent-browser-ca-{index}");
            let cert_path_arg = cert_path.display().to_string();
            let import_result = run_certutil(
                &[
                    "-A",
                    "-d",
                    &db,
                    "-t",
                    "C,,",
                    "-n",
                    &nickname,
                    "-i",
                    &cert_path_arg,
                ],
                "import the CA certificate",
            );
            let _ = std::fs::remove_file(&cert_path);
            import_result?;
        }

        Ok(())
    })();

    if let Err(error) = result {
        let _ = std::fs::remove_dir_all(&home);
        return Err(error);
    }

    Ok(PreparedNssHome {
        inner: Arc::new(PreparedNssHomeInner { path: home }),
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn prepare_nss_home(_ca_cert: &CaBundle) -> Result<PreparedNssHome, String> {
    Err("--ca-cert is currently supported only on Linux".to_string())
}

fn resolve_prepared_nss_home(options: &LaunchOptions) -> Result<Option<PreparedNssHome>, String> {
    if let Some(home) = options.prepared_nss_home.clone() {
        return Ok(Some(home));
    }

    let ca_bundle = match options.ca_bundle.clone() {
        Some(bundle) => Some(bundle),
        None => options
            .ca_cert
            .as_deref()
            .map(crate::ca_bundle::load)
            .transpose()?,
    };

    ca_bundle.as_ref().map(prepare_nss_home).transpose()
}

#[cfg(target_os = "linux")]
fn run_certutil(args: &[&str], action: &str) -> Result<(), String> {
    let output = Command::new("certutil").args(args).output().map_err(|e| {
        format!(
            "Failed to {action}: could not run certutil ({e}). Run agent-browser install --with-deps, or install libnss3-tools on Debian/Ubuntu or nss-tools on RPM Linux."
        )
    })?;
    if output.status.success() {
        return Ok(());
    }

    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if detail.is_empty() {
        Err(format!(
            "Failed to {action}: certutil exited with {}. Run agent-browser install --with-deps, or repair libnss3-tools on Debian/Ubuntu or nss-tools on RPM Linux.",
            output.status
        ))
    } else {
        Err(format!("Failed to {action}: {detail}"))
    }
}

#[cfg(unix)]
const TEMP_PROFILE_PREFIXES: [&str; 2] = ["agent-browser-chrome-", "agent-browser-profile-"];
#[cfg(unix)]
const STALE_PROFILE_MIN_AGE: Duration = Duration::from_secs(2 * 60 * 60);
#[cfg(unix)]
const STALE_PROFILE_MAX_PER_SWEEP: usize = 50;

/// What the sweep makes of a temp directory entry. Only `Stale` is removed:
/// `Active` has a live Chrome on its `SingletonLock`, `Recent` may belong to a
/// launch still starting, and `Skip` is not a temp profile or cannot be judged.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum TempProfileState {
    Stale,
    Active,
    Recent,
    Skip,
}

/// Starts removing temp profiles in `root` left by daemons that died before
/// `ChromeProcess::drop` ran. Runs on a detached thread so no launch waits on
/// recursive deletes, and returns `None` when that thread cannot start.
#[cfg(unix)]
fn spawn_stale_temp_profile_sweep(
    root: PathBuf,
    min_age: Duration,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("temp-profile-sweep".into())
        .spawn(move || sweep_stale_temp_profiles(&root, min_age))
        .ok()
}

/// Removes temp profiles in `root` left by daemons that died before
/// `ChromeProcess::drop` ran, at most `STALE_PROFILE_MAX_PER_SWEEP` per call.
#[cfg(unix)]
fn sweep_stale_temp_profiles(root: &Path, min_age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let _ = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| classify_temp_profile(path, min_age) == TempProfileState::Stale)
        .filter(|path| std::fs::remove_dir_all(path).is_ok())
        .take(STALE_PROFILE_MAX_PER_SWEEP)
        .count();
}

/// Decides the state of one temp directory entry. Only `<prefix><uuid>` names
/// are ours; the `SingletonLock` symlink (`<hostname>-<pid>`) shows a running Chrome.
#[cfg(unix)]
fn classify_temp_profile(path: &Path, min_age: Duration) -> TempProfileState {
    let is_temp_profile = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| {
            TEMP_PROFILE_PREFIXES
                .iter()
                .find_map(|p| name.strip_prefix(p))
        })
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
    let age = std::fs::symlink_metadata(path)
        .ok()
        .filter(|meta| is_temp_profile && meta.is_dir())
        .and_then(|meta| meta.modified().ok()?.elapsed().ok());
    let Some(age) = age else {
        return TempProfileState::Skip;
    };
    if age < min_age {
        return TempProfileState::Recent;
    }
    match std::fs::read_link(path.join("SingletonLock")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => TempProfileState::Stale,
        Err(_) => TempProfileState::Skip,
        Ok(target) => match local_lock_pid(&target.to_string_lossy()) {
            Some(pid) if crate::connection::is_pid_alive(pid) => TempProfileState::Active,
            Some(_) => TempProfileState::Stale,
            None => TempProfileState::Skip,
        },
    }
}

/// Returns the pid in a `SingletonLock` target when this host wrote it.
#[cfg(unix)]
fn local_lock_pid(target: &str) -> Option<u32> {
    let (host, pid) = target.rsplit_once('-')?;
    let pid = pid.parse::<i32>().ok().filter(|pid| *pid > 0)?;
    (host == local_hostname()?).then_some(pid as u32)
}

#[cfg(unix)]
fn local_hostname() -> Option<String> {
    let mut buf = [0 as libc::c_char; 257];
    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len() - 1) } != 0 {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

/// Time each launch attempt may wait for Chrome to publish a DevTools endpoint,
/// in order: a slow cold start still succeeds, and a start that never answers is
/// killed and retried with more time.
const CHROME_STARTUP_ATTEMPTS: [Duration; 2] = [Duration::from_secs(12), Duration::from_secs(18)];

/// Total time a cold start may spend: profile preparation, the launch attempts,
/// then the CDP dial and target setup that follow. The client sizes its read
/// timeout from this, so a wedged start still answers in time.
pub(crate) const CHROME_STARTUP_BUDGET: Duration = Duration::from_secs(30);

/// Pause between launch attempts.
const CHROME_STARTUP_RETRY_DELAY: Duration = Duration::from_millis(500);

/// How often the readiness wait checks the endpoint file and the process.
const CHROME_READINESS_POLL: Duration = Duration::from_millis(50);

/// Prefix Chrome writes to stderr once the DevTools endpoint is listening.
const DEVTOOLS_LISTENING_PREFIX: &str = "DevTools listening on ";

/// Chrome stderr lines kept for launch diagnostics.
const STDERR_TAIL_LINES: usize = 64;

/// Time the failure path waits for the stderr reader to flush before reporting.
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// Launches Chrome and waits for its DevTools endpoint until `deadline`, which
/// also covers the profile copy this launch needs first.
pub fn launch_chrome(
    options: &LaunchOptions,
    deadline: std::time::Instant,
) -> Result<ChromeProcess, String> {
    let chrome_path = match &options.executable_path {
        Some(p) => PathBuf::from(p),
        None => find_chrome().ok_or_else(|| {
            let cache_dir = crate::install::get_browsers_dir();
            format!(
                "engine_not_installed: Chrome not found. Checked:\n  \
                 - agent-browser cache: {}\n  \
                 - System Chrome installations\n  \
                 - Puppeteer browser cache\n  \
                 - Playwright browser cache\n\
                 Run `agent-browser install` to download Chrome, or use --executable-path.",
                cache_dir.display()
            )
        })?,
    };

    #[cfg(unix)]
    let _ = spawn_stale_temp_profile_sweep(std::env::temp_dir(), STALE_PROFILE_MIN_AGE);

    // Profile name preprocessing: if --profile is a Chrome profile name (not a
    // path), resolve it to a directory, copy the profile to a temp dir, and
    // rewrite options so the retry loop uses the copied profile.
    let mut resolved_options: Option<LaunchOptions> = None;
    let mut profile_temp_dir: Option<PathBuf> = None;

    if let Some(ref profile) = options.profile {
        if is_chrome_profile_name(profile) {
            let user_data_dir = find_chrome_user_data_dir().ok_or_else(|| {
                "No Chrome user data directory found. Cannot resolve profile name.\n\
                 If you meant a directory path, use a full path (e.g., /path/to/profile)."
                    .to_string()
            })?;
            let resolved = resolve_chrome_profile(&user_data_dir, profile)?;
            let temp_path = copy_chrome_profile(&user_data_dir, &resolved, deadline)?;
            // `temp_path` is a launcher-owned copy, so seeding its copied
            // Preferences never touches the user's real Chrome profile.
            let profile_arg = format!("--profile-directory={}", resolved);
            prepare_profile_preferences(&temp_path, std::slice::from_ref(&profile_arg));

            let mut opts = options.clone();
            opts.profile = Some(temp_path.display().to_string());
            opts.use_real_keychain = true;
            opts.args.push(profile_arg);
            profile_temp_dir = Some(temp_path);
            resolved_options = Some(opts);
        }
    }

    let effective_options = resolved_options.as_ref().unwrap_or(options);

    let max_attempts = CHROME_STARTUP_ATTEMPTS.len();
    let mut last_err = String::new();

    for (attempt, attempt_budget) in CHROME_STARTUP_ATTEMPTS.into_iter().enumerate() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let budget = attempt_budget.min(remaining);
        if budget.is_zero() {
            break;
        }
        match try_launch_chrome(&chrome_path, effective_options, budget) {
            Ok(mut process) => {
                // Transfer profile temp dir ownership to ChromeProcess for cleanup on Drop.
                // The try_launch_chrome temp_user_data_dir is None here because we set profile
                // to the temp path (treated as a user-supplied path, no second temp dir).
                if let Some(ref dir) = profile_temp_dir {
                    process.temp_user_data_dir = Some(dir.clone());
                }
                return Ok(process);
            }
            Err(e) => {
                let missing = error_code::declared_code(&e) == Some("engine_not_installed");
                last_err = e;
                if missing {
                    break;
                }
                if attempt + 1 < max_attempts {
                    // Use write! instead of eprintln! to avoid panicking
                    // if the daemon's stderr pipe is broken (parent dropped it).
                    let _ = writeln!(
                        std::io::stderr(),
                        "[chrome] Launch attempt {}/{} failed, retrying in {:?}...",
                        attempt + 1,
                        max_attempts,
                        CHROME_STARTUP_RETRY_DELAY
                    );
                    std::thread::sleep(CHROME_STARTUP_RETRY_DELAY);
                }
            }
        }
    }

    // All retries failed: clean up profile temp dir if we created one
    if let Some(ref dir) = profile_temp_dir {
        let _ = std::fs::remove_dir_all(dir);
    }

    if last_err.is_empty() {
        last_err = "Chrome launch timed out before starting".to_string();
    }
    Err(error_code::ensure_code(last_err, "driver_failed_to_start"))
}

/// Keeps whichever of fds 3 and 4 were free occupied across `Command::spawn`
/// so `std`'s internal spawn-error pipe is allocated at `>= 5` and cannot be
/// clobbered when `pre_exec` duplicates Chrome's lifetime pipe onto fds 3 and 4.
#[cfg(unix)]
struct ReservedPipeFds {
    _fds: Vec<std::fs::File>,
}

#[cfg(unix)]
fn reserve_pipe_fds() -> std::io::Result<ReservedPipeFds> {
    let mut skipped_stdio = Vec::new();
    let mut reserved = Vec::new();
    loop {
        // `File::open` sets `O_CLOEXEC` on Unix, so these placeholders never
        // leak past `exec` and are released when `ReservedPipeFds` drops.
        let file = std::fs::File::open("/dev/null")?;
        match file.as_raw_fd() {
            0..=2 => skipped_stdio.push(file),
            3 | 4 => reserved.push(file),
            _ => break,
        }
    }
    Ok(ReservedPipeFds { _fds: reserved })
}

/// Chrome watches fd 3 for commands and writes replies on fd 4. Keep this
/// channel idle: the client still speaks CDP over the debugging port.
#[cfg(unix)]
fn install_lifetime_pipe(cmd: &mut Command) -> std::io::Result<(OwnedFd, ReservedPipeFds)> {
    let reserved = reserve_pipe_fds()?;
    let (daemon_end, chrome_end) = UnixStream::pair()?;
    let mut chrome_end = OwnedFd::from(chrome_end);
    // Keep `chrome_end` at `>= 5` so stdio setup and `dup2` onto 3 and 4 never
    // collide with the source descriptor even if another thread closed a low fd.
    if chrome_end.as_raw_fd() <= 4 {
        // SAFETY: `chrome_end` is a valid owned fd; `F_DUPFD_CLOEXEC` with a
        // non-negative minimum fd returns `-1` on error or a fresh owned fd.
        let fd = unsafe { libc::fcntl(chrome_end.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
        if fd == -1 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: The successful `F_DUPFD_CLOEXEC` above created a distinct,
        // open descriptor. This is its first and only transfer to an owner.
        chrome_end = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    let setup_pipe = move || {
        for target in [3, 4] {
            loop {
                // SAFETY: `chrome_end` is a valid open fd owned by this closure
                // and `target` is 3 or 4 (Chrome's debugging pipe); `dup2` is
                // async-signal-safe.
                let rc = unsafe { libc::dup2(chrome_end.as_raw_fd(), target) };
                if rc != -1 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        Ok(())
    };
    // SAFETY: `setup_pipe` owns `chrome_end` through spawn and calls only
    // async-signal-safe operations between fork and exec. `UnixStream::pair`
    // marks `daemon_end` close-on-exec, so Chrome cannot keep itself alive,
    // and `reserved` keeps fds 3 and 4 occupied across `spawn` so `std`'s
    // internal spawn-error pipe is allocated at `>= 5`.
    unsafe {
        cmd.pre_exec(setup_pipe);
    }
    Ok((daemon_end.into(), reserved))
}

fn try_launch_chrome(
    chrome_path: &Path,
    options: &LaunchOptions,
    startup_budget: Duration,
) -> Result<ChromeProcess, String> {
    try_launch_chrome_with_seed(chrome_path, options, cfg!(windows), startup_budget)
}

fn try_launch_chrome_with_seed(
    chrome_path: &Path,
    options: &LaunchOptions,
    seed_local_state: bool,
    startup_budget: Duration,
) -> Result<ChromeProcess, String> {
    launch_attempt(
        chrome_path,
        options,
        seed_local_state,
        std::time::Instant::now() + startup_budget,
        cfg!(unix),
    )
}

fn launch_attempt(
    chrome_path: &Path,
    options: &LaunchOptions,
    seed_local_state: bool,
    deadline: std::time::Instant,
    use_lifetime_pipe: bool,
) -> Result<ChromeProcess, String> {
    let ChromeArgs {
        args,
        user_data_dir,
        temp_user_data_dir,
    } = build_chrome_args(options)?;
    #[cfg(unix)]
    let args = {
        let mut args = args;
        args.retain(|arg| {
            arg != "--remote-debugging-pipe" && !arg.starts_with("--remote-debugging-pipe=")
        });
        if use_lifetime_pipe {
            args.insert(0, "--remote-debugging-pipe".into());
        }
        args
    };

    let cleanup_temp_dir = |dir: &Option<PathBuf>| {
        if let Some(ref d) = dir {
            let _ = std::fs::remove_dir_all(d);
        }
    };

    if seed_local_state {
        if let Err(error) = prepare_profile_local_state(&user_data_dir) {
            cleanup_temp_dir(&temp_user_data_dir);
            return Err(error);
        }
    }

    // Disable Chrome's speculative preloading (`NETWORK_PREDICTION_NEVER`) on
    // launcher-owned temporary profiles so speculation-rules prefetch/prerender
    // cannot bypass `Fetch.enable` network guards during Poppy joins. Named
    // Chrome profiles copied to a temp dir are seeded when copied; persistent
    // user `--profile` directories are never mutated.
    if temp_user_data_dir.is_some() && !args_override_user_data_dir(&options.args) {
        prepare_profile_preferences(&user_data_dir, &args);
    }

    // Mitigate stale DevToolsActivePort risk (e.g., previous crash left it behind).
    // Puppeteer does similar cleanup before spawning.
    let _ = std::fs::remove_file(user_data_dir.join("DevToolsActivePort"));

    #[cfg(target_os = "linux")]
    let temp_nss_home = match resolve_prepared_nss_home(options) {
        Ok(home) => home,
        Err(error) => {
            cleanup_temp_dir(&temp_user_data_dir);
            return Err(error);
        }
    };
    #[cfg(not(target_os = "linux"))]
    let temp_nss_home: Option<PreparedNssHome> = None;

    #[cfg(target_os = "linux")]
    let xvfb = maybe_start_xvfb(options);

    #[cfg(not(windows))]
    let mut cmd = Command::new(chrome_path);
    #[cfg(not(windows))]
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    // Scope the virtual display and its auth cookie to the Chrome child;
    // the daemon's own environment is left untouched.
    #[cfg(target_os = "linux")]
    if let Some(ref x) = xvfb {
        cmd.env("DISPLAY", &x.display);
        cmd.env("XAUTHORITY", &x.auth_file);
    }
    #[cfg(target_os = "linux")]
    if let Some(ref home) = temp_nss_home {
        cmd.env("HOME", home.path());
        cmd.env("XDG_DATA_HOME", home.path().join(".local/share"));
    }

    // Place Chrome in its own process group so we can kill the entire tree
    // (main process + GPU/renderer/utility/crashpad helpers) with a single
    // killpg(), preventing orphaned processes (issue #1113).
    //
    // NOTE: Do NOT use PR_SET_PDEATHSIG here. Chrome is spawned via
    // tokio::task::spawn_blocking, and PR_SET_PDEATHSIG fires when the
    // *thread* that forked the child exits, not the process. Tokio reaps
    // idle blocking threads after ~10s, which kills Chrome (issue #1157).
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(unix)]
    let (lifetime_pipe, reserved_pipe_fds) = if use_lifetime_pipe {
        let (pipe, reserved) = install_lifetime_pipe(&mut cmd).map_err(|error| {
            cleanup_temp_dir(&temp_user_data_dir);
            format!("Failed to create Chrome lifetime pipe: {error}")
        })?;
        (Some(pipe), Some(reserved))
    } else {
        (None, None)
    };

    #[cfg(not(windows))]
    let spawned = cmd.spawn();
    #[cfg(unix)]
    {
        drop(reserved_pipe_fds);
        drop(cmd); // Release the parent's copy of the Chrome end immediately.
    }
    #[cfg(windows)]
    let spawned = Child::spawn(chrome_path, &args, options.effectively_headless());
    let mut child = spawned.map_err(|e| {
        cleanup_temp_dir(&temp_user_data_dir);
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "engine_not_installed: Chrome not found at {:?}: {}",
                chrome_path, e
            )
        } else {
            format!("Failed to launch Chrome at {:?}: {}", chrome_path, e)
        }
    })?;

    let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
    let (ws_tx, ws_rx) = mpsc::channel();
    let stderr: Option<Box<dyn Read + Send>> = child.stderr.take().map(|s| Box::new(s) as _);
    spawn_chrome_stderr_reader(stderr, ws_tx, stderr_tail.clone());

    let mut process = ChromeProcess {
        #[cfg(unix)]
        group: process_group_id(child.id()),
        child,
        ws_url: String::new(),
        temp_user_data_dir,
        temp_nss_home,
        #[cfg(unix)]
        lifetime_pipe,
        launch_args: args,
        #[cfg(target_os = "linux")]
        xvfb,
    };
    match wait_for_devtools_endpoint(&mut process, &user_data_dir, &ws_rx, deadline) {
        Ok(url) => process.ws_url = url,
        Err(error) => {
            let sandboxed = sandboxed_chrome(chrome_path, &process.launch_args);
            drop(process);
            let tail = collect_stderr_tail(&ws_rx, &stderr_tail, STDERR_DRAIN_GRACE);
            // Some launch wrappers close all non-stdio fds. Retry only that
            // diagnostic, once, within the original launch attempt's deadline.
            #[cfg(unix)]
            if use_lifetime_pipe
                && std::time::Instant::now() < deadline
                && tail.iter().any(|line| {
                    line.contains("Remote debugging pipe file descriptors are not open")
                })
            {
                return launch_attempt(chrome_path, options, seed_local_state, deadline, false);
            }
            return Err(chrome_launch_error(&error, &tail, sandboxed));
        }
    }
    Ok(process)
}

/// Reads Chrome stderr for the life of the process, so a full pipe can never
/// block Chrome. The DevTools URL goes to `ws_tx` and the last lines stay in
/// `tail` for launch diagnostics.
fn spawn_chrome_stderr_reader(
    stderr: Option<Box<dyn Read + Send>>,
    ws_tx: mpsc::Sender<String>,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let Some(stderr) = stderr else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("chrome-stderr-drain".into())
        .spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                if let Some(url) = line.strip_prefix(DEVTOOLS_LISTENING_PREFIX) {
                    let _ = ws_tx.send(url.trim().to_string());
                }
                let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                if tail.len() == STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line.trim_end_matches('\r').to_string());
            }
        });
}

/// Waits briefly for the stderr reader to finish, then snapshots its tail.
///
/// The reader is never joined outright: a killed tree can leave a helper
/// holding the pipe, and a diagnostic wait must not become the hang itself.
fn collect_stderr_tail(
    ws_rx: &mpsc::Receiver<String>,
    tail: &Arc<Mutex<VecDeque<String>>>,
    grace: Duration,
) -> Vec<String> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match ws_rx.recv_timeout(remaining.min(CHROME_READINESS_POLL)) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    tail.lock()
        .map(|tail| tail.iter().cloned().collect())
        .unwrap_or_default()
}

/// Waits for Chrome to publish its DevTools endpoint, bounded by `deadline`.
///
/// The endpoint comes from DevToolsActivePort or from the stderr line the
/// reader forwards. A silent launch is reported at the deadline instead of
/// blocking on a pipe, so a wedged Chrome cannot outlast the caller.
fn wait_for_devtools_endpoint(
    process: &mut ChromeProcess,
    user_data_dir: &Path,
    ws_rx: &mpsc::Receiver<String>,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let mut stderr_closed = false;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("Timeout waiting for the Chrome DevTools endpoint".to_string());
        }

        match ws_rx.recv_timeout(remaining.min(CHROME_READINESS_POLL)) {
            Ok(url) => return Ok(url),
            Err(mpsc::RecvTimeoutError::Disconnected) => stderr_closed = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if let Some((port, ws_path)) = read_devtools_active_port(user_data_dir) {
            return Ok(format!("ws://127.0.0.1:{}{}", port, ws_path));
        }

        match process.try_wait() {
            Ok(Some(status)) => {
                let code = status
                    .code()
                    .map(|c| format!("{}", c))
                    .unwrap_or_else(|| "unknown".to_string());
                return Err(format!(
                    "Chrome exited early (exit code: {}) without a DevTools endpoint",
                    code
                ));
            }
            Ok(None) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Err("Chrome exited early without a DevTools endpoint".to_string());
            }
            Err(error) => {
                return Err(format!("Failed to check Chrome process status: {error}"));
            }
        }

        if stderr_closed {
            std::thread::sleep(remaining.min(CHROME_READINESS_POLL));
        }
    }
}

/// Whether `arg` asks Chrome to run without its sandbox. Chromium accepts one or
/// two leading dashes and a bare or valued switch, so `-no-sandbox` and
/// `--no-sandbox=1` count as well.
fn is_no_sandbox_switch(arg: &str) -> bool {
    let switch = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
    let Some(switch) = switch else {
        return false;
    };
    let (name, _value) = switch.split_once('=').unwrap_or((switch, ""));
    name == "no-sandbox"
}

/// Whether `args` already ask Chrome to run without its sandbox. Chrome stops
/// parsing switches at a bare `--`, so anything after it is a positional
/// argument and a `--no-sandbox` there leaves the sandbox on.
fn has_no_sandbox_switch(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| is_no_sandbox_switch(arg))
}

/// Returns the Chrome binary when it was launched with its sandbox enabled,
/// so sandbox-specific hints only apply when the sandbox could have failed.
fn sandboxed_chrome<'a>(chrome_path: &'a Path, args: &[String]) -> Option<&'a Path> {
    (!has_no_sandbox_switch(args)).then_some(chrome_path)
}

/// Reports an automatic `--no-sandbox` under AGENT_BROWSER_DEBUG, so a silently
/// disabled browser sandbox can still be traced to its cause.
fn log_no_sandbox_added(inside_macos_sandbox: bool) {
    if std::env::var_os("AGENT_BROWSER_DEBUG").is_none() {
        return;
    }
    let reason = if inside_macos_sandbox {
        "agent-browser runs inside a macOS sandbox, which cannot nest Chrome's own"
    } else {
        "the launch environment does not support Chrome's sandbox"
    };
    let _ = writeln!(
        std::io::stderr(),
        "[chrome] adding --no-sandbox: {}",
        reason
    );
}

fn chrome_launch_error(
    message: &str,
    stderr_lines: &[String],
    sandboxed_chrome: Option<&Path>,
) -> String {
    format_chrome_launch_error(message, stderr_lines, || {
        sandboxed_chrome.and_then(apparmor_sandbox_hint)
    })
}

/// Builds the launch error. `sandbox_hint` is only called when the failure
/// looks sandbox-related (no stderr at all, or stderr mentioning the sandbox
/// or namespaces); its hint is placed before the generic `--no-sandbox` hint.
fn format_chrome_launch_error(
    message: &str,
    stderr_lines: &[String],
    sandbox_hint: impl FnOnce() -> Option<String>,
) -> String {
    let relevant: Vec<&String> = stderr_lines
        .iter()
        .filter(|l| {
            let lower = l.to_lowercase();
            lower.contains("error")
                || lower.contains("fatal")
                || lower.contains("sandbox")
                || lower.contains("namespace")
                || lower.contains("permission")
                || lower.contains("cannot")
                || lower.contains("failed")
                || lower.contains("abort")
        })
        .collect();

    if relevant.is_empty() {
        if stderr_lines.is_empty() {
            return format!(
                "{} (no stderr output from Chrome){}\nHint: try passing --args \"--no-sandbox\" if Chrome crashes silently in your environment",
                message,
                prefixed_hint(sandbox_hint())
            );
        }
        let last_lines: Vec<&String> = stderr_lines.iter().rev().take(5).collect();
        return format!(
            "{}\nChrome stderr (last {} lines):\n  {}",
            message,
            last_lines.len(),
            last_lines
                .into_iter()
                .rev()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }

    let hint = if relevant.iter().any(|l| {
        let lower = l.to_lowercase();
        lower.contains("sandbox") || lower.contains("namespace")
    }) {
        format!(
            "{}\nHint: try --args \"--no-sandbox\" (required in containers, VMs, and some Linux setups)",
            prefixed_hint(sandbox_hint())
        )
    } else {
        String::new()
    };

    format!(
        "{}\nChrome stderr:\n  {}{}",
        message,
        relevant
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  "),
        hint
    )
}

fn prefixed_hint(hint: Option<String>) -> String {
    hint.map(|h| format!("\nHint: {}", h)).unwrap_or_default()
}

/// When this sysctl reads 1, AppArmor only lets binaries covered by an AppArmor
/// profile create unprivileged user namespaces (Ubuntu 23.10+, per Chromium's
/// apparmor-userns-restrictions notes).
#[cfg(target_os = "linux")]
const APPARMOR_USERNS_SYSCTL: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

/// Returns a hint when the AppArmor user namespace restriction is the likely
/// reason the Chrome sandbox failed to start. Only the Chrome downloaded by
/// `agent-browser install` is flagged: no AppArmor profile covers it, while a
/// system-wide Google Chrome install usually is covered.
#[cfg(target_os = "linux")]
fn apparmor_sandbox_hint(chrome_path: &Path) -> Option<String> {
    let restricted = std::fs::read_to_string(APPARMOR_USERNS_SYSCTL)
        .map(|value| value.trim() == "1")
        .unwrap_or(false);
    let downloaded = chrome_path.starts_with(crate::install::get_browsers_dir());
    apparmor_sandbox_hint_for(restricted, downloaded, || {
        // Snap Chromium is left out on purpose: it has its own launch issues.
        find_linux_browser(
            LINUX_BROWSER_CANDIDATES
                .into_iter()
                .filter(|name| name.starts_with("google-chrome")),
        )
    })
}

#[cfg(not(target_os = "linux"))]
fn apparmor_sandbox_hint(_chrome_path: &Path) -> Option<String> {
    None
}

/// Decides the AppArmor hint from its inputs. `find_system_chrome` is only
/// called when the hint applies.
#[cfg(any(target_os = "linux", test))]
fn apparmor_sandbox_hint_for(
    restricted: bool,
    downloaded: bool,
    find_system_chrome: impl FnOnce() -> Option<PathBuf>,
) -> Option<String> {
    if !restricted || !downloaded {
        return None;
    }
    let cause = "AppArmor restricts unprivileged user namespaces on this system \
         (kernel.apparmor_restrict_unprivileged_userns=1), which likely blocks the sandbox \
         of the Chrome downloaded by `agent-browser install`.";
    Some(match find_system_chrome() {
        Some(path) => format!(
            "{} Use the system Chrome instead: --executable-path {} \
             (or set AGENT_BROWSER_EXECUTABLE_PATH)",
            cause,
            path.display()
        ),
        None => format!(
            "{} Install Google Chrome system-wide and pass it with --executable-path \
             (or set AGENT_BROWSER_EXECUTABLE_PATH)",
            cause
        ),
    })
}

/// Browser binaries looked up on PATH on Linux and Android, in order of preference.
#[cfg(any(target_os = "linux", target_os = "android"))]
const LINUX_BROWSER_CANDIDATES: [&str; 6] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium-browser",
    "chromium",
    "brave-browser",
    "brave-browser-stable",
];

/// Returns the first of `names` found on PATH.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn find_linux_browser<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<PathBuf> {
    for name in names {
        if let Ok(output) = Command::new("which").arg(name).output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
            }
        }
    }
    None
}

/// Finds Chrome from the install cache, macOS Applications directories, or system paths.
pub fn find_chrome() -> Option<PathBuf> {
    // 1. Check Chrome downloaded by `agent-browser install`
    if let Some(p) = crate::install::find_installed_chrome() {
        return Some(p);
    }

    // If the cache directory exists but no Chrome was found, warn -- this
    // likely means the cache is corrupted or the directory layout is unexpected.
    let cache_dir = crate::install::get_browsers_dir();
    if cache_dir.exists() {
        let _ = writeln!(
            std::io::stderr(),
            "Warning: Chrome cache directory exists ({}) but no Chrome binary found inside. \
             Falling back to system Chrome. Run `agent-browser install` to re-download.",
            cache_dir.display()
        );
    }

    // 2. Check system-installed Chrome
    #[cfg(target_os = "macos")]
    {
        let home_applications = std::env::home_dir().map(|home| home.join("Applications"));
        if let Some(path) =
            find_macos_chrome(Path::new("/Applications"), home_applications.as_deref())
        {
            return Some(path);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Some(path) = find_linux_browser(LINUX_BROWSER_CANDIDATES) {
            return Some(path);
        }
    }

    #[cfg(target_os = "windows")]
    {
        let candidates = [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let chrome = PathBuf::from(&local).join(r"Google\Chrome\Application\chrome.exe");
            if chrome.exists() {
                return Some(chrome);
            }
            let brave =
                PathBuf::from(&local).join(r"BraveSoftware\Brave-Browser\Application\brave.exe");
            if brave.exists() {
                return Some(brave);
            }
        }
        for c in &candidates {
            let p = PathBuf::from(c);
            if p.exists() {
                return Some(p);
            }
        }
    }

    // 3. Fallback: check Puppeteer / Playwright browser caches
    if let Some(p) = find_puppeteer_chrome() {
        return Some(p);
    }
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    if let Some(p) = find_playwright_chromium() {
        return Some(p);
    }

    None
}

#[cfg(any(target_os = "macos", test))]
fn find_macos_chrome(
    system_applications: &Path,
    home_applications: Option<&Path>,
) -> Option<PathBuf> {
    let candidates = [
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        "Chromium.app/Contents/MacOS/Chromium",
        "Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    for applications in std::iter::once(system_applications).chain(home_applications) {
        for candidate in &candidates {
            let path = applications.join(candidate);
            if path.exists() {
                return Some(path);
            }
        }
    }
    None
}

pub fn read_devtools_active_port(user_data_dir: &Path) -> Option<(u16, String)> {
    let path = user_data_dir.join("DevToolsActivePort");
    let content = std::fs::read_to_string(&path).ok()?;
    let mut lines = content.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let ws_path = lines
        .next()
        .unwrap_or("/devtools/browser")
        .trim()
        .to_string();
    Some((port, ws_path))
}

pub async fn auto_connect_cdp() -> Result<String, String> {
    let user_data_dirs = get_chrome_user_data_dirs();

    for dir in &user_data_dirs {
        if let Some((port, ws_path)) = read_devtools_active_port(dir) {
            match resolve_cdp_from_active_port(port, &ws_path).await {
                Ok(ws_url) => return Ok(ws_url),
                // Chrome is alive and still showing the permission prompt.
                // Probing further would open another prompt (#1365).
                Err(ActivePortError::AwaitingApproval) => {
                    return Err(format!(
                        "Chrome is waiting for remote-debugging approval on port {}. Approve the prompt in Chrome and retry.",
                        port
                    ));
                }
                Err(ActivePortError::Unreachable(_)) => {}
            }
            // Port is dead — remove the stale file so future runs skip it.
            let stale = dir.join("DevToolsActivePort");
            let _ = std::fs::remove_file(&stale);
        }
    }

    // Fallback: probe common ports
    for port in [9222u16, 9229] {
        if let Ok(ws_url) = discover_cdp_url("127.0.0.1", port, None).await {
            return Ok(ws_url);
        }
    }

    Err("No running Chrome instance found. Launch Chrome with --remote-debugging-port or use --cdp.".to_string())
}

/// Resolve a CDP WebSocket URL from a DevToolsActivePort entry.
///
/// Tries the exact WebSocket path from DevToolsActivePort first (single
/// prompt on M144+), then falls back to legacy HTTP discovery for older
/// Chrome versions. This order avoids triggering duplicate remote-debugging
/// permission prompts (#1210, #1206).
async fn resolve_cdp_from_active_port(port: u16, ws_path: &str) -> Result<String, ActivePortError> {
    resolve_cdp_from_active_port_within(port, ws_path, AUTO_CONNECT_WS_VERIFY_TIMEOUT).await
}

#[derive(Debug, PartialEq)]
enum ActivePortError {
    /// The handshake stayed open past the timeout: Chrome is holding it for
    /// the remote-debugging permission prompt.
    AwaitingApproval,
    Unreachable(String),
}

async fn resolve_cdp_from_active_port_within(
    port: u16,
    ws_path: &str,
    timeout: Duration,
) -> Result<String, ActivePortError> {
    let ws_url = format!("ws://127.0.0.1:{}{}", port, ws_path);
    match verify_ws_endpoint(&ws_url, timeout).await {
        WsVerify::Live => return Ok(ws_url),
        WsVerify::TimedOut => return Err(ActivePortError::AwaitingApproval),
        WsVerify::Failed => {}
    }

    // Pre-M144 fallback: HTTP endpoints (/json/version, /json/list, etc.)
    if let Ok(ws_url) = discover_cdp_url("127.0.0.1", port, None).await {
        return Ok(ws_url);
    }

    Err(ActivePortError::Unreachable(format!(
        "Cannot connect to Chrome on port {}: both direct WebSocket and HTTP discovery failed",
        port
    )))
}

/// How long `--auto-connect` keeps the direct WebSocket handshake open.
/// Chrome 144+ holds the handshake while it shows the remote-debugging
/// permission prompt, so this must leave time to approve it (#1365). It stays
/// below the client's 30s read timeout (`connection::read_timeout_for`) so the
/// daemon answers before the client gives up and retries.
const AUTO_CONNECT_WS_VERIFY_TIMEOUT: Duration = Duration::from_secs(20);

enum WsVerify {
    Live,
    TimedOut,
    Failed,
}

/// Verify that a WebSocket endpoint is a live CDP server by sending
/// `Browser.getVersion` and checking for a valid response.
async fn verify_ws_endpoint(ws_url: &str, timeout: Duration) -> WsVerify {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let result = tokio::time::timeout(timeout, async {
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.ok()?;
        let cmd = r#"{"id":1,"method":"Browser.getVersion"}"#;
        ws.send(Message::Text(cmd.into())).await.ok()?;
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if v.get("id").and_then(|id| id.as_u64()) == Some(1) {
                        let _ = ws.close(None).await;
                        return Some(());
                    }
                }
            }
        }
        None
    })
    .await;
    match result {
        Ok(Some(())) => WsVerify::Live,
        Ok(None) => WsVerify::Failed,
        Err(_) => WsVerify::TimedOut,
    }
}

/// Returns the default Chrome user-data directory paths for the current platform.
/// Includes Chrome, Chrome Canary, Chromium, and Brave.
pub fn get_chrome_user_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::home_dir() {
            let base = home.join("Library/Application Support");
            for name in [
                "Google/Chrome",
                "Google/Chrome Canary",
                "Chromium",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs.push(base.join(name));
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::home_dir() {
            let config = home.join(".config");
            for name in [
                "google-chrome",
                "google-chrome-unstable",
                "chromium",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs.push(config.join(name));
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            for name in [
                r"Google\Chrome\User Data",
                r"Google\Chrome SxS\User Data",
                r"Chromium\User Data",
                r"BraveSoftware\Brave-Browser\User Data",
            ] {
                dirs.push(base.join(name));
            }
        }
    }

    dirs
}

/// Returns true if the given string looks like a Chrome profile name rather than
/// a file path. A profile name contains no `/`, `\`, or `~` characters.
pub fn is_chrome_profile_name(s: &str) -> bool {
    !s.contains('/') && !s.contains('\\') && !s.contains('~')
}

/// Returns the first existing Chrome user-data directory that contains a
/// `Local State` file.
pub fn find_chrome_user_data_dir() -> Option<PathBuf> {
    get_chrome_user_data_dirs()
        .into_iter()
        .find(|dir| dir.join("Local State").is_file())
}

/// A Chrome profile entry parsed from `Local State`.
#[derive(Debug, Clone)]
pub struct ChromeProfile {
    /// The directory name (e.g., "Default", "Profile 1").
    pub directory: String,
    /// The user-visible display name (e.g., "Person 1").
    pub name: String,
}

/// Lists all Chrome profiles found in the given user-data directory by reading
/// the `Local State` JSON file. Returns an empty vec if the file is missing,
/// malformed, or lacks the expected `profile.info_cache` key.
pub fn list_chrome_profiles(user_data_dir: &Path) -> Vec<ChromeProfile> {
    let local_state_path = user_data_dir.join("Local State");
    let content = match std::fs::read_to_string(&local_state_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let info_cache = match json.get("profile").and_then(|p| p.get("info_cache")) {
        Some(obj) if obj.is_object() => obj.as_object().unwrap(),
        _ => return Vec::new(),
    };

    let mut profiles: Vec<ChromeProfile> = info_cache
        .iter()
        .map(|(dir_name, info)| {
            let display_name = info
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or(dir_name)
                .to_string();
            ChromeProfile {
                directory: dir_name.clone(),
                name: display_name,
            }
        })
        .collect();
    profiles.sort_by(|a, b| a.directory.cmp(&b.directory));
    profiles
}

/// Resolves a profile input string to a Chrome profile directory name using
/// three-tier matching:
/// 1. Exact directory name match
/// 2. Case-insensitive display name match (error if ambiguous)
/// 3. Case-insensitive directory name match
///
/// Returns the resolved directory name, or an error with available profiles.
pub fn resolve_chrome_profile(user_data_dir: &Path, input: &str) -> Result<String, String> {
    let profiles = list_chrome_profiles(user_data_dir);

    if profiles.is_empty() {
        return Err(format!(
            "No Chrome profiles found in {}.\n\
             If you meant a directory path, use a full path (e.g., /path/to/profile).",
            user_data_dir.display()
        ));
    }

    // Tier 1: exact directory name match
    if let Some(p) = profiles.iter().find(|p| p.directory == input) {
        return Ok(p.directory.clone());
    }

    // Tier 2: case-insensitive display name match
    let input_lower = input.to_lowercase();
    let display_matches: Vec<&ChromeProfile> = profiles
        .iter()
        .filter(|p| p.name.to_lowercase() == input_lower)
        .collect();
    match display_matches.len() {
        1 => return Ok(display_matches[0].directory.clone()),
        n if n > 1 => {
            return Err(format!(
                "Ambiguous profile name \"{}\". Multiple profiles match:\n{}\n\
                 Use the directory name instead.",
                input,
                format_profile_list(&display_matches)
            ));
        }
        _ => {}
    }

    // Tier 3: case-insensitive directory name match
    if let Some(p) = profiles
        .iter()
        .find(|p| p.directory.to_lowercase() == input_lower)
    {
        return Ok(p.directory.clone());
    }

    let all_profiles: Vec<&ChromeProfile> = profiles.iter().collect();
    Err(format!(
        "Chrome profile \"{}\" not found. Available profiles:\n{}\n\
         If you meant a directory path, use a full path (e.g., /path/to/profile).",
        input,
        format_profile_list(&all_profiles)
    ))
}

fn format_profile_list(profiles: &[&ChromeProfile]) -> String {
    profiles
        .iter()
        .map(|p| format!("  {} ({})", p.directory, p.name))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Seeds `Local State` so Chrome on Windows skips its blank-password `LogonUser` probe (event 4625 per fresh profile).
/// `os_password_last_changed` is an int64 pref, stored as a JSON string.
fn seed_blank_password_probe_cache(user_data_dir: &Path) -> std::io::Result<()> {
    let local_state = serde_json::json!({
        "password_manager": {
            "os_password_blank": false,
            "os_password_last_changed": i64::MAX.to_string(),
        }
    });
    let path = user_data_dir.join("Local State");
    let mut file = std::fs::File::create_new(&path)?;
    let result = file.write_all(local_state.to_string().as_bytes());
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    result
}

/// Ensures `Local State` exists in the profile directory without overwriting an existing file.
fn prepare_profile_local_state(user_data_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(user_data_dir)
        .map_err(|e| format!("Failed to initialize Windows Chrome profile: {e}"))?;
    match seed_blank_password_probe_cache(user_data_dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("Failed to initialize Windows Chrome profile: {e}")),
    }
}

/// Extracts the active profile subdirectory from `--profile-directory=...` as a
/// single normalized path component (no trailing slashes or traversal);
/// defaults to `"Default"`.
fn profile_directory_name(args: &[String]) -> &std::ffi::OsStr {
    let mut selected: Option<&str> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--profile-directory=") {
            selected = Some(val);
        } else if arg == "--profile-directory" {
            if let Some(val) = iter.next() {
                selected = Some(val.as_str());
            }
        }
    }
    selected
        .and_then(|name| {
            let mut comps = Path::new(name).components();
            match (comps.next(), comps.next()) {
                (Some(std::path::Component::Normal(segment)), None) => Some(segment),
                _ => None,
            }
        })
        .unwrap_or_else(|| std::ffi::OsStr::new("Default"))
}

fn args_override_user_data_dir(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="))
}

fn path_is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Seeds `net.network_prediction_options = 2` (`NETWORK_PREDICTION_NEVER`) in
/// a launcher-owned temporary Chrome profile's `Preferences` file while
/// preserving any existing keys. Refuses to follow symlinks on the root,
/// profile directory, or `Preferences` file. Poppy joins independently verify
/// `disabledByPreference: true` via CDP `Preload.enable` before navigating.
fn prepare_profile_preferences(user_data_dir: &Path, args: &[String]) {
    if path_is_symlink(user_data_dir) {
        return;
    }
    let profile_dir = user_data_dir.join(profile_directory_name(args));
    if path_is_symlink(&profile_dir) {
        return;
    }
    if std::fs::create_dir_all(&profile_dir).is_err() {
        return;
    }
    if path_is_symlink(&profile_dir) {
        return;
    }
    let preferences_path = profile_dir.join("Preferences");
    if path_is_symlink(&preferences_path) {
        return;
    }
    let mut preferences = match std::fs::read(&preferences_path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(map)) => serde_json::Value::Object(map),
            _ => return,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => return,
    };
    let Some(root) = preferences.as_object_mut() else {
        return;
    };
    let net = root
        .entry("net".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !net.is_object() {
        *net = serde_json::json!({});
    }
    if let Some(net_map) = net.as_object_mut() {
        net_map.insert(
            "network_prediction_options".to_string(),
            serde_json::json!(2),
        );
    }
    // Disable non-proxied WebRTC UDP at the profile level so pages running in a
    // pinned proxy context cannot leak direct UDP traffic even after a join
    // restores `RTCPeerConnection`.
    let webrtc = root
        .entry("webrtc".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !webrtc.is_object() {
        *webrtc = serde_json::json!({});
    }
    if let Some(webrtc_map) = webrtc.as_object_mut() {
        webrtc_map.insert(
            "ip_handling_policy".to_string(),
            serde_json::json!("disable_non_proxied_udp"),
        );
    }
    let Ok(bytes) = serde_json::to_vec(&preferences) else {
        return;
    };
    let candidate = profile_dir.join(format!(".Preferences-{}.tmp", uuid::Uuid::new_v4()));
    if std::fs::write(&candidate, bytes).is_ok() {
        let _ = std::fs::rename(&candidate, &preferences_path);
    }
    let _ = std::fs::remove_file(&candidate);
}

/// Directories to exclude when copying a Chrome profile. These are large
/// non-auth directories that are not needed for reusing login state, plus the
/// extension and session directories that would otherwise restore unrelated
/// tabs and background workers and make the copy exceed the CLI timeout
/// (#2637). Sign-in state lives in files (`Cookies`, `Login Data`, `Web Data`)
/// and in the `Local Storage`, `Session Storage` and `IndexedDB` directories,
/// which stay: sites that keep their session token in IndexedDB (Firebase Auth,
/// several SPAs) drop out of the profile otherwise.
const PROFILE_COPY_EXCLUDE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "Service Worker",
    "blob_storage",
    "File System",
    "GCM Store",
    "optimization_guide",
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "component_crx_cache",
    "Extensions",
    "Extension State",
    "Extension Rules",
    "Extension Scripts",
    "Local Extension Settings",
    "Sync Extension Settings",
    "Managed Extension Settings",
    "Sessions",
    "shared_proto_db",
    "Site Characteristics Database",
    "Segmentation Platform",
    "Sync Data",
    "Media Cache",
    "Application Cache",
    "Platform Notifications",
];

/// Files to exclude when copying a Chrome profile: browsing history and the
/// session files that make Chrome restore every tab the human had open
/// (#2637). Files that hold sign-in state (`Cookies`, `Network/Cookies`,
/// `Login Data`, `Web Data`, `Local State`, `Preferences`) are always copied.
const PROFILE_COPY_EXCLUDE_FILES: &[&str] = &[
    "History",
    "History-journal",
    "History Provider Cache",
    "Favicons",
    "Favicons-journal",
    "Top Sites",
    "Top Sites-journal",
    "Visited Links",
    "Shortcuts",
    "Shortcuts-journal",
    "Media History",
    "Media History-journal",
    "Network Action Predictor",
    "Current Session",
    "Current Tabs",
    "Last Session",
    "Last Tabs",
];

/// Copies a Chrome profile subdirectory and `Local State` to a temp directory
/// with a two-level structure suitable for `--user-data-dir`. Returns the temp
/// directory path on success.
///
/// The copy is best-effort: individual file failures (e.g., `SingletonLock`)
/// are skipped with a warning. If the source profile directory is missing or
/// the temp dir cannot be created, returns an error after cleaning up.
/// A copied `Preferences` with `profile.exit_type` of `Crashed` is set to `Normal`, best effort.
pub fn copy_chrome_profile(
    user_data_dir: &Path,
    profile_directory: &str,
    deadline: std::time::Instant,
) -> Result<PathBuf, String> {
    let temp_dir =
        std::env::temp_dir().join(format!("agent-browser-profile-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create temp profile dir: {}", e))?;

    // Copy Local State (non-fatal if missing or unreadable)
    let local_state_src = user_data_dir.join("Local State");
    if let Err(e) = std::fs::copy(&local_state_src, temp_dir.join("Local State")) {
        let _ = writeln!(
            std::io::stderr(),
            "Warning: could not copy Local State from {}: {}",
            local_state_src.display(),
            e
        );
    }

    // Copy profile subdirectory
    let src_profile = user_data_dir.join(profile_directory);
    if !src_profile.is_dir() {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!(
            "Profile directory not found: {}",
            src_profile.display()
        ));
    }
    let dst_profile = temp_dir.join(profile_directory);
    if let Err(e) = copy_dir_recursive(&src_profile, &dst_profile, deadline) {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!("Failed to copy profile: {}", e));
    }

    let preferences_path = dst_profile.join("Preferences");
    let normalized = (|| {
        let bytes = std::fs::read(&preferences_path).ok()?;
        let mut preferences: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let exit_type = preferences.pointer_mut("/profile/exit_type")?;
        if exit_type.as_str() != Some("Crashed") {
            return None;
        }
        *exit_type = serde_json::Value::String("Normal".to_string());
        serde_json::to_vec(&preferences).ok()
    })();
    if let Some(bytes) = normalized {
        let candidate = dst_profile.join(format!(".Preferences-{}.tmp", uuid::Uuid::new_v4()));
        if std::fs::write(&candidate, bytes).is_ok() {
            let _ = std::fs::rename(&candidate, &preferences_path);
        }
        let _ = std::fs::remove_file(&candidate);
    }

    Ok(temp_dir)
}

/// Recursively copies a directory, skipping entries in
/// [`PROFILE_COPY_EXCLUDE_DIRS`] and [`PROFILE_COPY_EXCLUDE_FILES`] and any
/// symlink. Individual file copy failures are logged to stderr but do not fail
/// the operation.
fn copy_dir_recursive(src: &Path, dst: &Path, deadline: std::time::Instant) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("Failed to create directory {}: {}", dst.display(), e))?;

    let entries = std::fs::read_dir(src)
        .map_err(|e| format!("Failed to read directory {}: {}", src.display(), e))?;

    for entry in entries {
        if std::time::Instant::now() >= deadline {
            return Err("Profile copy timed out".to_string());
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: failed to read entry in {}: {}",
                    src.display(),
                    e
                );
                continue;
            }
        };

        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path();
        let dst_path = dst.join(&name);

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: failed to get file type for {}: {}",
                    src_path.display(),
                    e
                );
                continue;
            }
        };

        // A profile directory is user-writable, so a link inside it can point
        // anywhere: `fs::copy` would follow it and pull the target's contents
        // into the copy, and a link loop would recurse forever. Skip links.
        if file_type.is_symlink() {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: skipping symlink {} in the profile copy",
                src_path.display()
            );
            continue;
        }

        if file_type.is_dir() {
            if PROFILE_COPY_EXCLUDE_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            copy_dir_recursive(&src_path, &dst_path, deadline)?;
        } else if PROFILE_COPY_EXCLUDE_FILES.contains(&name_str.as_ref()) {
            continue;
        } else if let Err(e) = std::fs::copy(&src_path, &dst_path) {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: failed to copy {}: {}",
                src_path.display(),
                e
            );
        }
    }

    Ok(())
}

/// Returns true if Chrome's sandbox should be disabled because the environment
/// doesn't support it (nested macOS sandboxes, containers, VMs, CI runners,
/// running as root). `inside_macos_sandbox` is passed in so the decision can be
/// tested on every platform.
fn should_disable_sandbox_in(existing_args: &[String], inside_macos_sandbox: bool) -> bool {
    if has_no_sandbox_switch(existing_args) {
        return false; // already set by user
    }

    // macOS refuses to apply a sandbox to a process that already has one, so
    // Chrome's helper processes cannot start while agent-browser itself runs
    // under Seatbelt (sandbox-exec, sandbox_init, App Sandbox). The outer
    // sandbox confines the browser, as a container does in the checks below.
    if inside_macos_sandbox {
        return true;
    }

    // CI environments (GitHub Actions, GitLab CI, etc.) often lack user namespace
    // support due to AppArmor or kernel restrictions.
    if std::env::var("CI").is_ok() {
        return true;
    }

    #[cfg(unix)]
    {
        // Root user -- standard container default, Chrome sandbox requires non-root
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }

        // Docker container
        if Path::new("/.dockerenv").exists() {
            return true;
        }

        // Podman container
        if Path::new("/run/.containerenv").exists() {
            return true;
        }

        // Generic container detection: cgroup contains docker/kubepods/lxc
        if let Ok(cgroup) = std::fs::read_to_string("/proc/1/cgroup") {
            if cgroup.contains("docker") || cgroup.contains("kubepods") || cgroup.contains("lxc") {
                return true;
            }
        }
    }

    false
}

/// Returns true when this process already runs inside a macOS Seatbelt sandbox.
#[cfg(target_os = "macos")]
fn is_inside_macos_sandbox() -> bool {
    // Only the kernel can answer, and only for this process. An inherited
    // APP_SANDBOX_CONTAINER_ID proves nothing about this process (a stale marker
    // would silently disable Chrome's sandbox), and sandbox-exec or sandbox_init
    // profiles export no variable at all. A failed query returns a negative
    // value, which leaves Chrome's own sandbox in place.
    // SAFETY: getpid returns this process's PID. A null operation with
    // SANDBOX_FILTER_NONE takes no filter arguments and dereferences no pointer.
    let confined = unsafe { sandbox_check(libc::getpid(), std::ptr::null(), SANDBOX_FILTER_NONE) };
    confined > 0
}

#[cfg(not(target_os = "macos"))]
fn is_inside_macos_sandbox() -> bool {
    false
}

#[cfg(target_os = "macos")]
extern "C" {
    /// From libsystem_sandbox, declared in `<sandbox.h>`. A null operation with
    /// `SANDBOX_FILTER_NONE` answers whether any sandbox applies to the process.
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        kind: libc::c_int,
        ...
    ) -> libc::c_int;
}

/// From `<sandbox.h>`: ask about the sandbox itself, not a filtered operation.
#[cfg(target_os = "macos")]
const SANDBOX_FILTER_NONE: libc::c_int = 0;

#[cfg(any(target_os = "linux", test))]
const MIN_DEV_SHM_AVAILABLE_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn available_filesystem_bytes(path: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();

    // SAFETY: `path` is a valid, NUL-terminated C string and `stats` points to
    // writable storage for a `statvfs` value. A successful call initializes it.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }

    let stats = unsafe { stats.assume_init() };
    let available_bytes = u128::from(stats.f_bavail).saturating_mul(u128::from(stats.f_frsize));
    Some(u64::try_from(available_bytes).unwrap_or(u64::MAX))
}

#[cfg(any(target_os = "linux", test))]
fn dev_shm_is_too_small(available_bytes: u64) -> bool {
    available_bytes < MIN_DEV_SHM_AVAILABLE_BYTES
}

/// Returns true if Chrome should use disk instead of `/dev/shm` for shared memory.
/// Prefer the actual filesystem capacity over environment markers because some
/// container runtimes expose no conventional marker and others provision a large mount.
fn should_disable_dev_shm(existing_args: &[String]) -> bool {
    if existing_args.iter().any(|a| a == "--disable-dev-shm-usage") {
        return false;
    }

    #[cfg(target_os = "linux")]
    if let Some(available_bytes) = available_filesystem_bytes(Path::new("/dev/shm")) {
        return dev_shm_is_too_small(available_bytes);
    }

    // Preserve the existing safe fallback when `/dev/shm` cannot be inspected.
    if std::env::var("CI").is_ok() {
        return true;
    }

    #[cfg(unix)]
    {
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }
        if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
            return true;
        }
        if let Ok(cgroup) = std::fs::read_to_string("/proc/1/cgroup") {
            if cgroup.contains("docker") || cgroup.contains("kubepods") || cgroup.contains("lxc") {
                return true;
            }
        }
    }

    false
}

/// Search Puppeteer's browser cache for a Chrome binary.
/// Puppeteer v19+ stores Chrome in ~/.cache/puppeteer/chrome/<platform>-<version>/
fn find_puppeteer_chrome() -> Option<PathBuf> {
    let mut search_dirs = Vec::new();

    if let Ok(custom) = std::env::var("PUPPETEER_CACHE_DIR") {
        search_dirs.push(PathBuf::from(custom).join("chrome"));
    }

    if let Some(home) = std::env::home_dir() {
        search_dirs.push(home.join(".cache/puppeteer/chrome"));
    }

    for dir in &search_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut matches: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    let candidate = build_puppeteer_binary_path(&e.path());
                    if candidate.exists() {
                        Some(candidate)
                    } else {
                        None
                    }
                })
                .collect();
            matches.sort();
            matches.reverse();
            if let Some(p) = matches.into_iter().next() {
                return Some(p);
            }
        }
    }

    None
}

#[cfg(target_os = "linux")]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    version_dir.join("chrome-linux64/chrome")
}

#[cfg(target_os = "macos")]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    // Puppeteer uses chrome-mac-arm64 or chrome-mac-x64 depending on arch
    let arm = version_dir.join(
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    );
    if arm.exists() {
        return arm;
    }
    version_dir.join(
        "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    )
}

#[cfg(target_os = "windows")]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    version_dir.join(r"chrome-win64\chrome.exe")
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    version_dir.join("chrome")
}

/// Search Playwright's browser cache for a Chromium binary.
/// Legacy fallback for users who previously installed Chromium via Playwright.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn find_playwright_chromium() -> Option<PathBuf> {
    let mut search_dirs = Vec::new();

    if let Ok(custom) = std::env::var("PLAYWRIGHT_BROWSERS_PATH") {
        search_dirs.push(PathBuf::from(custom));
    }

    if let Some(home) = std::env::home_dir() {
        search_dirs.push(home.join(".cache/ms-playwright"));
    }

    for dir in &search_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut matches: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.starts_with("chromium-"))
                        .unwrap_or(false)
                })
                .filter_map(|e| {
                    let candidate = build_playwright_binary_path(&e.path());
                    if candidate.exists() {
                        Some(candidate)
                    } else {
                        None
                    }
                })
                .collect();
            // Sort descending so the newest version wins
            matches.sort();
            matches.reverse();
            if let Some(p) = matches.into_iter().next() {
                return Some(p);
            }
        }
    }

    None
}

#[cfg(any(target_os = "linux", test))]
fn build_linux_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    // Playwright's Linux layout is chrome-linux/chrome; chrome-linux64 and
    // chrome-linux-arm64 are Chrome-for-Testing layouts kept as fallbacks.
    for rel in ["chrome-linux/chrome", "chrome-linux-arm64/chrome"] {
        let candidate = chromium_dir.join(rel);
        if candidate.exists() {
            return candidate;
        }
    }
    chromium_dir.join("chrome-linux64/chrome")
}

#[cfg(target_os = "linux")]
fn build_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    build_linux_playwright_binary_path(chromium_dir)
}

#[cfg(target_os = "macos")]
fn build_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    chromium_dir.join("chrome-mac/Chromium.app/Contents/MacOS/Chromium")
}

#[cfg(target_os = "windows")]
fn build_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    chromium_dir.join("chrome-win/chrome.exe")
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~') {
        if let Some(home) = std::env::home_dir() {
            return home
                .join(rest.strip_prefix('/').unwrap_or(rest))
                .to_string_lossy()
                .to_string();
        }
    }
    path.to_string()
}

#[cfg(test)]
pub(crate) mod tests;
