use super::*;

mod arguments;
mod global_options;
mod protocol;
mod responses;
mod sessions;
mod tool_parity;

#[cfg(unix)]
#[test]
fn run_command_returns_when_a_grandchild_holds_the_pipe() {
    let keep_open = tempfile::NamedTempFile::new().unwrap();
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "(i=0; while [ -e \"$1\" ] && [ \"$i\" -lt 30 ]; do sleep 1; i=$((i + 1)); done) & echo ready",
            "sh",
        ])
        .arg(keep_open.path());
    let started = Instant::now();
    let run = run_command(command, None, 25_000).expect("run_command should succeed");
    drop(keep_open);
    assert_eq!(run.exit_code, Some(0));
    assert!(run.stdout.contains("ready"), "stdout: {:?}", run.stdout);
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[cfg(unix)]
#[test]
fn run_command_rejects_nonpositive_wait_ids() {
    for pid in [-1, 0] {
        assert_eq!(
            wait_for_child_exit_nowait(pid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[cfg(unix)]
#[test]
fn run_command_times_out_and_kills_child_promptly() {
    for script in ["exec sleep 30", "kill -STOP $$"] {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let started = Instant::now();
        let run = run_command(command, None, 150).expect("run_command should return timeout");
        assert_eq!(run.exit_code, None);
        assert!(
            run.stderr.contains("timed out after 150ms"),
            "stderr: {:?}",
            run.stderr
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

/// Every tool with its startup profiles, in the shape `tools/list` returns, for clients that ship the catalog.
fn tool_catalog() -> Value {
    let profiles = [
        ToolProfile::Core,
        ToolProfile::Network,
        ToolProfile::State,
        ToolProfile::Debug,
        ToolProfile::Tabs,
        ToolProfile::React,
        ToolProfile::Mobile,
        ToolProfile::Webmcp,
    ];
    let mut tools = tools();
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    for tool in &mut tools {
        let name = tool["name"].as_str().unwrap_or_default().to_string();
        tool["profiles"] = json!(profiles
            .iter()
            .filter(|profile| profile.tools().contains(&name.as_str()))
            .map(|profile| profile.name())
            .collect::<Vec<_>>());
    }
    json!({ "protocolVersion": PROTOCOL_VERSION, "tools": tools })
}

#[test]
fn mcp_tool_catalog_snapshot_is_current() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../packages/@agent-browser/sandbox/mcp-tools.json");
    let expected = format!(
        "{}\n",
        serde_json::to_string_pretty(&tool_catalog()).unwrap()
    );
    if std::env::var_os("AGENT_BROWSER_UPDATE_MCP_TOOLS").is_some() {
        std::fs::write(&path, &expected).unwrap();
    }
    let actual = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        actual == expected,
        "{} is out of date. Run `pnpm mcp-tools:sync`.",
        path.display()
    );
}

fn record_call(name: &str, arguments: Value) -> (Result<Value, ProtocolError>, Vec<Vec<String>>) {
    let previous = RECORDED_ARGV.with(|r| r.replace(Some(Vec::new())));
    let call = || {
        call_tool(
            Some(&json!({"name": name, "arguments": arguments})),
            &McpConfig::all(),
        )
    };
    let result = if TEST_SERVER_SETTINGS.with(|slot| slot.borrow().is_some()) {
        call()
    } else {
        with_server_settings(test_settings(None, None), call)
    };
    let runs = RECORDED_ARGV.with(|r| r.replace(previous).unwrap());
    (result, runs)
}

fn test_settings(pinned_session: Option<&str>, max_sessions: Option<usize>) -> ServerSettings {
    ServerSettings {
        content_boundaries: false,
        max_output: None,
        pinned_session: pinned_session.map(str::to_string),
        max_sessions,
    }
}

fn with_server_settings<T>(settings: ServerSettings, call: impl FnOnce() -> T) -> T {
    let previous = TEST_SERVER_SETTINGS.with(|slot| slot.replace(Some(settings)));
    let value = call();
    TEST_SERVER_SETTINGS.with(|slot| slot.replace(previous));
    value
}

fn parse_cli(args: &[String]) -> Value {
    let flags = crate::flags::parse_flags(args);
    crate::commands::parse_command(&crate::flags::clean_args(args), &flags)
        .unwrap_or_else(|error| panic!("{args:?}: {}", error.format()))
}
