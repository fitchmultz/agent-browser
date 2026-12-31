use crate::color;
use crate::plugins::PluginConfig;
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const CONFIG_DIR: &str = ".agent-browser";
const CONFIG_FILENAME: &str = "config.json";
const PROJECT_CONFIG_FILENAME: &str = "agent-browser.json";
pub(crate) const PROJECT_CONFIG_ALLOWED_KEYS: &[&str] = &[
    "headed",
    "background",
    "json",
    "debug",
    "userAgent",
    "hideScrollbars",
    "annotate",
    "colorScheme",
    "maxOutput",
    "screenshotQuality",
    "screenshotFormat",
    "idleTimeout",
];

const MISSING_ALLOWED_DOMAINS_VALUE: &str = "--allowed-domains needs a value";

const INVALID_OBSERVE_VALUE: &str = "Invalid --observe value: use --observe or --observe=false";
const INVALID_BACKGROUND_VALUE: &str =
    "Invalid --background value: use --background or --background=false";

/// Config keys that carry containment. A file that sets one must load whole or
/// fail; dropping the file would run the session without it.
const SECURITY_CONFIG_KEYS: &[&str] = &["allowedDomains", "actionPolicy", "confirmActions"];

/// Fails when a config file tries to set a security key and cannot: the value
/// is unusable, or another field makes the whole file unreadable.
fn check_security_config(path: &Path) -> Result<(), String> {
    let result = check_security_config_inner(path);
    match result {
        Err(error) if LENIENT_SECURITY_CONFIG.load(std::sync::atomic::Ordering::Relaxed) => {
            eprintln!("{} {}", color::warning_indicator(), error);
            Ok(())
        }
        other => other,
    }
}

/// Whether the command can run a browser or apply settings. Help, version and
/// commands that only manage files, sessions or the install never do, so a
/// bad security setting is reported for them but does not stop them.
///
/// It reads the arguments the way dispatch does: after `clean_args` has taken
/// global flags and their values out, so a value such as the `--help` in
/// `--user-agent --help` is not a help flag.
pub fn command_runs_browser(args: &[String]) -> bool {
    let clean = clean_args(args);
    if before_end_of_options(&clean)
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-V"))
    {
        return false;
    }
    !matches!(
        clean.first().map(|s| s.as_str()),
        None | Some(
            "close"
                | "quit"
                | "exit"
                | "install"
                | "upgrade"
                | "doctor"
                | "dashboard"
                | "profiles"
                | "skills"
                | "plugin"
                | "plugins"
                | "mcp"
                | "session"
        )
    )
}

/// Set for commands that cannot run a browser: an unusable security config is
/// reported but does not stop them, so it can be fixed with them still usable.
static LENIENT_SECURITY_CONFIG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn allow_unusable_security_config() {
    LENIENT_SECURITY_CONFIG.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The text with JSON `\uXXXX` escapes decoded, so an escaped key name still
/// matches.
fn decode_unicode_escapes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'u') && i + 6 <= bytes.len() {
            let decoded = std::str::from_utf8(&bytes[i + 2..i + 6])
                .ok()
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .and_then(char::from_u32);
            if let Some(c) = decoded {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                i += 6;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn check_security_config_inner(path: &Path) -> Result<(), String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot read config {}: {}", path.display(), e)),
    };
    let decoded = decode_unicode_escapes(&bytes);
    let mentions_security = SECURITY_CONFIG_KEYS
        .iter()
        .any(|k| decoded.windows(k.len()).any(|w| w == k.as_bytes()));
    let object = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(serde_json::Value::Object(object)) => object,
        Ok(_) | Err(_) if mentions_security => {
            return Err(format!(
                "invalid config file {}: not a valid JSON object; it mentions security settings, so it is not skipped",
                path.display()
            ));
        }
        _ => return Ok(()),
    };
    if !SECURITY_CONFIG_KEYS.iter().any(|k| object.contains_key(*k)) {
        return Ok(());
    }
    if let Some(value) = object.get("allowedDomains") {
        let usable = value.as_array().is_some_and(|domains| {
            let domains: Vec<&str> = domains.iter().filter_map(|d| d.as_str()).collect();
            crate::native::network::ensure_allowed_domains_not_empty(&domains).is_ok()
        });
        if !usable {
            return Err(format!(
                "config file {}: allowedDomains must be an array with at least one domain; remove the key to run without containment",
                path.display()
            ));
        }
    }
    serde_json::from_slice::<Config>(&bytes)
        .map(|_| ())
        .map_err(|e| {
            format!(
                "invalid config file {}: {}; it sets security settings, so it is not skipped",
                path.display(),
                e
            )
        })
}

/// Split `--args` into launch args. Newlines always separate args; commas separate
/// only before another `--` flag, so values like `--disable-features=A,B` and
/// `--window-position=-32000,-32000` stay whole.
pub fn split_launch_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        let ends_arg = match ch {
            '\n' | '\r' => true,
            ',' => {
                let mut rest = chars.clone().skip_while(|c| *c == ' ' || *c == '\t');
                rest.next() == Some('-') && rest.next() == Some('-')
            }
            _ => false,
        };
        if ends_arg {
            push_launch_arg(&mut args, &mut current);
        } else {
            current.push(ch);
        }
    }
    push_launch_arg(&mut args, &mut current);
    args
}

fn push_launch_arg(args: &mut Vec<String>, current: &mut String) {
    let arg = current.trim_matches(|c: char| c == ',' || c.is_whitespace());
    if !arg.is_empty() {
        args.push(arg.to_string());
    }
    current.clear();
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|d| d.trim().to_lowercase())
        .filter(|d| !d.is_empty())
        .collect()
}

/// Parse idle timeout from user-friendly format, returning an error on conversion overflow.
/// Supports "10s" (seconds), "3m" (minutes), "1h" (hours), or raw milliseconds.
fn parse_idle_timeout(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("Empty idle timeout".to_string());
    }

    // If the value ends with a unit suffix, convert it to milliseconds.
    if s.chars().last().is_some_and(|c| c.is_ascii_alphabetic()) {
        let (num_str, unit) = s.split_at(s.len() - 1);
        let num: u64 = num_str.parse().map_err(|_| "Invalid number")?;

        let multiplier: u64 = match unit {
            "s" => 1000,
            "m" => 60 * 1000,
            "h" => 60 * 60 * 1000,
            _ => return Err("Invalid idle timeout unit (use s, m, h, or raw ms)".to_string()),
        };
        let ms = num
            .checked_mul(multiplier)
            .ok_or("Idle timeout too large")?;
        return Ok(ms.to_string());
    }

    // Pure numbers are already expressed in milliseconds.
    s.parse::<u64>().map_err(|_| "Invalid idle timeout")?;
    Ok(s.to_string())
}

fn parse_idle_timeout_value(value: Option<String>, source: &str) -> Option<String> {
    value.and_then(|raw| match parse_idle_timeout(&raw) {
        Ok(ms) => Some(ms),
        Err(e) => {
            eprintln!(
                "{} invalid idle timeout from {}: {}",
                color::warning_indicator(),
                source,
                e
            );
            None
        }
    })
}

/// Parse max-output with usize's existing syntax and warn when the value is invalid.
fn parse_max_output_value(value: &str, source: &str) -> Option<usize> {
    match value.parse::<usize>() {
        Ok(limit) => Some(limit),
        Err(_) => {
            eprintln!(
                "{} Invalid {} value: {}",
                color::warning_indicator(),
                source,
                value
            );
            None
        }
    }
}

/// Parse a max-sessions value with usize's syntax and warn when it is invalid.
/// `0` is kept: it is an explicit "unlimited" that overrides a config ceiling.
fn parse_max_sessions_value(value: &str, source: &str) -> Option<usize> {
    match value.trim().parse::<usize>() {
        Ok(limit) => Some(limit),
        Err(_) => {
            eprintln!(
                "{} Invalid {} value: {}",
                color::warning_indicator(),
                source,
                value
            );
            None
        }
    }
}

/// Reads `maxSessions` leniently: an unusable value warns and is dropped, so
/// the rest of the config still loads, like every other config value.
fn deserialize_max_sessions<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let invalid = |value: &serde_json::Value| {
        eprintln!(
            "{} Invalid config maxSessions value: {}",
            color::warning_indicator(),
            value
        );
        None
    };
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => None,
        serde_json::Value::Number(number) => {
            match number.as_u64().and_then(|n| usize::try_from(n).ok()) {
                Some(limit) => Some(limit),
                None => invalid(&serde_json::Value::Number(number)),
            }
        }
        serde_json::Value::String(raw) => parse_max_sessions_value(&raw, "config maxSessions"),
        other => invalid(&other),
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub headed: Option<bool>,
    pub json: Option<bool>,
    pub debug: Option<bool>,
    pub session: Option<String>,
    pub session_name: Option<String>,
    pub restore: Option<String>,
    pub restore_save: Option<String>,
    pub restore_check_url: Option<String>,
    pub restore_check_text: Option<String>,
    pub restore_check_fn: Option<String>,
    pub namespace: Option<String>,
    pub executable_path: Option<String>,
    pub extensions: Option<Vec<String>>,
    pub init_scripts: Option<Vec<String>>,
    pub enable: Option<Vec<String>>,
    pub profile: Option<String>,
    pub state: Option<String>,
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
    pub args: Option<String>,
    pub user_agent: Option<String>,
    pub provider: Option<String>,
    pub device: Option<String>,
    pub hide_scrollbars: Option<bool>,
    pub webgpu: Option<bool>,
    pub smooth_scrolling: Option<bool>,
    pub no_webmcp: Option<bool>,
    pub ignore_https_errors: Option<bool>,
    pub ca_cert: Option<String>,
    pub clear_ca_cert: Option<bool>,
    pub use_system_ca: Option<bool>,
    pub allow_file_access: Option<bool>,
    pub cdp: Option<String>,
    pub cdp_headers: Option<String>,
    pub capabilities: Option<String>,
    pub auto_connect: Option<bool>,
    pub pin_tab: Option<bool>,
    pub headers: Option<String>,
    pub annotate: Option<bool>,
    pub color_scheme: Option<String>,
    pub download_path: Option<String>,
    pub content_boundaries: Option<bool>,
    pub observe: Option<bool>,
    pub max_output: Option<usize>,
    /// Machine-wide ceiling on live session daemons; `0` or absent is
    /// unlimited. Ignored in the automatic project config.
    #[serde(default, deserialize_with = "deserialize_max_sessions")]
    pub max_sessions: Option<usize>,
    pub allowed_domains: Option<Vec<String>>,
    pub capture: Option<Vec<String>>,
    pub action_policy: Option<String>,
    pub confirm_actions: Option<String>,
    pub confirm_interactive: Option<bool>,
    pub engine: Option<String>,
    pub screenshot_dir: Option<String>,
    pub screenshot_quality: Option<u32>,
    pub screenshot_format: Option<String>,
    pub idle_timeout: Option<String>,
    pub background: Option<bool>,
    pub no_auto_dialog: Option<bool>,
    pub model: Option<String>,
    pub plugins: Option<Vec<PluginConfig>>,
}

impl Config {
    fn merge(self, other: Config) -> Config {
        let (ca_cert, clear_ca_cert) = if other.ca_cert.is_some() {
            (other.ca_cert, Some(false))
        } else {
            match other.clear_ca_cert {
                Some(true) => (None, Some(true)),
                Some(false) => (self.ca_cert, Some(false)),
                None => (self.ca_cert, self.clear_ca_cert),
            }
        };
        Config {
            headed: other.headed.or(self.headed),
            json: other.json.or(self.json),
            debug: other.debug.or(self.debug),
            session: other.session.or(self.session),
            session_name: other.session_name.or(self.session_name),
            restore: other.restore.or(self.restore),
            restore_save: other.restore_save.or(self.restore_save),
            restore_check_url: other.restore_check_url.or(self.restore_check_url),
            restore_check_text: other.restore_check_text.or(self.restore_check_text),
            restore_check_fn: other.restore_check_fn.or(self.restore_check_fn),
            namespace: other.namespace.or(self.namespace),
            executable_path: other.executable_path.or(self.executable_path),
            extensions: match (self.extensions, other.extensions) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
            init_scripts: match (self.init_scripts, other.init_scripts) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
            enable: match (self.enable, other.enable) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
            profile: other.profile.or(self.profile),
            state: other.state.or(self.state),
            proxy: other.proxy.or(self.proxy),
            proxy_bypass: other.proxy_bypass.or(self.proxy_bypass),
            args: other.args.or(self.args),
            user_agent: other.user_agent.or(self.user_agent),
            provider: other.provider.or(self.provider),
            device: other.device.or(self.device),
            hide_scrollbars: other.hide_scrollbars.or(self.hide_scrollbars),
            webgpu: other.webgpu.or(self.webgpu),
            smooth_scrolling: other.smooth_scrolling.or(self.smooth_scrolling),
            no_webmcp: other.no_webmcp.or(self.no_webmcp),
            ignore_https_errors: other.ignore_https_errors.or(self.ignore_https_errors),
            ca_cert,
            clear_ca_cert,
            use_system_ca: other.use_system_ca.or(self.use_system_ca),
            allow_file_access: other.allow_file_access.or(self.allow_file_access),
            cdp: other.cdp.or(self.cdp),
            cdp_headers: other.cdp_headers.or(self.cdp_headers),
            capabilities: other.capabilities.or(self.capabilities),
            auto_connect: other.auto_connect.or(self.auto_connect),
            pin_tab: other.pin_tab.or(self.pin_tab),
            headers: other.headers.or(self.headers),
            annotate: other.annotate.or(self.annotate),
            color_scheme: other.color_scheme.or(self.color_scheme),
            download_path: other.download_path.or(self.download_path),
            content_boundaries: other.content_boundaries.or(self.content_boundaries),
            observe: other.observe.or(self.observe),
            max_output: other.max_output.or(self.max_output),
            max_sessions: other.max_sessions.or(self.max_sessions),
            allowed_domains: other.allowed_domains.or(self.allowed_domains),
            capture: other.capture.or(self.capture),
            action_policy: other.action_policy.or(self.action_policy),
            confirm_actions: other.confirm_actions.or(self.confirm_actions),
            confirm_interactive: other.confirm_interactive.or(self.confirm_interactive),
            engine: other.engine.or(self.engine),
            screenshot_dir: other.screenshot_dir.or(self.screenshot_dir),
            screenshot_quality: other.screenshot_quality.or(self.screenshot_quality),
            screenshot_format: other.screenshot_format.or(self.screenshot_format),
            idle_timeout: other.idle_timeout.or(self.idle_timeout),
            background: other.background.or(self.background),
            no_auto_dialog: other.no_auto_dialog.or(self.no_auto_dialog),
            model: other.model.or(self.model),
            plugins: match (self.plugins, other.plugins) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => b.or(a),
            },
        }
    }
}

/// Read configuration, applying the preference allowlist to automatic project files.
fn read_config_file(path: &Path, is_auto_project_config: bool) -> Option<Config> {
    let content = fs::read_to_string(path).ok()?;
    let parsed = if is_auto_project_config {
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&content).and_then(
            |mut object| {
                let mut ignored = 0;
                object.retain(|key, value| {
                    let allowed = PROJECT_CONFIG_ALLOWED_KEYS.contains(&key.as_str());
                    if !allowed && key != "$schema" && !value.is_null() {
                        ignored += 1;
                    }
                    allowed
                });
                if ignored > 0 {
                    eprintln!(
                        "{} ignoring {} unsupported settings from ./{} (automatic project config is untrusted). Set required settings in ~/{}/{} or select a trusted file with --config or AGENT_BROWSER_CONFIG when starting the CLI or MCP server. An explicitly selected file replaces default config discovery.",
                        color::warning_indicator(),
                        ignored,
                        PROJECT_CONFIG_FILENAME,
                        CONFIG_DIR,
                        CONFIG_FILENAME
                    );
                }
                serde_json::from_value::<Config>(serde_json::Value::Object(object))
            },
        )
    } else {
        serde_json::from_str::<Config>(&content)
    };
    match parsed {
        Ok(mut config) => {
            config.idle_timeout = parse_idle_timeout_value(
                config.idle_timeout.take(),
                &format!("config file {}", path.display()),
            );
            Some(config)
        }
        Err(e) => {
            if is_auto_project_config {
                eprintln!(
                    "{} invalid config file ./{}: expected a JSON object with correctly typed preferences",
                    color::warning_indicator(),
                    PROJECT_CONFIG_FILENAME
                );
            } else {
                eprintln!(
                    "{} invalid config file {}: {}",
                    color::warning_indicator(),
                    path.display(),
                    e
                );
            }
            None
        }
    }
}

/// Check if a boolean environment variable is set to a truthy value.
/// Returns false when unset, empty, or set to "0", "false", or "no" (case-insensitive).
fn env_var_is_truthy(name: &str) -> bool {
    match env::var(name) {
        Ok(val) => !matches!(val.to_lowercase().as_str(), "0" | "false" | "no" | ""),
        Err(_) => false,
    }
}

fn env_var_bool(name: &str) -> Option<bool> {
    env::var(name).ok().map(|val| parse_env_bool(&val))
}

pub(crate) fn parse_env_bool(value: &str) -> bool {
    !matches!(
        value.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | ""
    )
}

fn resolve_ca_cert(
    config_ca_cert: Option<String>,
    config_clear_ca_cert: Option<bool>,
    env_ca_cert: Option<String>,
    env_clear_ca_cert: Option<bool>,
) -> (Option<String>, bool) {
    if let Some(ca_cert) = env_ca_cert {
        (Some(ca_cert), false)
    } else if let Some(clear_ca_cert) = env_clear_ca_cert {
        (
            if clear_ca_cert { None } else { config_ca_cert },
            clear_ca_cert,
        )
    } else if let Some(ca_cert) = config_ca_cert {
        (Some(ca_cert), false)
    } else {
        (None, config_clear_ca_cert.unwrap_or(false))
    }
}

/// Resolve TLS trust environment variables using the same parsing rules as CLI flags.
pub fn tls_env_flags() -> (Option<String>, bool, bool) {
    let (ca_cert, clear_ca_cert) = resolve_ca_cert(
        None,
        None,
        env::var("AGENT_BROWSER_CA_CERT").ok(),
        env_var_bool("AGENT_BROWSER_CLEAR_CA_CERT"),
    );
    let use_system_ca = env_var_bool("AGENT_BROWSER_USE_SYSTEM_CA").unwrap_or(false);
    (ca_cert, clear_ca_cert, use_system_ca)
}

/// Parse an optional boolean value after a flag. Returns (value, consumed_next_arg).
/// Recognizes "true" as true, "false" as false. Bare flag defaults to true.
fn parse_bool_arg(args: &[String], i: usize) -> (bool, bool) {
    if let Some(v) = args.get(i + 1) {
        match v.as_str() {
            "true" => (true, true),
            "false" => (false, true),
            _ => (true, false),
        }
    } else {
        (true, false)
    }
}

/// Extract --config <path> from args before full flag parsing.
/// Returns `Some(Some(path))` if --config <path> found, `Some(None)` if --config
/// was the last arg with no value, `None` if --config not present.
///
/// Only flags that consume a following argument need to be listed here.
/// Boolean flags (--content-boundaries, --confirm-interactive, etc.) are
/// intentionally absent -- they don't take a value, so they can't cause
/// the next argument to be mis-consumed.
pub(crate) fn extract_config_path(args: &[String]) -> Option<Option<String>> {
    const FLAGS_WITH_VALUE: &[&str] = &[
        "--session",
        "--restore-save",
        "--restore-check-url",
        "--restore-check-text",
        "--restore-check-fn",
        "--namespace",
        "--headers",
        "--executable-path",
        "--cdp",
        "--cdp-headers",
        "--capabilities",
        "--extension",
        "--init-script",
        "--enable",
        "--profile",
        "--state",
        "--proxy",
        "--proxy-bypass",
        "--args",
        "--user-agent",
        "-p",
        "--provider",
        "--device",
        "--session-name",
        "--color-scheme",
        "--download-path",
        "--max-output",
        "--max-sessions",
        "--allowed-domains",
        "--capture",
        "--action-policy",
        "--confirm-actions",
        "--engine",
        "--input-mode",
        "--screenshot-dir",
        "--screenshot-quality",
        "--screenshot-format",
        "--idle-timeout",
        "--ca-cert",
        "--model",
    ];
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            break;
        }
        if args[i] == "--config" {
            return Some(args.get(i + 1).cloned());
        }
        if FLAGS_WITH_VALUE.contains(&args[i].as_str()) {
            i += 1;
        }
        i += 1;
    }
    None
}

/// Load trusted configuration and allowed preferences from the automatic project file.
pub fn load_config(args: &[String]) -> Result<Config, String> {
    let explicit = extract_config_path(args)
        .map(|p| ("--config", p))
        .or_else(|| {
            env::var("AGENT_BROWSER_CONFIG")
                .ok()
                .map(|p| ("AGENT_BROWSER_CONFIG", Some(p)))
        });

    if let Some((source, maybe_path)) = explicit {
        let path_str = maybe_path.ok_or_else(|| format!("{} requires a file path", source))?;
        let path = PathBuf::from(&path_str);
        if !path.exists() {
            return Err(format!("config file not found: {}", path_str));
        }
        check_security_config(&path)?;
        return read_config_file(&path, false)
            .ok_or_else(|| format!("failed to load config from {}", path_str));
    }

    let user_config_path = std::env::home_dir().map(|d| d.join(CONFIG_DIR).join(CONFIG_FILENAME));
    if let Some(path) = user_config_path.as_deref() {
        check_security_config(path)?;
    }
    let user_config = user_config_path
        .and_then(|p| read_config_file(&p, false))
        .unwrap_or_default();

    let project_config = read_config_file(Path::new(PROJECT_CONFIG_FILENAME), true);

    Ok(match project_config {
        Some(project) => user_config.merge(project),
        None => user_config,
    })
}

#[cfg_attr(test, derive(Debug))]
pub struct Flags {
    pub json: bool,
    pub headed: bool,
    pub debug: bool,
    pub session: String,
    pub session_source: &'static str,
    pub restore: Option<String>,
    pub restore_save: Option<String>,
    pub restore_check_url: Option<String>,
    pub restore_check_text: Option<String>,
    pub restore_check_fn: Option<String>,
    pub namespace: Option<String>,
    pub restore_uses_session: bool,
    pub headers: Option<String>,
    pub executable_path: Option<String>,
    pub cdp: Option<String>,
    /// JSON object of WebSocket headers for `--cdp` connect (e.g. Authorization).
    /// Distinct from page/origin `--headers`.
    pub cdp_headers: Option<String>,
    /// JSON object of protocol capabilities for an attached endpoint.
    pub capabilities: Option<String>,
    pub extensions: Vec<String>,
    pub init_scripts: Vec<String>,
    pub enable: Vec<String>,
    pub profile: Option<String>,
    pub state: Option<String>,
    pub proxy: Option<crate::session_settings::ParsedProxy>,
    pub proxy_bypass: Option<String>,
    pub args: Option<String>,
    pub user_agent: Option<String>,
    pub provider: Option<String>,
    pub ignore_https_errors: bool,
    pub ca_cert: Option<String>,
    pub clear_ca_cert: bool,
    pub use_system_ca: bool,
    pub allow_file_access: bool,
    pub hide_scrollbars: bool,
    pub webgpu: bool,
    pub smooth_scrolling: bool,
    pub no_webmcp: bool,
    /// Env-only (AGENT_BROWSER_NO_XVFB): disable automatic Xvfb for headed
    /// launches on displayless Linux hosts.
    pub no_xvfb: bool,
    /// AGENT_BROWSER_NO_XVFB is set, to any value, so an off value can be sent.
    pub no_xvfb_set: bool,
    pub device: Option<String>,
    pub auto_connect: bool,
    pub pin_tab: bool,
    pub session_name: Option<String>,
    pub annotate: bool,
    pub color_scheme: Option<String>,
    pub download_path: Option<String>,
    pub content_boundaries: bool,
    pub observe: bool,
    pub max_output: Option<usize>,
    /// Resolved ceiling for this invocation: flag over env over config.
    /// `Some(0)` means explicitly unlimited, `None` means unset.
    pub max_sessions: Option<usize>,
    pub allowed_domains: Option<Vec<String>>,
    pub capture: Option<Vec<String>>,
    /// AGENT_BROWSER_FLOW_AUTO, kept as typed: resolved flags are rebuilt for
    /// every command, so a running session can be opted out or narrowed
    /// without closing it.
    pub flow_auto: Option<String>,
    pub action_policy: Option<String>,
    pub confirm_actions: Option<String>,
    pub confirm_interactive: bool,
    pub engine: Option<String>,
    pub screenshot_dir: Option<String>,
    pub screenshot_quality: Option<u32>,
    pub screenshot_format: Option<String>,
    pub idle_timeout: Option<String>, // Canonical milliseconds string for AGENT_BROWSER_IDLE_TIMEOUT_MS
    pub default_timeout: Option<u64>, // AGENT_BROWSER_DEFAULT_TIMEOUT in ms
    pub background: Option<bool>,
    pub no_auto_dialog: bool,
    /// `--relaunch`: relaunch the session's browser even when no setting changed.
    pub relaunch: bool,
    pub model: Option<String>,
    pub plugins: Vec<PluginConfig>,
    pub verbose: bool,
    pub quiet: bool,
    /// Session input behavior selected with `--input-mode`.
    pub input_mode: String,

    // Track which launch-time options were explicitly passed via CLI
    // (as opposed to being set only via environment variables)
    pub cli_executable_path: bool,
    pub cli_extensions: bool,
    pub cli_profile: bool,
    pub cli_state: bool,
    pub cli_proxy: bool,
    pub cli_ca_cert: bool,
    pub cli_use_system_ca: bool,
    pub cli_allow_file_access: bool,
    pub cli_hide_scrollbars: bool,
    pub cli_annotate: bool,
    pub cli_download_path: bool,
    pub cli_headed: bool,
    pub cli_webgpu: bool,
    pub cli_smooth_scrolling: bool,
    pub cli_no_webmcp: bool,
    /// True when `--auto-connect` was passed on the command line.
    pub cli_auto_connect: bool,
    /// True when `--cdp`, `--cdp-headers` or `--provider` was passed on the command line.
    /// Without it the value came from the environment or config and is only a
    /// session default.
    pub cli_cdp: bool,
    pub cli_cdp_headers: bool,
    /// True when `--capabilities` was passed on the command line.
    pub cli_capabilities: bool,
    /// The endpoint the environment or config names, kept when `--cdp`
    /// replaces `cdp`. Headers from the same sources belong to it.
    pub default_cdp: Option<String>,
    /// The provider the environment or config names, kept when `-p`/`--provider`
    /// replaces `provider`. Ambient capabilities belong to it.
    pub default_provider: Option<String>,
    pub cli_provider: bool,
    /// True when `--no-auto-connect` (or `--auto-connect false`) was passed:
    /// the session returns to a local launch, unless an env or config target
    /// then applies to it as the session default.
    pub no_auto_connect: bool,
    /// True when --pin-tab / --no-pin-tab was passed on the command line, so
    /// an explicit disable can be sent to the daemon (a bare `pin_tab: false`
    /// just means "absent" and must not override a sticky pin).
    pub cli_pin_tab: bool,
    /// True when `--input-mode` was explicitly passed, including `instant`.
    pub cli_input_mode: bool,
}

impl Flags {
    /// The endpoint the environment or config names, whether or not `--cdp`
    /// replaced it.
    pub fn default_endpoint(&self) -> Option<&str> {
        let value = if self.cli_cdp {
            self.default_cdp.as_deref()
        } else {
            self.cdp.as_deref()
        };
        value.map(str::trim).filter(|v| !v.is_empty())
    }

    /// Whether `--cdp-headers` values from the environment or config may go to
    /// `endpoint`. They belong to the endpoint those sources name; with none
    /// named they go with whichever endpoint the command names.
    pub fn default_headers_fit(&self, endpoint: &str) -> bool {
        self.default_endpoint()
            .is_none_or(|default| default == endpoint.trim())
    }

    /// Whether explicit CLI `--cdp-headers` overrides the HTTP `Host` header,
    /// which could route ambient credentials to a different virtual host.
    pub fn cli_headers_override_host(&self) -> bool {
        if !self.cli_cdp_headers {
            return false;
        }
        let Some(raw) = self.cdp_headers.as_deref() else {
            return false;
        };
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| {
                v.as_object()
                    .map(|map| map.keys().any(|k| k.eq_ignore_ascii_case("host")))
            })
            .unwrap_or(false)
    }

    /// The provider the environment or config names, whether or not `-p`/`--provider`
    /// replaced it.
    pub fn default_provider(&self) -> Option<&str> {
        let value = if self.cli_provider {
            self.default_provider.as_deref()
        } else {
            self.provider.as_deref()
        };
        value.map(str::trim).filter(|v| !v.is_empty())
    }

    /// Whether ambient `--capabilities` from the environment or config may go
    /// to `provider`. Ambient values bind only when that provider is the effective
    /// default destination (no default `--cdp` endpoint takes precedence) and
    /// caller-supplied `--cdp-headers` does not override `Host`.
    pub fn default_provider_capabilities_fit(&self, provider: &str) -> bool {
        self.default_endpoint().is_none()
            && !self.cli_headers_override_host()
            && self
                .default_provider()
                .is_some_and(|default| default == provider.trim())
    }

    /// Whether ambient `--capabilities` from the environment or config may go
    /// to `endpoint`. Capabilities can carry vendor credentials, so ambient
    /// values only bind to the configured default endpoint and are withheld
    /// when caller-supplied `--cdp-headers` overrides `Host`.
    pub fn default_capabilities_fit(&self, endpoint: &str) -> bool {
        !self.cli_headers_override_host()
            && self
                .default_endpoint()
                .is_some_and(|default| default == endpoint.trim())
    }
}

fn resolve_proxy(
    explicit: Option<&str>,
    configured: Option<&str>,
) -> Option<crate::session_settings::ParsedProxy> {
    use crate::session_settings::parse_proxy;

    let configured = configured.map(parse_proxy);
    let explicit = explicit.map(parse_proxy);
    let accepts_separate_credentials = configured.as_ref().is_some_and(|default| {
        explicit
            .as_ref()
            .is_none_or(|proxy| proxy.server == default.server)
    });
    let mut proxy = explicit.or(configured).or_else(|| {
        [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ]
        .iter()
        .find_map(|name| env::var(name).ok())
        .as_deref()
        .map(parse_proxy)
    })?;
    if accepts_separate_credentials && proxy.username.is_none() && proxy.password.is_none() {
        proxy.username = env::var("AGENT_BROWSER_PROXY_USERNAME").ok();
        proxy.password = env::var("AGENT_BROWSER_PROXY_PASSWORD").ok();
    }
    Some(proxy)
}

pub fn parse_flags(args: &[String]) -> Flags {
    try_parse_flags(args).unwrap_or_else(|e| {
        eprintln!("{} {}", color::warning_indicator(), e);
        std::process::exit(1);
    })
}

/// Parse flags and return errors when the selected config cannot be loaded.
pub fn try_parse_flags(args: &[String]) -> Result<Flags, String> {
    let config = load_config(args)?;

    let extensions_env = env::var("AGENT_BROWSER_EXTENSIONS")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let extensions = if !extensions_env.is_empty() {
        extensions_env
    } else {
        config.extensions.unwrap_or_default()
    };

    let init_scripts_env = env::var("AGENT_BROWSER_INIT_SCRIPTS")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let init_scripts = if !init_scripts_env.is_empty() {
        init_scripts_env
    } else {
        config.init_scripts.unwrap_or_default()
    };

    let enable_env = env::var("AGENT_BROWSER_ENABLE")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let enable = if !enable_env.is_empty() {
        enable_env
    } else {
        config.enable.unwrap_or_default()
    };

    let plugins = env::var("AGENT_BROWSER_PLUGINS")
        .ok()
        .and_then(
            |raw| match serde_json::from_str::<Vec<PluginConfig>>(&raw) {
                Ok(plugins) => Some(plugins),
                Err(e) => {
                    eprintln!(
                        "{} invalid AGENT_BROWSER_PLUGINS value: {}",
                        color::warning_indicator(),
                        e
                    );
                    None
                }
            },
        )
        .unwrap_or_else(|| config.plugins.unwrap_or_default());

    let (ca_cert, clear_ca_cert) = resolve_ca_cert(
        config.ca_cert,
        config.clear_ca_cert,
        env::var("AGENT_BROWSER_CA_CERT").ok(),
        env_var_bool("AGENT_BROWSER_CLEAR_CA_CERT"),
    );

    let session_env = env::var("AGENT_BROWSER_SESSION").ok();
    let session_source = if session_env.is_some() {
        "AGENT_BROWSER_SESSION"
    } else if config.session.is_some() {
        "config session"
    } else {
        "default"
    };
    let configured_proxy = env::var("AGENT_BROWSER_PROXY").ok().or(config.proxy);
    let mut explicit_proxy = None;
    let mut flags = Flags {
        json: env_var_is_truthy("AGENT_BROWSER_JSON") || config.json.unwrap_or(false),
        headed: env_var_is_truthy("AGENT_BROWSER_HEADED") || config.headed.unwrap_or(false),
        debug: env_var_is_truthy("AGENT_BROWSER_DEBUG") || config.debug.unwrap_or(false),
        session: session_env
            .or(config.session)
            .unwrap_or_else(|| "default".to_string()),
        session_source,
        restore: env::var("AGENT_BROWSER_RESTORE").ok().or(config.restore),
        restore_save: env::var("AGENT_BROWSER_RESTORE_SAVE")
            .ok()
            .or(config.restore_save),
        restore_check_url: env::var("AGENT_BROWSER_RESTORE_CHECK_URL")
            .ok()
            .or(config.restore_check_url),
        restore_check_text: env::var("AGENT_BROWSER_RESTORE_CHECK_TEXT")
            .ok()
            .or(config.restore_check_text),
        restore_check_fn: env::var("AGENT_BROWSER_RESTORE_CHECK_FN")
            .ok()
            .or(config.restore_check_fn),
        namespace: env::var("AGENT_BROWSER_NAMESPACE")
            .ok()
            .or(config.namespace),
        restore_uses_session: false,
        headers: config.headers,
        executable_path: env::var("AGENT_BROWSER_EXECUTABLE_PATH")
            .ok()
            .or(config.executable_path),
        cdp: env::var("AGENT_BROWSER_CDP").ok().or(config.cdp),
        cdp_headers: env::var("AGENT_BROWSER_CDP_HEADERS")
            .ok()
            .or(config.cdp_headers),
        capabilities: env::var("AGENT_BROWSER_CAPABILITIES")
            .ok()
            .or(config.capabilities),
        extensions,
        init_scripts,
        enable,
        profile: env::var("AGENT_BROWSER_PROFILE").ok().or(config.profile),
        state: env::var("AGENT_BROWSER_STATE").ok().or(config.state),
        proxy: None,
        proxy_bypass: env::var("AGENT_BROWSER_PROXY_BYPASS")
            .ok()
            .or(config.proxy_bypass)
            .or_else(|| env::var("NO_PROXY").ok())
            .or_else(|| env::var("no_proxy").ok()),
        args: env::var("AGENT_BROWSER_ARGS").ok().or(config.args),
        user_agent: env::var("AGENT_BROWSER_USER_AGENT")
            .ok()
            .or(config.user_agent),
        provider: env::var("AGENT_BROWSER_PROVIDER").ok().or(config.provider),
        ignore_https_errors: env_var_is_truthy("AGENT_BROWSER_IGNORE_HTTPS_ERRORS")
            || config.ignore_https_errors.unwrap_or(false),
        ca_cert,
        clear_ca_cert,
        use_system_ca: env_var_bool("AGENT_BROWSER_USE_SYSTEM_CA")
            .or(config.use_system_ca)
            .unwrap_or(false),
        allow_file_access: env_var_is_truthy("AGENT_BROWSER_ALLOW_FILE_ACCESS")
            || config.allow_file_access.unwrap_or(false),
        hide_scrollbars: env_var_bool("AGENT_BROWSER_HIDE_SCROLLBARS")
            .or(config.hide_scrollbars)
            .unwrap_or(true),
        webgpu: env_var_is_truthy("AGENT_BROWSER_WEBGPU") || config.webgpu.unwrap_or(false),
        smooth_scrolling: env_var_bool("AGENT_BROWSER_SMOOTH_SCROLLING")
            .or(config.smooth_scrolling)
            .unwrap_or(false),
        no_webmcp: env_var_is_truthy("AGENT_BROWSER_NO_WEBMCP")
            || config.no_webmcp.unwrap_or(false),
        no_xvfb: env_var_is_truthy("AGENT_BROWSER_NO_XVFB"),
        no_xvfb_set: env::var_os("AGENT_BROWSER_NO_XVFB").is_some(),
        device: env::var("AGENT_BROWSER_IOS_DEVICE").ok().or(config.device),
        auto_connect: env_var_is_truthy("AGENT_BROWSER_AUTO_CONNECT")
            || config.auto_connect.unwrap_or(false),
        pin_tab: env_var_is_truthy("AGENT_BROWSER_PIN_TAB") || config.pin_tab.unwrap_or(false),
        session_name: env::var("AGENT_BROWSER_SESSION_NAME")
            .ok()
            .or(config.session_name),
        annotate: env_var_is_truthy("AGENT_BROWSER_ANNOTATE") || config.annotate.unwrap_or(false),
        color_scheme: env::var("AGENT_BROWSER_COLOR_SCHEME")
            .ok()
            .or(config.color_scheme),
        download_path: env::var("AGENT_BROWSER_DOWNLOAD_PATH")
            .ok()
            .or(config.download_path),
        content_boundaries: env_var_is_truthy("AGENT_BROWSER_CONTENT_BOUNDARIES")
            || config.content_boundaries.unwrap_or(false),
        observe: env_var_is_truthy("AGENT_BROWSER_OBSERVE") || config.observe.unwrap_or(false),
        max_output: env::var("AGENT_BROWSER_MAX_OUTPUT")
            .ok()
            .and_then(|value| parse_max_output_value(&value, "AGENT_BROWSER_MAX_OUTPUT"))
            .or(config.max_output),
        max_sessions: env::var(crate::admission::MAX_SESSIONS_ENV)
            .ok()
            .and_then(|value| parse_max_sessions_value(&value, crate::admission::MAX_SESSIONS_ENV))
            .or(config.max_sessions),
        allowed_domains: env::var("AGENT_BROWSER_ALLOWED_DOMAINS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(|d| d.trim().to_lowercase())
                    .filter(|d| !d.is_empty())
                    .collect()
            })
            .or(config.allowed_domains),
        capture: env::var("AGENT_BROWSER_CAPTURE")
            .ok()
            .map(|s| split_list(&s))
            .or(config.capture),
        flow_auto: env::var("AGENT_BROWSER_FLOW_AUTO").ok(),
        action_policy: env::var("AGENT_BROWSER_ACTION_POLICY")
            .ok()
            .or(config.action_policy),
        confirm_actions: env::var("AGENT_BROWSER_CONFIRM_ACTIONS")
            .ok()
            .or(config.confirm_actions),
        confirm_interactive: env_var_is_truthy("AGENT_BROWSER_CONFIRM_INTERACTIVE")
            || config.confirm_interactive.unwrap_or(false),
        engine: env::var("AGENT_BROWSER_ENGINE").ok().or(config.engine),
        screenshot_dir: env::var("AGENT_BROWSER_SCREENSHOT_DIR")
            .ok()
            .or(config.screenshot_dir),
        screenshot_quality: env::var("AGENT_BROWSER_SCREENSHOT_QUALITY")
            .ok()
            .and_then(|s| s.parse().ok())
            .or(config.screenshot_quality),
        screenshot_format: env::var("AGENT_BROWSER_SCREENSHOT_FORMAT")
            .ok()
            .or(config.screenshot_format)
            .filter(|s| s == "png" || s == "jpeg"),
        idle_timeout: parse_idle_timeout_value(
            env::var("AGENT_BROWSER_IDLE_TIMEOUT_MS").ok(),
            "AGENT_BROWSER_IDLE_TIMEOUT_MS",
        )
        .or(config.idle_timeout),
        default_timeout: env::var("AGENT_BROWSER_DEFAULT_TIMEOUT")
            .ok()
            .and_then(|s| s.parse::<u64>().ok()),
        background: env_var_bool("AGENT_BROWSER_BACKGROUND").or(config.background),
        no_auto_dialog: env_var_is_truthy("AGENT_BROWSER_NO_AUTO_DIALOG")
            || config.no_auto_dialog.unwrap_or(false),
        relaunch: false,
        model: env::var("AI_GATEWAY_MODEL").ok().or(config.model),
        plugins,
        verbose: false,
        quiet: false,
        input_mode: "instant".to_string(),
        cli_executable_path: false,
        cli_extensions: false,
        cli_profile: false,
        cli_state: false,
        cli_proxy: false,
        cli_ca_cert: false,
        cli_use_system_ca: false,
        cli_allow_file_access: false,
        cli_hide_scrollbars: false,
        cli_annotate: false,
        cli_download_path: false,
        cli_headed: false,
        cli_webgpu: false,
        cli_smooth_scrolling: false,
        cli_no_webmcp: false,
        cli_auto_connect: false,
        cli_cdp: false,
        cli_cdp_headers: false,
        cli_capabilities: false,
        default_cdp: None,
        default_provider: None,
        cli_provider: false,
        no_auto_connect: false,
        cli_pin_tab: false,
        cli_input_mode: false,
    };

    let mut i = 0;
    let mut seen_command = false;
    let mut wait_command_seen = false;
    let mut plugin_command_seen = false;
    let mut plugin_subcommand_seen = false;
    let mut plugin_owns_capabilities = false;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if plugin_command_seen && !plugin_subcommand_seen && !arg.starts_with('-') {
            plugin_subcommand_seen = true;
            plugin_owns_capabilities = owns_plugin_capabilities(arg);
        } else if !arg.starts_with('-') && looks_like_command(arg) {
            if !seen_command {
                wait_command_seen = arg == "wait";
                plugin_command_seen = is_plugin_command(arg);
            }
            seen_command = true;
        }
        match arg {
            s if s.starts_with("--restore=") => {
                let value = s.strip_prefix("--restore=").unwrap_or(s);
                if value.is_empty() {
                    flags.restore_uses_session = true;
                } else {
                    flags.restore = Some(value.to_string());
                    flags.restore_uses_session = false;
                }
            }
            "--json" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.json = val;
                if consumed {
                    i += 1;
                }
            }
            "--headed" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.headed = val;
                flags.cli_headed = true;
                if consumed {
                    i += 1;
                }
            }
            "--webgpu" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.webgpu = val;
                flags.cli_webgpu = true;
                if consumed {
                    i += 1;
                }
            }
            "--smooth-scrolling" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.smooth_scrolling = val;
                flags.cli_smooth_scrolling = true;
                if consumed {
                    i += 1;
                }
            }
            "--no-webmcp" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.no_webmcp = val;
                flags.cli_no_webmcp = true;
                if consumed {
                    i += 1;
                }
            }
            "--debug" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.debug = val;
                if consumed {
                    i += 1;
                }
            }
            "--session" => {
                if let Some(s) = args.get(i + 1) {
                    flags.session = s.clone();
                    flags.session_source = "--session";
                    i += 1;
                }
            }
            "--restore" => {
                let next = args.get(i + 1);
                if seen_command {
                    flags.restore_uses_session = true;
                } else if let Some(s) = next {
                    if !s.starts_with('-') && !looks_like_command(s) {
                        flags.restore = Some(s.clone());
                        flags.restore_uses_session = false;
                        i += 1;
                    } else {
                        flags.restore_uses_session = true;
                    }
                } else {
                    flags.restore_uses_session = true;
                }
            }
            "--restore-save" => {
                if let Some(s) = args.get(i + 1) {
                    flags.restore_save = Some(s.clone());
                    i += 1;
                }
            }
            "--restore-check-url" => {
                if let Some(s) = args.get(i + 1) {
                    flags.restore_check_url = Some(s.clone());
                    i += 1;
                }
            }
            "--restore-check-text" => {
                if let Some(s) = args.get(i + 1) {
                    flags.restore_check_text = Some(s.clone());
                    i += 1;
                }
            }
            "--restore-check-fn" => {
                if let Some(s) = args.get(i + 1) {
                    flags.restore_check_fn = Some(s.clone());
                    i += 1;
                }
            }
            "--namespace" => {
                if let Some(s) = args.get(i + 1) {
                    flags.namespace = Some(s.clone());
                    i += 1;
                }
            }
            "--idle-timeout" => {
                if let Some(s) = args.get(i + 1) {
                    match parse_idle_timeout(s) {
                        Ok(ms) => flags.idle_timeout = Some(ms),
                        Err(e) => eprintln!(
                            "{} Invalid --idle-timeout: {}",
                            color::warning_indicator(),
                            e
                        ),
                    }
                    i += 1;
                }
            }
            "--headers" => {
                if let Some(h) = args.get(i + 1) {
                    flags.headers = Some(h.clone());
                    i += 1;
                }
            }
            "--executable-path" => {
                if let Some(s) = args.get(i + 1) {
                    flags.executable_path = Some(s.clone());
                    flags.cli_executable_path = true;
                    i += 1;
                }
            }
            "--extension" => {
                if let Some(s) = args.get(i + 1) {
                    flags.extensions.push(s.clone());
                    flags.cli_extensions = true;
                    i += 1;
                }
            }
            "--init-script" => {
                if let Some(s) = args.get(i + 1) {
                    flags.init_scripts.push(s.clone());
                    i += 1;
                }
            }
            "--enable" => {
                if let Some(s) = args.get(i + 1) {
                    // Allow either repeated --enable foo --enable bar, or
                    // a single --enable foo,bar comma-list for convenience.
                    for item in s.split(',') {
                        let trimmed = item.trim();
                        if !trimmed.is_empty() {
                            flags.enable.push(trimmed.to_string());
                        }
                    }
                    i += 1;
                }
            }
            "--cdp" => {
                if let Some(s) = args.get(i + 1) {
                    if !flags.cli_cdp {
                        flags.default_cdp = flags.cdp.clone();
                    }
                    flags.cdp = Some(s.clone());
                    flags.cli_cdp = true;
                    i += 1;
                }
            }
            "--cdp-headers" => {
                if let Some(h) = args.get(i + 1) {
                    flags.cdp_headers = Some(h.clone());
                    flags.cli_cdp_headers = true;
                    i += 1;
                }
            }
            s if s.starts_with("--cdp-headers=") => {
                if let Some(h) = s.strip_prefix("--cdp-headers=") {
                    flags.cdp_headers = Some(h.to_string());
                    flags.cli_cdp_headers = true;
                }
            }
            // `plugin add --capabilities` names the capabilities of the plugin
            // being added, so that subcommand keeps it rather than the global
            // launch flag that parses it here.
            "--capabilities" if !plugin_owns_capabilities => {
                if let Some(c) = args.get(i + 1) {
                    flags.capabilities = Some(c.clone());
                    flags.cli_capabilities = true;
                    i += 1;
                }
            }
            s if !plugin_owns_capabilities && s.starts_with("--capabilities=") => {
                if let Some(c) = s.strip_prefix("--capabilities=") {
                    flags.capabilities = Some(c.to_string());
                    flags.cli_capabilities = true;
                }
            }
            "--profile" => {
                if let Some(s) = args.get(i + 1) {
                    flags.profile = Some(s.clone());
                    flags.cli_profile = true;
                    i += 1;
                }
            }
            "--state" => {
                if !wait_command_seen {
                    if let Some(s) = args.get(i + 1) {
                        flags.state = Some(s.clone());
                        flags.cli_state = true;
                        i += 1;
                    }
                }
            }
            "--proxy" => {
                if let Some(p) = args.get(i + 1) {
                    explicit_proxy = Some(p.clone());
                    flags.cli_proxy = true;
                    i += 1;
                }
            }
            "--proxy-bypass" => {
                if let Some(s) = args.get(i + 1) {
                    flags.proxy_bypass = Some(s.clone());
                    i += 1;
                }
            }
            "--args" => {
                if let Some(s) = args.get(i + 1) {
                    flags.args = Some(s.clone());
                    i += 1;
                }
            }
            "--user-agent" => {
                if let Some(s) = args.get(i + 1) {
                    flags.user_agent = Some(s.clone());
                    i += 1;
                }
            }
            "-p" | "--provider" => {
                if let Some(p) = args.get(i + 1) {
                    if !flags.cli_provider {
                        flags.default_provider = flags.provider.clone();
                    }
                    flags.provider = Some(p.clone());
                    flags.cli_provider = true;
                    i += 1;
                }
            }
            "--ignore-https-errors" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.ignore_https_errors = val;
                if consumed {
                    i += 1;
                }
            }
            "--ca-cert" => {
                if let Some(s) = args.get(i + 1) {
                    flags.ca_cert = Some(s.clone());
                    flags.clear_ca_cert = false;
                    flags.cli_ca_cert = true;
                    i += 1;
                }
            }
            "--no-ca-cert" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.clear_ca_cert = val;
                if val {
                    flags.ca_cert = None;
                }
                flags.cli_ca_cert = true;
                if consumed {
                    i += 1;
                }
            }
            "--use-system-ca" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.use_system_ca = val;
                flags.cli_use_system_ca = true;
                if consumed {
                    i += 1;
                }
            }
            "--allow-file-access" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.allow_file_access = val;
                flags.cli_allow_file_access = true;
                if consumed {
                    i += 1;
                }
            }
            "--hide-scrollbars" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.hide_scrollbars = val;
                flags.cli_hide_scrollbars = true;
                if consumed {
                    i += 1;
                }
            }
            "--device" => {
                if let Some(d) = args.get(i + 1) {
                    flags.device = Some(d.clone());
                    i += 1;
                }
            }
            "--auto-connect" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.auto_connect = val;
                if val {
                    flags.cli_auto_connect = true;
                } else {
                    flags.no_auto_connect = true;
                }
                if consumed {
                    i += 1;
                }
            }
            "--no-auto-connect" => {
                let (val, consumed) = parse_bool_arg(args, i);
                if val {
                    flags.auto_connect = false;
                    flags.no_auto_connect = true;
                }
                if consumed {
                    i += 1;
                }
            }
            "--pin-tab" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.pin_tab = val;
                flags.cli_pin_tab = true;
                if consumed {
                    i += 1;
                }
            }
            "--no-pin-tab" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.pin_tab = !val;
                flags.cli_pin_tab = true;
                if consumed {
                    i += 1;
                }
            }
            "--session-name" => {
                if let Some(s) = args.get(i + 1) {
                    flags.session_name = Some(s.clone());
                    i += 1;
                }
            }
            "--annotate" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.annotate = val;
                flags.cli_annotate = true;
                if consumed {
                    i += 1;
                }
            }
            "--color-scheme" => {
                if let Some(s) = args.get(i + 1) {
                    flags.color_scheme = Some(s.clone());
                    i += 1;
                }
            }
            "--download-path" => {
                if let Some(s) = args.get(i + 1) {
                    flags.download_path = Some(s.clone());
                    flags.cli_download_path = true;
                    i += 1;
                }
            }
            "--content-boundaries" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.content_boundaries = val;
                if consumed {
                    i += 1;
                }
            }
            "--observe" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.observe = val;
                if consumed {
                    i += 1;
                }
            }
            s if s.starts_with("--observe=") => {
                flags.observe = match s.strip_prefix("--observe=").unwrap_or_default() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(INVALID_OBSERVE_VALUE.to_string()),
                };
            }
            "--max-output" => {
                if let Some(s) = args.get(i + 1) {
                    if let Some(n) = parse_max_output_value(s, "--max-output") {
                        flags.max_output = Some(n);
                    }
                    i += 1;
                }
            }
            "--max-sessions" => {
                if let Some(s) = args.get(i + 1) {
                    if let Some(n) = parse_max_sessions_value(s, "--max-sessions") {
                        flags.max_sessions = Some(n);
                    }
                    i += 1;
                }
            }
            "--allowed-domains" => {
                let s = args.get(i + 1).ok_or(MISSING_ALLOWED_DOMAINS_VALUE)?;
                flags.allowed_domains = Some(
                    s.split(',')
                        .map(|d| d.trim().to_lowercase())
                        .filter(|d| !d.is_empty())
                        .collect(),
                );
                i += 1;
            }
            "--capture" => {
                if let Some(s) = args.get(i + 1) {
                    flags.capture = Some(split_list(s));
                    i += 1;
                }
            }
            "--action-policy" => {
                let s = args.get(i + 1).ok_or("--action-policy needs a value")?;
                flags.action_policy = Some(s.clone());
                i += 1;
            }
            "--confirm-actions" => {
                let s = args.get(i + 1).ok_or("--confirm-actions needs a value")?;
                flags.confirm_actions = Some(s.clone());
                i += 1;
            }
            "--confirm-interactive" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.confirm_interactive = val;
                if consumed {
                    i += 1;
                }
            }
            "--engine" => {
                if let Some(s) = args.get(i + 1) {
                    flags.engine = Some(s.clone());
                    i += 1;
                }
            }
            "--input-mode" => {
                if let Some(s) = args.get(i + 1) {
                    if matches!(s.as_str(), "instant" | "smooth" | "human") {
                        flags.input_mode = s.clone();
                        flags.cli_input_mode = true;
                    } else {
                        eprintln!(
                            "{} --input-mode must be instant, smooth, or human, got '{}'",
                            color::warning_indicator(),
                            s
                        );
                    }
                    i += 1;
                }
            }
            "--screenshot-dir" => {
                if let Some(s) = args.get(i + 1) {
                    flags.screenshot_dir = Some(s.clone());
                    i += 1;
                }
            }
            "--screenshot-quality" => {
                if let Some(s) = args.get(i + 1) {
                    if let Ok(n) = s.parse::<u32>() {
                        if n <= 100 {
                            flags.screenshot_quality = Some(n);
                        } else {
                            eprintln!(
                                "{} --screenshot-quality must be 0-100, got {}",
                                color::warning_indicator(),
                                n
                            );
                        }
                    }
                    i += 1;
                }
            }
            "--screenshot-format" => {
                if let Some(s) = args.get(i + 1) {
                    if s == "png" || s == "jpeg" {
                        flags.screenshot_format = Some(s.clone());
                    } else {
                        eprintln!(
                            "{} --screenshot-format must be png or jpeg, got '{}'",
                            color::warning_indicator(),
                            s
                        );
                    }
                    i += 1;
                }
            }
            s if s.starts_with("--background=") => {
                flags.background =
                    Some(match s.strip_prefix("--background=").unwrap_or_default() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(INVALID_BACKGROUND_VALUE.to_string()),
                    });
            }
            "--background" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.background = Some(val);
                i += usize::from(consumed);
            }
            "--no-auto-dialog" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.no_auto_dialog = val;
                if consumed {
                    i += 1;
                }
            }
            "--relaunch" => {
                let (val, consumed) = parse_bool_arg(args, i);
                flags.relaunch = val;
                if consumed {
                    i += 1;
                }
            }
            "--model" => {
                if let Some(s) = args.get(i + 1) {
                    flags.model = Some(s.clone());
                    i += 1;
                }
            }
            "-v" | "--verbose" => {
                flags.verbose = true;
            }
            "-q" | "--quiet" => {
                flags.quiet = true;
            }
            "--config" => {
                // Already handled by load_config(); skip the value
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    flags.proxy = resolve_proxy(explicit_proxy.as_deref(), configured_proxy.as_deref());

    // The policy is stored with the session and read again by later daemons,
    // which start in whatever directory their command ran from.
    if let (Some(path), Ok(cwd)) = (flags.action_policy.as_mut(), env::current_dir()) {
        *path = absolute_policy_path(path, &cwd).map_err(|e| format!("--action-policy: {}", e))?;
    }
    Ok(flags)
}

/// `path` made absolute against `cwd`; a blank value (a reset) is left alone.
/// A result that is not valid UTF-8 is an error: storing a lossy path would
/// point nowhere and the policy would deny every action.
pub(crate) fn absolute_policy_path(path: &str, cwd: &std::path::Path) -> Result<String, String> {
    if path.trim().is_empty() {
        return Ok(path.to_string());
    }
    let joined = cwd.join(path);
    joined.to_str().map(str::to_string).ok_or_else(|| {
        format!(
            "the policy path {} must be valid UTF-8; pass an absolute path to a file whose directories are valid UTF-8",
            joined.display()
        )
    })
}

fn looks_like_command(value: &str) -> bool {
    crate::commands::is_top_level_command(value)
}

/// Top-level commands that dispatch to the plugin subcommands.
fn is_plugin_command(value: &str) -> bool {
    matches!(value, "plugin" | "plugins")
}

/// Plugin subcommands that parse their own `--capabilities`.
fn owns_plugin_capabilities(value: &str) -> bool {
    matches!(value, "add" | "install")
}

/// Return arguments before the end-of-options marker.
pub fn before_end_of_options(args: &[String]) -> &[String] {
    &args[..args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len())]
}

// Boolean flags that optionally take true/false
pub(crate) const GLOBAL_BOOL_FLAGS: &[&str] = &[
    "--json",
    "--headed",
    "--webgpu",
    "--smooth-scrolling",
    "--no-webmcp",
    "--debug",
    "--ignore-https-errors",
    "--allow-file-access",
    "--hide-scrollbars",
    "--auto-connect",
    "--no-auto-connect",
    "--pin-tab",
    "--no-pin-tab",
    "--no-ca-cert",
    "--use-system-ca",
    "--annotate",
    "--content-boundaries",
    "--observe",
    "--confirm-interactive",
    "--background",
    "--no-auto-dialog",
    "--relaunch",
    "-v",
    "--verbose",
    "-q",
    "--quiet",
    // doctor-specific flags; harmless on other commands (ignored)
    "--offline",
    "--quick",
    "--fix",
];

// Global flags that always take a value (need to skip the next arg too)
pub(crate) const GLOBAL_FLAGS_WITH_VALUE: &[&str] = &[
    "--session",
    "--restore-save",
    "--restore-check-url",
    "--restore-check-text",
    "--restore-check-fn",
    "--namespace",
    "--headers",
    "--executable-path",
    "--cdp",
    "--cdp-headers",
    "--capabilities",
    "--extension",
    "--init-script",
    "--enable",
    "--profile",
    "--state",
    "--proxy",
    "--proxy-bypass",
    "--args",
    "--user-agent",
    "-p",
    "--provider",
    "--device",
    "--session-name",
    "--color-scheme",
    "--download-path",
    "--max-output",
    "--max-sessions",
    "--allowed-domains",
    "--capture",
    "--action-policy",
    "--confirm-actions",
    "--config",
    "--engine",
    "--input-mode",
    "--screenshot-dir",
    "--screenshot-quality",
    "--screenshot-format",
    "--idle-timeout",
    "--ca-cert",
    "--model",
];

pub fn clean_args(args: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    let mut skip_next = false;

    let mut i = 0;
    let mut seen_command = false;
    let mut wait_command_seen = false;
    let mut plugin_command_seen = false;
    let mut plugin_subcommand_seen = false;
    let mut plugin_owns_capabilities = false;
    while i < args.len() {
        let arg = &args[i];
        if skip_next {
            skip_next = false;
            i += 1;
            continue;
        }
        if arg == "--" {
            result.extend_from_slice(&args[i..]);
            break;
        }
        if arg.starts_with("--restore=") || arg.starts_with("--cdp-headers=") {
            i += 1;
            continue;
        }
        // `plugin add --capabilities` consumes the flag itself.
        if arg.starts_with("--capabilities=") && !plugin_owns_capabilities {
            i += 1;
            continue;
        }
        // The `=` form of a global boolean names the same flag, not an operand.
        if arg.starts_with("--observe=") || arg.starts_with("--background=") {
            i += 1;
            continue;
        }
        if arg == "--state" && wait_command_seen {
            result.push(arg.clone());
            i += 1;
            continue;
        }
        if GLOBAL_FLAGS_WITH_VALUE.contains(&arg.as_str())
            && !(arg == "--capabilities" && plugin_owns_capabilities)
        {
            skip_next = true;
            i += 1;
            continue;
        }
        if arg == "--restore" {
            if !seen_command {
                if let Some(v) = args.get(i + 1) {
                    if !v.starts_with('-') && !looks_like_command(v) {
                        i += 1;
                    }
                }
            }
            i += 1;
            continue;
        }
        if GLOBAL_BOOL_FLAGS.contains(&arg.as_str()) {
            if let Some(v) = args.get(i + 1) {
                if matches!(v.as_str(), "true" | "false") {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        if plugin_command_seen && !plugin_subcommand_seen && !arg.starts_with('-') {
            plugin_subcommand_seen = true;
            plugin_owns_capabilities = owns_plugin_capabilities(arg);
        } else if !arg.starts_with('-') && looks_like_command(arg) {
            if !seen_command {
                wait_command_seen = arg == "wait";
                plugin_command_seen = is_plugin_command(arg);
            }
            seen_command = true;
        }
        result.push(arg.clone());
        i += 1;
    }
    result
}

/// Reports whether a token is a global or top-level control flag.
pub fn is_global_flag(arg: &str) -> bool {
    if matches!(arg, "--help" | "-h" | "--version" | "-V") {
        return true;
    }
    // `--flag=value` names the same global flag as the space-separated form, so
    // a batch item carrying one is rejected without echoing the payload.
    if let Some((name, _)) = arg.split_once('=') {
        if GLOBAL_FLAGS_WITH_VALUE.contains(&name) || GLOBAL_BOOL_FLAGS.contains(&name) {
            return true;
        }
    }
    clean_args(&[arg.to_string()]).is_empty()
}

#[cfg(test)]
mod tests;
