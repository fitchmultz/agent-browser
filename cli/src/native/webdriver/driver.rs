use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use crate::native::actions::TeardownQueue;
use crate::native::browser_process::{self, GroupChild as Child, LaunchFailure, StartingChild};
use crate::native::connect::Endpoint;
use crate::native::webdriver::client::WebDriverClient;
use crate::tls::TrustOptions;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub struct DriverProcess {
    child: Option<Child>,
    pub(crate) driver: LocalDriver,
    /// True when the browser was launched without a window.
    pub headless: bool,
}

impl DriverProcess {
    pub(super) fn finish_process(mut self) -> Result<(), String> {
        self.child
            .take()
            .map_or(Ok(()), |mut child| child.finish_tree())
    }

    pub(super) fn kill_process(&mut self) -> Result<(), String> {
        if let Some(child) = self.child.as_mut() {
            child.kill_tree()?;
            self.child = None;
        }
        Ok(())
    }

    pub(super) fn leader_has_exited(&mut self) -> bool {
        self.child.as_mut().is_none_or(Child::leader_has_exited)
    }

    pub(crate) fn process_state(&mut self) -> browser_process::ProcessState {
        self.child
            .as_mut()
            .map_or(browser_process::ProcessState::Exited, |child| {
                browser_process::ProcessState::from_wait(child.try_wait())
            })
    }

    #[cfg(test)]
    fn for_test(mut child: Child) -> Self {
        browser_process::ChildOutput::capture(&mut child);
        Self {
            child: Some(child),
            driver: LocalDriver::Safari,
            headless: false,
        }
    }
}

/// A desktop browser automated through a WebDriver server the daemon spawns
/// on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalDriver {
    Safari,
    Ladybird,
}

impl LocalDriver {
    /// Maps a lowercase `--provider` name to its local driver.
    pub fn from_provider(provider: &str) -> Option<Self> {
        match provider {
            "safari" => Some(Self::Safari),
            "ladybird" => Some(Self::Ladybird),
            _ => None,
        }
    }

    /// The provider name, which is also the engine name and WebDriver `browserName`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Safari => "safari",
            Self::Ladybird => "ladybird",
        }
    }

    /// The browser name used in user-facing messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Safari => "Safari",
            Self::Ladybird => "Ladybird",
        }
    }

    /// Whether this is Safari, which reports its own automation refusal.
    pub fn is_safari(self) -> bool {
        self == Self::Safari
    }

    pub(crate) fn find(self) -> Option<PathBuf> {
        let candidates: &[&str] = match self {
            Self::Safari => &["/usr/bin/safaridriver"],
            Self::Ladybird => &[
                "/opt/ladybird/bin/ladybird-driver",
                "/Applications/Ladybird.app/Contents/MacOS/ladybird-driver",
                "/opt/ladybird/bin/WebDriver",
                "/Applications/Ladybird.app/Contents/MacOS/WebDriver",
            ],
        };
        if let Some(path) = candidates.iter().map(PathBuf::from).find(|p| p.exists()) {
            return Some(path);
        }

        let which_path = |bin: &str| -> Option<PathBuf> {
            let output = Command::new("which").arg(bin).output().ok()?;
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (output.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
        };
        match self {
            Self::Safari => which_path("safaridriver"),
            Self::Ladybird => which_path("ladybird-driver").or_else(|| {
                let dir = which_path("ladybird")?.canonicalize().ok()?;
                let parent = dir.parent()?;
                ["ladybird-driver", "WebDriver"]
                    .into_iter()
                    .map(|name| parent.join(name))
                    .find(|p| p.exists())
            }),
        }
    }

    /// Spawns the browser's WebDriver server on `port` and waits for its
    /// status endpoint to report ready. `headless` applies to Ladybird only;
    /// Safari always runs headed.
    pub(crate) async fn launch(
        self,
        port: u16,
        headless: bool,
        pending: &TeardownQueue,
    ) -> Result<(DriverProcess, Endpoint), LaunchFailure> {
        let driver_path = self.find().ok_or_else(|| {
            LaunchFailure::Fatal(match self {
                Self::Safari => {
                    "driver_not_installed: safaridriver not found. Safari WebDriver requires macOS with Safari.".to_string()
                }
                Self::Ladybird => {
                    "driver_not_installed: Ladybird WebDriver not found. Install Ladybird from https://ladybird.org/download/"
                        .to_string()
                }
            })
        })?;
        let endpoint = Endpoint::parse(&port.to_string(), Vec::new(), TrustOptions::default())
            .map_err(LaunchFailure::Fatal)?;

        let headless = headless && self == Self::Ladybird;
        let mut command = Command::new(&driver_path);
        command.arg("--port").arg(port.to_string());
        if headless {
            command.arg("--headless");
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = Child::spawn(&mut command).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => LaunchFailure::Fatal(format!(
                "driver_not_installed: {} not found at {}",
                self.label(),
                driver_path.display()
            )),
            _ => LaunchFailure::Fatal(format!(
                "driver_failed_to_start: Failed to launch {} WebDriver: {error}",
                self.label()
            )),
        })?;

        let child = wait_until_ready(self, StartingChild::new(child, pending), &endpoint).await?;
        Ok((
            DriverProcess {
                child: Some(child),
                driver: self,
                headless,
            },
            endpoint,
        ))
    }
}

/// Waits for the driver to answer its status endpoint, and refuses an answer
/// from anything else when this launch's child is gone.
async fn wait_until_ready(
    driver: LocalDriver,
    mut startup: StartingChild<'_>,
    endpoint: &Endpoint,
) -> Result<Child, LaunchFailure> {
    let failure = tokio::select! {
        biased;
        status = wait_for_exit(startup.child()) => exit_message(driver, status),
        ready = WebDriverClient::wait_until_ready(endpoint, STARTUP_TIMEOUT) => {
            match ready {
                Err(error) => format!("{} WebDriver failed to start: {error}", driver.label()),
                Ok(_) if matches!(startup.child().try_wait(), Ok(None)) => return Ok(startup.ready()),
                Ok(_) => format!("{} WebDriver exited before it was ready", driver.label()),
            }
        }
    };
    Err(startup
        .failed(format!("driver_failed_to_start: {failure}"), false)
        .await)
}

fn exit_message(driver: LocalDriver, status: std::io::Result<ExitStatus>) -> String {
    match status {
        Ok(status) => format!(
            "{} WebDriver exited before it was ready ({status})",
            driver.label()
        ),
        Err(error) => format!(
            "Failed to check {} WebDriver process: {error}",
            driver.label()
        ),
    }
}

async fn wait_for_exit(child: &mut Child) -> std::io::Result<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => tokio::time::sleep(EXIT_POLL_INTERVAL).await,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_wire::{spawn_http, HttpReply};

    #[test]
    fn test_find_safaridriver() {
        // Only check on macOS
        if cfg!(target_os = "macos") {
            let result = LocalDriver::Safari.find();
            // Don't assert Some since it may not be enabled
            if let Some(path) = result {
                assert!(path.exists());
            }
        }
    }

    #[cfg(unix)]
    fn stub_child(script: &str) -> Child {
        Child::spawn(
            Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap()
    }

    async fn ready_endpoint() -> (crate::native::test_wire::MockServer, Endpoint) {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":{"ready":true}}"#)).await;
        let endpoint = Endpoint::parse(
            &format!("http://127.0.0.1:{}/", server.port),
            Vec::new(),
            TrustOptions::default(),
        )
        .unwrap();
        (server, endpoint)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_driver_exit_probe_leaves_helpers_and_leader_untouched() {
        use crate::native::webdriver::backend::{OwnedDriver, WebDriverSession};
        let (child, mut helper) =
            Child::exited_with_helper(Command::new("cat").stdin(Stdio::piped()));
        let id = child.id();
        let mut session = WebDriverSession::with_driver(
            WebDriverClient::new_stub(),
            Some(OwnedDriver::Local(DriverProcess::for_test(child))),
        );
        let exited = session.has_exited();
        let reserved = browser_process::leader_exited(id);
        drop(helper.stdin.take());
        let status = helper.wait().unwrap();
        session.close().await.unwrap();
        assert!(status.success(), "read-only probe killed the helper");
        assert!(exited, "an exited driver must not accept more commands");
        assert!(reserved.unwrap(), "command probe reaped the leader");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_competing_server_never_hides_a_dead_child() {
        let (_server, endpoint) = ready_endpoint().await;
        let mut process = stub_child("echo 'Address already in use' >&2; exit 1");
        while process.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let failure = wait_until_ready(
            LocalDriver::Safari,
            StartingChild::new(process, &TeardownQueue::default()),
            &endpoint,
        )
        .await
        .unwrap_err();

        assert!(failure.is_bind_conflict(), "{}", failure.into_message());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_child_serving_the_endpoint_is_ready() {
        let (_server, endpoint) = ready_endpoint().await;
        let process = stub_child("sleep 5");

        let mut process = wait_until_ready(
            LocalDriver::Safari,
            StartingChild::new(process, &TeardownQueue::default()),
            &endpoint,
        )
        .await
        .unwrap();

        assert_eq!(
            browser_process::ProcessState::from_wait(process.try_wait()),
            browser_process::ProcessState::Running
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_early_exit_without_a_port_conflict_is_fatal() {
        let (_server, endpoint) = ready_endpoint().await;
        let mut process = stub_child("echo 'Fatal: no usable display' >&2; exit 1");
        while process.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let failure = wait_until_ready(
            LocalDriver::Ladybird,
            StartingChild::new(process, &TeardownQueue::default()),
            &endpoint,
        )
        .await
        .unwrap_err();

        assert!(!failure.is_bind_conflict());
        assert!(failure.into_message().contains("no usable display"));
    }
}
