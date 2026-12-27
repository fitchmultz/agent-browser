use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::backend::whole;
use crate::native::browser_process::{ChildOutput, GroupChild as Child, ProcessState};
use crate::native::connect::Endpoint;
use crate::native::webdriver::client::WebDriverClient;
use crate::tls::TrustOptions;

const APPIUM_DEFAULT_PORT: u16 = 4723;
const APPIUM_STARTUP_TIMEOUT_SECS: u64 = 30;
const STATUS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct AppiumManager {
    /// The server this manager started, or `None` when it attached to one it does not own.
    appium_process: Option<Child>,
    /// The server's pipes, read so a chatty server cannot block on a full pipe.
    output: Option<ChildOutput>,
    pub device_udid: Option<String>,
}

impl AppiumManager {
    #[cfg(all(test, unix))]
    pub(crate) fn draining_for_test() -> (Self, std::process::Child) {
        let (child, helper) = Child::exited_with_helper(Command::new("sleep").arg("30"));
        let manager = Self {
            appium_process: Some(child),
            output: None,
            device_udid: None,
        };
        (manager, helper)
    }

    /// Connects to a running Appium server or starts one, returning the server
    /// endpoint so the caller can open the WebDriver session.
    pub async fn connect_or_launch(device_udid: Option<&str>) -> Result<(Self, Endpoint), String> {
        let port = APPIUM_DEFAULT_PORT;
        let endpoint = Endpoint::parse(&port.to_string(), Vec::new(), TrustOptions::default())?;

        let startup_timeout = Duration::from_secs(APPIUM_STARTUP_TIMEOUT_SECS);
        if let Ok(Ok(_)) =
            tokio::time::timeout(STATUS_PROBE_TIMEOUT, WebDriverClient::status(&endpoint)).await
        {
            WebDriverClient::wait_until_ready(&endpoint, startup_timeout)
                .await
                .map_err(|error| format!("driver_failed_to_start: Appium is not ready: {error}"))?;
            return Ok((
                Self {
                    appium_process: None,
                    output: None,
                    device_udid: device_udid.map(String::from),
                },
                endpoint,
            ));
        }

        let (child, output) = launch_appium(port)?;
        let mut manager = Self {
            appium_process: Some(child),
            output: Some(output),
            device_udid: device_udid.map(String::from),
        };
        if let Err(error) = WebDriverClient::wait_until_ready(&endpoint, startup_timeout).await {
            return Err(manager.failed_start(error).await);
        }

        Ok((manager, endpoint))
    }

    async fn failed_start(&mut self, error: String) -> String {
        let mut message = format!("driver_failed_to_start: Appium failed to become ready: {error}");
        if let Some(mut child) = self.appium_process.take() {
            match tokio::task::spawn_blocking(move || child.finish_tree()).await {
                Ok(Ok(())) => {}
                Ok(Err(cleanup)) => message.push_str(&format!("; {cleanup}")),
                Err(error) => message.push_str(&format!("; Appium cleanup task failed: {error}")),
            }
        }
        if let Some(output) = &self.output {
            output.wait_for_eof().await;
            message.push_str(&output.detail());
        }
        message
    }

    pub fn build_ios_capabilities(
        device_udid: Option<&str>,
        device_name: Option<&str>,
        platform_version: Option<&str>,
    ) -> Value {
        let mut caps = json!({
            "platformName": "iOS",
            "appium:automationName": "XCUITest",
            "browserName": "Safari",
            "appium:noReset": true,
        });

        if let Some(name) = device_name {
            caps["appium:deviceName"] = json!(name);
        } else {
            caps["appium:deviceName"] = json!("iPhone");
        }

        if let Some(ver) = platform_version {
            caps["appium:platformVersion"] = json!(ver);
        }

        if let Some(udid) = device_udid {
            caps["appium:udid"] = json!(udid);
        }

        caps
    }

    pub async fn tap(client: &WebDriverClient, x: f64, y: f64) -> Result<(), String> {
        let (x, y) = (whole(x)?, whole(y)?);
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": x, "y": y },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pause", "duration": 100 },
                    { "type": "pointerUp", "button": 0 },
                ]
            }]
        });
        client.execute_actions(&actions).await
    }

    pub async fn swipe(
        client: &WebDriverClient,
        start_x: f64,
        start_y: f64,
        end_x: f64,
        end_y: f64,
        duration_ms: u64,
    ) -> Result<(), String> {
        let start = (whole(start_x)?, whole(start_y)?);
        let end = (whole(end_x)?, whole(end_y)?);
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": start.0, "y": start.1 },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pointerMove", "duration": duration_ms, "x": end.0, "y": end.1 },
                    { "type": "pointerUp", "button": 0 },
                ]
            }]
        });
        client.execute_actions(&actions).await
    }

    /// Stops the server this manager started and every process it spawned, so
    /// nothing keeps port 4723 bound after the manager goes away. A server
    /// `has_exited` already reaped is only dropped: its pid may belong to
    /// another process by now, so signalling its old process group could kill
    /// something unrelated.
    pub(super) fn kill_process(&mut self) -> Result<(), String> {
        if let Some(child) = self.appium_process.as_mut() {
            child.kill_tree()?;
            self.appium_process = None;
        }
        Ok(())
    }

    #[cfg(test)]
    fn output(&self) -> Option<&ChildOutput> {
        self.output.as_ref()
    }

    /// Whether this manager started the Appium server it talks to.
    pub fn owns_process(&self) -> bool {
        self.appium_process.is_some()
    }

    pub(crate) fn process_state(&mut self) -> ProcessState {
        self.appium_process
            .as_mut()
            .map_or(ProcessState::Running, Child::observe_group)
    }

    /// Whether the Appium server this manager started has exited. An attached server is never ours.
    /// Collecting the exit status reaps the child, so teardown stops signalling
    /// its process group from then on.
    pub fn has_exited(&mut self) -> bool {
        self.appium_process
            .as_mut()
            .is_some_and(|child| matches!(child.try_reap(), Ok(Some(_))))
    }
}

/// Builds a server command that streams both pipes into the manager.
fn appium_command(program: &str, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Spawns `command` in a process group of its own and starts draining both
/// pipes, so the server never blocks on a full pipe and its whole tree can be
/// stopped later.
fn spawn_server(command: &mut Command) -> std::io::Result<(Child, ChildOutput)> {
    let mut child = Child::spawn(command)?;
    let output = ChildOutput::capture(&mut child);
    Ok((child, output))
}

fn launch_appium(port: u16) -> Result<(Child, ChildOutput), String> {
    let port = port.to_string();
    // Try npx appium first, then direct appium
    let mut via_npx = appium_command("npx", &["appium", "--relaxed-security", "--port", &port]);
    if let Ok(spawned) = spawn_server(&mut via_npx) {
        return Ok(spawned);
    }
    let mut direct = appium_command("appium", &["--relaxed-security", "--port", &port]);
    spawn_server(&mut direct).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            "driver_not_installed: Appium not found. Install it with: npm install -g appium"
                .to_string()
        }
        _ => format!("driver_failed_to_start: Failed to launch Appium: {error}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_appium_constants() {
        assert_eq!(APPIUM_DEFAULT_PORT, 4723);
        assert_eq!(APPIUM_STARTUP_TIMEOUT_SECS, 30);
    }

    #[test]
    fn test_ios_capabilities_use_vendor_prefix() {
        let caps = AppiumManager::build_ios_capabilities(
            Some("TEST-UDID-123"),
            Some("iPhone 16 Pro"),
            Some("18.5"),
        );

        // W3C standard capabilities must NOT have vendor prefix
        assert!(caps.get("platformName").is_some());
        assert!(caps.get("browserName").is_some());

        // Non-standard capabilities MUST have appium: vendor prefix
        assert!(caps.get("appium:automationName").is_some());
        assert!(caps.get("appium:noReset").is_some());
        assert!(caps.get("appium:deviceName").is_some());
        assert!(caps.get("appium:platformVersion").is_some());
        assert!(caps.get("appium:udid").is_some());

        // Must NOT have unprefixed non-standard capabilities
        assert!(caps.get("automationName").is_none());
        assert!(caps.get("noReset").is_none());
        assert!(caps.get("deviceName").is_none());
        assert!(caps.get("udid").is_none());
    }

    /// A manager built the way `launch_appium` builds one, but running a shell
    /// script instead of Appium.
    #[cfg(unix)]
    fn stub_manager(script: &str) -> AppiumManager {
        let mut command = appium_command("/bin/sh", &["-c", script]);
        let (child, output) = spawn_server(&mut command).unwrap();
        AppiumManager {
            appium_process: Some(child),
            output: Some(output),
            device_udid: None,
        }
    }

    #[cfg(unix)]
    async fn first_output_line(manager: &AppiumManager) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(APPIUM_STARTUP_TIMEOUT_SECS);
        loop {
            let line = manager
                .output()
                .map(|output| {
                    output
                        .text()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_string()
                })
                .unwrap_or_default();
            if !line.is_empty() {
                return line;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the stub server never printed its child pid"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_chatty_server_is_drained_and_runs_in_its_own_process_group() {
        // 256 KiB is four times a pipe buffer: without a reader the server would
        // block here forever instead of finishing.
        let mut manager =
            stub_manager("head -c 262144 /dev/zero | tr '\\0' 'x'; echo 'server ready' >&2");
        let pid = manager.appium_process.as_ref().unwrap().id() as i32;
        assert_eq!(
            unsafe { libc::getpgid(pid) },
            pid,
            "the server must lead its own process group"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let exited = manager.appium_process.as_mut().unwrap().try_wait().unwrap();
            if exited.is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a full pipe blocked the server"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let output = manager.output().unwrap();
        output.wait_for_eof().await;
        let text = output.text();
        assert!(text.starts_with('x'), "stdout tail was lost: {text:?}");
        assert!(text.contains("server ready"), "stderr was lost: {text:?}");
        assert!(
            text.len() <= 3 * 8 * 1024,
            "the captured output must stay bounded, got {} bytes",
            text.len()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn webdriver_observes_appium_draining_without_stopping_sessions() {
        use crate::native::webdriver::backend::{OwnedDriver, WebDriverSession};

        let (manager, mut helper) = AppiumManager::draining_for_test();
        let mut session = WebDriverSession::with_driver(
            WebDriverClient::new_stub(),
            Some(OwnedDriver::Appium(manager)),
        );
        let state = session.process_state();
        let alive = helper.try_wait().unwrap().is_none();
        helper.kill().unwrap();
        helper.wait().unwrap();
        assert_eq!(state, ProcessState::Draining);
        assert!(alive);
        assert_eq!(session.process_state(), ProcessState::Exited);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn appium_failed_cleanup_includes_server_output() {
        let (mut child, mut helper) = Child::exited_with_zombie();
        let output = ChildOutput::capture(&mut child);
        let mut manager = AppiumManager {
            appium_process: Some(child),
            output: Some(output),
            device_udid: None,
        };
        let error = manager.failed_start("probe failed".into()).await;
        helper.wait().unwrap();
        assert!(error.contains("probe failed"), "{error}");
        assert!(error.contains("browser process group"), "{error}");
        assert!(error.contains("startup-error"), "{error}");
        assert!(!manager.owns_process());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn appium_teardown_preserves_the_group_until_retry_succeeds() {
        use crate::native::browser_process::leader_exited;

        let (child, mut helper) = Child::exited_with_zombie();
        let id = child.id();
        let mut manager = AppiumManager {
            appium_process: Some(child),
            output: None,
            device_udid: None,
        };
        for _ in 0..2 {
            assert!(manager
                .kill_process()
                .unwrap_err()
                .contains("browser process group"));
            assert!(manager.owns_process());
            assert!(leader_exited(id).unwrap());
        }
        helper.wait().unwrap();
        manager.kill_process().unwrap();
        assert!(!manager.owns_process());
        assert_eq!(
            leader_exited(id).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_process_stops_the_whole_server_tree() {
        // The background sleep stands in for the Appium server a wrapper
        // process starts: killing only the wrapper would orphan it.
        let mut manager = stub_manager("sleep 30 & echo $!; wait");
        let grandchild: i32 = first_output_line(&manager)
            .await
            .parse()
            .expect("the stub server prints its child pid");

        manager.kill_process().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(grandchild, 0) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "kill_process orphaned process {grandchild}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!manager.owns_process());
    }

    /// `has_exited` reaps the server, and a reaped pid can be handed to another
    /// process, so teardown must never signal the old process group. The
    /// background sleep stands in for whatever is still in that group: it keeps
    /// the group alive, and signalling it would be the stale-pid kill.
    #[cfg(unix)]
    #[tokio::test]
    async fn teardown_does_not_signal_the_group_of_a_reaped_server() {
        let mut manager = stub_manager("sleep 30 & echo $!; sleep 0.2");
        let leftover: i32 = first_output_line(&manager)
            .await
            .parse()
            .expect("the stub server prints its child pid");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !manager.has_exited() {
            assert!(
                std::time::Instant::now() < deadline,
                "the stub server never exited"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        manager.kill_process().unwrap();

        // Give the process group time to receive a signal it should never get.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            assert!(
                unsafe { libc::kill(leftover, 0) } == 0,
                "teardown signalled the process group of a server it had already reaped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        unsafe { libc::kill(leftover, libc::SIGKILL) };
    }
}
