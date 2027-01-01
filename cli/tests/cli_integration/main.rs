mod action_policy_cli;
mod allowed_domains_cli;
mod batch_cli;
mod chat_output_cli;
mod daemon_acquire_cli;
mod dashboard_cli;
mod doctor_cli;
#[cfg(unix)]
mod firefox_proxy_cli;
mod max_output_cli;
mod mcp_call_cli;
mod mcp_unknown_commands_cli;
mod obscura_cli;
mod pin_tab_cli;
mod session_files_cli;
mod session_limit_cli;
mod session_settings_cli;
mod session_validation_cli;
mod skills_cli;
mod tls_cli;
mod unknown_commands_cli;

use std::io::{Read, Seek};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Barrier, OnceLock};
use std::thread;

#[cfg(unix)]
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    time::{Duration, Instant},
};

fn isolated_cli(home: &Path, sockets: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(home)
        .env("HOME", home)
        .env("AGENT_BROWSER_SOCKET_DIR", sockets)
        .env("NO_COLOR", "1");
    cmd
}

fn concurrent_cli_outputs<const N: usize>(commands: [Command; N]) -> [Output; N] {
    // Avoid capture pipes that can leak into sibling children on macOS (rust-lang/rust#95584).
    let captures = commands.map(|mut cmd| {
        let stdout = tempfile::tempfile().unwrap();
        let stderr = tempfile::tempfile().unwrap();
        cmd.stdin(Stdio::null())
            .stdout(stdout.try_clone().unwrap())
            .stderr(stderr.try_clone().unwrap());
        (cmd, stdout, stderr)
    });
    let gate = OnceLock::<Option<Barrier>>::new();
    thread::scope(|scope| {
        let workers = captures.map(|(mut cmd, stdout, stderr)| {
            let gate = &gate;
            thread::Builder::new().spawn_scoped(scope, move || {
                gate.wait().as_ref()?.wait();
                let status = cmd.status().unwrap();
                let [stdout, stderr] = [stdout, stderr].map(|mut file| {
                    let mut bytes = Vec::new();
                    file.rewind().unwrap();
                    file.read_to_end(&mut bytes).unwrap();
                    bytes
                });
                Some(Output {
                    status,
                    stdout,
                    stderr,
                })
            })
        });
        // If a thread failed to spawn, release the others without running any commands.
        gate.set(workers.iter().all(Result::is_ok).then(|| Barrier::new(N)))
            .unwrap();
        workers.map(|worker| worker.unwrap().join().unwrap().unwrap())
    })
}

struct OwnedChild(Child);

impl OwnedChild {
    fn spawn(cmd: &mut Command) -> Self {
        Self(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to start fixture child"),
        )
    }

    #[cfg(unix)]
    fn crash(&mut self) {
        self.0.kill().unwrap();
        let status = self.0.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");
    }

    #[cfg(unix)]
    fn wait_for_socket(&mut self, socket: &Path, timeout: Duration) {
        let start = Instant::now();
        while UnixStream::connect(socket).is_err() {
            assert!(self.0.try_wait().unwrap().is_none(), "daemon exited");
            assert!(
                start.elapsed() < timeout,
                "{} did not open",
                socket.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
fn request_shutdown(socket: &Path) -> io::Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"{\"id\":\"cleanup\",\"action\":\"__agent_browser_internal_shutdown\"}\n")?;
    // The daemon replies after dropping its listener and removing its files.
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

#[cfg(unix)]
fn shutdown_daemons(sockets: &Path) {
    // Unlike close, shutdown cannot park or start a daemon for orphaned settings.
    let namespaces = fs::read_dir(sockets.join("namespaces"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join("run"));
    for dir in std::iter::once(sockets.to_path_buf()).chain(namespaces) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "sock") {
                let _ = request_shutdown(&path);
            }
        }
    }
}
