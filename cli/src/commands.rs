use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::cell::Cell;
use std::io::{self, BufRead};

use crate::color;
use crate::flags::{is_global_flag, Flags};
use crate::validation::{is_valid_session_name, session_name_error};

/// Error type for command parsing with contextual information
#[derive(Debug)]
pub enum ParseError {
    /// Command does not exist
    UnknownCommand { command: String },
    /// Command exists but subcommand is invalid
    UnknownSubcommand {
        subcommand: String,
        valid_options: &'static [&'static str],
    },
    /// Command/subcommand exists but required arguments are missing
    MissingArguments {
        context: String,
        usage: &'static str,
    },
    /// Argument exists but has an invalid value
    InvalidValue {
        message: String,
        usage: &'static str,
    },
    /// Invalid session name (path traversal or invalid characters)
    InvalidSessionName { name: String },
}

impl ParseError {
    pub fn format(&self) -> String {
        match self {
            ParseError::UnknownCommand { command } => {
                format!("Unknown command: {}", escape_control_chars(command))
            }
            ParseError::UnknownSubcommand {
                subcommand,
                valid_options,
            } => {
                format!(
                    "Unknown subcommand: {}\nValid options: {}",
                    escape_control_chars(subcommand),
                    valid_options.join(", ")
                )
            }
            ParseError::MissingArguments { context, usage } => {
                format!(
                    "Missing arguments for: {}\nUsage: agent-browser {}",
                    escape_control_chars(context),
                    usage
                )
            }
            ParseError::InvalidValue { message, usage } => {
                format!(
                    "{}\nUsage: agent-browser {}",
                    escape_control_chars(message),
                    usage
                )
            }
            ParseError::InvalidSessionName { name } => {
                session_name_error(&escape_control_chars(name))
            }
        }
    }
}

pub fn gen_id() -> String {
    format!(
        "r{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros()
            % 1000000
    )
}

/// Normalize browser navigation inputs while preserving schemes Chrome can
/// open directly. Bare hostnames use HTTPS, matching the `open` command.
fn normalize_navigation_url(url: &str) -> String {
    let url_lower = url.to_lowercase();
    if url_lower.starts_with("http://")
        || url_lower.starts_with("https://")
        || url_lower.starts_with("about:")
        || url_lower.starts_with("data:")
        || url_lower.starts_with("file:")
        || url_lower.starts_with("chrome-extension://")
        || url_lower.starts_with("chrome://")
        || url_lower.starts_with("edge://")
    {
        url.to_string()
    } else {
        format!("https://{}", url)
    }
}

pub fn is_top_level_command(value: &str) -> bool {
    matches!(
        value,
        "open"
            | "goto"
            | "navigate"
            | "back"
            | "forward"
            | "bringtofront"
            | "reload"
            | "read"
            | "click"
            | "dblclick"
            | "fill"
            | "type"
            | "hover"
            | "focus"
            | "check"
            | "uncheck"
            | "select"
            | "drag"
            | "upload"
            | "download"
            | "press"
            | "key"
            | "keydown"
            | "keyup"
            | "keyboard"
            | "scroll"
            | "scrollintoview"
            | "scrollinto"
            | "wait"
            | "screenshot"
            | "pdf"
            | "snapshot"
            | "eval"
            | "close"
            | "quit"
            | "exit"
            | "inspect"
            | "auth"
            | "confirm"
            | "deny"
            | "connect"
            | "stream"
            | "get"
            | "is"
            | "find"
            | "mouse"
            | "set"
            | "network"
            | "storage"
            | "cookies"
            | "tab"
            | "window"
            | "frame"
            | "dialog"
            | "trace"
            | "profiler"
            | "record"
            | "console"
            | "errors"
            | "highlight"
            | "clipboard"
            | "state"
            | "tap"
            | "swipe"
            | "device"
            | "diff"
            | "batch"
            | "react"
            | "vitals"
            | "web-vitals"
            | "a11y"
            | "pushstate"
            | "removeinitscript"
            | "session"
            | "mcp"
            | "doctor"
            | "install"
            | "upgrade"
            | "profiles"
            | "skills"
            | "dashboard"
            | "pip"
            | "plugin"
            | "plugins"
            | "chat"
            | "webmcp"
            | "flow"
            | "poppy"
    )
}

/// Parse a cookies file in one of three auto-detected formats:
///
/// 1. JSON array — `[{"name":"x","value":"y"}, ...]`
/// 2. cURL dump  — the output of DevTools → Network → Copy → Copy as cURL
///    (the Cookie header is extracted from `-H 'cookie: ...'` or
///    `-b '...'`/`--cookie '...'`)
/// 3. Bare cookie header — `name=value; name2=value2`
///
/// Returns a JSON array of cookie objects (each `{ name, value }`) suitable
/// for the `cookies_set` daemon action. Error text never echoes the secret
/// value.
pub fn parse_curl_cookies(raw: &str) -> Result<Vec<Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("cookies file is empty".to_string());
    }

    if trimmed.starts_with('[') {
        let arr: Vec<Value> = serde_json::from_str(trimmed)
            .map_err(|e| format!("cookies JSON parse error: {}", e))?;
        let mut out = Vec::with_capacity(arr.len());
        for (i, c) in arr.into_iter().enumerate() {
            let name = c
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("cookies[{}] missing string name", i))?;
            let value = c
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("cookies[{}] missing string value", i))?;
            out.push(json!({ "name": name, "value": value }));
        }
        return Ok(out);
    }

    // Heuristic: cURL commands start with `curl` followed by space/quote.
    let looks_like_curl = {
        let head: String = trimmed.chars().take(5).collect::<String>().to_lowercase();
        head.starts_with("curl") && head.len() > 4 && {
            let c = head.chars().nth(4).unwrap();
            c.is_whitespace() || c == '\'' || c == '"'
        }
    };

    let header = if looks_like_curl {
        extract_cookie_header_from_curl(trimmed).ok_or_else(|| {
            "no Cookie header found in this cURL - right-click an authenticated request in DevTools → Network → Copy → Copy as cURL".to_string()
        })?
    } else {
        trimmed.to_string()
    };

    parse_cookie_header(&header)
}

fn extract_cookie_header_from_curl(curl: &str) -> Option<String> {
    // Strip bash (`\`) and cmd (`^`) line continuations so -H is on one line.
    let joined = curl
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace("^\r\n", " ")
        .replace("^\n", " ");
    if let Some(v) = match_quoted_arg(&joined, "-H", Some("cookie")) {
        return Some(v);
    }
    if let Some(v) = match_quoted_arg(&joined, "-b", None) {
        return Some(v);
    }
    if let Some(v) = match_quoted_arg(&joined, "--cookie", None) {
        return Some(v);
    }
    None
}

/// Find `flag <quote>[header:]value<quote>` in haystack and return the value.
/// When `expect_header` is set, the quoted value must start with that header
/// name followed by a colon (case-insensitive) and the prefix is stripped.
fn match_quoted_arg(haystack: &str, flag: &str, expect_header: Option<&str>) -> Option<String> {
    let bytes = haystack.as_bytes();
    let flag_b = flag.as_bytes();
    let mut i = 0;
    while i + flag_b.len() < bytes.len() {
        if &bytes[i..i + flag_b.len()] != flag_b {
            i += 1;
            continue;
        }
        // Must be at a word boundary on the left (start of string or whitespace).
        if i > 0 && !bytes[i - 1].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let mut j = i + flag_b.len();
        // Require a whitespace separator after the flag.
        if j >= bytes.len() || !bytes[j].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() {
            return None;
        }
        let quote = bytes[j];
        if quote != b'\'' && quote != b'"' {
            i = j;
            continue;
        }
        let start = j + 1;
        let mut k = start;
        while k < bytes.len() && bytes[k] != quote {
            k += 1;
        }
        if k >= bytes.len() {
            return None;
        }
        let value = String::from_utf8_lossy(&bytes[start..k]).into_owned();
        if let Some(header) = expect_header {
            let lower = value.to_lowercase();
            let prefix = format!("{}:", header.to_lowercase());
            if let Some(stripped) = lower.strip_prefix(&prefix) {
                let _ = stripped;
                return Some(value[prefix.len()..].trim().to_string());
            }
            i = k + 1;
            continue;
        }
        return Some(value);
    }
    None
}

fn parse_cookie_header(header: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for piece in header.split(';') {
        let piece = piece.trim();
        let Some(eq) = piece.find('=') else { continue };
        let name = piece[..eq].trim();
        let value = piece[eq + 1..].trim();
        if !name.is_empty() {
            out.push(json!({ "name": name, "value": value }));
        }
    }
    if out.is_empty() {
        return Err("no cookies found in input".to_string());
    }
    Ok(out)
}

/// The headers a `connect` sends to the endpoint it names: those given on the
/// command line, or the ones the environment or config set for that endpoint.
fn connect_headers<'a>(flags: &'a Flags, endpoint: &str) -> Option<&'a str> {
    flags
        .cdp_headers
        .as_deref()
        .filter(|_| flags.cli_cdp_headers || flags.default_headers_fit(endpoint))
}

/// Parses `--cdp-headers`: a JSON object of string values sent on the CDP
/// WebSocket handshake (distinct from page-level `--headers`).
pub fn parse_cdp_headers(raw: &str) -> Result<Value, String> {
    let headers = serde_json::from_str::<Value>(raw)
        .map_err(|e| format!("Invalid JSON for --cdp-headers at column {}", e.column()))?;
    let valid = headers
        .as_object()
        .is_some_and(|map| map.values().all(Value::is_string));
    if !valid {
        return Err("--cdp-headers must be a JSON object with string values".to_string());
    }
    Ok(headers)
}

/// Parses `--capabilities`: a JSON object of WebDriver `alwaysMatch`
/// capabilities for the endpoint a launch attaches to.
pub fn parse_capabilities(raw: &str) -> Result<Value, String> {
    let capabilities = serde_json::from_str::<Value>(raw)
        .map_err(|e| format!("Invalid JSON for --capabilities at column {}", e.column()))?;
    if !capabilities.is_object() {
        return Err("--capabilities must be a JSON object".to_string());
    }
    Ok(capabilities)
}

/// Adds `--capabilities` to an attach envelope when passed explicitly or when
/// ambient capabilities belong to `endpoint`.
fn attach_capabilities(cmd: &mut Value, flags: &Flags, endpoint: &str) -> Result<(), ParseError> {
    let Some(raw) = flags
        .capabilities
        .as_deref()
        .filter(|_| flags.cli_capabilities || flags.default_capabilities_fit(endpoint))
    else {
        return Ok(());
    };
    cmd["capabilities"] = parse_capabilities(raw).map_err(|message| ParseError::InvalidValue {
        message,
        usage: r#"connect <url> --capabilities '{"browserName":"firefox"}'"#,
    })?;
    if !flags.cli_capabilities {
        cmd["capabilitiesTarget"] = json!(format!("cdp:{}", endpoint.trim()));
    }
    Ok(())
}

/// Resolves a local file path argument against this process's working
/// directory, expanding a leading `~`. The daemon runs elsewhere, so a relative
/// path sent as-is would resolve there.
fn absolute_path_arg(path: &str) -> String {
    // A dry parse classifies the command without looking up the home directory
    // or the working directory; the run resolves the path when it reaches it.
    if !parse_reads_input() {
        return path.to_string();
    }
    let expanded = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', std::path::MAIN_SEPARATOR]) => {
            match std::env::home_dir() {
                Some(home) => match rest.trim_start_matches(['/', std::path::MAIN_SEPARATOR]) {
                    "" => home,
                    tail => home.join(tail),
                },
                None => std::path::PathBuf::from(path),
            }
        }
        _ => std::path::PathBuf::from(path),
    };
    std::path::absolute(&expanded)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

/// Parses command arguments, including literal fill/type text after `--`.
/// Wait selector `--state` values are accepted only for selector waits.
pub fn parse_command(args: &[String], flags: &Flags) -> Result<Value, ParseError> {
    parse_command_with_batch_scope(args, flags, false)
}

/// Parses a batch item and rejects global flags that belong on the outer invocation.
pub fn parse_batch_command(args: &[String], flags: &Flags) -> Result<Value, ParseError> {
    parse_command_with_batch_scope(args, flags, true)
}

/// Number of words that precede the operands of a command whose parser reads
/// them directly, or `None` for commands that handle `--` themselves.
fn operands_after(cmd: &str, rest: &[&str]) -> Option<usize> {
    match cmd {
        "select" | "upload" | "press" | "key" | "keydown" | "keyup" | "removeinitscript"
        | "confirm" | "deny" => Some(0),
        "keyboard" | "set" | "clipboard" | "auth" | "webmcp" | "plugin" | "plugins" | "dialog" => {
            Some(1)
        }
        "tab" => Some(usize::from(matches!(
            rest.first(),
            Some(&("close" | "keep"))
        ))),
        _ => None,
    }
}

/// Removes the `--` marker that precedes operands, so the values after it stay
/// data. A lone `--` is itself the operand and is kept.
fn drop_end_of_options<'a>(cmd: &str, mut rest: Vec<&'a str>) -> Vec<&'a str> {
    if let Some(at) = operands_after(cmd, &rest) {
        if rest.get(at) == Some(&"--") && rest.len() > at + 1 {
            rest.remove(at);
        }
    }
    rest
}

/// Same as [`drop_end_of_options`] for commands dispatched before parsing.
pub fn strip_operand_marker(args: &mut Vec<String>) {
    let Some(cmd) = args.first().cloned() else {
        return;
    };
    let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    if let Some(at) = operands_after(&cmd, &rest) {
        if args.get(at + 1).map(String::as_str) == Some("--") && args.len() > at + 2 {
            args.remove(at + 1);
        }
    }
}

thread_local! {
    /// Whether a parse may read stdin and import files and print its notices.
    /// The batch observation planner parses items it may never run, so it turns
    /// them off; the run then parses each item for real when it reaches it.
    static PARSE_EFFECTS: Cell<bool> = const { Cell::new(true) };
}

/// Whether the current parse may read stdin and files and print notices.
fn parse_reads_input() -> bool {
    PARSE_EFFECTS.with(Cell::get)
}

fn parse_notice(message: std::fmt::Arguments<'_>) {
    if parse_reads_input() {
        eprintln!("{message}");
    }
}

/// Runs `f` with stdin, file reads, and parse notices turned off, so a caller
/// can parse a command for its shape without waiting on a pipe, opening an
/// import file, or reporting on a command the run has not reached yet. Syntax,
/// arguments, and command resolution still run exactly as they do live.
pub(crate) fn dry_parse<T>(f: impl FnOnce() -> T) -> T {
    let previous = PARSE_EFFECTS.with(|enabled| enabled.replace(false));
    let result = f();
    PARSE_EFFECTS.with(|enabled| enabled.set(previous));
    result
}

fn parse_command_with_batch_scope(
    args: &[String],
    flags: &Flags,
    batch_item: bool,
) -> Result<Value, ParseError> {
    let mut result = parse_command_inner(args, flags, batch_item)?;

    // Inject AGENT_BROWSER_DEFAULT_TIMEOUT into any wait-family command that
    // doesn't already carry an explicit timeout. Centralised here so that new
    // wait variants automatically inherit the default without per-variant wiring.
    inherit_wait_timeout(&mut result, flags.default_timeout);

    Ok(result)
}

fn reject_batch_global_flag(batch_item: bool, arg: &str) -> Result<(), ParseError> {
    if batch_item && is_global_flag(arg) {
        Err(ParseError::InvalidValue {
            message: "Pass global flags on the outer batch invocation, not inside a batch item."
                .to_string(),
            usage: "[global flags] batch <commands...>",
        })
    } else {
        Ok(())
    }
}

/// Adds the launch settings that also apply when attaching to a running browser.
pub fn apply_attach_launch_options(cmd: &mut Value, flags: &Flags) {
    if let Some(ref domains) = flags.allowed_domains {
        cmd["allowedDomains"] = json!(domains);
    }
    if let Some(ref path) = flags.download_path {
        cmd["downloadPath"] = json!(path);
    }
    if let Some(ref engine) = flags.engine {
        cmd["engine"] = json!(engine);
    }
}

/// Stamps `timeout` on a wait-family command, `flow_save`, `flow_run` or
/// `poppy_join` that has none, so the client read timeout follows it.
pub fn inherit_wait_timeout(cmd: &mut Value, timeout: Option<u64>) {
    let Some(timeout) = timeout else {
        return;
    };
    let is_wait = cmd
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| {
            action.starts_with("wait") || matches!(action, "flow_save" | "flow_run" | "poppy_join")
        });
    if is_wait && cmd.get("timeout").is_none() {
        cmd["timeout"] = json!(timeout);
    }
}

/// One accepted command flag, its aliases, and whether it consumes a value.
struct FlagSpec {
    name: &'static str,
    aliases: &'static [&'static str],
    takes_value: bool,
}

impl FlagSpec {
    fn matches(&self, arg: &str) -> bool {
        self.name == arg || self.aliases.contains(&arg)
    }
}

/// Reports whether a token is a recognized option or the `--` separator.
fn is_option_token(value: &str, flags: &[FlagSpec]) -> bool {
    value == "--" || flags.iter().any(|flag| flag.matches(value)) || is_global_flag(value)
}

/// A command argument after classification.
enum ScannedArg<'a> {
    BoolFlag(&'static str),
    ValueFlag { name: &'static str, value: &'a str },
    Data(&'a str),
}

/// The scanner's position relative to the `--` marker.
#[derive(Clone, Copy)]
enum ArgState {
    Options,
    Literal,
}

/// How the scanner treats an unrecognized token that starts with `-`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DashPolicy {
    Reject,
    Numeric,
}

/// Whether batch-global rejection runs before or after declared local flags.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchCheck {
    BeforeLocal,
    AfterLocal,
}

/// Escapes control characters so a malformed argument cannot forge terminal output.
fn escape_control_chars(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Drops the value from a header flag token, so a diagnostic never echoes a
/// payload that can carry session tokens. The argument itself stays usable.
fn display_flag_token(arg: &str) -> &str {
    let is_header_flag = |name: &str| {
        name.eq_ignore_ascii_case("--headers") || name.eq_ignore_ascii_case("--cdp-headers")
    };
    match arg.split_once('=') {
        Some((name, _)) if is_header_flag(name) => name,
        _ => arg,
    }
}

/// Classifies command arguments as known flags or positional data, treating `--` as the end of options.
struct ArgScanner<'a> {
    args: &'a [&'a str],
    flags: &'static [FlagSpec],
    command: &'static str,
    usage: &'static str,
    batch_item: bool,
    batch_check: BatchCheck,
    dash: DashPolicy,
    index: usize,
    state: ArgState,
}

impl<'a> ArgScanner<'a> {
    fn new(
        args: &'a [&'a str],
        flags: &'static [FlagSpec],
        command: &'static str,
        usage: &'static str,
        batch_item: bool,
        dash: DashPolicy,
    ) -> Self {
        Self {
            args,
            flags,
            command,
            usage,
            batch_item,
            batch_check: BatchCheck::AfterLocal,
            dash,
            index: 0,
            state: ArgState::Options,
        }
    }

    fn reject_globals_before_local(mut self) -> Self {
        self.batch_check = BatchCheck::BeforeLocal;
        self
    }

    fn next(&mut self) -> Result<Option<ScannedArg<'a>>, ParseError> {
        while let Some(&arg) = self.args.get(self.index) {
            self.index += 1;
            match (self.state, arg) {
                (ArgState::Literal, arg) => return Ok(Some(ScannedArg::Data(arg))),
                (ArgState::Options, "--") => {
                    self.state = ArgState::Literal;
                }
                (ArgState::Options, arg) if arg.len() > 1 && arg.starts_with('-') => {
                    if self.batch_check == BatchCheck::BeforeLocal {
                        reject_batch_global_flag(self.batch_item, arg)?;
                    }
                    if let Some(flag) = self.flags.iter().find(|flag| flag.matches(arg)) {
                        if flag.takes_value {
                            let value = self
                                .args
                                .get(self.index)
                                .copied()
                                .filter(|value| !is_option_token(value, self.flags))
                                .ok_or_else(|| ParseError::MissingArguments {
                                    context: format!("{} {}", self.command, flag.name),
                                    usage: self.usage,
                                })?;
                            self.index += 1;
                            return Ok(Some(ScannedArg::ValueFlag {
                                name: flag.name,
                                value,
                            }));
                        }
                        return Ok(Some(ScannedArg::BoolFlag(flag.name)));
                    }
                    if self.batch_check == BatchCheck::AfterLocal {
                        reject_batch_global_flag(self.batch_item, arg)?;
                    }
                    if self.dash == DashPolicy::Numeric && arg.parse::<f64>().is_ok() {
                        return Ok(Some(ScannedArg::Data(arg)));
                    }
                    return Err(ParseError::InvalidValue {
                        message: format!(
                            "unknown flag '{}' for {}",
                            display_flag_token(arg),
                            self.command
                        ),
                        usage: self.usage,
                    });
                }
                (ArgState::Options, arg) => return Ok(Some(ScannedArg::Data(arg))),
            }
        }
        Ok(None)
    }
}

/// Scans a command that accepts one optional positional and no flags.
fn scan_single<'a>(
    args: &'a [&'a str],
    command: &'static str,
    usage: &'static str,
    batch_item: bool,
) -> Result<Option<&'a str>, ParseError> {
    let mut scanner = ArgScanner::new(args, &[], command, usage, batch_item, DashPolicy::Reject);
    let mut path = None;
    while let Some(arg) = scanner.next()? {
        match arg {
            ScannedArg::Data(value) => {
                if path.is_none() {
                    path = Some(value);
                }
            }
            ScannedArg::BoolFlag(_) | ScannedArg::ValueFlag { .. } => {
                unreachable!("{command} has no flags")
            }
        }
    }
    Ok(path)
}

/// Parses a command that takes one selector and no flags.
fn parse_selector_command(
    rest: &[&str],
    id: &str,
    action: &'static str,
    usage: &'static str,
    batch_item: bool,
) -> Result<Value, ParseError> {
    let selector = scan_single(rest, action, usage, batch_item)?.ok_or_else(|| {
        ParseError::MissingArguments {
            context: action.to_string(),
            usage,
        }
    })?;
    Ok(json!({ "id": id, "action": action, "selector": selector }))
}

/// Parses a command with no positionals, accepting only the listed boolean flags.
fn parse_bare_command(
    rest: &[&str],
    id: &str,
    action: &'static str,
    flags: &'static [FlagSpec],
    usage: &'static str,
    batch_item: bool,
) -> Result<Value, ParseError> {
    let mut scanner = ArgScanner::new(rest, flags, action, usage, batch_item, DashPolicy::Reject);
    while let Some(arg) = scanner.next()? {
        match arg {
            ScannedArg::BoolFlag(_) | ScannedArg::Data(_) => {}
            ScannedArg::ValueFlag { .. } => {
                unreachable!("{action} has no value flags")
            }
        }
    }
    Ok(json!({ "id": id, "action": action }))
}

/// Parses a command whose only flag is `--clear`.
fn parse_clear_command(
    rest: &[&str],
    id: &str,
    action: &'static str,
    usage: &'static str,
    batch_item: bool,
) -> Result<Value, ParseError> {
    const FLAGS: &[FlagSpec] = &[FlagSpec {
        name: "--clear",
        aliases: &[],
        takes_value: false,
    }];
    let mut clear = false;
    let mut scanner = ArgScanner::new(rest, FLAGS, action, usage, batch_item, DashPolicy::Reject);
    while let Some(arg) = scanner.next()? {
        match arg {
            ScannedArg::BoolFlag("--clear") => clear = true,
            ScannedArg::Data(_) => {}
            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                unreachable!("{action} flag {name} has no handler")
            }
        }
    }
    Ok(json!({ "id": id, "action": action, "clear": clear }))
}

/// Reports whether a single screenshot positional is a file path rather than a selector.
fn screenshot_path_hint(value: &str, windows: bool) -> bool {
    let relative = value.starts_with("./") || value.starts_with("../");
    let lower = value.to_ascii_lowercase();
    let image = [".png", ".jpg", ".jpeg", ".webp"]
        .iter()
        .any(|extension| lower.ends_with(extension));
    relative || value.contains('/') || image || (windows && windows_path_hint(value))
}

fn windows_path_hint(value: &str) -> bool {
    let bytes = value.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc = value.starts_with(r"\\") && value[2..].contains('\\');
    drive || unc
}

/// Reports whether a one-positional `screenshot` argument is an output path rather than a selector.
pub(crate) fn screenshot_positional_is_path(value: &str) -> bool {
    let relative = value.starts_with("./") || value.starts_with("../");
    let selector =
        !relative && (value.starts_with('.') || value.starts_with('#') || value.starts_with('@'));
    !selector && screenshot_path_hint(value, cfg!(windows))
}

fn parse_command_inner(
    args: &[String],
    flags: &Flags,
    batch_item: bool,
) -> Result<Value, ParseError> {
    if args.is_empty() {
        return Err(ParseError::MissingArguments {
            context: "".to_string(),
            usage: "<command> [args...]",
        });
    }

    reject_batch_global_flag(batch_item, &args[0])?;
    let cmd = args[0].as_str();
    if batch_item && cmd == "poppy" {
        // A join runs discovery, the authorizer and a sign-in, so it is not a batch step.
        return Err(ParseError::InvalidValue {
            message: "poppy join cannot run inside batch".to_string(),
            usage: "poppy join <url> --authorizer <command>",
        });
    }
    let rest: Vec<&str> = args[1..].iter().map(|s| s.as_str()).collect();
    let rest = drop_end_of_options(cmd, rest);
    let id = gen_id();

    if flags.cli_annotate && cmd != "screenshot" {
        parse_notice(format_args!(
            "{} --annotate only applies to the screenshot command",
            color::warning_indicator()
        ));
    }

    match cmd {
        // === Navigation ===
        // Maps to the "navigate" action, in the "navigate" category of native::policy.
        "open" | "goto" | "navigate" => {
            let (command, usage) = match cmd {
                "goto" => ("goto", "goto <url>"),
                "navigate" => ("navigate", "navigate <url>"),
                _ => ("open", "open [url]"),
            };
            let url = scan_single(&rest, command, usage, batch_item)?;
            // Validate --headers before the URL-less `open` launch path: a
            // malformed payload must never start a browser.
            let headers = match flags.headers {
                Some(ref headers_json) => {
                    Some(crate::validation::parse_headers_json(headers_json).map_err(
                        |message| ParseError::InvalidValue {
                            message,
                            usage: "open <url> --headers '{\"Key\": \"Value\"}'",
                        },
                    )?)
                }
                None => None,
            };
            // `open` without a URL launches the browser but stays on
            // about:blank. Lets agents set up routes, cookies, or init
            // scripts before the first real navigation (see `batch`).
            // `goto` and `navigate` still require a URL since those verbs
            // imply the navigation itself.
            let url = match url {
                Some(u) => u,
                None if cmd == "open" => {
                    return Ok(json!({ "id": id, "action": "launch" }));
                }
                None => {
                    return Err(ParseError::MissingArguments {
                        context: cmd.to_string(),
                        usage: "goto <url>",
                    });
                }
            };
            let url = normalize_navigation_url(url);
            let mut nav_cmd = json!({ "id": id, "action": "navigate", "url": url });
            // The provider that will apply: `--cdp` replaces a default one, and
            // `-p ""` names none.
            let provider = crate::session_settings::effective_targets(flags)
                .provider
                .filter(|p| !p.trim().is_empty());
            if provider.is_some() {
                nav_cmd["waitUntil"] = json!("none");
            }
            if let Some(headers) = headers {
                nav_cmd["headers"] = headers;
            }
            // Include iOS device info if specified (needed for auto-launch with existing daemon)
            if provider.as_deref() == Some("ios") {
                if let Some(ref device) = flags.device {
                    nav_cmd["iosDevice"] = json!(device);
                }
            }
            Ok(nav_cmd)
        }
        "back" => parse_bare_command(&rest, &id, "back", &[], "back", batch_item),
        "forward" => parse_bare_command(&rest, &id, "forward", &[], "forward", batch_item),
        "bringtofront" => {
            parse_bare_command(&rest, &id, "bringtofront", &[], "bringtofront", batch_item)
        }
        "reload" => parse_bare_command(&rest, &id, "reload", &[], "reload", batch_item),
        "read" => parse_read(&rest, &id, flags),
        "webmcp" => parse_webmcp(&rest, &id),
        "poppy" => parse_poppy(&rest, &id),
        "flow" => parse_flow(&rest, &id, batch_item),

        // === Core Actions ===
        "click" => parse_click(&rest, &id, "click", batch_item),
        "dblclick" => parse_click(&rest, &id, "dblclick", batch_item),
        "fill" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "fill".to_string(),
                usage: "fill <selector> <text>",
            })?;
            // Only text after `--` is literal by request. Before it, `--observe`
            // is a global flag, not something to type into the field.
            if rest.get(1) != Some(&"--") {
                if let Some(flag) = rest[1..]
                    .iter()
                    .find(|arg| **arg == "--observe" || arg.starts_with("--observe="))
                {
                    reject_batch_global_flag(batch_item, flag)?;
                }
            }
            let text = if rest.get(1) == Some(&"--") {
                &rest[2..]
            } else {
                &rest[1..]
            };
            Ok(json!({ "id": id, "action": "fill", "selector": sel, "value": text.join(" ") }))
        }
        "type" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "type".to_string(),
                usage: "type <selector> <text> [--clear] [--delay <ms>]",
            })?;
            // The daemon has always supported clear/delay, but the CLI used
            // to join every remaining arg into the text, so `--clear` was
            // literally typed into the field with a success response.
            let mut clear = false;
            let mut delay: Option<u64> = None;
            let mut text_parts: Vec<&str> = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "--" => {
                        text_parts.extend_from_slice(&rest[i + 1..]);
                        break;
                    }
                    "--clear" => clear = true,
                    "--delay" => {
                        // Error rather than silently drop a malformed value;
                        // a dropped flag would type its argument into the field.
                        let raw = rest
                            .get(i + 1)
                            .ok_or_else(|| ParseError::MissingArguments {
                                context: "type --delay".to_string(),
                                usage: "type <selector> <text> [--clear] [--delay <ms>]",
                            })?;
                        delay = Some(raw.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                            message: format!("--delay expects a number in ms, got '{}'", raw),
                            usage: "type <selector> <text> [--clear] [--delay <ms>]",
                        })?);
                        i += 1;
                    }
                    other => text_parts.push(other),
                }
                i += 1;
            }
            let mut cmd = json!({ "id": id, "action": "type", "selector": sel, "text": text_parts.join(" ") });
            if clear {
                cmd["clear"] = json!(true);
            }
            if let Some(ms) = delay {
                cmd["delay"] = json!(ms);
            }
            Ok(cmd)
        }
        "hover" => parse_selector_command(&rest, &id, "hover", "hover <selector>", batch_item),
        "focus" => parse_selector_command(&rest, &id, "focus", "focus <selector>", batch_item),
        "check" => parse_selector_command(&rest, &id, "check", "check <selector>", batch_item),
        "uncheck" => {
            parse_selector_command(&rest, &id, "uncheck", "uncheck <selector>", batch_item)
        }
        "select" => {
            const USAGE: &str = "select <selector> <value...> [--by value|label]";
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "select".to_string(),
                usage: USAGE,
            })?;
            // Only `--by <v>`, `--by=<v>` and a `--` marker are special. Every
            // other argument is an option value, including ones that start with
            // `-` such as "-- Select --" or "-none-"; after `--` nothing is.
            let mut by: Option<&str> = None;
            let mut values: Vec<&str> = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                let arg = rest[i];
                let by_value = if arg == "--by" {
                    i += 1;
                    Some(*rest.get(i).ok_or_else(|| ParseError::MissingArguments {
                        context: "select --by".to_string(),
                        usage: USAGE,
                    })?)
                } else {
                    arg.strip_prefix("--by=")
                };
                match by_value {
                    Some(value) => {
                        if value != "value" && value != "label" {
                            return Err(ParseError::InvalidValue {
                                message: format!("--by must be 'value' or 'label', got '{value}'"),
                                usage: USAGE,
                            });
                        }
                        if by.is_some() {
                            return Err(ParseError::InvalidValue {
                                message: "--by was given more than once".to_string(),
                                usage: USAGE,
                            });
                        }
                        by = Some(value);
                    }
                    None if arg == "--" => {
                        values.extend_from_slice(&rest[i + 1..]);
                        break;
                    }
                    None => values.push(arg),
                }
                i += 1;
            }
            if values.is_empty() {
                return Err(ParseError::MissingArguments {
                    context: "select".to_string(),
                    usage: USAGE,
                });
            }
            let mut cmd = if values.len() == 1 {
                json!({ "id": id, "action": "select", "selector": sel, "values": values[0] })
            } else {
                json!({ "id": id, "action": "select", "selector": sel, "values": values })
            };
            if let Some(by) = by {
                cmd["by"] = json!(by);
            }
            Ok(cmd)
        }
        "drag" => {
            const USAGE: &str = "drag <source> <target> [--human]";
            const FLAGS: &[FlagSpec] = &[FlagSpec {
                name: "--human",
                aliases: &[],
                takes_value: false,
            }];
            let mut human = false;
            let mut positionals = Vec::new();
            let mut scanner =
                ArgScanner::new(&rest, FLAGS, "drag", USAGE, batch_item, DashPolicy::Reject);
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--human") => human = true,
                    ScannedArg::Data(value) => positionals.push(value),
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("drag flag {name} has no handler")
                    }
                }
            }
            let src = positionals
                .first()
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "drag".to_string(),
                    usage: USAGE,
                })?;
            let tgt = positionals
                .get(1)
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "drag".to_string(),
                    usage: USAGE,
                })?;
            let mut cmd = json!({ "id": id, "action": "drag", "source": src, "target": tgt });
            if human {
                cmd["inputMode"] = json!("human");
            }
            Ok(cmd)
        }
        "upload" => {
            let sel = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "upload".to_string(),
                usage: "upload <selector> <files...>",
            })?;
            let files: Vec<String> = rest[1..].iter().map(|f| absolute_path_arg(f)).collect();
            Ok(json!({ "id": id, "action": "upload", "selector": sel, "files": files }))
        }
        "download" => {
            const USAGE: &str = "download <selector> <path>";
            let mut scanner = ArgScanner::new(
                &rest,
                &[],
                "download",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            );
            let mut positionals = Vec::new();
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::Data(value) => positionals.push(value),
                    ScannedArg::BoolFlag(_) | ScannedArg::ValueFlag { .. } => {
                        unreachable!("download has no flags")
                    }
                }
            }
            let sel = positionals
                .first()
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "download".to_string(),
                    usage: USAGE,
                })?;
            let path = positionals
                .get(1)
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "download".to_string(),
                    usage: USAGE,
                })?;
            Ok(json!({ "id": id, "action": "download", "selector": sel, "path": path }))
        }

        // === Keyboard ===
        "press" | "key" => {
            let key = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "press".to_string(),
                usage: "press <key>",
            })?;
            Ok(json!({ "id": id, "action": "press", "key": key }))
        }
        "keydown" => {
            let key = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "keydown".to_string(),
                usage: "keydown <key>",
            })?;
            Ok(json!({ "id": id, "action": "keydown", "key": key }))
        }
        "keyup" => {
            let key = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "keyup".to_string(),
                usage: "keyup <key>",
            })?;
            Ok(json!({ "id": id, "action": "keyup", "key": key }))
        }
        "keyboard" => {
            let sub = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "keyboard".to_string(),
                usage: "keyboard <type|inserttext> <text>",
            })?;
            match *sub {
                "type" => {
                    let text: String = rest[1..].join(" ");
                    if text.is_empty() {
                        return Err(ParseError::MissingArguments {
                            context: "keyboard type".to_string(),
                            usage: "keyboard type <text>",
                        });
                    }
                    Ok(json!({ "id": id, "action": "keyboard", "subaction": "type", "text": text }))
                }
                "inserttext" | "insertText" => {
                    let text: String = rest[1..].join(" ");
                    if text.is_empty() {
                        return Err(ParseError::MissingArguments {
                            context: "keyboard inserttext".to_string(),
                            usage: "keyboard inserttext <text>",
                        });
                    }
                    Ok(
                        json!({ "id": id, "action": "keyboard", "subaction": "insertText", "text": text }),
                    )
                }
                _ => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: &["type", "inserttext"],
                }),
            }
        }

        // === Scroll ===
        "scroll" => {
            const USAGE: &str = "scroll [direction] [amount] [--selector <sel>]";
            const FLAGS: &[FlagSpec] = &[FlagSpec {
                name: "--selector",
                aliases: &["-s"],
                takes_value: true,
            }];
            let mut cmd = json!({ "id": id, "action": "scroll" });
            let obj = cmd.as_object_mut().unwrap();
            let mut positional_index = 0;
            let mut scanner = ArgScanner::new(
                &rest,
                FLAGS,
                "scroll",
                USAGE,
                batch_item,
                DashPolicy::Numeric,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::ValueFlag {
                        name: "--selector",
                        value,
                    } => {
                        obj.insert("selector".to_string(), json!(value));
                    }
                    ScannedArg::Data(value) => {
                        match positional_index {
                            0 => {
                                obj.insert("direction".to_string(), json!(value));
                            }
                            1 => {
                                if let Ok(n) = value.parse::<i32>() {
                                    obj.insert("amount".to_string(), json!(n));
                                }
                            }
                            _ => {}
                        }
                        positional_index += 1;
                    }
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("scroll flag {name} has no handler")
                    }
                }
            }
            if !obj.contains_key("direction") {
                obj.insert("direction".to_string(), json!("down"));
            }
            let direction = obj
                .get("direction")
                .and_then(Value::as_str)
                .unwrap_or("down");
            if !matches!(direction, "up" | "down" | "left" | "right") {
                return Err(ParseError::InvalidValue {
                    message: format!("Invalid scroll direction: {}", direction),
                    usage: USAGE,
                });
            }
            if !obj.contains_key("amount") {
                obj.insert("amount".to_string(), json!(300));
            }
            Ok(cmd)
        }
        "scrollintoview" | "scrollinto" => parse_selector_command(
            &rest,
            &id,
            "scrollintoview",
            "scrollintoview <selector>",
            batch_item,
        ),

        // === Wait ===
        "wait" => {
            // --timeout applies to EVERY wait variant (the docs advertise
            // e.g. `wait --url "**/dashboard" --timeout 120000`); it used to
            // be parsed only for --text/--download and silently ignored
            // elsewhere. Extract it first so variants parse independently.
            let mut rest = rest.clone();
            let mut timeout_ms: Option<u64> = None;
            if let Some(idx) = rest.iter().position(|&s| s == "--timeout") {
                // Error rather than silently drop a malformed value; a dropped
                // flag would leave its argument to be misread as a selector.
                let raw = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --timeout".to_string(),
                        usage: "wait <selector|ms|--url|--load|--fn|--text> [--timeout <ms>]",
                    })?;
                timeout_ms = Some(raw.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                    message: format!("--timeout expects a number in ms, got '{}'", raw),
                    usage: "wait <selector|ms|--url|--load|--fn|--text> [--timeout <ms>]",
                })?);
                rest.drain(idx..=idx + 1);
            }
            let mut element_state: Option<&str> = None;
            if let Some(idx) = rest.iter().position(|&s| s == "--state") {
                let raw = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --state".to_string(),
                        usage: "wait <selector> --state <visible|hidden|attached|detached>",
                    })?;
                if !matches!(*raw, "visible" | "hidden" | "attached" | "detached") {
                    return Err(ParseError::InvalidValue {
                        message: format!(
                            "--state expects visible, hidden, attached, or detached, got '{}'. To load a state file, put --state <path> before wait.",
                            raw
                        ),
                        usage: "wait <selector> --state <visible|hidden|attached|detached>",
                    });
                }
                element_state = Some(*raw);
                rest.drain(idx..=idx + 1);
            }
            let uses_non_selector_wait =
                rest.iter().any(|arg| {
                    matches!(
                        *arg,
                        "--url"
                            | "-u"
                            | "--load"
                            | "-l"
                            | "--fn"
                            | "-f"
                            | "--text"
                            | "-t"
                            | "--download"
                            | "-d"
                    )
                }) || rest.first().is_some_and(|arg| arg.parse::<u64>().is_ok());
            if element_state.is_some() && uses_non_selector_wait {
                return Err(ParseError::InvalidValue {
                    message: "--state can only be used with a selector wait".to_string(),
                    usage: "wait <selector> --state <visible|hidden|attached|detached>",
                });
            }
            let with_timeout = |mut cmd: Value| {
                if let Some(ms) = timeout_ms {
                    cmd["timeout"] = json!(ms);
                }
                cmd
            };

            // Check for --url flag: wait --url "**/dashboard"
            if let Some(idx) = rest.iter().position(|&s| s == "--url" || s == "-u") {
                let url = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --url".to_string(),
                        usage: "wait --url <pattern>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "waitforurl", "url": url }),
                ));
            }

            // Check for --load flag: wait --load networkidle
            if let Some(idx) = rest.iter().position(|&s| s == "--load" || s == "-l") {
                let state = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --load".to_string(),
                        usage: "wait --load <state>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "waitforloadstate", "state": state }),
                ));
            }

            // Check for --fn flag: wait --fn "window.ready === true"
            if let Some(idx) = rest.iter().position(|&s| s == "--fn" || s == "-f") {
                let expr = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --fn".to_string(),
                        usage: "wait --fn <expression>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "waitforfunction", "expression": expr }),
                ));
            }

            // Check for --text flag: wait --text "Welcome"
            if let Some(idx) = rest.iter().position(|&s| s == "--text" || s == "-t") {
                let text = rest
                    .get(idx + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "wait --text".to_string(),
                        usage: "wait --text <text>",
                    })?;
                return Ok(with_timeout(
                    json!({ "id": id, "action": "wait", "text": text }),
                ));
            }

            // Check for --download flag: wait --download [path]
            if rest.iter().any(|&s| s == "--download" || s == "-d") {
                let mut cmd = json!({ "id": id, "action": "waitfordownload" });
                // Check for optional path (first non-flag argument after --download)
                let download_idx = rest
                    .iter()
                    .position(|&s| s == "--download" || s == "-d")
                    .unwrap();
                if let Some(path) = rest.get(download_idx + 1) {
                    if !path.starts_with("--") {
                        cmd["path"] = json!(path);
                    }
                }
                return Ok(with_timeout(cmd));
            }

            // Default: selector or timeout
            if let Some(arg) = rest.first() {
                if let Ok(timeout) = arg.parse::<u64>() {
                    Ok(json!({ "id": id, "action": "wait", "timeout": timeout }))
                } else {
                    let mut cmd = json!({ "id": id, "action": "wait", "selector": arg });
                    if let Some(state) = element_state {
                        cmd["state"] = json!(state);
                    }
                    Ok(with_timeout(cmd))
                }
            } else {
                Err(ParseError::MissingArguments {
                    context: "wait".to_string(),
                    usage: "wait <selector|ms|--url|--load|--fn|--text>",
                })
            }
        }

        // === Screenshot/PDF ===
        "screenshot" => {
            // screenshot [selector] [path] [--full/-f]
            // selector: @ref or CSS selector
            // path: file path (contains / or . or ends with known extension)
            const FLAGS: &[FlagSpec] = &[
                FlagSpec {
                    name: "--full",
                    aliases: &["-f"],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--if-changed",
                    aliases: &[],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--threshold",
                    aliases: &[],
                    takes_value: true,
                },
            ];
            const USAGE: &str =
                "screenshot [selector] [path] [--full|-f] [--if-changed] [--threshold <0-1>]";
            let mut full_page = false;
            let mut if_changed = false;
            let mut threshold = None;
            let mut positional = Vec::new();
            let mut scanner = ArgScanner::new(
                &rest,
                FLAGS,
                "screenshot",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--full") => full_page = true,
                    ScannedArg::BoolFlag("--if-changed") => if_changed = true,
                    ScannedArg::ValueFlag {
                        name: "--threshold",
                        value: raw,
                    } => {
                        let value = raw.parse::<f64>().map_err(|_| ParseError::InvalidValue {
                            message: format!(
                                "--threshold expects a number from 0 to 1, got '{}'",
                                raw
                            ),
                            usage: USAGE,
                        })?;
                        if !(0.0..=1.0).contains(&value) {
                            return Err(ParseError::InvalidValue {
                                message: format!("--threshold must be from 0 to 1, got '{}'", raw),
                                usage: USAGE,
                            });
                        }
                        threshold = Some(value);
                        if_changed = true;
                    }
                    ScannedArg::Data(value) => positional.push(value),
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("screenshot flag {name} has no handler")
                    }
                }
            }
            let (selector, path) = match (positional.first(), positional.get(1)) {
                (Some(first), Some(second)) => {
                    // Two args: first is selector, second is path
                    (Some(*first), Some(*second))
                }
                (Some(first), None) => {
                    if screenshot_positional_is_path(first) {
                        (None, Some(*first))
                    } else {
                        (Some(*first), None)
                    }
                }
                _ => (None, None),
            };
            let requested_format = flags.screenshot_format.as_deref();
            // Validate the path suffix and the requested format before dispatch,
            // so a `.webp` path never starts a browser. The daemon resolves the
            // pair again and reports a suffix conflict in `Response.warning`.
            let resolved_format =
                crate::native::screenshot::resolve_screenshot_format(path, requested_format)
                    .map_err(|message| ParseError::InvalidValue {
                        message,
                        usage: USAGE,
                    })?;
            let mut cmd = json!({
                "id": id, "action": "screenshot",
                "path": path, "selector": selector,
                "fullPage": full_page, "annotate": flags.annotate
            });
            // Forward the requested format, not the resolved one: the daemon
            // then warns about the conflict in the response, which text,
            // --json, batch, and MCP callers all surface.
            cmd["format"] = json!(requested_format.unwrap_or(&resolved_format.format));
            if let Some(q) = flags.screenshot_quality {
                cmd["quality"] = json!(q);
                if resolved_format.format != "jpeg" {
                    parse_notice(format_args!(
                        "{} --screenshot-quality is ignored for PNG; use --screenshot-format jpeg or a .jpg path",
                        color::warning_indicator()
                    ));
                }
            }
            if let Some(ref dir) = flags.screenshot_dir {
                cmd["screenshotDir"] = json!(dir);
            }
            if if_changed {
                cmd["ifChanged"] = json!(true);
            }
            if let Some(value) = threshold {
                cmd["threshold"] = json!(value);
            }
            Ok(cmd)
        }
        "pdf" => {
            const USAGE: &str = "pdf <path>";
            let path = scan_single(&rest, "pdf", USAGE, batch_item)?.ok_or_else(|| {
                ParseError::MissingArguments {
                    context: "pdf".to_string(),
                    usage: USAGE,
                }
            })?;
            Ok(json!({ "id": id, "action": "pdf", "path": path }))
        }

        // === Snapshot ===
        "snapshot" => {
            const USAGE: &str = "snapshot [options]";
            const FLAGS: &[FlagSpec] = &[
                FlagSpec {
                    name: "--interactive",
                    aliases: &["-i"],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--compact",
                    aliases: &["-c"],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--cursor",
                    aliases: &["-C"],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--urls",
                    aliases: &["-u"],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--depth",
                    aliases: &["-d"],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--selector",
                    aliases: &["-s"],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--delta",
                    aliases: &[],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--full",
                    aliases: &[],
                    takes_value: false,
                },
            ];
            let mut cmd = json!({ "id": id, "action": "snapshot" });
            let obj = cmd.as_object_mut().unwrap();
            let mut scanner = ArgScanner::new(
                &rest,
                FLAGS,
                "snapshot",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--interactive") => {
                        obj.insert("interactive".to_string(), json!(true));
                    }
                    ScannedArg::BoolFlag("--compact") => {
                        obj.insert("compact".to_string(), json!(true));
                    }
                    ScannedArg::BoolFlag("--cursor") => {
                        obj.insert("cursor".to_string(), json!(true));
                    }
                    ScannedArg::BoolFlag("--urls") => {
                        obj.insert("urls".to_string(), json!(true));
                    }
                    ScannedArg::BoolFlag("--delta") => {
                        obj.insert("delta".to_string(), json!(true));
                    }
                    ScannedArg::BoolFlag("--full") => {
                        obj.insert("full".to_string(), json!(true));
                        obj.insert("delta".to_string(), json!(true));
                    }
                    ScannedArg::ValueFlag {
                        name: "--depth",
                        value,
                    } => {
                        let depth = value.parse::<i32>().map_err(|_| ParseError::InvalidValue {
                            message: format!("--depth expects an integer, got '{}'", value),
                            usage: USAGE,
                        })?;
                        obj.insert("maxDepth".to_string(), json!(depth));
                    }
                    ScannedArg::ValueFlag {
                        name: "--selector",
                        value,
                    } => {
                        obj.insert("selector".to_string(), json!(value));
                    }
                    ScannedArg::Data(_) => {}
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("snapshot flag {name} has no handler")
                    }
                }
            }
            Ok(cmd)
        }

        // === Eval ===
        "eval" => {
            // Check for flags: -b/--base64 or --stdin
            let (is_base64, is_stdin, script_parts): (bool, bool, &[&str]) =
                if rest.first() == Some(&"-b") || rest.first() == Some(&"--base64") {
                    (true, false, &rest[1..])
                } else if rest.first() == Some(&"--stdin") {
                    (false, true, &rest[1..])
                } else {
                    (false, false, rest.as_slice())
                };

            let script = if is_stdin {
                if parse_reads_input() {
                    // Read script from stdin
                    let stdin = io::stdin();
                    let lines: Vec<String> = stdin
                        .lock()
                        .lines()
                        .map(|l| l.unwrap_or_default())
                        .collect();
                    lines.join("\n")
                } else {
                    // A dry parse classifies the command without waiting on stdin.
                    String::new()
                }
            } else {
                let raw_script = script_parts.join(" ");
                if is_base64 {
                    let decoded =
                        STANDARD
                            .decode(&raw_script)
                            .map_err(|_| ParseError::InvalidValue {
                                message: "Invalid base64 encoding".to_string(),
                                usage: "eval -b <base64-encoded-script>",
                            })?;
                    String::from_utf8(decoded).map_err(|_| ParseError::InvalidValue {
                        message: "Base64 decoded to invalid UTF-8".to_string(),
                        usage: "eval -b <base64-encoded-script>",
                    })?
                } else {
                    raw_script
                }
            };
            Ok(json!({ "id": id, "action": "evaluate", "script": script }))
        }

        // === Close ===
        "close" | "quit" | "exit" => {
            const FLAGS: &[FlagSpec] = &[FlagSpec {
                name: "--all",
                aliases: &[],
                takes_value: false,
            }];
            let mut scanner = ArgScanner::new(
                &rest,
                FLAGS,
                "close",
                "close [--all]",
                batch_item,
                DashPolicy::Reject,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--all") => {
                        if batch_item {
                            return Err(ParseError::InvalidValue {
                                message: format!("{cmd} --all is only supported outside a batch"),
                                usage: "close [--all]",
                            });
                        }
                    }
                    ScannedArg::Data(_) => {}
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("close flag {name} has no handler")
                    }
                }
            }
            Ok(json!({ "id": id, "action": "close" }))
        }

        // === Inspect ===
        "inspect" => parse_bare_command(&rest, &id, "inspect", &[], "inspect", batch_item),

        // === Authentication Vault ===
        "auth" => {
            let sub = rest.first().map(|s| s.as_ref());
            match sub {
                Some("save") => {
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth save".to_string(),
                        usage: "auth save <name> --url <url> --username <user> --password <pass>",
                    })?;

                    let mut url = None;
                    let mut username = None;
                    let mut password = None;
                    let mut password_stdin = false;
                    let mut username_selector = None;
                    let mut password_selector = None;
                    let mut submit_selector = None;

                    let mut j = 2;
                    while j < rest.len() {
                        match rest[j] {
                            "--url" => {
                                url = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--username" => {
                                username = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--password" => {
                                password = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--password-stdin" => {
                                password_stdin = true;
                            }
                            "--username-selector" => {
                                username_selector = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--password-selector" => {
                                password_selector = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            "--submit-selector" => {
                                submit_selector = rest.get(j + 1).cloned();
                                j += 1;
                            }
                            other => {
                                if other.starts_with("--") {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("unknown flag '{}' for auth save", other),
                                        usage: "auth save <name> --url <url> --username <user> --password <pass>",
                                    });
                                }
                            }
                        }
                        j += 1;
                    }

                    let url_val = url.ok_or_else(|| ParseError::MissingArguments {
                        context: "auth save".to_string(),
                        usage: "auth save <name> --url <url> --username <user> --password <pass> [--password-stdin]",
                    })?;
                    let user_val = username.ok_or_else(|| ParseError::MissingArguments {
                        context: "auth save".to_string(),
                        usage: "auth save <name> --url <url> --username <user> --password <pass> [--password-stdin]",
                    })?;

                    if !password_stdin && password.is_none() {
                        return Err(ParseError::MissingArguments {
                            context: "auth save".to_string(),
                            usage: "auth save <name> --url <url> --username <user> --password <pass> [--password-stdin]",
                        });
                    }

                    let mut cmd = json!({
                        "id": id,
                        "action": "auth_save",
                        "name": name,
                        "url": url_val,
                        "username": user_val,
                    });
                    if password_stdin {
                        cmd["passwordStdin"] = json!(true);
                    }
                    if let Some(pass_val) = password {
                        cmd["password"] = json!(pass_val);
                    }
                    if let Some(us) = username_selector {
                        cmd["usernameSelector"] = json!(us);
                    }
                    if let Some(ps) = password_selector {
                        cmd["passwordSelector"] = json!(ps);
                    }
                    if let Some(ss) = submit_selector {
                        cmd["submitSelector"] = json!(ss);
                    }
                    Ok(cmd)
                }
                Some("login") => {
                    const AUTH_LOGIN_USAGE: &str = "auth login <name> [--no-navigate] [--credential-provider <plugin>] [--item <ref>] [--url <url>] [--username-selector <s>] [--password-selector <s>] [--submit-selector <s>]";
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth login".to_string(),
                        usage: AUTH_LOGIN_USAGE,
                    })?;
                    let mut credential_provider: Option<String> = None;
                    let mut credential_item: Option<String> = None;
                    let mut url: Option<String> = None;
                    let mut username_selector: Option<String> = None;
                    let mut password_selector: Option<String> = None;
                    let mut submit_selector: Option<String> = None;
                    let mut no_navigate = false;

                    let mut j = 2;
                    while j < rest.len() {
                        match rest[j] {
                            "--no-navigate" => {
                                if rest
                                    .get(j + 1)
                                    .is_some_and(|value| !value.starts_with("--"))
                                {
                                    return Err(ParseError::InvalidValue {
                                        message: "--no-navigate does not accept a value"
                                            .to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                }
                                no_navigate = true;
                            }
                            "--credential-provider" => {
                                let Some(value) = rest.get(j + 1).filter(|v| !v.starts_with("--"))
                                else {
                                    return Err(ParseError::MissingArguments {
                                        context: "auth login --credential-provider".to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                };
                                credential_provider = Some((*value).to_string());
                                j += 1;
                            }
                            "--item" => {
                                let Some(value) = rest.get(j + 1).filter(|v| !v.starts_with("--"))
                                else {
                                    return Err(ParseError::MissingArguments {
                                        context: "auth login --item".to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                };
                                credential_item = Some((*value).to_string());
                                j += 1;
                            }
                            "--url" => {
                                let Some(value) = rest.get(j + 1).filter(|v| !v.starts_with("--"))
                                else {
                                    return Err(ParseError::MissingArguments {
                                        context: "auth login --url".to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                };
                                url = Some((*value).to_string());
                                j += 1;
                            }
                            "--username-selector" => {
                                let Some(value) = rest.get(j + 1).filter(|v| !v.starts_with("--"))
                                else {
                                    return Err(ParseError::MissingArguments {
                                        context: "auth login --username-selector".to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                };
                                username_selector = Some((*value).to_string());
                                j += 1;
                            }
                            "--password-selector" => {
                                let Some(value) = rest.get(j + 1).filter(|v| !v.starts_with("--"))
                                else {
                                    return Err(ParseError::MissingArguments {
                                        context: "auth login --password-selector".to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                };
                                password_selector = Some((*value).to_string());
                                j += 1;
                            }
                            "--submit-selector" => {
                                let Some(value) = rest.get(j + 1).filter(|v| !v.starts_with("--"))
                                else {
                                    return Err(ParseError::MissingArguments {
                                        context: "auth login --submit-selector".to_string(),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                };
                                submit_selector = Some((*value).to_string());
                                j += 1;
                            }
                            other => {
                                if other.starts_with("--") {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("unknown flag '{}' for auth login", other),
                                        usage: AUTH_LOGIN_USAGE,
                                    });
                                }
                            }
                        }
                        j += 1;
                    }

                    let mut cmd = json!({ "id": id, "action": "auth_login", "name": name });
                    if let Some(provider) = credential_provider {
                        cmd["credentialProvider"] = json!(provider);
                    }
                    if let Some(item) = credential_item {
                        cmd["credentialItem"] = json!(item);
                    }
                    if let Some(url) = url {
                        cmd["url"] = json!(url);
                    }
                    if let Some(us) = username_selector {
                        cmd["usernameSelector"] = json!(us);
                    }
                    if let Some(ps) = password_selector {
                        cmd["passwordSelector"] = json!(ps);
                    }
                    if let Some(ss) = submit_selector {
                        cmd["submitSelector"] = json!(ss);
                    }
                    if no_navigate {
                        // Invocation-only behavior. This is intentionally not
                        // stored in AuthProfile or credential provider data.
                        cmd["noNavigate"] = json!(true);
                    }
                    Ok(cmd)
                }
                Some("list") => Ok(json!({ "id": id, "action": "auth_list" })),
                Some("delete") | Some("remove") => {
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth delete".to_string(),
                        usage: "auth delete <name>",
                    })?;
                    Ok(json!({ "id": id, "action": "auth_delete", "name": name }))
                }
                Some("show") => {
                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "auth show".to_string(),
                        usage: "auth show <name>",
                    })?;
                    Ok(json!({ "id": id, "action": "auth_show", "name": name }))
                }
                _ => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.unwrap_or("(none)").to_string(),
                    valid_options: &["save", "login", "list", "delete", "show"],
                }),
            }
        }

        // === Action Confirmation ===
        "confirm" => {
            let cid = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "confirm".to_string(),
                usage: "confirm <confirmation-id>",
            })?;
            Ok(json!({ "id": id, "action": "confirm", "confirmationId": cid }))
        }
        "deny" => {
            let cid = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "deny".to_string(),
                usage: "deny <confirmation-id>",
            })?;
            Ok(json!({ "id": id, "action": "deny", "confirmationId": cid }))
        }

        // === Connect (CDP) ===
        "connect" => {
            let endpoint = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "connect".to_string(),
                usage: "connect <port|url>",
            })?;
            // Check if it's a URL (ws://, wss://, http://, https://)
            if endpoint.starts_with("ws://")
                || endpoint.starts_with("wss://")
                || endpoint.starts_with("http://")
                || endpoint.starts_with("https://")
            {
                let mut cmd = json!({ "id": id, "action": "launch", "cdpUrl": endpoint });
                apply_attach_launch_options(&mut cmd, flags);
                if let Some(raw) = connect_headers(flags, endpoint) {
                    cmd["cdpHeaders"] =
                        parse_cdp_headers(raw).map_err(|message| ParseError::InvalidValue {
                            message,
                            usage: r#"connect <url> --cdp-headers '{"Authorization":"Bearer <token>"}'"#,
                        })?;
                }
                attach_capabilities(&mut cmd, flags, endpoint)?;
                Ok(cmd)
            } else {
                // It's a port number - validate and use cdpPort field
                let port: u16 = match endpoint.parse::<u32>() {
                    Ok(0) => {
                        return Err(ParseError::InvalidValue {
                            message: "Invalid port: port must be greater than 0".to_string(),
                            usage: "connect <port|url>",
                        });
                    }
                    Ok(p) if p > 65535 => {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "Invalid port: {} is out of range (valid range: 1-65535)",
                                p
                            ),
                            usage: "connect <port|url>",
                        });
                    }
                    Ok(p) => p as u16,
                    Err(_) => {
                        return Err(ParseError::InvalidValue {
                            message: format!(
                                "Invalid value: '{}' is not a valid port number or URL",
                                endpoint
                            ),
                            usage: "connect <port|url>",
                        });
                    }
                };
                let mut cmd = json!({ "id": id, "action": "launch", "cdpPort": port });
                apply_attach_launch_options(&mut cmd, flags);
                if let Some(raw) = connect_headers(flags, endpoint) {
                    cmd["cdpHeaders"] =
                        parse_cdp_headers(raw).map_err(|message| ParseError::InvalidValue {
                            message,
                            usage: r#"connect <port> --cdp-headers '{"Authorization":"Bearer <token>"}'"#,
                        })?;
                }
                attach_capabilities(&mut cmd, flags, endpoint)?;
                Ok(cmd)
            }
        }

        // === Runtime stream control ===
        "stream" => match rest.first().copied() {
            Some("enable") => {
                let mut cmd = json!({ "id": id, "action": "stream_enable" });
                let mut i = 1;
                while i < rest.len() {
                    match rest[i] {
                        "--port" => {
                            let value =
                                rest.get(i + 1)
                                    .ok_or_else(|| ParseError::MissingArguments {
                                        context: "stream enable --port".to_string(),
                                        usage: "stream enable [--port <port>]",
                                    })?;
                            let port =
                                value.parse::<u32>().map_err(|_| ParseError::InvalidValue {
                                    message: format!(
                                        "Invalid port: '{}' is not a valid integer",
                                        value
                                    ),
                                    usage: "stream enable [--port <port>]",
                                })?;
                            if port > u16::MAX as u32 {
                                return Err(ParseError::InvalidValue {
                                    message: format!(
                                        "Invalid port: {} is out of range (valid range: 0-65535)",
                                        port
                                    ),
                                    usage: "stream enable [--port <port>]",
                                });
                            }
                            cmd["port"] = json!(port);
                            i += 2;
                        }
                        flag => {
                            return Err(ParseError::InvalidValue {
                                message: format!("Unknown flag for stream enable: {}", flag),
                                usage: "stream enable [--port <port>]",
                            });
                        }
                    }
                }
                Ok(cmd)
            }
            Some("disable") => Ok(json!({ "id": id, "action": "stream_disable" })),
            Some("status") => Ok(json!({ "id": id, "action": "stream_status" })),
            Some(sub) => Err(ParseError::UnknownSubcommand {
                subcommand: sub.to_string(),
                valid_options: &["enable", "disable", "status"],
            }),
            None => Err(ParseError::MissingArguments {
                context: "stream".to_string(),
                usage: "stream <enable|disable|status>",
            }),
        },

        // === Get ===
        "get" => parse_get(&rest, &id),

        // === Is (state checks) ===
        "is" => parse_is(&rest, &id),

        // === Find (locators) ===
        "find" => parse_find(&rest, &id),

        // === Mouse ===
        "mouse" => parse_mouse(&rest, &id),

        // === Set (browser settings) ===
        "set" => parse_set(&rest, &id),

        // === Network ===
        "network" => parse_network(&rest, &id, batch_item),

        // === Storage ===
        "storage" => parse_storage(&rest, &id),

        // === Cookies ===
        "cookies" => {
            const COOKIES_SET_USAGE: &str = "cookies set <name> <value> [--url <url>] [--domain <domain>] [--path <path>] [--http-only] [--secure] [--same-site <Strict|Lax|None>] [--expires <timestamp>]\n  or:  cookies set --curl <file> [--domain <domain>] [--url <url>]";
            let op = rest.first().unwrap_or(&"get");
            match *op {
                "set" => {
                    // --curl <file> mode: import cookies from a JSON array,
                    // raw cURL dump, or bare Cookie header. Scoped to the
                    // host of --domain if provided; otherwise the cookies
                    // have no scope (daemon falls back to current origin).
                    if let Some(curl_idx) = rest.iter().position(|a| *a == "--curl") {
                        let path =
                            rest.get(curl_idx + 1)
                                .ok_or_else(|| {
                                    ParseError::MissingArguments {
                            context: "cookies set --curl".to_string(),
                            usage: "cookies set --curl <file> [--domain <domain>] [--url <url>]",
                        }
                                })?;
                        // A dry parse classifies the command without opening the
                        // file; the import is validated when the item runs.
                        if !parse_reads_input() {
                            return Ok(json!({
                                "id": id,
                                "action": "cookies_set",
                                "cookies": [],
                            }));
                        }
                        let raw = std::fs::read_to_string(path).map_err(|e| {
                            ParseError::InvalidValue {
                                message: format!("cookies --curl: cannot read '{}': {}", path, e),
                                usage: "cookies set --curl <file>",
                            }
                        })?;
                        let mut cookies =
                            parse_curl_cookies(&raw).map_err(|e| ParseError::InvalidValue {
                                message: format!("cookies --curl: {}", e),
                                usage: "cookies set --curl <file>",
                            })?;

                        let domain_idx = rest.iter().position(|a| *a == "--domain");
                        let domain = domain_idx.and_then(|i| rest.get(i + 1).copied());
                        let url_idx = rest.iter().position(|a| *a == "--url");
                        let url = url_idx.and_then(|i| rest.get(i + 1).copied());

                        for cookie in cookies.iter_mut() {
                            if let Some(d) = domain {
                                cookie["domain"] = json!(d);
                                cookie["path"] = cookie.get("path").cloned().unwrap_or(json!("/"));
                            }
                            if let Some(u) = url {
                                cookie["url"] = json!(u);
                            }
                        }

                        return Ok(json!({
                            "id": id,
                            "action": "cookies_set",
                            "cookies": cookies,
                        }));
                    }

                    let name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "cookies set".to_string(),
                        usage: COOKIES_SET_USAGE,
                    })?;
                    let value = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                        context: "cookies set".to_string(),
                        usage: COOKIES_SET_USAGE,
                    })?;

                    let mut cookie = json!({ "name": name, "value": value });

                    // Parse optional flags
                    let mut i = 3;
                    while i < rest.len() {
                        match rest[i] {
                            "--url" => {
                                if let Some(url) = rest.get(i + 1) {
                                    cookie["url"] = json!(url);
                                    i += 2;
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --url".to_string(),
                                        usage: "--url <url>",
                                    });
                                }
                            }
                            "--domain" => {
                                if let Some(domain) = rest.get(i + 1) {
                                    cookie["domain"] = json!(domain);
                                    i += 2;
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --domain".to_string(),
                                        usage: "--domain <domain>",
                                    });
                                }
                            }
                            "--path" => {
                                if let Some(path) = rest.get(i + 1) {
                                    cookie["path"] = json!(path);
                                    i += 2;
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --path".to_string(),
                                        usage: "--path <path>",
                                    });
                                }
                            }
                            "--http-only" | "--httpOnly" => {
                                cookie["httpOnly"] = json!(true);
                                i += 1;
                            }
                            "--secure" => {
                                cookie["secure"] = json!(true);
                                i += 1;
                            }
                            "--same-site" | "--sameSite" => {
                                if let Some(same_site) = rest.get(i + 1) {
                                    // Validate sameSite value
                                    if *same_site == "Strict"
                                        || *same_site == "Lax"
                                        || *same_site == "None"
                                    {
                                        cookie["sameSite"] = json!(same_site);
                                        i += 2;
                                    } else {
                                        return Err(ParseError::MissingArguments {
                                            context: "cookies set --same-site".to_string(),
                                            usage: "--same-site <Strict|Lax|None>",
                                        });
                                    }
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --same-site".to_string(),
                                        usage: "--same-site <Strict|Lax|None>",
                                    });
                                }
                            }
                            "--expires" => {
                                if let Some(expires_str) = rest.get(i + 1) {
                                    if let Ok(expires) = expires_str.parse::<i64>() {
                                        cookie["expires"] = json!(expires);
                                        i += 2;
                                    } else {
                                        return Err(ParseError::MissingArguments {
                                            context: "cookies set --expires".to_string(),
                                            usage: "--expires <timestamp>",
                                        });
                                    }
                                } else {
                                    return Err(ParseError::MissingArguments {
                                        context: "cookies set --expires".to_string(),
                                        usage: "--expires <timestamp>",
                                    });
                                }
                            }
                            other => {
                                let message = if other.starts_with("--") {
                                    format!("cookies set: unknown flag '{}'", other)
                                } else {
                                    "cookies set: unexpected argument".to_string()
                                };
                                return Err(ParseError::InvalidValue {
                                    message,
                                    usage: COOKIES_SET_USAGE,
                                });
                            }
                        }
                    }

                    Ok(json!({ "id": id, "action": "cookies_set", "cookies": [cookie] }))
                }
                "clear" => Ok(json!({ "id": id, "action": "cookies_clear" })),
                "get" => Ok(json!({ "id": id, "action": "cookies_get" })),
                _ => Err(ParseError::UnknownSubcommand {
                    subcommand: op.to_string(),
                    valid_options: &["get", "set", "clear"],
                }),
            }
        }

        // === Tabs ===
        "tab" => {
            match rest.first().copied() {
                Some("new") => {
                    // Accepted forms:
                    //   tab new [url]
                    //   tab new --label <name> [url]
                    //   tab new [url] --label <name>
                    //   tab new [--label <name>] -- <url>
                    let mut cmd = json!({ "id": id, "action": "tab_new" });
                    let mut i = 1;
                    while i < rest.len() {
                        match rest[i] {
                            "--label" => {
                                let name = rest.get(i + 1).ok_or(ParseError::MissingArguments {
                                    context: "tab new --label".to_string(),
                                    usage: "tab new --label <name> [url]",
                                })?;
                                cmd["label"] = json!(name);
                                i += 2;
                            }
                            "--" => {
                                if let Some(url) =
                                    rest.get(i + 1).filter(|_| cmd.get("url").is_none())
                                {
                                    cmd["url"] = json!(url);
                                }
                                i += 2;
                            }
                            other if !other.starts_with("--") && cmd.get("url").is_none() => {
                                cmd["url"] = json!(other);
                                i += 1;
                            }
                            other => {
                                return Err(ParseError::UnknownSubcommand {
                                    subcommand: other.to_string(),
                                    valid_options: &["--label", "<url>"],
                                });
                            }
                        }
                    }
                    Ok(cmd)
                }
                Some("list") => Ok(json!({ "id": id, "action": "tab_list" })),
                Some("close") => {
                    let mut cmd = json!({ "id": id, "action": "tab_close" });
                    if let Some(tab_ref) = rest.get(1) {
                        cmd["tabId"] = json!(tab_ref);
                    }
                    Ok(cmd)
                }
                Some("keep") if rest.len() > 1 => {
                    let keep = rest[1];
                    if !matches!(keep, "live" | "throttled" | "frozen") {
                        return Err(ParseError::UnknownSubcommand {
                            subcommand: keep.to_string(),
                            valid_options: &["live", "throttled", "frozen"],
                        });
                    }
                    let mut cmd = json!({ "id": id, "action": "tab_keep", "keep": keep });
                    if let Some(tab_ref) = rest.get(2) {
                        cmd["tabId"] = json!(tab_ref);
                    }
                    Ok(cmd)
                }
                Some("keep") => Err(ParseError::MissingArguments {
                    context: "tab keep".to_string(),
                    usage: "tab keep <live|throttled|frozen> [t<N>|label|target]",
                }),
                Some(tab_ref) => Ok(json!({
                    "id": id,
                    "action": "tab_switch",
                    "tabId": tab_ref,
                })),
                None => Ok(json!({ "id": id, "action": "tab_list" })),
            }
        }

        // === Window ===
        "window" => {
            const VALID: &[&str] = &["new"];
            match rest.first().copied() {
                Some("new") => Ok(json!({ "id": id, "action": "window_new" })),
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "window".to_string(),
                    usage: "window <new>",
                }),
            }
        }

        // === Frame ===
        "frame" => {
            const USAGE: &str = "frame <selector|main>";
            let target = scan_single(&rest, "frame", USAGE, batch_item)?.ok_or_else(|| {
                ParseError::MissingArguments {
                    context: "frame".to_string(),
                    usage: USAGE,
                }
            })?;
            if target == "main" {
                Ok(json!({ "id": id, "action": "mainframe" }))
            } else {
                Ok(json!({ "id": id, "action": "frame", "selector": target }))
            }
        }

        // === Dialog ===
        "dialog" => {
            const VALID: &[&str] = &["accept", "dismiss", "status"];
            match rest.first().copied() {
                Some("accept") => {
                    let mut cmd = json!({ "id": id, "action": "dialog", "response": "accept" });
                    if let Some(prompt_text) = rest.get(1) {
                        cmd["promptText"] = json!(prompt_text);
                    }
                    Ok(cmd)
                }
                Some("dismiss") => {
                    let mut cmd = json!({ "id": id, "action": "dialog", "response": "dismiss" });
                    if let Some(prompt_text) = rest.get(1) {
                        cmd["promptText"] = json!(prompt_text);
                    }
                    Ok(cmd)
                }
                Some("status") => Ok(json!({ "id": id, "action": "dialog", "response": "status" })),
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "dialog".to_string(),
                    usage: "dialog <accept|dismiss|status> [text]",
                }),
            }
        }

        // === Debug ===
        "trace" => {
            const VALID: &[&str] = &["start", "stop"];
            match rest.first().copied() {
                Some("start") => {
                    let mut scanner = ArgScanner::new(
                        &rest[1..],
                        &[],
                        "trace start",
                        "trace start",
                        batch_item,
                        DashPolicy::Reject,
                    );
                    while scanner.next()?.is_some() {}
                    Ok(json!({ "id": id, "action": "trace_start" }))
                }
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "trace_stop" });
                    if let Some(path) =
                        scan_single(&rest[1..], "trace stop", "trace stop <path>", batch_item)?
                    {
                        cmd["path"] = json!(path);
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "trace".to_string(),
                    usage: "trace <start|stop> [path]",
                }),
            }
        }

        // === Profiler (CDP Tracing / Chromium profiling) ===
        "profiler" => {
            const VALID: &[&str] = &["start", "stop"];
            match rest.first().copied() {
                Some("start") => {
                    const FLAGS: &[FlagSpec] = &[FlagSpec {
                        name: "--categories",
                        aliases: &[],
                        takes_value: true,
                    }];
                    let mut cmd = json!({ "id": id, "action": "profiler_start" });
                    let mut scanner = ArgScanner::new(
                        &rest[1..],
                        FLAGS,
                        "profiler start",
                        "profiler start [--categories <list>]",
                        batch_item,
                        DashPolicy::Reject,
                    );
                    while let Some(arg) = scanner.next()? {
                        match arg {
                            ScannedArg::ValueFlag {
                                name: "--categories",
                                value,
                            } => {
                                let categories: Vec<&str> = value.split(',').collect();
                                cmd["categories"] = json!(categories);
                            }
                            ScannedArg::Data(_) => {}
                            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                                unreachable!("profiler start flag {name} has no handler")
                            }
                        }
                    }
                    Ok(cmd)
                }
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "profiler_stop" });
                    if let Some(path) = scan_single(
                        &rest[1..],
                        "profiler stop",
                        "profiler stop <path>",
                        batch_item,
                    )? {
                        cmd["path"] = json!(path);
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "profiler".to_string(),
                    usage: "profiler <start|stop> [options]",
                }),
            }
        }

        // === Recording (browser video recording) ===
        "record" => {
            const VALID: &[&str] = &["start", "stop", "restart"];
            match rest.first().copied() {
                Some("start") => parse_record_take(
                    &id,
                    "recording_start",
                    &rest[1..],
                    "record start",
                    "record start <output.webm|output.mp4> [url] [--fps <n>] [--cursor] [--contact-sheet] [--contact-sheet-threshold <0-1>]",
                    batch_item,
                ),
                Some("stop") => Ok(json!({ "id": id, "action": "recording_stop" })),
                Some("restart") => parse_record_take(
                    &id,
                    "recording_restart",
                    &rest[1..],
                    "record restart",
                    "record restart <output.webm|output.mp4> [url] [--fps <n>] [--cursor] [--contact-sheet] [--contact-sheet-threshold <0-1>]",
                    batch_item,
                ),
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "record".to_string(),
                    usage: "record <start|stop|restart> [path] [url] [--fps <n>]",
                }),
            }
        }
        "console" => parse_clear_command(&rest, &id, "console", "console [--clear]", batch_item),
        "errors" => parse_clear_command(&rest, &id, "errors", "errors [--clear]", batch_item),
        "highlight" => {
            parse_selector_command(&rest, &id, "highlight", "highlight <selector>", batch_item)
        }

        // === Clipboard ===
        "clipboard" => match rest.first().copied() {
            Some("read") | None => {
                Ok(json!({ "id": id, "action": "clipboard", "operation": "read" }))
            }
            Some("write") => {
                rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                    context: "clipboard write".to_string(),
                    usage: "clipboard write <text>",
                })?;
                let text = rest[1..].join(" ");
                Ok(json!({ "id": id, "action": "clipboard", "operation": "write", "text": text }))
            }
            Some("copy") => Ok(json!({ "id": id, "action": "clipboard", "operation": "copy" })),
            Some("paste") => Ok(json!({ "id": id, "action": "clipboard", "operation": "paste" })),
            Some(sub) => Err(ParseError::UnknownSubcommand {
                subcommand: sub.to_string(),
                valid_options: &["read", "write", "copy", "paste"],
            }),
        },

        // === State ===
        "state" => {
            const VALID: &[&str] = &["save", "load", "list", "clear", "show", "clean", "rename"];
            match rest.first().copied() {
                Some("save") => {
                    const USAGE: &str = "state save <path>";
                    let path = scan_single(&rest[1..], "state save", USAGE, batch_item)?
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "state save".to_string(),
                            usage: USAGE,
                        })?;
                    Ok(json!({ "id": id, "action": "state_save", "path": path }))
                }
                Some("load") => {
                    const USAGE: &str = "state load <path>";
                    let path = scan_single(&rest[1..], "state load", USAGE, batch_item)?
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "state load".to_string(),
                            usage: USAGE,
                        })?;
                    Ok(json!({ "id": id, "action": "state_load", "path": path }))
                }
                Some("list") => {
                    let mut scanner = ArgScanner::new(
                        &rest[1..],
                        &[],
                        "state list",
                        "state list",
                        batch_item,
                        DashPolicy::Reject,
                    );
                    while scanner.next()?.is_some() {}
                    Ok(json!({ "id": id, "action": "state_list" }))
                }
                Some("clear") => {
                    const USAGE: &str = "state clear [session] [--all]";
                    const FLAGS: &[FlagSpec] = &[FlagSpec {
                        name: "--all",
                        aliases: &["-a"],
                        takes_value: false,
                    }];
                    let mut session_name: Option<&str> = None;
                    let mut all = false;
                    let mut scanner = ArgScanner::new(
                        &rest[1..],
                        FLAGS,
                        "state clear",
                        USAGE,
                        batch_item,
                        DashPolicy::Reject,
                    );
                    while let Some(arg) = scanner.next()? {
                        match arg {
                            ScannedArg::BoolFlag("--all") => all = true,
                            ScannedArg::Data(value) => session_name = Some(value),
                            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                                unreachable!("state clear flag {name} has no handler")
                            }
                        }
                    }

                    if let Some(name) = session_name {
                        if !is_valid_session_name(name) {
                            return Err(ParseError::InvalidSessionName {
                                name: name.to_string(),
                            });
                        }
                    }

                    let mut cmd = json!({ "id": id, "action": "state_clear" });
                    if all {
                        cmd["all"] = json!(true);
                    }
                    if let Some(name) = session_name {
                        cmd["sessionName"] = json!(name);
                    }
                    Ok(cmd)
                }
                Some("show") => {
                    const USAGE: &str = "state show <filename>";
                    let filename = scan_single(&rest[1..], "state show", USAGE, batch_item)?
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "state show".to_string(),
                            usage: USAGE,
                        })?;
                    Ok(json!({ "id": id, "action": "state_show", "path": filename }))
                }
                Some("clean") => {
                    const USAGE: &str = "state clean --older-than <days>";
                    const FLAGS: &[FlagSpec] = &[FlagSpec {
                        name: "--older-than",
                        aliases: &[],
                        takes_value: true,
                    }];
                    let mut days: Option<i64> = None;
                    let mut scanner = ArgScanner::new(
                        &rest[1..],
                        FLAGS,
                        "state clean",
                        USAGE,
                        batch_item,
                        DashPolicy::Reject,
                    );
                    while let Some(arg) = scanner.next()? {
                        match arg {
                            ScannedArg::ValueFlag {
                                name: "--older-than",
                                value,
                            } => {
                                days = value.parse().ok();
                            }
                            ScannedArg::Data(_) => {}
                            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                                unreachable!("state clean flag {name} has no handler")
                            }
                        }
                    }

                    let days = days.ok_or_else(|| ParseError::MissingArguments {
                        context: "state clean".to_string(),
                        usage: USAGE,
                    })?;

                    Ok(json!({ "id": id, "action": "state_clean", "days": days }))
                }
                Some("rename") => {
                    let old_name = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                        context: "state rename".to_string(),
                        usage: "state rename <old-name> <new-name>",
                    })?;
                    let new_name = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                        context: "state rename".to_string(),
                        usage: "state rename <old-name> <new-name>",
                    })?;
                    let old_name = old_name.trim_end_matches(".json");
                    let new_name = new_name.trim_end_matches(".json");

                    if !is_valid_session_name(old_name) {
                        return Err(ParseError::InvalidSessionName {
                            name: old_name.to_string(),
                        });
                    }
                    if !is_valid_session_name(new_name) {
                        return Err(ParseError::InvalidSessionName {
                            name: new_name.to_string(),
                        });
                    }

                    Ok(
                        json!({ "id": id, "action": "state_rename", "oldName": old_name, "newName": new_name }),
                    )
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "state".to_string(),
                    usage: "state <save|load|list|clear|show|clean|rename> ...",
                }),
            }
        }

        // === iOS-specific commands ===
        "tap" => parse_selector_command(&rest, &id, "tap", "tap <selector>", batch_item),
        "swipe" => {
            let direction = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "swipe".to_string(),
                usage: "swipe <up|down|left|right> [distance]",
            })?;
            let valid_directions = ["up", "down", "left", "right"];
            if !valid_directions.contains(direction) {
                return Err(ParseError::InvalidValue {
                    message: format!("Invalid swipe direction: {}", direction),
                    usage: "swipe <up|down|left|right> [distance]",
                });
            }
            let mut cmd = json!({ "id": id, "action": "swipe", "direction": direction });
            if let Some(distance) = rest.get(1) {
                if let Ok(d) = distance.parse::<u32>() {
                    cmd.as_object_mut()
                        .unwrap()
                        .insert("distance".to_string(), json!(d));
                }
            }
            Ok(cmd)
        }
        "device" => {
            match rest.first().copied() {
                Some("list") | None => {
                    // List available iOS simulators
                    Ok(json!({ "id": id, "action": "device_list" }))
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: &["list"],
                }),
            }
        }

        "diff" => parse_diff(&rest, &id),

        // === Batch ===
        "batch" => {
            let bail = rest.contains(&"--bail");
            let omit_command = rest.contains(&"--omit-command");
            let commands: Vec<&str> = rest
                .iter()
                .filter(|a| **a != "--bail" && **a != "--omit-command")
                .copied()
                .collect();
            let mut cmd =
                json!({ "id": id, "action": "batch", "bail": bail, "omitCommand": omit_command });
            if !commands.is_empty() {
                cmd["commands"] = json!(commands);
            }
            Ok(cmd)
        }

        // === React (requires `open --enable react-devtools`) ===
        "react" => parse_react(&rest, &id, batch_item),

        // === Core Web Vitals + hydration ===
        "vitals" | "web-vitals" => {
            const USAGE: &str = "vitals [url] [--json]";
            const FLAGS: &[FlagSpec] = &[FlagSpec {
                name: "--json",
                aliases: &[],
                takes_value: false,
            }];
            let mut cmd = json!({ "id": id, "action": "vitals" });
            let mut scanner = ArgScanner::new(
                &rest,
                FLAGS,
                "vitals",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            )
            .reject_globals_before_local();
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--json") => {
                        cmd["json"] = json!(true);
                    }
                    ScannedArg::Data(value) => {
                        if cmd.get("url").is_none() {
                            cmd["url"] = json!(value);
                        }
                    }
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("vitals flag {name} has no handler")
                    }
                }
            }
            Ok(cmd)
        }

        // === Accessibility audit (axe-core) ===
        "a11y" => {
            const A11Y_USAGE: &str = "a11y [url] [--tags <tag1,tag2>] [--selector <css>] [--json]";
            let mut cmd = json!({ "id": id, "action": "a11y" });
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--tags" => {
                        i += 1;
                        let value = rest
                            .get(i)
                            .copied()
                            .filter(|value| {
                                !matches!(*value, "--tags" | "--selector" | "-s" | "--json")
                            })
                            .ok_or(ParseError::MissingArguments {
                                context: "a11y --tags".to_string(),
                                usage: A11Y_USAGE,
                            })?;
                        cmd["tags"] = json!(value);
                    }
                    "--selector" | "-s" => {
                        i += 1;
                        let value = rest
                            .get(i)
                            .copied()
                            .filter(|value| {
                                !matches!(*value, "--tags" | "--selector" | "-s" | "--json")
                            })
                            .ok_or(ParseError::MissingArguments {
                                context: "a11y --selector".to_string(),
                                usage: A11Y_USAGE,
                            })?;
                        cmd["selector"] = json!(value);
                    }
                    "--json" => {
                        cmd["json"] = json!(true);
                    }
                    other if !other.starts_with('-') => {
                        if cmd.get("url").is_some() {
                            return Err(ParseError::InvalidValue {
                                message: format!("Unexpected argument: {}", other),
                                usage: A11Y_USAGE,
                            });
                        }
                        cmd["url"] = json!(normalize_navigation_url(other));
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: A11Y_USAGE,
                        });
                    }
                }
                i += 1;
            }
            Ok(cmd)
        }

        // === SPA client-side navigation ===
        "pushstate" => {
            const USAGE: &str = "pushstate <url>";
            let url = scan_single(&rest, "pushstate", USAGE, batch_item)?.ok_or_else(|| {
                ParseError::MissingArguments {
                    context: "pushstate".to_string(),
                    usage: USAGE,
                }
            })?;
            Ok(json!({ "id": id, "action": "pushstate", "url": url }))
        }

        // === Remove init script ===
        "removeinitscript" => {
            let identifier = rest.first().ok_or_else(|| ParseError::MissingArguments {
                context: "removeinitscript".to_string(),
                usage: "removeinitscript <identifier>",
            })?;
            Ok(json!({ "id": id, "action": "removeinitscript", "identifier": identifier }))
        }

        _ => Err(ParseError::UnknownCommand {
            command: cmd.to_string(),
        }),
    }
}

/// Parse `flow <steps|save|run|list>`: save a task captured with `--capture flow`, run it by sending its requests directly, from the page, or by replaying the recorded commands.
fn parse_flow(rest: &[&str], id: &str, batch_item: bool) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["steps", "save", "run", "list"];
    const USAGE: &str = "flow <steps [--json]|save <name> [--from <seq>] [--to <seq>] [--param k=v]... [--output <id>] [--description <text>]|run <name> [--param k=v]... [--origin <host>] [--allow-write <all|id,...>]|list [--origin <host>]>";

    fn params(args: &[&str], usage: &'static str) -> Result<Value, ParseError> {
        let mut out = serde_json::Map::new();
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--param" {
                let pair = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "flow --param".to_string(),
                        usage,
                    })?;
                let (k, v) = pair
                    .split_once('=')
                    .ok_or_else(|| ParseError::InvalidValue {
                        message: format!("Invalid --param '{}': expected name=value", pair),
                        usage,
                    })?;
                out.insert(k.to_string(), json!(v));
                i += 2;
            } else {
                i += 1;
            }
        }
        Ok(Value::Object(out))
    }

    fn flag_value<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| *a == flag)
            .and_then(|i| args.get(i + 1).copied())
    }

    /// `--timeout <ms>`, which `flow save` and `flow run` both take.
    fn timeout_flag(
        args: &[&str],
        cmd: &mut Value,
        context: &str,
        usage: &'static str,
    ) -> Result<(), ParseError> {
        if !args.contains(&"--timeout") {
            return Ok(());
        }
        let raw = flag_value(args, "--timeout").ok_or_else(|| ParseError::MissingArguments {
            context: context.to_string(),
            usage,
        })?;
        let n: u64 = raw.parse().map_err(|_| ParseError::InvalidValue {
            message: format!("Invalid --timeout '{}': expected a number in ms", raw),
            usage,
        })?;
        cmd["timeout"] = json!(n);
        Ok(())
    }

    match rest.first().copied() {
        Some("steps") => {
            const FLAGS: &[FlagSpec] = &[FlagSpec {
                name: "--json",
                aliases: &[],
                takes_value: false,
            }];
            let mut scanner = ArgScanner::new(
                &rest[1..],
                FLAGS,
                "flow steps",
                "flow steps [--json]",
                batch_item,
                DashPolicy::Reject,
            );
            while scanner.next()?.is_some() {}
            Ok(json!({ "id": id, "action": "flow_steps" }))
        }
        Some("save") => {
            const SAVE_USAGE: &str = "flow save <name> [--from <seq>] [--to <seq>] [--param name=value]... [--output <request-id>] [--description <text>] [--timeout <ms>]";
            let name = rest
                .get(1)
                .filter(|n| !n.starts_with("--"))
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "flow save".to_string(),
                    usage: SAVE_USAGE,
                })?;
            let mut cmd = json!({
                "id": id,
                "action": "flow_save",
                "name": name,
                "params": params(&rest[2..], SAVE_USAGE)?,
            });
            if let Some(output) = flag_value(rest, "--output") {
                cmd["output"] = json!(output);
            }
            if let Some(from) = flag_value(rest, "--from") {
                let n: u64 = from.parse().map_err(|_| ParseError::InvalidValue {
                    message: format!("Invalid --from '{}': expected a step number", from),
                    usage: SAVE_USAGE,
                })?;
                cmd["from"] = json!(n);
            }
            if let Some(to) = flag_value(rest, "--to") {
                let n: u64 = to.parse().map_err(|_| ParseError::InvalidValue {
                    message: format!("Invalid --to '{}': expected a step number", to),
                    usage: SAVE_USAGE,
                })?;
                cmd["to"] = json!(n);
            }
            if let Some(description) = flag_value(rest, "--description") {
                cmd["description"] = json!(description);
            }
            timeout_flag(rest, &mut cmd, "flow save --timeout", SAVE_USAGE)?;
            Ok(cmd)
        }
        Some("run") => {
            let name = rest
                .get(1)
                .filter(|n| !n.starts_with("--"))
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "flow run".to_string(),
                    usage:
                        "flow run <name> [--param name=value]... [--origin <host>] [--allow-write <all|id,...>] [--timeout <ms>]",
                })?;
            let mut cmd = json!({
                "id": id,
                "action": "flow_run",
                "name": name,
                "params": params(&rest[2..], "flow run <name> [--param name=value]...")?,
            });
            if let Some(pos) = rest.iter().position(|a| *a == "--allow-write") {
                let usage = "flow run <name> --allow-write <all|id,id,...>";
                let value = rest
                    .get(pos + 1)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| ParseError::InvalidValue {
                        message: "--allow-write takes `all` or comma-separated write ids; `flow save` lists them".to_string(),
                        usage,
                    })?;
                cmd["allowWrite"] = json!(value);
            }
            if let Some(origin) = flag_value(rest, "--origin") {
                cmd["origin"] = json!(origin);
            }
            let mut filters = serde_json::Map::new();
            for (i, a) in rest.iter().enumerate() {
                if *a == "--where" {
                    let pair = rest
                        .get(i + 1)
                        .ok_or_else(|| ParseError::MissingArguments {
                            context: "flow run --where".to_string(),
                            usage: "flow run <name> --where field=value",
                        })?;
                    let (k, v) = pair
                        .split_once('=')
                        .ok_or_else(|| ParseError::InvalidValue {
                            message: format!("Invalid --where '{}': expected field=value", pair),
                            usage: "flow run <name> --where field=value",
                        })?;
                    filters.insert(k.to_string(), json!(v));
                }
            }
            if !filters.is_empty() {
                cmd["where"] = Value::Object(filters);
            }
            if let Some(fields) = flag_value(rest, "--fields") {
                cmd["fields"] = json!(fields);
            }
            if let Some(limit) = flag_value(rest, "--limit") {
                let n: u64 = limit.parse().map_err(|_| ParseError::InvalidValue {
                    message: format!("Invalid --limit '{}'", limit),
                    usage: "flow run <name> --limit <n>",
                })?;
                cmd["limit"] = json!(n);
            }
            timeout_flag(
                rest,
                &mut cmd,
                "flow run --timeout",
                "flow run <name> --timeout <ms>",
            )?;
            Ok(cmd)
        }
        Some("list") => {
            const USAGE: &str = "flow list [--origin <host>]";
            const FLAGS: &[FlagSpec] = &[FlagSpec {
                name: "--origin",
                aliases: &[],
                takes_value: true,
            }];
            let mut origin = None;
            let mut scanner = ArgScanner::new(
                &rest[1..],
                FLAGS,
                "flow list",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::ValueFlag {
                        name: "--origin",
                        value,
                    } => {
                        if origin.is_none() {
                            origin = Some(value);
                        }
                    }
                    ScannedArg::Data(_) => {}
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("flow list flag {name} has no handler")
                    }
                }
            }
            let mut cmd = json!({ "id": id, "action": "flow_list" });
            if let Some(origin) = origin {
                cmd["origin"] = json!(origin);
            }
            Ok(cmd)
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "flow".to_string(),
            usage: USAGE,
        }),
    }
}

const INVOKE_USAGE: &str =
    "webmcp invoke <tool> [<json|@file> | --params <json|@file>] [--frame <frame-id>] [--detach] [--timeout <ms>]";

/// Reads the value that follows an invoke flag. A dash-prefixed token is the next
/// option with its value missing, never the value itself.
fn invoke_flag_value<'a>(
    rest: &'a [&'a str],
    index: usize,
    flag: &str,
    usage: &'static str,
) -> Result<&'a str, ParseError> {
    match rest.get(index + 1) {
        Some(value) if !value.starts_with('-') => Ok(value),
        _ => Err(ParseError::MissingArguments {
            context: format!("webmcp invoke {}", flag),
            usage,
        }),
    }
}

/// Reads a tool's input from inline JSON or `@file`, given as `--params` or as the
/// argument after the tool name. Giving it twice is an error, not a silent override.
fn set_invoke_params(
    command: &mut Value,
    has_params: &mut bool,
    raw: &str,
) -> Result<(), ParseError> {
    if *has_params {
        return Err(ParseError::InvalidValue {
            message: "WebMCP params given twice; pass them once, as JSON after the tool name or with --params".to_string(),
            usage: INVOKE_USAGE,
        });
    }
    if raw.starts_with('@') && !parse_reads_input() {
        // A dry parse classifies the tool call without opening the params file.
        *has_params = true;
        return Ok(());
    }
    let payload = if let Some(path) = raw.strip_prefix('@') {
        let metadata = std::fs::metadata(path).map_err(|error| ParseError::InvalidValue {
            message: format!("Unable to read WebMCP params file '{}': {}", path, error),
            usage: "webmcp invoke <tool> --params @input.json",
        })?;
        if metadata.len() as usize > crate::native::webmcp::MAX_INPUT_BYTES {
            return Err(ParseError::InvalidValue {
                message: format!(
                    "WebMCP params file is {} bytes; maximum is {} bytes",
                    metadata.len(),
                    crate::native::webmcp::MAX_INPUT_BYTES
                ),
                usage: "webmcp invoke <tool> --params @input.json",
            });
        }
        std::fs::read_to_string(path).map_err(|error| ParseError::InvalidValue {
            message: format!("Unable to read WebMCP params file '{}': {}", path, error),
            usage: "webmcp invoke <tool> --params @input.json",
        })?
    } else {
        raw.to_string()
    };
    let params: Value =
        serde_json::from_str(&payload).map_err(|error| ParseError::InvalidValue {
            message: format!("Invalid JSON for WebMCP params: {}", error),
            usage: "webmcp invoke <tool> --params '{\"key\":\"value\"}'",
        })?;
    crate::native::webmcp::validate_input(&params).map_err(|message| ParseError::InvalidValue {
        message,
        usage: "webmcp invoke <tool> --params <json|@file>",
    })?;
    command["params"] = params;
    *has_params = true;
    Ok(())
}

const POPPY_JOIN_USAGE: &str = "poppy join <url> --authorizer <command>";

fn parse_poppy(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let subcommand = rest.first().ok_or_else(|| ParseError::MissingArguments {
        context: "poppy".to_string(),
        usage: POPPY_JOIN_USAGE,
    })?;
    if *subcommand != "join" {
        return Err(ParseError::UnknownSubcommand {
            subcommand: subcommand.to_string(),
            valid_options: &["join"],
        });
    }
    let mut url = None;
    let mut authorizer = None;
    let mut args = rest[1..].iter().copied();
    while let Some(arg) = args.next() {
        match arg {
            "--authorizer" => authorizer = args.next(),
            other if other.starts_with("--") => {
                return Err(ParseError::InvalidValue {
                    message: format!("Unknown poppy join option: {}", other),
                    usage: POPPY_JOIN_USAGE,
                });
            }
            other if url.is_none() => url = Some(other),
            other => {
                return Err(ParseError::InvalidValue {
                    message: format!("Unexpected argument for poppy join: {}", other),
                    usage: POPPY_JOIN_USAGE,
                });
            }
        }
    }
    match (url, authorizer) {
        (Some(url), Some(authorizer)) => {
            Ok(json!({ "id": id, "action": "poppy_join", "url": url, "authorizer": authorizer }))
        }
        _ => Err(ParseError::MissingArguments {
            context: "poppy join".to_string(),
            usage: POPPY_JOIN_USAGE,
        }),
    }
}

fn parse_webmcp(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    let subcommand = rest.first().ok_or_else(|| ParseError::MissingArguments {
        context: "webmcp".to_string(),
        usage: "webmcp <list|invoke|result|cancel>",
    })?;
    match *subcommand {
        "list" => {
            let mut command = json!({"id": id, "action": "webmcp_list"});
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "--frame" if rest.get(i + 1).is_some_and(|v| !v.starts_with("--")) => {
                        command["frameId"] = json!(rest[i + 1]);
                        i += 2;
                    }
                    name if !name.starts_with("--") && command.get("tool").is_none() => {
                        command["tool"] = json!(name);
                        i += 1;
                    }
                    argument => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument for webmcp list: {}", argument),
                            usage: "webmcp list [tool] [--frame <frame-id>]",
                        })
                    }
                }
            }
            Ok(command)
        }
        "invoke" => {
            let tool = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "webmcp invoke".to_string(),
                usage: INVOKE_USAGE,
            })?;
            let mut command = json!({
                "id": id,
                "action": "webmcp_invoke",
                "tool": tool,
                "params": {},
            });
            let mut has_params = false;
            let mut index = 2;
            while index < rest.len() {
                match rest[index] {
                    "--params" => {
                        let raw = invoke_flag_value(rest, index, "--params", INVOKE_USAGE)?;
                        set_invoke_params(&mut command, &mut has_params, raw)?;
                        index += 1;
                    }
                    "--frame" => {
                        let frame = invoke_flag_value(
                            rest,
                            index,
                            "--frame",
                            "webmcp invoke <tool> --frame <frame-id>",
                        )?;
                        command["frameId"] = json!(frame);
                        index += 1;
                    }
                    "--detach" => command["detach"] = json!(true),
                    "--timeout" => {
                        let raw = invoke_flag_value(
                            rest,
                            index,
                            "--timeout",
                            "webmcp invoke <tool> --timeout <ms>",
                        )?;
                        let timeout = raw.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                            message: format!("--timeout expects a number in ms, got '{}'", raw),
                            usage: "webmcp invoke <tool> --timeout <ms>",
                        })?;
                        command["timeout"] = json!(timeout);
                        index += 1;
                    }
                    raw if !raw.starts_with('-') => {
                        set_invoke_params(&mut command, &mut has_params, raw)?;
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown webmcp invoke option: {}", other),
                            usage: INVOKE_USAGE,
                        })
                    }
                }
                index += 1;
            }
            Ok(command)
        }
        "result" => {
            let invocation_id = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "webmcp result".to_string(),
                usage: "webmcp result <invocation-id> [--timeout <ms>]",
            })?;
            let mut command = json!({
                "id": id,
                "action": "webmcp_result",
                "invocationId": invocation_id,
            });
            let mut index = 2;
            while index < rest.len() {
                match rest[index] {
                    "--timeout" => {
                        let raw =
                            rest.get(index + 1)
                                .ok_or_else(|| ParseError::MissingArguments {
                                    context: "webmcp result --timeout".to_string(),
                                    usage: "webmcp result <invocation-id> --timeout <ms>",
                                })?;
                        command["timeout"] =
                            json!(raw.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                                message: format!("--timeout expects a number in ms, got '{}'", raw),
                                usage: "webmcp result <invocation-id> --timeout <ms>",
                            })?);
                        index += 1;
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown webmcp result option: {}", other),
                            usage: "webmcp result <invocation-id> [--timeout <ms>]",
                        });
                    }
                }
                index += 1;
            }
            Ok(command)
        }
        "cancel" => {
            let invocation_id = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "webmcp cancel".to_string(),
                usage: "webmcp cancel <invocation-id>",
            })?;
            if let Some(argument) = rest.get(2) {
                return Err(ParseError::InvalidValue {
                    message: format!("Unexpected argument for webmcp cancel: {}", argument),
                    usage: "webmcp cancel <invocation-id>",
                });
            }
            Ok(json!({
                "id": id,
                "action": "webmcp_cancel",
                "invocationId": invocation_id,
            }))
        }
        _ => Err(ParseError::UnknownSubcommand {
            subcommand: subcommand.to_string(),
            valid_options: &["list", "invoke", "result", "cancel"],
        }),
    }
}

fn parse_read(rest: &[&str], id: &str, flags: &Flags) -> Result<Value, ParseError> {
    const READ_USAGE: &str =
        "read [url] [--raw] [--require-md] [--llms <index|full>] [--outline] [--filter <text>] [--timeout <ms>]";
    let mut cmd = json!({
        "id": id,
        "action": "read",
        "timeout": crate::read::default_timeout_ms(),
    });
    let mut url: Option<&str> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--raw" => {
                cmd["raw"] = json!(true);
            }
            "--require-md" => {
                cmd["requireMd"] = json!(true);
            }
            "--llms" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --llms".to_string(),
                        usage: READ_USAGE,
                    })?;
                crate::read::parse_llms_mode(value).map_err(|message| {
                    ParseError::InvalidValue {
                        message,
                        usage: READ_USAGE,
                    }
                })?;
                cmd["llms"] = json!(value);
                i += 1;
            }
            "--outline" => {
                cmd["outline"] = json!(true);
            }
            "--filter" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --filter".to_string(),
                        usage: READ_USAGE,
                    })?;
                cmd["filter"] = json!(value);
                i += 1;
            }
            "--timeout" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| ParseError::MissingArguments {
                        context: "read --timeout".to_string(),
                        usage: READ_USAGE,
                    })?;
                let timeout = crate::read::parse_timeout_ms(value).map_err(|message| {
                    ParseError::InvalidValue {
                        message,
                        usage: READ_USAGE,
                    }
                })?;
                cmd["timeout"] = json!(timeout);
                i += 1;
            }
            "--json" => {
                cmd["json"] = json!(true);
            }
            arg if arg.starts_with("--") => {
                return Err(ParseError::UnknownSubcommand {
                    subcommand: arg.to_string(),
                    valid_options: &[
                        "--raw",
                        "--require-md",
                        "--llms",
                        "--outline",
                        "--filter",
                        "--timeout",
                        "--json",
                    ],
                });
            }
            arg => {
                if url.is_some() {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unexpected read argument: {}", arg),
                        usage: READ_USAGE,
                    });
                }
                url = Some(arg);
            }
        }
        i += 1;
    }
    if cmd.get("llms").is_some()
        && cmd
            .get("outline")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return Err(ParseError::InvalidValue {
            message: "read --llms and --outline cannot be used together".to_string(),
            usage: READ_USAGE,
        });
    }
    if let Some(url) = url {
        cmd["url"] = json!(url);
    }
    if let Some(ref headers_json) = flags.headers {
        let headers = crate::validation::parse_headers_json(headers_json).map_err(|message| {
            ParseError::InvalidValue {
                message,
                usage: READ_USAGE,
            }
        })?;
        cmd["headers"] = headers;
    }
    if let Some(ref allowed_domains) = flags.allowed_domains {
        cmd["allowedDomains"] = json!(allowed_domains);
    }
    Ok(cmd)
}

/// Parse the arguments shared by `record start` and `record restart`:
/// `<path> [url] [--fps <n>] [--cursor] [--contact-sheet]` plus an optional
/// contact-sheet pixel-difference threshold.
///
/// `rest` excludes the subcommand. `path` needs an extension so ffmpeg can
/// pick a container (`.webm` and `.mp4` are the tuned ones). Recording
/// defaults to
/// `recording::DEFAULT_FPS`; `--fps` accepts anything up to
/// `recording::MAX_FPS`, with 60 reserved for motion-heavy takes.
fn parse_record_take(
    id: &str,
    action: &str,
    rest: &[&str],
    context: &'static str,
    usage: &'static str,
    batch_item: bool,
) -> Result<Value, ParseError> {
    let max_fps = crate::native::recording::MAX_FPS;
    let mut path: Option<&str> = None;
    let mut url: Option<&str> = None;
    let mut fps: Option<u32> = None;
    let mut cursor = false;
    let mut contact_sheet = false;
    let mut contact_sheet_threshold: Option<f64> = None;

    const FLAGS: &[FlagSpec] = &[
        FlagSpec {
            name: "--fps",
            aliases: &[],
            takes_value: true,
        },
        FlagSpec {
            name: "--cursor",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--contact-sheet",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--contact-sheet-threshold",
            aliases: &[],
            takes_value: true,
        },
    ];
    let mut scanner = ArgScanner::new(rest, FLAGS, context, usage, batch_item, DashPolicy::Reject);
    while let Some(arg) = scanner.next()? {
        match arg {
            ScannedArg::ValueFlag {
                name: "--fps",
                value,
            } => {
                let parsed = value.parse::<u32>().map_err(|_| ParseError::InvalidValue {
                    message: format!("Invalid fps: '{}' is not a valid integer", value),
                    usage,
                })?;
                if parsed == 0 || parsed > max_fps {
                    return Err(ParseError::InvalidValue {
                        message: format!(
                            "Invalid fps: {} is out of range (valid range: 1-{})",
                            parsed, max_fps
                        ),
                        usage,
                    });
                }
                fps = Some(parsed);
            }
            ScannedArg::BoolFlag("--cursor") => cursor = true,
            ScannedArg::BoolFlag("--contact-sheet") => contact_sheet = true,
            ScannedArg::ValueFlag {
                name: "--contact-sheet-threshold",
                value,
            } => {
                let parsed = value.parse::<f64>().map_err(|_| ParseError::InvalidValue {
                    message: format!(
                        "Invalid contact sheet threshold: '{}' is not a number",
                        value
                    ),
                    usage,
                })?;
                if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
                    return Err(ParseError::InvalidValue {
                        message: format!(
                            "Invalid contact sheet threshold: {} is out of range (valid range: 0-1)",
                            parsed
                        ),
                        usage,
                    });
                }
                contact_sheet = true;
                contact_sheet_threshold = Some(parsed);
            }
            ScannedArg::Data(positional) => {
                if path.is_none() {
                    path = Some(positional);
                } else if url.is_none() {
                    url = Some(positional);
                } else {
                    return Err(ParseError::InvalidValue {
                        message: format!("Unexpected argument for {}: {}", context, positional),
                        usage,
                    });
                }
            }
            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                unreachable!("{context} flag {name} has no handler")
            }
        }
    }

    let path = path.ok_or_else(|| ParseError::MissingArguments {
        context: context.to_string(),
        usage,
    })?;

    // ffmpeg picks the container from the extension and only fails at
    // `record stop`, so reject extensionless paths before the daemon is asked.
    crate::native::recording::validate_output_path(path)
        .map_err(|message| ParseError::InvalidValue { message, usage })?;

    let mut cmd = json!({ "id": id, "action": action, "path": path });
    if let Some(u) = url {
        let url_str = normalize_navigation_url(u);
        cmd["url"] = json!(url_str);
    }
    if let Some(rate) = fps {
        cmd["fps"] = json!(rate);
    }
    if cursor {
        cmd["cursor"] = json!(true);
    }
    if contact_sheet {
        cmd["contactSheet"] = json!(true);
    }
    if let Some(threshold) = contact_sheet_threshold {
        cmd["contactSheetThreshold"] = json!(threshold);
    }
    Ok(cmd)
}

fn parse_react(rest: &[&str], id: &str, batch_item: bool) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["tree", "inspect", "renders", "suspense"];
    const COMMON_FLAGS: &[FlagSpec] = &[
        FlagSpec {
            name: "--json",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--raw-json",
            aliases: &[],
            takes_value: false,
        },
    ];
    const SUSPENSE_FLAGS: &[FlagSpec] = &[
        FlagSpec {
            name: "--json",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--raw-json",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--only-dynamic",
            aliases: &[],
            takes_value: false,
        },
    ];
    let sub = rest.first().copied().ok_or(ParseError::MissingArguments {
        context: "react".to_string(),
        usage: "react <tree|inspect|renders|suspense>",
    })?;
    let flags = if sub == "suspense" {
        SUSPENSE_FLAGS
    } else {
        COMMON_FLAGS
    };
    let mut json_out = false;
    let mut only_dynamic = false;
    let mut positionals = Vec::new();
    let mut scanner = ArgScanner::new(
        &rest[1..],
        flags,
        "react",
        "react <tree|inspect|renders|suspense>",
        batch_item,
        DashPolicy::Reject,
    );
    while let Some(arg) = scanner.next()? {
        match arg {
            ScannedArg::BoolFlag("--json") | ScannedArg::BoolFlag("--raw-json") => {
                json_out = true;
            }
            ScannedArg::BoolFlag("--only-dynamic") => only_dynamic = true,
            ScannedArg::Data(value) => positionals.push(value),
            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                unreachable!("react flag {name} has no handler")
            }
        }
    }
    let flag = |key: &str| -> Value {
        if json_out {
            json!({ "id": id, "action": key, "json": true })
        } else {
            json!({ "id": id, "action": key })
        }
    };
    match sub {
        "tree" => Ok(flag("react_tree")),
        "inspect" => {
            let id_arg = positionals
                .first()
                .copied()
                .ok_or(ParseError::MissingArguments {
                    context: "react inspect".to_string(),
                    usage: "react inspect <id>",
                })?;
            let numeric: i64 = id_arg.parse().map_err(|_| ParseError::InvalidValue {
                message: format!("react inspect id must be a number, got '{}'", id_arg),
                usage: "react inspect <id>",
            })?;
            let mut cmd = json!({ "id": id, "action": "react_inspect", "fiberId": numeric });
            if json_out {
                cmd["json"] = json!(true);
            }
            Ok(cmd)
        }
        "renders" => {
            let op = positionals.first().copied().unwrap_or("start");
            match op {
                "start" => Ok(flag("react_renders_start")),
                "stop" => Ok(flag("react_renders_stop")),
                other => Err(ParseError::UnknownSubcommand {
                    subcommand: other.to_string(),
                    valid_options: &["start", "stop"],
                }),
            }
        }
        "suspense" => {
            let mut cmd = json!({ "id": id, "action": "react_suspense" });
            if json_out {
                cmd["json"] = json!(true);
            }
            if only_dynamic {
                cmd["onlyDynamic"] = json!(true);
            }
            Ok(cmd)
        }
        other => Err(ParseError::UnknownSubcommand {
            subcommand: other.to_string(),
            valid_options: VALID,
        }),
    }
}

fn parse_diff(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["snapshot", "screenshot", "url"];

    match rest.first().copied() {
        Some("snapshot") => {
            let mut cmd = json!({ "id": id, "action": "diff_snapshot" });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "-b" | "--baseline" => {
                        if let Some(path) = rest.get(i + 1) {
                            obj.insert("baseline".to_string(), json!(absolute_path_arg(path)));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff snapshot --baseline".to_string(),
                                usage: "diff snapshot --baseline <file>",
                            });
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff snapshot --selector".to_string(),
                                usage: "diff snapshot --selector <sel>",
                            });
                        }
                    }
                    "-c" | "--compact" => {
                        obj.insert("compact".to_string(), json!(true));
                    }
                    "-i" | "--interactive" => {
                        obj.insert("interactive".to_string(), json!(true));
                    }
                    "-u" | "--urls" => {
                        obj.insert("urls".to_string(), json!(true));
                    }
                    "-d" | "--depth" => {
                        if let Some(d) = rest.get(i + 1) {
                            match d.parse::<u32>() {
                                Ok(n) => {
                                    obj.insert("maxDepth".to_string(), json!(n));
                                    i += 1;
                                }
                                Err(_) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!(
                                            "Depth must be a non-negative integer, got: {}",
                                            d
                                        ),
                                        usage: "diff snapshot --depth <n>",
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff snapshot --depth".to_string(),
                                usage: "diff snapshot --depth <n>",
                            });
                        }
                    }
                    other if other.starts_with('-') => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: "diff snapshot [--baseline <file>] [--selector <sel>] [--interactive] [--compact] [--depth <n>] [--urls]",
                        });
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument: {}", other),
                            usage: "diff snapshot [--baseline <file>] [--selector <sel>] [--interactive] [--compact] [--depth <n>] [--urls]",
                        });
                    }
                }
                i += 1;
            }
            Ok(cmd)
        }
        Some("screenshot") => {
            let mut cmd = json!({ "id": id, "action": "diff_screenshot" });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "-b" | "--baseline" => {
                        if let Some(path) = rest.get(i + 1) {
                            obj.insert("baseline".to_string(), json!(path));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --baseline".to_string(),
                                usage: "diff screenshot --baseline <file>",
                            });
                        }
                    }
                    "-o" | "--output" => {
                        if let Some(path) = rest.get(i + 1) {
                            obj.insert("output".to_string(), json!(path));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --output".to_string(),
                                usage: "diff screenshot --output <file>",
                            });
                        }
                    }
                    "-t" | "--threshold" => {
                        if let Some(t) = rest.get(i + 1) {
                            match t.parse::<f64>() {
                                Ok(n) if (0.0..=1.0).contains(&n) => {
                                    obj.insert("threshold".to_string(), json!(n));
                                    i += 1;
                                }
                                Ok(n) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!(
                                            "Threshold must be between 0 and 1, got {}",
                                            n
                                        ),
                                        usage: "diff screenshot --threshold <0-1>",
                                    });
                                }
                                Err(_) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("Invalid threshold value: {}", t),
                                        usage: "diff screenshot --threshold <0-1>",
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --threshold".to_string(),
                                usage: "diff screenshot --threshold <0-1>",
                            });
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff screenshot --selector".to_string(),
                                usage: "diff screenshot --selector <sel>",
                            });
                        }
                    }
                    "--full" | "-f" => {
                        obj.insert("fullPage".to_string(), json!(true));
                    }
                    other if other.starts_with('-') => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: "diff screenshot --baseline <file> [--output <file>] [--threshold <0-1>] [--selector <sel>] [--full/-f]",
                        });
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument: {}", other),
                            usage: "diff screenshot --baseline <file> [--output <file>] [--threshold <0-1>] [--selector <sel>] [--full/-f]",
                        });
                    }
                }
                i += 1;
            }
            if !obj.contains_key("baseline") {
                return Err(ParseError::MissingArguments {
                    context: "diff screenshot".to_string(),
                    usage: "diff screenshot --baseline <file>",
                });
            }
            Ok(cmd)
        }
        Some("url") => {
            let url1 = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "diff url".to_string(),
                usage: "diff url <url1> <url2>",
            })?;
            let url2 = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "diff url".to_string(),
                usage: "diff url <url1> <url2>",
            })?;
            let mut cmd = json!({
                "id": id,
                "action": "diff_url",
                "url1": url1,
                "url2": url2,
            });
            let obj = cmd.as_object_mut().unwrap();
            let mut i = 3;
            while i < rest.len() {
                match rest[i] {
                    "--screenshot" => {
                        obj.insert("screenshot".to_string(), json!(true));
                    }
                    "--full" | "-f" => {
                        obj.insert("fullPage".to_string(), json!(true));
                    }
                    "--wait-until" => {
                        if let Some(val) = rest.get(i + 1) {
                            obj.insert("waitUntil".to_string(), json!(val));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff url --wait-until".to_string(),
                                usage: "diff url <url1> <url2> --wait-until <load|domcontentloaded|networkidle>",
                            });
                        }
                    }
                    "-s" | "--selector" => {
                        if let Some(s) = rest.get(i + 1) {
                            obj.insert("selector".to_string(), json!(s));
                            i += 1;
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff url --selector".to_string(),
                                usage: "diff url <url1> <url2> --selector <sel>",
                            });
                        }
                    }
                    "-c" | "--compact" => {
                        obj.insert("compact".to_string(), json!(true));
                    }
                    "-d" | "--depth" => {
                        if let Some(d) = rest.get(i + 1) {
                            match d.parse::<u32>() {
                                Ok(n) => {
                                    obj.insert("maxDepth".to_string(), json!(n));
                                    i += 1;
                                }
                                Err(_) => {
                                    return Err(ParseError::InvalidValue {
                                        message: format!(
                                            "Depth must be a non-negative integer, got: {}",
                                            d
                                        ),
                                        usage: "diff url <url1> <url2> --depth <n>",
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::MissingArguments {
                                context: "diff url --depth".to_string(),
                                usage: "diff url <url1> <url2> --depth <n>",
                            });
                        }
                    }
                    other if other.starts_with('-') => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unknown flag: {}", other),
                            usage: "diff url <url1> <url2> [--screenshot] [--full/-f] [--wait-until <strategy>] [--selector <sel>] [--compact] [--depth <n>]",
                        });
                    }
                    other => {
                        return Err(ParseError::InvalidValue {
                            message: format!("Unexpected argument: {}", other),
                            usage: "diff url <url1> <url2> [--screenshot] [--full/-f] [--wait-until <strategy>] [--selector <sel>] [--compact] [--depth <n>]",
                        });
                    }
                }
                i += 1;
            }
            let obj = cmd.as_object().unwrap();
            if obj.contains_key("fullPage") && !obj.contains_key("screenshot") {
                return Err(ParseError::InvalidValue {
                    message: "--full only applies to the screenshot diff; add --screenshot"
                        .to_string(),
                    usage: "diff url <url1> <url2> --screenshot --full",
                });
            }
            Ok(cmd)
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "diff".to_string(),
            usage: "diff <snapshot|screenshot|url>",
        }),
    }
}

fn parse_get(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &[
        "text", "html", "value", "attr", "url", "title", "count", "box", "styles", "cdp-url",
    ];

    match rest.first().copied() {
        Some("text") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get text".to_string(),
                usage: "get text <selector>",
            })?;
            Ok(json!({ "id": id, "action": "gettext", "selector": sel }))
        }
        Some("html") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get html".to_string(),
                usage: "get html <selector>",
            })?;
            Ok(json!({ "id": id, "action": "innerhtml", "selector": sel }))
        }
        Some("value") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get value".to_string(),
                usage: "get value <selector>",
            })?;
            Ok(json!({ "id": id, "action": "inputvalue", "selector": sel }))
        }
        Some("attr") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get attr".to_string(),
                usage: "get attr <selector> <attribute>",
            })?;
            let attr = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "get attr".to_string(),
                usage: "get attr <selector> <attribute>",
            })?;
            Ok(json!({ "id": id, "action": "getattribute", "selector": sel, "attribute": attr }))
        }
        Some("url") => Ok(json!({ "id": id, "action": "url" })),
        Some("cdp-url") => Ok(json!({ "id": id, "action": "cdp_url" })),
        Some("title") => Ok(json!({ "id": id, "action": "title" })),
        Some("count") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get count".to_string(),
                usage: "get count <selector>",
            })?;
            Ok(json!({ "id": id, "action": "count", "selector": sel }))
        }
        Some("box") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get box".to_string(),
                usage: "get box <selector>",
            })?;
            Ok(json!({ "id": id, "action": "boundingbox", "selector": sel }))
        }
        Some("styles") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "get styles".to_string(),
                usage: "get styles <selector>",
            })?;
            Ok(json!({ "id": id, "action": "styles", "selector": sel }))
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "get".to_string(),
            usage: "get <text|html|value|attr|url|title|count|box|styles|cdp-url> [args...]",
        }),
    }
}

fn parse_is(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["visible", "enabled", "checked"];

    match rest.first().copied() {
        Some("visible") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "is visible".to_string(),
                usage: "is visible <selector>",
            })?;
            Ok(json!({ "id": id, "action": "isvisible", "selector": sel }))
        }
        Some("enabled") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "is enabled".to_string(),
                usage: "is enabled <selector>",
            })?;
            Ok(json!({ "id": id, "action": "isenabled", "selector": sel }))
        }
        Some("checked") => {
            let sel = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "is checked".to_string(),
                usage: "is checked <selector>",
            })?;
            Ok(json!({ "id": id, "action": "ischecked", "selector": sel }))
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "is".to_string(),
            usage: "is <visible|enabled|checked> <selector>",
        }),
    }
}

fn parse_find(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &[
        "role",
        "text",
        "label",
        "placeholder",
        "alt",
        "title",
        "testid",
        "first",
        "last",
        "nth",
    ];

    let locator = rest.first().ok_or_else(|| ParseError::MissingArguments {
        context: "find".to_string(),
        usage: "find <locator> <value> [action] [text]",
    })?;

    match *locator {
        "role" | "text" | "label" | "placeholder" | "alt" | "title" | "testid" | "first"
        | "last" => {
            let usage = match *locator {
                "role" => "find role <role> [action] [--name <name>] [--exact]",
                "text" => "find text <text> [action] [value] [--exact]",
                "label" => "find label <label> [action] [text] [--exact]",
                "placeholder" => "find placeholder <text> [action] [text] [--exact]",
                "alt" => "find alt <text> [action] [value] [--exact]",
                "title" => "find title <text> [action] [value] [--exact]",
                "testid" => "find testid <id> [action] [text]",
                "first" => "find first <selector> [action] [text]",
                "last" => "find last <selector> [action] [text]",
                _ => "find <locator> <value> [action] [text]",
            };
            let value = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: format!("find {}", locator),
                usage,
            })?;
            let mut name: Option<&str> = None;
            let mut exact = false;
            let mut fill_parts: Vec<&str> = Vec::new();

            // Flags may come before the action, in which case the action
            // defaults to `click`. In that prefix, only `role` accepts `--name`
            // and only the name-bearing locators accept `--exact`; any other use
            // is rejected rather than dropped, and a find flag in the `--name`
            // value slot is a missing operand, so a requested filter never turns
            // into a plain click.
            let accepts_name = *locator == "role";
            let accepts_exact = matches!(
                *locator,
                "role" | "text" | "label" | "placeholder" | "alt" | "title"
            );

            let mut i = 2;
            while i < rest.len() {
                match rest[i] {
                    "--exact" if accepts_exact => {
                        exact = true;
                        i += 1;
                    }
                    "--name" if accepts_name => {
                        let n = rest
                            .get(i + 1)
                            .filter(|n| !matches!(**n, "--name" | "--exact"))
                            .ok_or_else(|| ParseError::MissingArguments {
                                context: format!("find {}", locator),
                                usage,
                            })?;
                        name = Some(*n);
                        i += 2;
                    }
                    flag @ ("--exact" | "--name") => {
                        return Err(ParseError::InvalidValue {
                            message: format!("unknown flag '{}' for find {}", flag, locator),
                            usage,
                        });
                    }
                    _ => break,
                }
            }

            let subaction = match rest.get(i) {
                Some(action) => {
                    i += 1;
                    *action
                }
                None => "click",
            };

            // After an explicit action, flags parse as they always have: both
            // are accepted for every locator (the MCP `find` tool emits them
            // there) and `--name` takes the next token literally.
            while i < rest.len() {
                match rest[i] {
                    "--exact" => {
                        exact = true;
                        i += 1;
                    }
                    "--name" => {
                        let n = rest
                            .get(i + 1)
                            .ok_or_else(|| ParseError::MissingArguments {
                                context: format!("find {}", locator),
                                usage: "find role <role> [action] [--name <name>] [--exact]",
                            })?;
                        name = Some(*n);
                        i += 2;
                    }
                    token => {
                        fill_parts.push(token);
                        i += 1;
                    }
                }
            }

            let fill_value = if fill_parts.is_empty() {
                None
            } else {
                Some(fill_parts.join(" "))
            };

            match *locator {
                "role" => {
                    let mut cmd = json!({ "id": id, "action": "getbyrole", "role": value, "subaction": subaction, "name": name, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "text" => {
                    let mut cmd = json!({ "id": id, "action": "getbytext", "text": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "label" => {
                    let mut cmd = json!({ "id": id, "action": "getbylabel", "label": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "placeholder" => {
                    let mut cmd = json!({ "id": id, "action": "getbyplaceholder", "placeholder": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "alt" => {
                    let mut cmd = json!({ "id": id, "action": "getbyalttext", "text": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "title" => {
                    let mut cmd = json!({ "id": id, "action": "getbytitle", "text": value, "subaction": subaction, "exact": exact });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "testid" => {
                    let mut cmd = json!({ "id": id, "action": "getbytestid", "testId": value, "subaction": subaction });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "first" => {
                    let mut cmd = json!({ "id": id, "action": "nth", "selector": value, "index": 0, "subaction": subaction });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                "last" => {
                    let mut cmd = json!({ "id": id, "action": "nth", "selector": value, "index": -1, "subaction": subaction });
                    if let Some(v) = fill_value {
                        cmd["value"] = json!(v);
                    }
                    Ok(cmd)
                }
                _ => unreachable!(),
            }
        }
        "nth" => {
            let idx_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "find nth".to_string(),
                usage: "find nth <index> <selector> [action] [text]",
            })?;
            let idx = idx_str
                .parse::<i32>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "find nth".to_string(),
                    usage: "find nth <index> <selector> [action] [text]",
                })?;
            let sel = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "find nth".to_string(),
                usage: "find nth <index> <selector> [action] [text]",
            })?;
            let sub = rest.get(3).unwrap_or(&"click");
            let fv = if rest.len() > 4 {
                Some(rest[4..].join(" "))
            } else {
                None
            };
            let mut cmd = json!({ "id": id, "action": "nth", "selector": sel, "index": idx, "subaction": sub });
            if let Some(v) = fv {
                cmd["value"] = json!(v);
            }
            Ok(cmd)
        }
        _ => Err(ParseError::UnknownSubcommand {
            subcommand: locator.to_string(),
            valid_options: VALID,
        }),
    }
}

/// Parse a click or dblclick command, accepting flags before or after the selector.
fn parse_click(
    rest: &[&str],
    id: &str,
    action: &'static str,
    batch_item: bool,
) -> Result<Value, ParseError> {
    let usage = match action {
        "click" => "click <selector> [--button <left|right|middle|back|forward>] [--modifiers <alt,control,meta,shift>] [--new-tab] [--human]",
        _ => "dblclick <selector> [--button <left|right|middle|back|forward>] [--modifiers <alt,control,meta,shift>] [--human]",
    };

    const CLICK_FLAGS: &[FlagSpec] = &[
        FlagSpec {
            name: "--human",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--new-tab",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--button",
            aliases: &[],
            takes_value: true,
        },
        FlagSpec {
            name: "--modifiers",
            aliases: &[],
            takes_value: true,
        },
    ];
    const DBLCLICK_FLAGS: &[FlagSpec] = &[
        FlagSpec {
            name: "--human",
            aliases: &[],
            takes_value: false,
        },
        FlagSpec {
            name: "--button",
            aliases: &[],
            takes_value: true,
        },
        FlagSpec {
            name: "--modifiers",
            aliases: &[],
            takes_value: true,
        },
    ];

    let flags = if action == "click" {
        CLICK_FLAGS
    } else {
        DBLCLICK_FLAGS
    };
    let mut cmd = json!({ "id": id, "action": action });
    let mut selector: Option<&str> = None;
    let mut scanner = ArgScanner::new(rest, flags, action, usage, batch_item, DashPolicy::Reject);
    while let Some(arg) = scanner.next()? {
        match arg {
            ScannedArg::BoolFlag("--human") => {
                cmd["inputMode"] = json!("human");
            }
            ScannedArg::BoolFlag("--new-tab") => {
                cmd["newTab"] = json!(true);
            }
            ScannedArg::ValueFlag {
                name: "--button",
                value,
            } => {
                cmd["button"] = json!(value);
            }
            ScannedArg::ValueFlag {
                name: "--modifiers",
                value,
            } => {
                let modifiers = crate::native::pointer::Modifiers::parse_list(value)
                    .map_err(|message| ParseError::InvalidValue { message, usage })?;
                cmd["modifiers"] = json!(modifiers.mask());
            }
            ScannedArg::Data(value) => {
                if selector.is_none() {
                    selector = Some(value);
                }
            }
            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                unreachable!("{action} flag {name} has no handler")
            }
        }
    }

    let selector = selector.ok_or_else(|| ParseError::MissingArguments {
        context: action.to_string(),
        usage,
    })?;
    cmd["selector"] = json!(selector);

    crate::native::pointer::ClickPlan::from_command(&cmd, 1)
        .map_err(|message| ParseError::InvalidValue { message, usage })?;
    Ok(cmd)
}

/// Parse mouse arguments, requiring finite coordinates and wheel deltas.
fn parse_mouse(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["move", "down", "up", "wheel"];

    match rest.first().copied() {
        Some("move") => {
            let x_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "mouse move".to_string(),
                usage: "mouse move <x> <y>",
            })?;
            let y_str = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "mouse move".to_string(),
                usage: "mouse move <x> <y>",
            })?;
            let x = parse_finite_f64(x_str, "mouse move x", "mouse move <x> <y>")?;
            let y = parse_finite_f64(y_str, "mouse move y", "mouse move <x> <y>")?;
            let mut cmd = json!({ "id": id, "action": "mousemove", "x": x, "y": y });
            let mut i = 3;
            while i < rest.len() {
                match rest[i] {
                    "--duration" | "--steps" | "--seed" => {
                        let flag = rest[i];
                        let raw = rest.get(i + 1).ok_or_else(|| ParseError::MissingArguments {
                            context: format!("mouse move {}", flag),
                            usage: "mouse move <x> <y> [--duration <ms>] [--steps <n>] [--seed <n>]",
                        })?;
                        let value = raw.parse::<u64>().map_err(|_| ParseError::InvalidValue {
                            message: format!("{} expects a non-negative integer, got '{}'", flag, raw),
                            usage: "mouse move <x> <y> [--duration <ms>] [--steps <n>] [--seed <n>]",
                        })?;
                        let key = match flag { "--duration" => "duration", "--steps" => "steps", _ => "seed" };
                        cmd[key] = json!(value);
                        i += 2;
                    }
                    "--human" => { cmd["inputMode"] = json!("human"); i += 1; }
                    other => return Err(ParseError::InvalidValue {
                        message: format!("unexpected argument '{}'", other),
                        usage: "mouse move <x> <y> [--duration <ms>] [--steps <n>] [--seed <n>] [--human]",
                    }),
                }
            }
            Ok(cmd)
        }
        Some("down") => {
            Ok(json!({ "id": id, "action": "mousedown", "button": rest.get(1).unwrap_or(&"left") }))
        }
        Some("up") => {
            Ok(json!({ "id": id, "action": "mouseup", "button": rest.get(1).unwrap_or(&"left") }))
        }
        Some("wheel") => {
            let usage = "mouse wheel [deltaY] [deltaX]";
            let dy = match rest.get(1) {
                Some(raw) => parse_finite_f64(raw, "mouse wheel deltaY", usage)?,
                None => 100.0,
            };
            let dx = match rest.get(2) {
                Some(raw) => parse_finite_f64(raw, "mouse wheel deltaX", usage)?,
                None => 0.0,
            };
            Ok(json!({ "id": id, "action": "wheel", "deltaX": dx, "deltaY": dy }))
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "mouse".to_string(),
            usage: "mouse <move|down|up|wheel> [args...]",
        }),
    }
}

/// Parse a finite floating-point argument for JSON serialization.
fn parse_finite_f64(raw: &str, what: &str, usage: &'static str) -> Result<f64, ParseError> {
    raw.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| ParseError::InvalidValue {
            message: format!("{} expects a finite number, got '{}'", what, raw),
            usage,
        })
}

fn parse_set(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &[
        "viewport",
        "device",
        "geo",
        "geolocation",
        "offline",
        "headers",
        "credentials",
        "auth",
        "media",
    ];

    match rest.first().copied() {
        Some("viewport") => {
            let w_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set viewport".to_string(),
                usage: "set viewport <width> <height> [scale]",
            })?;
            let h_str = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "set viewport".to_string(),
                usage: "set viewport <width> <height> [scale]",
            })?;
            let w = w_str
                .parse::<i32>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "set viewport".to_string(),
                    usage: "set viewport <width> <height> [scale]",
                })?;
            let h = h_str
                .parse::<i32>()
                .map_err(|_| ParseError::MissingArguments {
                    context: "set viewport".to_string(),
                    usage: "set viewport <width> <height> [scale]",
                })?;
            let mut cmd = json!({ "id": id, "action": "viewport", "width": w, "height": h });
            if let Some(scale_str) = rest.get(3) {
                let scale = parse_finite_f64(
                    scale_str,
                    "set viewport scale",
                    "set viewport <width> <height> [scale]",
                )?;
                cmd["deviceScaleFactor"] = json!(scale);
            }
            Ok(cmd)
        }
        Some("device") => {
            let dev = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set device".to_string(),
                usage: "set device <name>",
            })?;
            Ok(json!({ "id": id, "action": "device", "device": dev }))
        }
        Some("geo") | Some("geolocation") => {
            let lat_str = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set geo".to_string(),
                usage: "set geo <latitude> <longitude>",
            })?;
            let lng_str = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "set geo".to_string(),
                usage: "set geo <latitude> <longitude>",
            })?;
            let lat = parse_finite_f64(
                lat_str,
                "set geo latitude",
                "set geo <latitude> <longitude>",
            )?;
            let lng = parse_finite_f64(
                lng_str,
                "set geo longitude",
                "set geo <latitude> <longitude>",
            )?;
            Ok(json!({ "id": id, "action": "geolocation", "latitude": lat, "longitude": lng }))
        }
        Some("offline") => {
            let off = rest
                .get(1)
                .map(|s| *s != "off" && *s != "false")
                .unwrap_or(true);
            Ok(json!({ "id": id, "action": "offline", "offline": off }))
        }
        Some("headers") => {
            let headers_json = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set headers".to_string(),
                usage: "set headers <json>",
            })?;
            // Parse the JSON string into an object of string values
            let headers =
                crate::validation::parse_headers_json(headers_json).map_err(|message| {
                    ParseError::InvalidValue {
                        message,
                        usage: "set headers <json> (must be a JSON object of strings)",
                    }
                })?;
            Ok(json!({ "id": id, "action": "headers", "headers": headers }))
        }
        Some("credentials") | Some("auth") => {
            let user = rest.get(1).ok_or_else(|| ParseError::MissingArguments {
                context: "set credentials".to_string(),
                usage: "set credentials <username> <password>",
            })?;
            let pass = rest.get(2).ok_or_else(|| ParseError::MissingArguments {
                context: "set credentials".to_string(),
                usage: "set credentials <username> <password>",
            })?;
            Ok(json!({ "id": id, "action": "credentials", "username": user, "password": pass }))
        }
        Some("media") => {
            let color = if rest.contains(&"dark") {
                "dark"
            } else if rest.contains(&"light") {
                "light"
            } else {
                "no-preference"
            };
            let reduced = if rest.contains(&"reduced-motion") {
                "reduce"
            } else {
                "no-preference"
            };
            Ok(
                json!({ "id": id, "action": "emulatemedia", "colorScheme": color, "reducedMotion": reduced }),
            )
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "set".to_string(),
            usage: "set <viewport|device|geo|offline|headers|credentials|media> [args...]",
        }),
    }
}

/// Parse network interception, request inspection, and HAR recording commands.
fn parse_network(rest: &[&str], id: &str, batch_item: bool) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["route", "unroute", "requests", "request", "har"];

    match rest.first().copied() {
        Some("route") => {
            const USAGE: &str = "network route <url> [--abort|--body <json> [--allow-origin <origin>]] [--resource-type <csv>]";
            const FLAGS: &[FlagSpec] = &[
                FlagSpec {
                    name: "--abort",
                    aliases: &[],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--body",
                    aliases: &[],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--allow-origin",
                    aliases: &[],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--resource-type",
                    aliases: &["--resource-types"],
                    takes_value: true,
                },
            ];
            let mut abort = false;
            let mut body = None;
            let mut allow_origin = None;
            let mut resource_type = None;
            let mut url = None;
            let mut scanner = ArgScanner::new(
                &rest[1..],
                FLAGS,
                "network route",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--abort") => abort = true,
                    ScannedArg::ValueFlag {
                        name: "--body",
                        value,
                    } => body = Some(value),
                    ScannedArg::ValueFlag {
                        name: "--allow-origin",
                        value,
                    } => allow_origin = Some(value),
                    ScannedArg::ValueFlag {
                        name: "--resource-type",
                        value,
                    } => resource_type = Some(value),
                    ScannedArg::Data(value) => {
                        if url.is_none() {
                            url = Some(value);
                        }
                    }
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("network route flag {name} has no handler")
                    }
                }
            }
            let url = url.ok_or_else(|| ParseError::MissingArguments {
                context: "network route".to_string(),
                usage: USAGE,
            })?;
            if allow_origin.is_some() && body.is_none() {
                return Err(ParseError::MissingArguments {
                    context: "network route --allow-origin".to_string(),
                    usage: "network route <url> --body <json> --allow-origin <origin>",
                });
            }
            let mut cmd = json!({ "id": id, "action": "route", "url": url, "abort": abort });
            if let Some(body) = body {
                cmd["response"] = json!({ "body": body });
                if let Some(origin) = allow_origin {
                    cmd["response"]["allowOrigin"] = json!(origin);
                }
            }
            if let Some(rt) = resource_type {
                cmd["resourceType"] = json!(rt);
            }
            Ok(cmd)
        }
        Some("unroute") => {
            let mut cmd = json!({ "id": id, "action": "unroute" });
            if let Some(url) = scan_single(
                &rest[1..],
                "network unroute",
                "network unroute [url]",
                batch_item,
            )? {
                cmd["url"] = json!(url);
            }
            Ok(cmd)
        }
        Some("requests") => {
            const USAGE: &str = "network requests [--clear] [--filter <pattern>] [--type <types>] [--method <method>] [--status <code>]";
            const FLAGS: &[FlagSpec] = &[
                FlagSpec {
                    name: "--clear",
                    aliases: &[],
                    takes_value: false,
                },
                FlagSpec {
                    name: "--filter",
                    aliases: &[],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--type",
                    aliases: &[],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--method",
                    aliases: &[],
                    takes_value: true,
                },
                FlagSpec {
                    name: "--status",
                    aliases: &[],
                    takes_value: true,
                },
            ];
            let mut clear = false;
            let mut filter = None;
            let mut rtype = None;
            let mut method = None;
            let mut status = None;
            let mut scanner = ArgScanner::new(
                &rest[1..],
                FLAGS,
                "network requests",
                USAGE,
                batch_item,
                DashPolicy::Reject,
            );
            while let Some(arg) = scanner.next()? {
                match arg {
                    ScannedArg::BoolFlag("--clear") => clear = true,
                    ScannedArg::ValueFlag {
                        name: "--filter",
                        value,
                    } => filter = Some(value),
                    ScannedArg::ValueFlag {
                        name: "--type",
                        value,
                    } => rtype = Some(value),
                    ScannedArg::ValueFlag {
                        name: "--method",
                        value,
                    } => method = Some(value),
                    ScannedArg::ValueFlag {
                        name: "--status",
                        value,
                    } => status = Some(value),
                    ScannedArg::Data(_) => {}
                    ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                        unreachable!("network requests flag {name} has no handler")
                    }
                }
            }
            let mut cmd = json!({ "id": id, "action": "requests", "clear": clear });
            if let Some(f) = filter {
                cmd["filter"] = json!(f);
            }
            if let Some(t) = rtype {
                cmd["type"] = json!(t);
            }
            if let Some(m) = method {
                cmd["method"] = json!(m);
            }
            if let Some(s) = status {
                cmd["status"] = json!(s);
            }
            Ok(cmd)
        }
        Some("request") => {
            const USAGE: &str = "network request <requestId>";
            let request_id = scan_single(&rest[1..], "network request", USAGE, batch_item)?
                .ok_or_else(|| ParseError::MissingArguments {
                    context: "network request".to_string(),
                    usage: USAGE,
                })?;
            Ok(json!({ "id": id, "action": "request_detail", "requestId": request_id }))
        }
        Some("har") => {
            const HAR_VALID: &[&str] = &["start", "stop"];
            match rest.get(1).copied() {
                Some("start") => {
                    const USAGE: &str = "network har start [--content <all|text|none>]";
                    const FLAGS: &[FlagSpec] = &[FlagSpec {
                        name: "--content",
                        aliases: &[],
                        takes_value: true,
                    }];
                    let mut cmd = json!({ "id": id, "action": "har_start" });
                    let mut scanner = ArgScanner::new(
                        &rest[2..],
                        FLAGS,
                        "network har start",
                        USAGE,
                        batch_item,
                        DashPolicy::Reject,
                    );
                    while let Some(arg) = scanner.next()? {
                        match arg {
                            ScannedArg::ValueFlag {
                                name: "--content",
                                value: mode,
                            } => {
                                if !["all", "text", "none"].contains(&mode) {
                                    return Err(ParseError::InvalidValue {
                                        message: format!("Invalid --content mode '{}'", mode),
                                        usage: USAGE,
                                    });
                                }
                                cmd["content"] = json!(mode);
                            }
                            ScannedArg::Data(_) => {}
                            ScannedArg::BoolFlag(name) | ScannedArg::ValueFlag { name, .. } => {
                                unreachable!("network har start flag {name} has no handler")
                            }
                        }
                    }
                    Ok(cmd)
                }
                Some("stop") => {
                    let mut cmd = json!({ "id": id, "action": "har_stop" });
                    if let Some(path) = scan_single(
                        &rest[2..],
                        "network har stop",
                        "network har stop [path]",
                        batch_item,
                    )? {
                        cmd["path"] = json!(absolute_path_arg(path));
                    }
                    Ok(cmd)
                }
                Some(sub) => Err(ParseError::UnknownSubcommand {
                    subcommand: sub.to_string(),
                    valid_options: HAR_VALID,
                }),
                None => Err(ParseError::MissingArguments {
                    context: "network har".to_string(),
                    usage: "network har <start|stop> [path]",
                }),
            }
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "network".to_string(),
            usage: "network <route|unroute|requests|request|har> [args...]",
        }),
    }
}

/// Parses storage operations with exact operand counts and one-key read shorthand.
fn parse_storage(rest: &[&str], id: &str) -> Result<Value, ParseError> {
    const VALID: &[&str] = &["local", "session"];

    match rest.first().copied() {
        Some("local") | Some("session") => {
            let storage_type = rest.first().unwrap();
            let (op, key, value, max_rest_len) = match rest.get(1) {
                Some(&"get") => ("get", rest.get(2), None, 3),
                Some(&"set") => ("set", rest.get(2), rest.get(3), 4),
                Some(&"clear") => ("clear", None, None, 2),
                Some(_) => ("get", rest.get(1), None, 2),
                None => ("get", None, None, 2),
            };
            if let Some(extra) = rest.get(max_rest_len) {
                return Err(ParseError::InvalidValue {
                    message: format!("Unexpected argument: {}", extra),
                    usage:
                        "storage <local|session> [get [key] | set <key> <value> | clear | <key>]",
                });
            }
            match op {
                "set" => {
                    let k = key.ok_or_else(|| ParseError::MissingArguments {
                        context: format!("storage {} set", storage_type),
                        usage: "storage <local|session> set <key> <value>",
                    })?;
                    let v = value.ok_or_else(|| ParseError::MissingArguments {
                        context: format!("storage {} set", storage_type),
                        usage: "storage <local|session> set <key> <value>",
                    })?;
                    Ok(
                        json!({ "id": id, "action": "storage_set", "type": storage_type, "key": k, "value": v }),
                    )
                }
                "clear" => Ok(json!({ "id": id, "action": "storage_clear", "type": storage_type })),
                _ => {
                    let mut cmd =
                        json!({ "id": id, "action": "storage_get", "type": storage_type });
                    if let Some(k) = key {
                        cmd.as_object_mut()
                            .unwrap()
                            .insert("key".to_string(), json!(k));
                    }
                    Ok(cmd)
                }
            }
        }
        Some(sub) => Err(ParseError::UnknownSubcommand {
            subcommand: sub.to_string(),
            valid_options: VALID,
        }),
        None => Err(ParseError::MissingArguments {
            context: "storage".to_string(),
            usage: "storage <local|session> [get [key] | set <key> <value> | clear | <key>]",
        }),
    }
}

/// Split a string into arguments respecting shell quoting (double/single quotes, backslash escapes).
pub fn shell_words_split(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                if let Some(&next) = chars.peek() {
                    chars.next();
                    current.push(next);
                }
            }
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            ' ' if !in_double && !in_single => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests;
