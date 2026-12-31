use serde_json::Value;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const HOST: &str = "pin-tab-cli-host";
const VICTIM: &str = "pin-tab-cli-victim";

struct TestServer {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = [0u8; 2048];
                        let read = stream.read(&mut request).unwrap_or(0);
                        let request = String::from_utf8_lossy(&request[..read]);
                        let path = request.split_whitespace().nth(1).unwrap_or("/");
                        let body = match path {
                            "/shared" => "shared",
                            "/mine" => "mine",
                            _ => "not found",
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Loopback socket address of the DevTools HTTP endpoint behind a browser WebSocket URL.
fn devtools_loopback_addr(ws_url: &str) -> SocketAddr {
    let authority = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("invalid DevTools WebSocket URL: {ws_url}"));
    let addr: SocketAddr = if let Some(port) = authority.strip_prefix("localhost:") {
        let port: u16 = port
            .parse()
            .unwrap_or_else(|_| panic!("invalid DevTools port in {ws_url}"));
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        authority
            .parse()
            .unwrap_or_else(|_| panic!("non-numeric DevTools host in {ws_url}"))
    };
    assert!(
        addr.ip().is_loopback(),
        "refusing non-loopback DevTools endpoint: {ws_url}"
    );
    addr
}

/// One bounded HTTP GET against a loopback Chrome DevTools endpoint.
fn devtools_get(addr: SocketAddr, path: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("set write timeout: {e}"))?;
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .map_err(|e| format!("write {path}: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read headers {path}: {e}"))?;
        if n == 0 {
            return Err(format!("truncated HTTP headers for {path}"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|e| format!("non-UTF-8 headers for {path}: {e}"))?;
    let status = head.lines().next().unwrap_or_default();
    if !(status.starts_with("HTTP/1.1 200") || status.starts_with("HTTP/1.0 200")) {
        return Err(format!("non-200 DevTools response for {path}: {status}"));
    }
    let content_length = head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    });
    if let Some(len) = content_length {
        while buf.len() - header_end < len {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("read body {path}: {e}"))?;
            if n == 0 {
                return Err(format!("truncated HTTP body for {path}"));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(buf[header_end..header_end + len].to_vec())
            .map_err(|e| format!("non-UTF-8 body for {path}: {e}"))
    } else {
        stream
            .read_to_end(&mut buf)
            .map_err(|e| format!("read body {path}: {e}"))?;
        String::from_utf8(buf[header_end..].to_vec())
            .map_err(|e| format!("non-UTF-8 body for {path}: {e}"))
    }
}

/// Close a tab the way a user does in Chrome. A pinned tab resists
/// cross-session CLI closes, so the recovery path needs the browser side to do
/// it.
fn close_target_via_devtools(ws_url: &str, target_id: &str) {
    let addr = devtools_loopback_addr(ws_url);
    let body = devtools_get(addr, &format!("/json/close/{target_id}"))
        .expect("DevTools /json/close request failed");
    assert!(
        body.contains("Target is closing"),
        "unexpected DevTools close body: {body}"
    );
    // Wait until /json/list confirms the target is gone so the victim's next
    // command cannot race the close and see a stale tab.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match devtools_get(addr, "/json/list")
            .and_then(|body| serde_json::from_str::<Vec<Value>>(&body).map_err(|e| e.to_string()))
        {
            Ok(targets) => {
                let present = targets
                    .iter()
                    .any(|t| t.get("id").and_then(Value::as_str) == Some(target_id));
                if !present {
                    return;
                }
            }
            Err(err) => last_err = err,
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("tab {target_id} never left /json/list (last error: {last_err})");
}

struct Sessions {
    socket_dir: TempDir,
    names: Vec<&'static str>,
}

impl Sessions {
    fn new(names: &[&'static str]) -> Self {
        Self {
            socket_dir: TempDir::new().unwrap(),
            names: names.to_vec(),
        }
    }

    fn file(&self, session: &str, ext: &str) -> PathBuf {
        self.socket_dir.path().join(format!("{session}.{ext}"))
    }

    fn read_json_file(&self, session: &str, ext: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.file(session, ext)).unwrap()).unwrap()
    }

    fn command(&self, session: &str) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(["--session", session])
            .env("AGENT_BROWSER_SOCKET_DIR", self.socket_dir.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("AGENT_BROWSER_NAMESPACE")
            .env_remove("AGENT_BROWSER_PIN_TAB")
            .env_remove("AGENT_BROWSER_CDP")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env("NO_COLOR", "1");
        cmd
    }

    fn run_json(&self, session: &str, args: &[&str]) -> Value {
        let output = self
            .command(session)
            .args(args)
            .arg("--json")
            .output()
            .expect("failed to run agent-browser");
        assert!(
            output.status.success(),
            "command failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        parse_json(&output)
    }

    fn run_json_failure(&self, session: &str, args: &[&str]) -> Value {
        let output = self
            .command(session)
            .args(args)
            .arg("--json")
            .output()
            .expect("failed to run agent-browser");
        assert_eq!(
            output.status.code(),
            Some(1),
            "command unexpectedly succeeded or exited abnormally\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        parse_json(&output)
    }

    fn pid(&self, session: &str) -> String {
        std::fs::read_to_string(self.file(session, "pid"))
            .unwrap()
            .trim()
            .to_string()
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        for session in &self.names {
            let _ = self.command(session).arg("close").output();
        }
    }
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout was not JSON: {e}\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
#[ignore]
fn e2e_cdp_url_ignores_launch_configuration() {
    // Single CLI command with ambient invalid provider.
    {
        let sessions = Sessions::new(&[VICTIM]);
        let output = sessions
            .command(VICTIM)
            .env("AGENT_BROWSER_PROVIDER", "metadata-invalid-provider")
            .env("AGENT_BROWSER_PLUGINS", "[]")
            .args(["--json", "get", "cdp-url"])
            .output()
            .unwrap();
        let response = parse_json(&output);
        assert_eq!(output.status.code(), Some(1), "single cli: {response}");
        assert_eq!(response["error"], "Browser not launched", "{response}");
    }

    // CLI batches (arg string and stdin JSON) with distinct launch flags.
    let batch_cases: &[(&str, &[&str], Option<&str>)] = &[
        (
            "arg batch with -p",
            &["-p", "metadata-invalid-provider"],
            None,
        ),
        (
            "stdin batch with executable-path",
            &["--headed", "--executable-path", "/not/a/browser"],
            Some(r#"[["get","cdp-url"]]"#),
        ),
    ];
    for &(label, launch_args, stdin_payload) in batch_cases {
        let sessions = Sessions::new(&[VICTIM]);
        let mut command = sessions.command(VICTIM);
        command
            .env("AGENT_BROWSER_PLUGINS", "[]")
            .args(launch_args)
            .args(["--json", "batch"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_payload.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.arg("get cdp-url");
        }
        let mut child = command.spawn().unwrap();
        if let Some(payload) = stdin_payload {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let response = parse_json(&output);
        assert_eq!(output.status.code(), Some(1), "{label}: {response}");
        assert_eq!(
            response[0]["error"], "Browser not launched",
            "{label}: {response}"
        );
    }

    // MCP batch with ambient invalid provider.
    {
        let sessions = Sessions::new(&[VICTIM]);
        let output = sessions
            .command(VICTIM)
            .env("AGENT_BROWSER_PROVIDER", "metadata-invalid-provider")
            .env("AGENT_BROWSER_PLUGINS", "[]")
            .args([
                "mcp",
                "call",
                "agent_browser_batch",
                r#"{"session":"pin-tab-cli-victim","commands":[["get","cdp-url"]]}"#,
            ])
            .output()
            .unwrap();
        let response = parse_json(&output);
        assert_eq!(response["isError"], true, "mcp batch: {response}");
        assert_eq!(
            response["structuredContent"]["response"][0]["error"], "Browser not launched",
            "mcp batch: {response}"
        );
    }
}

#[test]
#[ignore]
fn e2e_external_cdp_disconnect_retires_daemon_and_keeps_attachment() {
    let sessions = Sessions::new(&[VICTIM, HOST]);

    sessions.run_json(HOST, &["open", "data:text/html,<title>metadata</title>"]);
    let cdp = sessions.run_json(HOST, &["get", "cdp-url"]);
    let ws_url = cdp["data"]["cdpUrl"].as_str().unwrap();
    sessions.run_json(VICTIM, &["--cdp", ws_url, "get", "url"]);
    let attached = sessions.run_json(VICTIM, &["get", "cdp-url"]);
    assert_eq!(attached["data"]["cdpUrl"], ws_url);
    let attach = std::fs::read(sessions.file(VICTIM, "attach")).unwrap();
    let target = std::fs::read(sessions.file(VICTIM, "target")).unwrap();
    assert!(sessions.file(VICTIM, "pid").exists());
    #[cfg(unix)]
    assert!(sessions.file(VICTIM, "sock").exists());

    sessions.run_json(HOST, &["close"]);
    let start = Instant::now();
    while sessions.file(VICTIM, "pid").exists() || sessions.file(VICTIM, "sock").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "daemon still running"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read(sessions.file(VICTIM, "attach")).unwrap(),
        attach
    );
    assert_eq!(
        std::fs::read(sessions.file(VICTIM, "target")).unwrap(),
        target
    );

    let response = sessions.run_json_failure(VICTIM, &["get", "cdp-url"]);
    assert_eq!(response["error"], "Browser not launched");
}

#[test]
#[ignore]
fn e2e_cdp_pin_tab_precedes_attach_in_existing_daemon() {
    let server = TestServer::start();
    let sessions = Sessions::new(&[VICTIM, HOST]);
    let shared_url = server.url("/shared");
    let mine_url = server.url("/mine");

    sessions.run_json(HOST, &["open", &shared_url]);
    let cdp = sessions.run_json(HOST, &["get", "cdp-url"]);
    let ws_url = cdp["data"]["cdpUrl"].as_str().unwrap();

    sessions.run_json(VICTIM, &["stream", "status"]);
    let pid_before = sessions.pid(VICTIM);
    assert!(!sessions.file(VICTIM, "target").exists());

    sessions.run_json(VICTIM, &["--cdp", ws_url, "--pin-tab", "open", &mine_url]);

    assert_eq!(sessions.pid(VICTIM), pid_before);
    let tabs = sessions.run_json(HOST, &["tab", "list"]);
    let tabs = tabs["data"]["tabs"].as_array().unwrap();
    let shared = tabs
        .iter()
        .find(|tab| tab["url"] == shared_url)
        .expect("shared target should remain unchanged");
    let mine = tabs
        .iter()
        .find(|tab| tab["url"] == mine_url)
        .expect("pinned session should navigate a distinct target");
    assert_ne!(shared["targetId"], mine["targetId"]);

    let binding = sessions.read_json_file(VICTIM, "target");
    assert_eq!(binding["pinned"], true);
    assert_eq!(binding["targetId"], mine["targetId"]);
}

#[test]
#[ignore]
fn e2e_tab_gone_exposes_safe_recovery_data_in_cli_and_batch() {
    let server = TestServer::start();
    let sessions = Sessions::new(&[VICTIM, HOST]);
    let shared_url = server.url("/shared");
    let safe_url = server.url("/mine");
    let navigated_url = format!("{safe_url}?token=secret#fragment");

    sessions.run_json(HOST, &["open", &shared_url]);
    let cdp = sessions.run_json(HOST, &["get", "cdp-url"]);
    let ws_url = cdp["data"]["cdpUrl"].as_str().unwrap();
    sessions.run_json(
        VICTIM,
        &["--cdp", ws_url, "--pin-tab", "open", &navigated_url],
    );

    let binding = sessions.read_json_file(VICTIM, "target");
    let target_id = binding["targetId"].as_str().unwrap();
    assert_eq!(binding["url"], safe_url);

    // While the victim holds the live pin, another session cannot close it.
    let locked = sessions.run_json_failure(HOST, &["tab", "close", target_id]);
    assert!(
        locked["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("tab_locked:"),
        "{locked}"
    );

    // A user closing the tab in Chrome is what a pin cannot prevent.
    close_target_via_devtools(ws_url, target_id);

    let single = sessions.run_json_failure(VICTIM, &["get", "url"]);
    assert_eq!(single["code"], "tab_gone");
    assert_eq!(single["data"]["targetId"], target_id);
    assert_eq!(single["data"]["lastUrl"], safe_url);

    let batch = sessions.run_json_failure(VICTIM, &["batch", "get url"]);
    assert_eq!(batch[0]["code"], "tab_gone");
    assert_eq!(batch[0]["result"]["targetId"], target_id);
    assert_eq!(batch[0]["result"]["lastUrl"], safe_url);
}
