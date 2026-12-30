use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::backend::whole;
use crate::native::actions::{ProcessGuard, TeardownQueue};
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
    #[cfg(test)]
    #[cfg(unix)]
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
    /// endpoint so the caller can open the WebDriver session and routing
    /// startup cancellation and failure teardown through `pending`.
    pub(crate) async fn connect_or_launch(
        device_udid: Option<&str>,
        pending: &TeardownQueue,
    ) -> Result<(Self, Endpoint), String> {
        Self::connect_or_launch_inner(device_udid, Some(pending)).await
    }

    async fn connect_or_launch_inner(
        device_udid: Option<&str>,
        pending: Option<&TeardownQueue>,
    ) -> Result<(Self, Endpoint), String> {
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
        let guard = ProcessGuard::new(child, pending);
        if let Err(error) = WebDriverClient::wait_until_ready(&endpoint, startup_timeout).await {
            return Err(failed_guarded_start(guard, Some(&output), error).await);
        }

        Ok((
            Self {
                appium_process: Some(guard.ready()),
                output: Some(output),
                device_udid: device_udid.map(String::from),
            },
            endpoint,
        ))
    }

    #[cfg(test)]
    #[cfg(target_os = "macos")]
    async fn failed_start(&mut self, error: String) -> String {
        match self.appium_process.take() {
            Some(child) => {
                failed_guarded_start(ProcessGuard::new(child, None), self.output.as_ref(), error)
                    .await
            }
            None => {
                let mut message =
                    format!("driver_failed_to_start: Appium failed to become ready: {error}");
                if let Some(output) = &self.output {
                    output.wait_for_eof().await;
                    message.push_str(&output.detail());
                }
                message
            }
        }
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

    pub(super) fn finish_process(mut self) -> Result<(), String> {
        self.appium_process
            .take()
            .map_or(Ok(()), |mut child| child.finish_tree())
    }

    /// Stops the server this manager started and every process it spawned, so
    /// nothing keeps port 4723 bound after the manager goes away. A server
    /// maintenance already reaped is only dropped: its pid may belong to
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

    /// Check command usability without taking ownership away from teardown.
    pub(super) fn server_exited(&mut self) -> bool {
        self.appium_process
            .as_mut()
            .is_some_and(Child::leader_has_exited)
    }
}

async fn failed_guarded_start(
    guard: ProcessGuard<'_, Child>,
    output: Option<&ChildOutput>,
    error: String,
) -> String {
    let mut message = guard
        .failed(format!(
            "driver_failed_to_start: Appium failed to become ready: {error}"
        ))
        .await;
    if let Some(output) = output {
        output.wait_for_eof().await;
        message.push_str(&output.detail());
    }
    message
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
        let server_exited = session.has_exited();
        let state = session.process_state();
        let alive = helper.try_wait().unwrap().is_none();
        helper.kill().unwrap();
        helper.wait().unwrap();
        assert!(server_exited);
        assert_eq!(state, ProcessState::Draining);
        assert!(alive);
        assert_eq!(session.process_state(), ProcessState::Exited);
        assert!(session.has_exited());
        let (_, mut driver) = session.close_with_driver(None).await;
        driver.as_mut().unwrap().kill_process().unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn dead_webdriver_client_stops_waiting_for_appium_helpers() {
        use crate::native::browser_process::leader_exited;
        use crate::native::webdriver::backend::{OwnedDriver, WebDriverSession};

        let (child, mut helper) = Child::exited_with_zombie();
        let id = child.id();
        let manager = AppiumManager {
            appium_process: Some(child),
            output: None,
            device_udid: None,
        };
        let mut session = WebDriverSession::with_driver(
            WebDriverClient::new_stub(),
            Some(OwnedDriver::Appium(manager)),
        );
        assert_eq!(session.process_state(), ProcessState::Draining);
        session.client.mark_dead();
        let state = session.process_state();
        let (_, driver) = session.close_with_driver(None).await;
        let mut driver = driver.unwrap();
        let result = driver.kill_process();
        let reserved = leader_exited(id);
        helper.wait().unwrap();
        assert_eq!(state, ProcessState::Exited);
        assert!(result.unwrap_err().contains("browser process group"));
        assert!(reserved.unwrap());
        driver.kill_process().unwrap();
        assert_eq!(
            leader_exited(id).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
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
            assert!(manager.server_exited());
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
        let grandchild: u32 = first_output_line(&manager)
            .await
            .parse()
            .expect("the stub server prints its child pid");

        manager.kill_process().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !crate::native::browser_process::process_exited_or_zombie(grandchild) {
            assert!(
                std::time::Instant::now() < deadline,
                "kill_process orphaned process {grandchild}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!manager.owns_process());
    }

    /// A command can notice an exited server before explicit close. The
    /// background session still belongs to us until the group drains.
    #[cfg(unix)]
    #[tokio::test]
    async fn teardown_stops_the_helpers_of_an_exited_server() {
        let mut manager = stub_manager("sleep 30 & echo $!");
        let helper: u32 = first_output_line(&manager).await.parse().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !manager.server_exited() {
            assert!(
                std::time::Instant::now() < deadline,
                "the stub server never exited"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(manager.process_state(), ProcessState::Draining);
        manager.kill_process().unwrap();
        while !crate::native::browser_process::process_exited_or_zombie(helper) {
            assert!(
                std::time::Instant::now() < deadline,
                "orphaned helper {helper}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
