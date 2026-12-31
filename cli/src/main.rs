mod admission;
mod browser_security;
mod ca_bundle;
mod chat;
mod color;
mod commands;
mod connection;
mod doctor;
mod flags;
mod install;
mod mcp;
mod native;
mod output;
mod pip;
mod plugins;
mod poppy;
mod read;
mod session_files;
mod session_settings;
mod skills;
#[cfg(test)]
mod test_utils;
mod tls;
mod upgrade;
mod validation;

use serde_json::json;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::PathBuf;
use std::process::{exit, Command};
use std::time::Duration;

#[cfg(windows)]
use windows_sys::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::OpenProcess;

use commands::{gen_id, parse_capabilities, parse_cdp_headers, parse_command, ParseError};
use connection::{
    daemon_unreachable, ensure_daemon, get_socket_dir, is_agent_browser_process, is_pid_alive,
    send_command, walk_daemons, DaemonOptions, Response,
};
use flags::{clean_args, parse_flags, Flags};
use install::run_install;
use output::{
    print_command_help, print_help, print_response_with_opts, print_version, OutputOptions,
};
use upgrade::run_upgrade;

fn serialize_json_value(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| {
        r#"{"success":false,"error":"Failed to serialize JSON response"}"#.to_string()
    })
}

fn print_json_value(value: serde_json::Value) {
    println!("{}", serialize_json_value(&value));
}

fn print_json_error(message: impl AsRef<str>) {
    print_json_value(json!({
        "success": false,
        "error": message.as_ref(),
    }));
}

fn print_json_error_with_type(message: impl AsRef<str>, error_type: &str) {
    print_json_value(json!({
        "success": false,
        "error": message.as_ref(),
        "type": error_type,
    }));
}

/// Prints a daemon start failure. Admission refusals keep a machine-readable
/// type in JSON mode so an agent can react without parsing prose.
fn print_daemon_start_error(flags: &Flags, message: &str) {
    if flags.json {
        if admission::is_session_limit(message) {
            print_json_error_with_type(message, "session_limit");
        } else if admission::is_admission_timeout(message) {
            print_json_error_with_type(message, "session_admission_timeout");
        } else {
            print_json_error(message);
        }
    } else {
        eprintln!("{} {}", color::error_indicator(), message);
    }
}

/// Whether a `close` that started its own daemon should stop it again: the
/// close did not complete, and it is not parked waiting for a later `confirm`,
/// which only that daemon can answer.
fn close_daemon_should_stop(started: bool, resp: &Response) -> bool {
    started && !close_completed(resp) && confirmation_prompt_from_response(resp).is_none()
}

fn attach_input_mode(cmd: &mut serde_json::Value, flags: &Flags) {
    if flags.cli_input_mode {
        cmd["defaultInputMode"] = json!(flags.input_mode);
    }
}

fn attach_plugins_to_command(cmd: &mut serde_json::Value, plugins: &[plugins::PluginConfig]) {
    cmd["plugins"] = json!(plugins);
}

/// Adds `--capabilities` to a command's launch envelope when passed on the
/// command line or when ambient capabilities belong to the configured default
/// endpoint/provider. Ambient values carry `capabilitiesTarget` so the daemon
/// drops them if an earlier `connect` switched the session elsewhere.
fn attach_capabilities_to_command(cmd: &mut serde_json::Value, flags: &Flags) {
    let Some(raw) = flags.capabilities.as_deref() else {
        return;
    };
    let is_connect_launch = cmd.get("action").and_then(|v| v.as_str()) == Some("launch")
        && (cmd.get("cdpUrl").is_some() || cmd.get("cdpPort").is_some());
    if is_connect_launch {
        return;
    }
    let ambient_target = if flags.cli_capabilities {
        None
    } else if flags.cli_headers_override_host() {
        return;
    } else if flags.cli_provider {
        let Some(provider) = flags.provider.as_deref().map(str::trim) else {
            return;
        };
        if !flags.default_provider_capabilities_fit(provider) {
            return;
        }
        Some(format!("provider:{provider}"))
    } else if flags.cli_cdp {
        let Some(cdp) = flags.cdp.as_deref().map(str::trim) else {
            return;
        };
        if !flags.default_capabilities_fit(cdp) {
            return;
        }
        Some(format!("cdp:{cdp}"))
    } else if let Some(endpoint) = flags.default_endpoint() {
        Some(format!("cdp:{endpoint}"))
    } else if let Some(provider) = flags
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        Some(format!("provider:{provider}"))
    } else {
        return;
    };
    if let Ok(capabilities) = parse_capabilities(raw) {
        cmd["capabilities"] = capabilities;
        if let Some(target) = ambient_target {
            cmd["capabilitiesTarget"] = json!(target);
        }
    }
}

fn attach_tls_to_command(cmd: &mut serde_json::Value, flags: &Flags) {
    if cmd.get("action").and_then(|v| v.as_str()) == Some("close") {
        return;
    }
    cmd["tls"] = json!(tls::session_options(flags, &flags.session));
}

/// Identifies CDP metadata requests, including batches containing only those requests.
fn command_is_cdp_url_metadata(cmd: &serde_json::Value) -> bool {
    match cmd.get("action").and_then(|value| value.as_str()) {
        Some("cdp_url") => true,
        Some("batch") => {
            if let Some(commands) = cmd.get("commands").and_then(|value| value.as_array()) {
                !commands.is_empty()
                    && commands.iter().all(|command| {
                        command.as_str().is_some_and(|command| {
                            commands::shell_words_split(command)
                                .starts_with(&["get".into(), "cdp-url".into()])
                        })
                    })
            } else if let Some(argv) = cmd.get("argv").and_then(|value| value.as_array()) {
                !argv.is_empty()
                    && argv.iter().all(|args| {
                        args.as_array()
                            .is_some_and(|args| args.starts_with(&[json!("get"), json!("cdp-url")]))
                    })
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Whether the command attaches to an endpoint it names itself (`connect`).
fn command_names_target(cmd: &serde_json::Value) -> bool {
    cmd.get("action").and_then(|v| v.as_str()) == Some("launch")
        && (cmd.get("cdpPort").is_some() || cmd.get("cdpUrl").is_some())
}

/// The endpoint a `connect` envelope names.
fn named_endpoint(cmd: &serde_json::Value) -> Option<String> {
    match (cmd.get("cdpUrl"), cmd.get("cdpPort")) {
        (Some(url), _) => url.as_str().map(str::to_string),
        (_, Some(port)) => Some(port.to_string()),
        _ => None,
    }
}

/// The settings patch one command carries. A browserless command never
/// launches a browser, so CA trust does not apply to it.
fn command_settings(flags: &Flags, cmd: &serde_json::Value) -> session_settings::Patch {
    let mut patch = session_settings::Patch::from_flags(flags);
    // `connect` names its endpoint in the launch envelope, so an environment
    // or config target must not ride along and replace it.
    if command_names_target(cmd) {
        patch = patch.without_ambient_connection();
        // Headers from the environment or config belong to the endpoint they
        // name, so another endpoint never receives them.
        let fits = named_endpoint(cmd).is_some_and(|e| flags.default_headers_fit(&e));
        if !flags.cli_cdp_headers && !fits {
            patch.remove(session_settings::Key::CdpHeaders);
        }
    }
    // Asking for a running browser's CDP URL never launches or relaunches one,
    // so launch settings do not apply to it.
    if command_is_cdp_url_metadata(cmd) {
        return patch.without_launch_settings();
    }
    // Closing a session applies no allowlist, so one that cannot be used does
    // not ride along and fail the close.
    if cmd.get("action").and_then(|v| v.as_str()) == Some("close")
        && flags
            .allowed_domains
            .as_deref()
            .is_some_and(|d| native::network::ensure_allowed_domains_not_empty(d).is_err())
    {
        patch.remove(session_settings::Key::AllowedDomains);
    }
    if command_is_browserless(cmd) {
        patch.remove(session_settings::Key::CaCert);
        patch.remove(session_settings::Key::ClearCaCert);
    }
    patch
}

/// Whether a settings patch sets an action policy or a confirmation rule.
/// Only the daemon evaluates those.
fn patch_has_policy_or_confirm(patch: &session_settings::Patch) -> bool {
    [
        session_settings::Key::ActionPolicy,
        session_settings::Key::ConfirmActions,
    ]
    .into_iter()
    .any(|key| {
        patch
            .value(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    })
}

/// Whether a `close` needs a daemon to answer it: an action policy or
/// confirmation rules are configured for the command, and only the daemon
/// evaluates them. A close answered without a daemon would clear the saved
/// attach and pin state with none of those rules having run.
fn close_needs_daemon(flags: &Flags, cmd: &serde_json::Value) -> bool {
    patch_has_policy_or_confirm(&command_settings(flags, cmd))
}

/// Whether `session` keeps an action policy or confirmation rule from an
/// earlier command. A later command that repeats neither still has to reach
/// the daemon, the only place those rules run.
fn session_has_stored_policy_or_confirm(session: &str) -> bool {
    let store = session_settings::FsStore::new(&get_socket_dir(), session);
    match session_settings::Store::load(&store) {
        Ok(Some(view)) => {
            view.action_policy_path
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
                || view
                    .confirm_actions
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
        }
        // A stored file that cannot be read refuses a daemon start; send the
        // command to the daemon so it reports why instead of bypassing it.
        Err(_) => true,
        Ok(None) => false,
    }
}

/// Whether a state-file command has to be answered by the daemon: this
/// invocation configures a policy or confirmation rule, the session keeps one,
/// or a daemon is already up. The CLI otherwise runs these file operations
/// itself, which would skip the gates.
fn state_commands_need_daemon(flags: &Flags, cmd: &serde_json::Value) -> bool {
    patch_has_policy_or_confirm(&command_settings(flags, cmd))
        || session_has_stored_policy_or_confirm(&flags.session)
        || connection::daemon_ready(&flags.session)
}

/// State-file commands whose `path`-like arguments name files the caller can
/// see. The daemon works from its own directory, so a relative path is
/// resolved here, against the caller's directory, before the command is sent.
fn absolutize_state_paths(cmd: &mut serde_json::Value) {
    let Some(action) = cmd.get("action").and_then(serde_json::Value::as_str) else {
        return;
    };
    if !matches!(
        action,
        "state_show" | "state_save" | "state_load" | "state_clear" | "state_rename"
    ) {
        return;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    for key in ["path", "oldPath", "newPath"] {
        let Some(value) = cmd.get(key).and_then(serde_json::Value::as_str) else {
            continue;
        };
        let path = std::path::Path::new(value);
        if path.is_relative() {
            cmd[key] = json!(joined_state_path(&cwd, path));
        }
    }
}

/// Names a caller's relative path from the daemon's side by joining it to the
/// caller's directory. `..` components stay in the result: the kernel resolves
/// them together with the symlinks the path crosses, so `link/../file.json`
/// reaches the file the caller named even when `link` points at another
/// directory. Popping `..` here would resolve it lexically and name a
/// different file.
fn joined_state_path(cwd: &std::path::Path, path: &std::path::Path) -> String {
    cwd.join(path).to_string_lossy().into_owned()
}

/// The settings for one command of a batch. `--relaunch` asks for one relaunch
/// per invocation: every command that can launch a browser carries it until the
/// daemon reports it applied (`relaunch_applied`).
fn batch_item_settings(
    flags: &Flags,
    cmd: &serde_json::Value,
    relaunch_applied: bool,
) -> session_settings::Patch {
    let mut patch = command_settings(flags, cmd);
    if relaunch_applied || !native::actions::command_launches_browser(cmd) {
        patch.clear_relaunch();
    }
    patch
}

/// Whether the daemon applied a forced relaunch for this response. A command
/// denied by policy or parked for confirmation never reaches the launch, so it
/// reports none and the next command carries the relaunch. `confirm` replays
/// the parked command and nests that command's response under `result`.
fn response_applied_relaunch(resp: &connection::Response) -> bool {
    let Some(data) = resp.data.as_ref() else {
        return false;
    };
    [
        "/lifecycle/settings/forcedRelaunch",
        "/result/data/lifecycle/settings/forcedRelaunch",
    ]
    .iter()
    .any(|path| data.pointer(path).and_then(|v| v.as_bool()) == Some(true))
}

/// Checks the CDP value and headers this invocation will send. The value is
/// either a port number or a ws, wss, http or https URL.
fn validate_cdp_flags(flags: &Flags, cmd: &serde_json::Value) -> Result<(), String> {
    // A default target is checked only when it will be sent: `connect` names
    // its own endpoint and drops it, and a target on the command line or a
    // higher-precedence default replaces it.
    let targets = session_settings::effective_targets(flags);
    if let Some(cdp_value) = targets
        .cdp
        .as_deref()
        .filter(|_| flags.cli_cdp || !command_names_target(cmd))
    {
        validate_cdp_value(cdp_value)?;
    }
    // Headers are checked whenever they can be sent: explicit ones always, and
    // ones from the environment or config only with a CDP endpoint.
    let patch = command_settings(flags, cmd);
    if let Some(session_settings::Requested::Set(serde_json::Value::String(raw))) =
        patch.get(session_settings::Key::CdpHeaders)
    {
        let sent = !patch.is_ambient(session_settings::Key::CdpHeaders)
            || patch.get(session_settings::Key::Cdp).is_some();
        if sent {
            parse_cdp_headers(raw)?;
        }
    }
    Ok(())
}

/// Checks the `--capabilities` object this invocation will send: always when
/// given on the command line, and from the environment or config only when the
/// command can launch a browser.
fn validate_capabilities_flag(flags: &Flags, cmd: &serde_json::Value) -> Result<(), String> {
    let Some(raw) = flags.capabilities.as_deref() else {
        return Ok(());
    };
    if !flags.cli_capabilities && !native::actions::command_launches_browser(cmd) {
        return Ok(());
    }
    parse_capabilities(raw).map(|_| ())
}

fn validate_cdp_value(cdp_value: &str) -> Result<(), String> {
    let is_url = ["ws://", "wss://", "http://", "https://"]
        .iter()
        .any(|scheme| cdp_value.starts_with(scheme));
    if !is_url {
        match cdp_value.parse::<u32>() {
            Ok(0) => return Err("Invalid CDP port: port must be greater than 0".to_string()),
            Ok(port) if port > 65535 => {
                return Err(format!(
                    "Invalid CDP port: {} is out of range (valid range: 1-65535)",
                    port
                ))
            }
            Ok(_) => {}
            Err(_) => {
                return Err(format!(
                    "Invalid CDP value: '{}' is not a valid port number or URL",
                    cdp_value
                ))
            }
        }
    }
    Ok(())
}

/// Commands that make their own HTTPS requests and never need a browser
/// launch. `--ca-cert` applies only to CLI trust for these. A `batch` given
/// as arguments counts when every command in it is one of these.
fn command_is_browserless(cmd: &serde_json::Value) -> bool {
    match cmd.get("action").and_then(|value| value.as_str()) {
        Some("read") => true,
        Some("batch") => {
            let first_words: Vec<Option<String>> =
                if let Some(argv) = cmd.get("argv").and_then(|v| v.as_array()) {
                    argv.iter()
                        .map(|c| c.get(0).and_then(|w| w.as_str()).map(str::to_string))
                        .collect()
                } else if let Some(commands) = cmd.get("commands").and_then(|v| v.as_array()) {
                    commands
                        .iter()
                        .map(|c| {
                            c.as_str()
                                .and_then(|c| commands::shell_words_split(c).into_iter().next())
                        })
                        .collect()
                } else {
                    return false;
                };
            !first_words.is_empty() && first_words.iter().all(|w| w.as_deref() == Some("read"))
        }
        _ => false,
    }
}

fn restore_key_from_flags(flags: &Flags) -> Option<&str> {
    flags.restore.as_deref().or(flags.session_name.as_deref())
}

/// The save policy is checked with or without a restore key, so a bad value
/// from a flag, env or config never passes silently.
fn validate_restore_settings(flags: &Flags) -> Result<(), (&'static str, String)> {
    if let Some(policy) = flags.restore_save.as_deref() {
        if !matches!(policy, "auto" | "always" | "never") {
            return Err((
                "invalid_value",
                format!(
                    "Invalid --restore-save value '{}'. Use auto, always, or never.",
                    policy
                ),
            ));
        }
    }
    session_settings::Patch::from_flags(flags)
        .validate()
        .map_err(|invalid| (invalid.error_type, invalid.message))
}

fn incompatible_launch_mode_error(flags: &Flags) -> Option<&'static str> {
    // Only targets that will apply count: a target on the command line wins
    // over environment and config defaults, and two defaults resolve by
    // precedence, so neither is a conflict.
    let targets = session_settings::effective_targets(flags);
    let cdp = targets.cdp.is_some();
    let auto_connect = targets.auto_connect;
    // `-p ""` resets the session and names no provider, so a default target
    // can still apply after it.
    let provider_reset = flags.cli_provider
        && !flags.cli_cdp
        && (cdp || auto_connect)
        && targets
            .provider
            .as_deref()
            .is_some_and(|v| v.trim().is_empty());
    let provider = targets.provider.is_some() && !provider_reset;
    if cdp && provider {
        return Some("Cannot use --cdp and -p/--provider together");
    }

    if flags.cli_auto_connect && flags.no_auto_connect {
        return Some("Cannot use --auto-connect and --no-auto-connect together");
    }

    if auto_connect && cdp {
        return Some("Cannot use --auto-connect and --cdp together");
    }

    if auto_connect && provider {
        return Some("Cannot use --auto-connect and -p/--provider together");
    }

    if provider && !flags.extensions.is_empty() {
        return Some(
            "Cannot use --extension with -p/--provider (extensions require local browser)",
        );
    }

    if flags.webgpu && provider {
        return Some(
            "Cannot use --webgpu with -p/--provider (the WebGPU preset requires a local browser launch; pass --webgpu false to override env/config)",
        );
    }
    if flags.webgpu && auto_connect {
        return Some(
            "Cannot use --webgpu with --auto-connect (the WebGPU preset requires a local browser launch; pass --webgpu false to override env/config)",
        );
    }

    if flags.ca_cert.is_some() && flags.ignore_https_errors {
        return Some("Cannot use --ca-cert with --ignore-https-errors");
    }
    if flags.ca_cert.is_some() && flags.clear_ca_cert {
        return Some("Cannot use --ca-cert with --no-ca-cert");
    }
    if flags.ca_cert.is_some() && !provider {
        if cdp {
            return Some(
                "Cannot use --ca-cert with --cdp (--ca-cert requires a locally launched Chromium browser on Linux)",
            );
        }
        if auto_connect {
            return Some(
                "Cannot use --ca-cert with --auto-connect (--ca-cert requires a locally launched Chromium browser on Linux)",
            );
        }
        if flags.profile.is_some() {
            return Some(
                "Cannot use --ca-cert with --profile because isolated CA trust would change the profile's NSS environment",
            );
        }
        if flags
            .engine
            .as_deref()
            .is_some_and(|engine| !engine.eq_ignore_ascii_case("chrome"))
        {
            return Some("--ca-cert is supported only with the Chrome engine on Linux");
        }
        if !cfg!(target_os = "linux") {
            return Some("--ca-cert browser trust is currently supported only on Linux (read, install, upgrade, and doctor accept it on every platform)");
        }
    }

    None
}

fn mark_restarted_background(resp: &mut Response) {
    if !resp.success {
        return;
    }

    let Some(data) = resp.data.as_mut().and_then(|v| v.as_object_mut()) else {
        return;
    };

    let lifecycle = data
        .entry("lifecycle".to_string())
        .or_insert_with(|| json!({}));
    if !lifecycle.is_object() {
        *lifecycle = json!({});
    }
    if let Some(obj) = lifecycle.as_object_mut() {
        obj.insert("restartedBackground".to_string(), json!(true));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfirmationPrompt {
    action: String,
    category: String,
    description: String,
    confirmation_id: String,
}

fn confirmation_prompt_from_data(data: &serde_json::Value) -> Option<ConfirmationPrompt> {
    if data
        .get("confirmation_required")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let action = data
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        return Some(ConfirmationPrompt {
            action: action.clone(),
            category: data
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            description: data
                .get("description")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(action.as_str())
                .to_string(),
            confirmation_id: data
                .get("confirmation_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }

    data.get("result")
        .and_then(|v| v.get("data"))
        .and_then(confirmation_prompt_from_data)
}

fn confirmation_prompt_from_response(resp: &Response) -> Option<ConfirmationPrompt> {
    resp.data.as_ref().and_then(confirmation_prompt_from_data)
}

fn run_interactive_confirmations(
    mut resp: Response,
    flags: &Flags,
    output_opts: &OutputOptions,
) -> Response {
    while let Some(prompt) = confirmation_prompt_from_response(&resp) {
        eprintln!("[agent-browser] Action requires confirmation:");
        if prompt.category.is_empty() {
            eprintln!("  {}", prompt.description);
        } else {
            eprintln!("  {}: {}", prompt.category, prompt.description);
        }
        eprint!("  Allow? [y/N]: ");

        let mut input = String::new();
        let approved = if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            std::io::stdin().read_line(&mut input).is_ok()
                && matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
        } else {
            false
        };

        let confirm_cmd = if approved {
            json!({
                "id": gen_id(),
                "action": "confirm",
                "confirmationId": prompt.confirmation_id
            })
        } else {
            json!({
                "id": gen_id(),
                "action": "deny",
                "confirmationId": prompt.confirmation_id
            })
        };

        match send_command(confirm_cmd, &flags.session) {
            Ok(next_resp) => {
                if !approved {
                    eprintln!("{} Action denied", color::error_indicator());
                    exit(1);
                }
                resp = next_resp;
            }
            Err(e) => {
                eprintln!("{} {}", color::error_indicator(), e);
                exit(1);
            }
        }
    }

    print_response_with_opts(&resp, None, output_opts);
    resp
}

fn run_profiles(json_mode: bool) {
    use crate::native::cdp::chrome::{find_chrome_user_data_dir, list_chrome_profiles};

    let user_data_dir = match find_chrome_user_data_dir() {
        Some(dir) => dir,
        None => {
            if json_mode {
                print_json_error("No Chrome user data directory found");
            } else {
                eprintln!("{}", color::red("No Chrome user data directory found"));
            }
            exit(1);
        }
    };

    let profiles = list_chrome_profiles(&user_data_dir);
    if profiles.is_empty() {
        if json_mode {
            print_json_value(json!({
                "success": true,
                "data": []
            }));
        } else {
            println!("No Chrome profiles found");
        }
        return;
    }

    if json_mode {
        let items: Vec<serde_json::Value> = profiles
            .iter()
            .map(|p| {
                json!({
                    "directory": p.directory,
                    "name": p.name
                })
            })
            .collect();
        print_json_value(json!({
            "success": true,
            "data": items
        }));
    } else {
        println!(
            "{} ({}):\n",
            color::bold("Chrome profiles"),
            user_data_dir.display()
        );
        for p in &profiles {
            println!(
                "  {}  {}",
                color::bold(&p.directory),
                color::dim(&format!("({})", p.name))
            );
        }
    }
}

fn canonical_path(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

fn git_toplevel() -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let path = raw.trim();
    if path.is_empty() {
        None
    } else {
        Some(canonical_path(PathBuf::from(path)))
    }
}

fn resolve_session_id_scope(scope: &str) -> Result<(String, PathBuf), String> {
    match scope {
        "worktree" => {
            let path = git_toplevel().unwrap_or_else(|| {
                canonical_path(env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            });
            Ok(("worktree".to_string(), path))
        }
        "cwd" => {
            let path = canonical_path(env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            Ok(("cwd".to_string(), path))
        }
        "git-root" => git_toplevel()
            .map(|path| ("git-root".to_string(), path))
            .ok_or_else(|| "Not inside a Git working tree".to_string()),
        other => Err(format!(
            "Unknown session id scope '{}'. Use worktree, cwd, or git-root.",
            other
        )),
    }
}

fn run_session_id(args: &[String], json_mode: bool) {
    let mut scope = "worktree".to_string();
    let mut prefix: Option<String> = None;
    let mut json_output = json_mode;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--scope" => {
                if let Some(value) = args.get(i + 1) {
                    scope = value.clone();
                    i += 1;
                }
            }
            "--prefix" => {
                if let Some(value) = args.get(i + 1) {
                    prefix = Some(value.clone());
                    i += 1;
                }
            }
            "--json" => json_output = true,
            _ => {}
        }
        i += 1;
    }

    let (resolved_scope, path) = match resolve_session_id_scope(&scope) {
        Ok(result) => result,
        Err(e) => {
            if json_output {
                print_json_error(e);
            } else {
                eprintln!("{} {}", color::error_indicator(), e);
            }
            exit(1);
        }
    };

    let path_str = path.to_string_lossy().to_string();
    let mut hasher = Sha256::new();
    hasher.update(path_str.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    let suffix = &hash[..12];

    let prefix = prefix
        .as_deref()
        .map(validation::sanitize_session_component)
        .filter(|s| !s.is_empty());
    let session = match prefix {
        Some(prefix) => format!("{}-{}", prefix, suffix),
        None => suffix.to_string(),
    };

    if json_output {
        print_json_value(json!({
            "success": true,
            "data": {
                "session": session,
                "scope": resolved_scope,
                "path": path_str,
                "hash": suffix
            }
        }));
    } else {
        println!("{}", session);
    }
}

fn run_session_info(session: &str, json_mode: bool) {
    let inventory = walk_daemons();
    let active = inventory.sessions.iter().find(|s| s.name == session);
    let runtime = active.and_then(|_| {
        send_command(
            json!({
                "id": gen_id(),
                "action": "session_info"
            }),
            session,
        )
        .ok()
    });

    let runtime_data = runtime.as_ref().and_then(|resp| resp.data.clone());
    let runtime_error = runtime.as_ref().and_then(|resp| {
        if resp.success {
            None
        } else {
            resp.error.clone()
        }
    });

    if json_mode {
        print_json_value(json!({
            "success": true,
            "data": {
                "session": session,
                "namespace": env::var("AGENT_BROWSER_NAMESPACE").ok(),
                "socketDir": get_socket_dir().to_string_lossy(),
                "active": active.is_some(),
                "pid": active.map(|s| s.pid),
                "version": active.and_then(|s| s.version.clone()),
                "runtime": runtime_data,
                "runtimeError": runtime_error,
            }
        }));
        return;
    }

    println!("Session: {}", session);
    println!("Socket dir: {}", get_socket_dir().to_string_lossy());
    if let Ok(namespace) = env::var("AGENT_BROWSER_NAMESPACE") {
        println!("Namespace: {}", namespace);
    }
    if let Some(active) = active {
        println!("Daemon: running (pid {})", active.pid);
        if let Some(ref version) = active.version {
            println!("Version: {}", version);
        }
    } else {
        println!("Daemon: not running");
    }
    if let Some(data) = runtime_data {
        if let Some(restore_status) = data.get("restoreStatus").and_then(|v| v.as_str()) {
            println!("Restore status: {}", restore_status);
        }
        if let Some(save_status) = data.get("saveStatus").and_then(|v| v.as_str()) {
            println!("Save status: {}", save_status);
        }
        if let Some(engine) = data.get("engine").and_then(|v| v.as_str()) {
            println!("Engine: {}", engine);
        }
        if let Some(launched) = data.get("browserLaunched").and_then(|v| v.as_bool()) {
            println!("Browser launched: {}", launched);
        }
    } else if let Some(err) = runtime_error {
        println!("Runtime info unavailable: {}", err);
    }
}

fn run_session(args: &[String], session: &str, json_mode: bool) {
    let subcommand = args.get(1).map(|s| s.as_str());

    match subcommand {
        Some("id") => run_session_id(args, json_mode),
        Some("info") => run_session_info(session, json_mode),
        Some("list") => {
            let sessions: Vec<String> = walk_daemons()
                .sessions
                .into_iter()
                .map(|s| s.name)
                .collect();

            if json_mode {
                println!(
                    r#"{{"success":true,"data":{{"sessions":{}}}}}"#,
                    serde_json::to_string(&sessions).unwrap_or_default()
                );
            } else if sessions.is_empty() {
                println!("No active sessions");
            } else {
                println!("Active sessions:");
                for s in &sessions {
                    let marker = if s == session {
                        color::cyan("→")
                    } else {
                        " ".to_string()
                    };
                    println!("{} {}", marker, s);
                }
            }
        }
        None | Some(_) => {
            // Just show current session
            if json_mode {
                print_json_value(json!({
                    "success": true,
                    "data": {
                        "session": session,
                    },
                }));
            } else {
                println!("{}", session);
            }
        }
    }
}

fn get_dashboard_pid_path() -> std::path::PathBuf {
    get_socket_dir().join("dashboard.pid")
}

fn get_dashboard_config_path() -> std::path::PathBuf {
    get_socket_dir().join("dashboard.config")
}

fn get_dashboard_ready_path() -> std::path::PathBuf {
    get_socket_dir().join("dashboard.ready")
}

/// Written by the dashboard server once it has bound its port. The token comes
/// from the environment of the process this CLI started, so a record can only
/// exist for a dashboard that owns the port it reports.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct DashboardReady {
    pid: u32,
    port: u16,
    token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct DashboardConfig {
    port: u16,
    allowed_origins: Vec<String>,
    #[serde(default)]
    access_token: Option<String>,
}

impl DashboardConfig {
    fn new(port: u16, allowed_origins: Vec<String>) -> Result<Self, String> {
        let access_token = if allowed_origins.is_empty() {
            None
        } else {
            Some(generate_dashboard_access_token()?)
        };
        Ok(Self {
            port,
            allowed_origins,
            access_token,
        })
    }

    fn allowed_origins_description(&self) -> String {
        if self.allowed_origins.is_empty() {
            "loopback origins only".to_string()
        } else {
            self.allowed_origins.join(",")
        }
    }

    fn has_valid_access_token(&self) -> bool {
        self.allowed_origins.is_empty()
            || self
                .access_token
                .as_deref()
                .is_some_and(native::stream::is_valid_dashboard_access_token)
    }

    fn has_same_settings_as(&self, requested: &Self) -> bool {
        self.port == requested.port && self.allowed_origins == requested.allowed_origins
    }

    fn access_urls(&self) -> Vec<String> {
        let Some(token) = self.access_token.as_deref() else {
            return Vec::new();
        };
        self.allowed_origins
            .iter()
            .map(|origin| format!("{origin}/#dashboard-access-token={token}"))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DashboardCommand {
    Start {
        port: u16,
        allowed_origins: Option<String>,
    },
    Stop,
}

/// Parse dashboard-specific arguments independently of the general command
/// parser. This keeps the standalone lifecycle strict: unknown flags, missing
/// values, invalid ports, and options supplied to `stop` are all errors.
fn parse_dashboard_command(args: &[String]) -> Result<DashboardCommand, String> {
    let (subcommand, mut index) = match args.first().map(String::as_str) {
        Some("start") => ("start", 1),
        Some("stop") => ("stop", 1),
        Some(value) if !value.starts_with('-') => {
            return Err(format!("Unknown dashboard subcommand: {value}"));
        }
        _ => ("start", 0),
    };

    if subcommand == "stop" {
        if let Some(argument) = args.get(index) {
            return Err(format!(
                "Dashboard stop does not accept argument '{argument}'."
            ));
        }
        return Ok(DashboardCommand::Stop);
    }

    let mut port = 4848;
    let mut saw_port = false;
    let mut allowed_origins = None;

    while let Some(argument) = args.get(index) {
        match argument.as_str() {
            "--port" => {
                if saw_port {
                    return Err(
                        "Dashboard option '--port' was provided more than once.".to_string()
                    );
                }
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.starts_with('-'))
                    .ok_or_else(|| "Dashboard option '--port' requires a value.".to_string())?;
                port = value.parse::<u16>().ok().filter(|port| *port > 0).ok_or_else(|| {
                    format!("Invalid dashboard port '{value}'. Expected an integer from 1 to 65535.")
                })?;
                saw_port = true;
                index += 2;
            }
            "--allowed-origins" => {
                if allowed_origins.is_some() {
                    return Err(
                        "Dashboard option '--allowed-origins' was provided more than once."
                            .to_string(),
                    );
                }
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.starts_with('-'))
                    .ok_or_else(|| {
                        "Dashboard option '--allowed-origins' requires a value.".to_string()
                    })?;
                allowed_origins = Some(value.clone());
                index += 2;
            }
            value if value.starts_with('-') => {
                return Err(format!("Unknown dashboard option: {value}"));
            }
            value => {
                return Err(format!("Unexpected dashboard argument: {value}"));
            }
        }
    }

    Ok(DashboardCommand::Start {
        port,
        allowed_origins,
    })
}

fn generate_dashboard_access_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("Failed to generate dashboard access token: {error}"))?;
    Ok(hex::encode(bytes))
}

fn read_dashboard_config() -> Option<DashboardConfig> {
    let contents = fs::read_to_string(get_dashboard_config_path()).ok()?;
    serde_json::from_str(&contents).ok()
}

fn remove_dashboard_sidecars() {
    let _ = fs::remove_file(get_dashboard_pid_path());
    let _ = fs::remove_file(get_dashboard_config_path());
    let _ = fs::remove_file(get_dashboard_ready_path());
}

fn read_dashboard_ready() -> Option<DashboardReady> {
    let contents = fs::read_to_string(get_dashboard_ready_path()).ok()?;
    serde_json::from_str(&contents).ok()
}

/// Port of the dashboard that is running right now, once its ready record shows
/// the live process wrote it.
fn verified_dashboard_port() -> Option<u16> {
    let pid = fs::read_to_string(get_dashboard_pid_path())
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if !is_pid_alive(pid) || !is_agent_browser_process(pid) {
        return None;
    }
    let ready = read_dashboard_ready()?;
    (ready.pid == pid).then_some(ready.port)
}

fn write_dashboard_config(config: &DashboardConfig) -> std::io::Result<()> {
    let contents = serde_json::to_vec(config).map_err(std::io::Error::other)?;
    let path = get_dashboard_config_path();

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(&contents)
    }

    #[cfg(windows)]
    {
        fs::write(path, contents)
    }
}

fn dashboard_config_issue(
    running: Option<&DashboardConfig>,
    requested: &DashboardConfig,
) -> Option<String> {
    let Some(running) = running else {
        return Some(
            "Dashboard is already running, but its configuration could not be verified. Run 'agent-browser dashboard stop' before starting it again."
                .to_string(),
        );
    };
    if !running.has_valid_access_token() {
        return Some(
            "Dashboard is already running, but its access-token configuration could not be verified. Run 'agent-browser dashboard stop' before starting it again."
                .to_string(),
        );
    }
    if running.has_same_settings_as(requested) {
        return None;
    }

    Some(format!(
        "Dashboard is already running with port {} and {}. Run 'agent-browser dashboard stop' before starting it with different settings.",
        running.port,
        running.allowed_origins_description()
    ))
}

/// Start the dashboard with an explicit proxy-origin allowlist and a unique
/// access token. Both are kept separate from the request Host so DNS rebinding
/// cannot grant access to an attacker-controlled origin. Persist the effective
/// settings beside the PID so repeated starts cannot silently claim that a live
/// process adopted different settings.
fn run_dashboard_start(port: u16, allowed_origins: Vec<String>, json_mode: bool) {
    let pid_path = get_dashboard_pid_path();

    // Check if already running
    if let Ok(pid_str) = fs::read_to_string(&pid_path) {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            if is_pid_alive(pid) {
                let running_config = read_dashboard_config();
                let requested_config = DashboardConfig {
                    port,
                    allowed_origins,
                    access_token: None,
                };
                if let Some(error) =
                    dashboard_config_issue(running_config.as_ref(), &requested_config)
                {
                    if json_mode {
                        print_json_error(error);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), error);
                    }
                    exit(1);
                }
                if json_mode {
                    let access_urls = running_config
                        .as_ref()
                        .map(DashboardConfig::access_urls)
                        .unwrap_or_default();
                    print_json_value(json!({
                        "success": true,
                        "data": { "port": requested_config.port, "pid": pid, "already_running": true, "access_urls": access_urls },
                    }));
                } else {
                    println!(
                        "Dashboard already running at http://localhost:{}",
                        requested_config.port
                    );
                    print_dashboard_access_urls(&running_config.expect("verified above"));
                }
                return;
            }
        }
    }
    remove_dashboard_sidecars();

    let requested_config = match DashboardConfig::new(port, allowed_origins) {
        Ok(config) => config,
        Err(error) => {
            if json_mode {
                print_json_error(error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    };

    let socket_dir = get_socket_dir();
    if !socket_dir.exists() {
        let _ = fs::create_dir_all(&socket_dir);
    }

    let exe_path = match env::current_exe() {
        Ok(p) => p.canonicalize().unwrap_or(p),
        Err(e) => {
            if json_mode {
                print_json_error(format!("Failed to get executable path: {}", e));
            } else {
                eprintln!(
                    "{} Failed to get executable path: {}",
                    color::error_indicator(),
                    e
                );
            }
            exit(1);
        }
    };

    let ready_token = match generate_dashboard_access_token() {
        Ok(token) => token,
        Err(error) => {
            if json_mode {
                print_json_error(error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    };

    let mut cmd = std::process::Command::new(&exe_path);
    cmd.env("AGENT_BROWSER_DASHBOARD", "1")
        .env(
            "AGENT_BROWSER_DASHBOARD_PORT",
            requested_config.port.to_string(),
        )
        .env("AGENT_BROWSER_DASHBOARD_READY_TOKEN", &ready_token);
    if requested_config.allowed_origins.is_empty() {
        cmd.env_remove("AGENT_BROWSER_DASHBOARD_ALLOWED_ORIGINS");
        cmd.env_remove("AGENT_BROWSER_DASHBOARD_ACCESS_TOKEN");
    } else {
        cmd.env(
            "AGENT_BROWSER_DASHBOARD_ALLOWED_ORIGINS",
            requested_config.allowed_origins.join(","),
        )
        .env(
            "AGENT_BROWSER_DASHBOARD_ACCESS_TOKEN",
            requested_config
                .access_token
                .as_deref()
                .expect("generated above"),
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const DETACHED_PROCESS: u32 = 0x00000008;
        connection::prevent_stdio_handle_inheritance();
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    let mut child = match cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            remove_dashboard_sidecars();
            if json_mode {
                print_json_error(format!("Failed to start dashboard: {}", e));
            } else {
                eprintln!(
                    "{} Failed to start dashboard: {}",
                    color::error_indicator(),
                    e
                );
            }
            exit(1);
        }
    };

    let ready = match wait_for_dashboard_ready(&mut child, &ready_token) {
        Ok(ready) => ready,
        Err(error) => {
            let _ = child.kill();
            remove_dashboard_sidecars();
            if json_mode {
                print_json_error(error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    };
    let pid = ready.pid;
    let write_result = write_dashboard_config(&requested_config)
        .and_then(|()| fs::write(&pid_path, pid.to_string()));
    if let Err(error) = write_result {
        let _ = child.kill();
        remove_dashboard_sidecars();
        if json_mode {
            print_json_error(format!("Failed to save dashboard state: {error}"));
        } else {
            eprintln!(
                "{} Failed to save dashboard state: {}",
                color::error_indicator(),
                error
            );
        }
        exit(1);
    }

    if json_mode {
        print_json_value(json!({
            "success": true,
            "data": { "port": ready.port, "pid": pid, "access_urls": requested_config.access_urls() },
        }));
    } else {
        println!(
            "Dashboard started{}",
            if requested_config.access_urls().is_empty() {
                format!(" at http://localhost:{}", ready.port)
            } else {
                "; open one of the private access URLs below".to_string()
            }
        );
        print_dashboard_access_urls(&requested_config);
    }
}

fn exit_with_error(message: impl AsRef<str>, json_mode: bool) -> ! {
    if json_mode {
        print_json_error(message);
    } else {
        eprintln!("{} {}", color::error_indicator(), message.as_ref());
    }
    exit(1);
}

const DASHBOARD_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DASHBOARD_READY_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Wait for the child to prove it bound its port; a port another process owns
/// leaves no ready record, so startup fails instead of reporting success.
fn wait_for_dashboard_ready(
    child: &mut std::process::Child,
    token: &str,
) -> Result<DashboardReady, String> {
    let deadline = std::time::Instant::now() + DASHBOARD_READY_TIMEOUT;
    loop {
        if let Some(ready) = read_dashboard_ready() {
            if ready.pid == child.id() && ready.token == token {
                return Ok(ready);
            }
        }
        if let Ok(Some(_)) = child.try_wait() {
            return Err(
                "Failed to start dashboard: the server stopped before it bound its port. Another process may already use that port."
                    .to_string(),
            );
        }
        if std::time::Instant::now() >= deadline {
            return Err(
                "Failed to start dashboard: the server did not bind its port in time. Another process may already use that port."
                    .to_string(),
            );
        }
        std::thread::sleep(DASHBOARD_READY_POLL);
    }
}

fn unverified_dashboard_message() -> String {
    "Dashboard is running, but its port could not be verified. Run 'agent-browser dashboard stop' and try again.".to_string()
}

/// Port of the running dashboard, starting one on `requested` when none runs.
/// The port is only returned once the dashboard's ready record shows the live
/// process bound it, so callers never load a port another process answers on.
fn ensure_dashboard_port(requested: u16) -> Result<u16, String> {
    if let Some(port) = verified_dashboard_port() {
        return Ok(port);
    }
    if let Ok(pid) = fs::read_to_string(get_dashboard_pid_path()) {
        if pid
            .trim()
            .parse::<u32>()
            .is_ok_and(is_agent_browser_process)
        {
            return Err(unverified_dashboard_message());
        }
    }

    let exe = env::current_exe().map_err(|e| format!("Failed to get executable path: {e}"))?;
    let output = std::process::Command::new(exe)
        .args([
            "dashboard",
            "start",
            "--port",
            &requested.to_string(),
            "--json",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("Failed to start dashboard: {e}"))?;
    let response: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Failed to start dashboard.".to_string())?;
    if response.get("success").and_then(|v| v.as_bool()) != Some(true) {
        let error = response
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Failed to start dashboard.");
        return Err(error.to_string());
    }
    verified_dashboard_port().ok_or_else(unverified_dashboard_message)
}

/// Open a floating window that shows the active session live.
fn run_pip_open(port: Option<u16>, json_mode: bool) {
    if !cfg!(target_os = "macos") {
        let port = port.unwrap_or(pip::DEFAULT_DASHBOARD_PORT);
        exit_with_error(
            format!(
                "The PiP window is available on macOS only. Run 'agent-browser dashboard start --port {port}' and open {} in a browser instead.",
                pip::pip_url(port)
            ),
            json_mode,
        );
    }

    if let Some(pid) = pip::running_pid().unwrap_or_else(|error| exit_with_error(error, json_mode))
    {
        if json_mode {
            print_json_value(
                json!({ "success": true, "data": { "pid": pid, "already_running": true } }),
            );
        } else {
            println!("PiP window is already open");
        }
        return;
    }

    let exe = env::current_exe()
        .map(|p| p.canonicalize().unwrap_or(p))
        .unwrap_or_else(|e| {
            exit_with_error(format!("Failed to get executable path: {e}"), json_mode)
        });
    let Some(helper) = pip::find_helper(&exe) else {
        exit_with_error(
            format!(
                "PiP helper not found next to {}. From a source checkout, run 'pnpm build:pip'.",
                exe.display()
            ),
            json_mode,
        );
    };

    let dashboard_port = ensure_dashboard_port(port.unwrap_or(pip::DEFAULT_DASHBOARD_PORT))
        .unwrap_or_else(|error| exit_with_error(error, json_mode));
    let url = pip::pip_url(dashboard_port);
    let pid =
        pip::spawn_helper(&helper, &url).unwrap_or_else(|error| exit_with_error(error, json_mode));

    if json_mode {
        print_json_value(
            json!({ "success": true, "data": { "pid": pid, "url": url, "dashboard_port": dashboard_port } }),
        );
    } else {
        println!("PiP window opened for {url}");
    }
}

fn run_pip_stop(json_mode: bool) {
    let stopped = pip::stop().unwrap_or_else(|error| exit_with_error(error, json_mode));
    if json_mode {
        print_json_value(json!({ "success": true, "data": { "stopped": stopped } }));
    } else if stopped {
        println!("PiP window closed");
    } else {
        println!("PiP window is not open");
    }
}

fn print_dashboard_access_urls(config: &DashboardConfig) {
    let access_urls = config.access_urls();
    if access_urls.is_empty() {
        return;
    }

    eprintln!(
        "{} Keep these reverse-proxy dashboard URLs private: they contain access tokens.",
        color::warning_indicator()
    );
    for url in access_urls {
        println!("{url}");
    }
}

fn run_dashboard_stop(json_mode: bool) {
    let pid_path = get_dashboard_pid_path();

    let pid_str = match fs::read_to_string(&pid_path) {
        Ok(s) => s,
        Err(_) => {
            remove_dashboard_sidecars();
            if json_mode {
                print_json_value(
                    json!({ "success": true, "data": { "stopped": false, "reason": "not running" } }),
                );
            } else {
                println!("Dashboard is not running");
            }
            return;
        }
    };

    let pid: u32 = match pid_str.trim().parse() {
        Ok(p) => p,
        Err(_) => {
            remove_dashboard_sidecars();
            if json_mode {
                print_json_value(
                    json!({ "success": true, "data": { "stopped": false, "reason": "invalid pid" } }),
                );
            } else {
                println!("Dashboard is not running");
            }
            return;
        }
    };

    if !is_agent_browser_process(pid) {
        remove_dashboard_sidecars();
        if json_mode {
            print_json_value(
                json!({ "success": true, "data": { "stopped": false, "reason": "not running" } }),
            );
        } else {
            println!("Dashboard is not running");
        }
        return;
    }

    #[cfg(unix)]
    if let Some(pid) = connection::positive_pid(pid) {
        // SAFETY: The target is a single validated dashboard PID.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                remove_dashboard_sidecars();
                if json_mode {
                    print_json_value(
                        json!({ "success": true, "data": { "stopped": false, "reason": "not running" } }),
                    );
                } else {
                    println!("Dashboard is not running");
                }
                return;
            }
            exit_with_error(
                format!("Failed to stop dashboard (pid {pid}): {err}"),
                json_mode,
            );
        }
    }
    #[cfg(windows)]
    {
        unsafe {
            let handle = OpenProcess(1, 0, pid); // PROCESS_TERMINATE = 1
            if handle != 0 {
                windows_sys::Win32::System::Threading::TerminateProcess(handle, 0);
                CloseHandle(handle);
            }
        }
    }

    remove_dashboard_sidecars();

    if json_mode {
        print_json_value(json!({ "success": true, "data": { "stopped": true } }));
    } else {
        println!("{} Dashboard stopped", color::green("✓"));
    }
}

/// Forgets what a session keeps once it is closed: its saved TLS selection and
/// its stored security settings. Called only after the daemon confirmed the
/// close, so a close that policy denied or a confirmation parked leaves the
/// session contained.
fn clear_closed_session(session: &str) {
    tls::clear_session(session);
    if let Err(e) = session_settings::clear_file(session) {
        eprintln!("{} {}", color::warning_indicator(), e);
    }
}

/// What `close` forgets before it is sent. The stored security settings stay:
/// the daemon that handles the close (a running one, or one `close` starts)
/// enforces them, so a policy that denies `close` still applies, and drops
/// them itself once the close succeeds.
fn forget_before_close(session: &str) {
    tls::clear_session(session);
}

/// Starts or reuses the session's daemon. A `close` whose daemon refuses to
/// start because of the stored settings file clears that file and tries once
/// more, so a corrupt file can always be cleared with `close`.
fn ensure_daemon_for(
    session: &str,
    opts: &DaemonOptions,
    is_close: bool,
) -> Result<connection::DaemonResult, String> {
    match ensure_daemon(session, opts) {
        Err(e) if is_close && session_settings::is_refusal(&e) => {
            session_settings::clear_file(session)?;
            ensure_daemon(session, opts)
        }
        other => other,
    }
}

/// Whether a response says the browser was closed, as opposed to denied,
/// parked for confirmation or failed.
fn close_completed(resp: &connection::Response) -> bool {
    resp.success
        && resp
            .data
            .as_ref()
            .and_then(|d| d.get("closed"))
            .and_then(|v| v.as_bool())
            == Some(true)
}

/// Whether the invocation asks to close every session before the `--` marker.
fn close_all_requested(args: &[String]) -> bool {
    matches!(
        args.first().map(|s| s.as_str()),
        Some("close") | Some("quit") | Some("exit")
    ) && flags::before_end_of_options(args)
        .iter()
        .any(|arg| arg == "--all")
}

/// A lost close reply is not proof that the session ended. Keep both locks
/// through the last settings write so cleanup cannot affect a replacement.
fn finish_unanswered_close(session: &str, pid: u32) -> Result<(), String> {
    let dir = get_socket_dir();
    let busy = || format!("Session '{session}' changed during close. Retry the close.");
    let _spawn = connection::try_lock_session(&dir, session).ok_or_else(busy)?;
    let _publication =
        connection::try_lock_session(&dir, &connection::publication_lock_name(session))
            .ok_or_else(busy)?;
    if !session_files::owns_session(&dir, session, pid) {
        return Err(busy());
    }
    if admission::recorded_daemon_is_running(&dir, session) {
        #[cfg(unix)]
        if let Some(target) = connection::positive_pid(pid) {
            // SAFETY: The record still identifies this single local daemon,
            // not the caller, its parent, or a process group.
            if unsafe { libc::kill(target, libc::SIGKILL) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    return Err(format!("Failed to stop daemon (pid {pid}): {err}"));
                }
            }
        }
        #[cfg(windows)]
        {
            // SAFETY: Request only PROCESS_TERMINATE for the recorded PID.
            let handle = unsafe { OpenProcess(1, 0, pid) };
            if handle != 0 {
                // SAFETY: The process handle is valid until CloseHandle below.
                unsafe { windows_sys::Win32::System::Threading::TerminateProcess(handle, 1) };
                // SAFETY: This is the sole owner of the open process handle.
                unsafe { CloseHandle(handle) };
            }
        }
        if !connection::wait_for_daemon_exit(session, Duration::from_secs(5)) {
            return Err(busy());
        }
    }
    if !connection::session_endpoint_stale(session)
        || !session_files::owns_session(&dir, session, pid)
    {
        return Err(busy());
    }
    session_files::remove_daemon_files(&dir, session);
    native::attach_record::clear(session);
    clear_closed_session(session);
    Ok(())
}

fn run_close_all(flags: &Flags) {
    // walk_daemons auto-cleans stale .pid / .sock / .stream sidecar files and
    // separates out the standalone dashboard. We only want to send `close` to
    // real session daemons; the dashboard has its own `dashboard stop`.
    let inventory = walk_daemons();
    let mut sessions: Vec<(String, Option<u32>)> = inventory
        .sessions
        .iter()
        .map(|s| (s.name.clone(), Some(s.pid)))
        .collect();

    // Sessions whose daemon is gone still hold stored security settings that
    // govern them. They are closed like the others: a daemon starts with those
    // settings, so a policy denying `close` still applies.
    let orphans = session_settings::orphan_sessions(&get_socket_dir(), |session| {
        sessions.iter().any(|(name, _)| name == session)
            || !connection::session_endpoint_stale(session)
    });
    sessions.extend(orphans.into_iter().map(|name| (name, None)));

    // A session whose daemon is gone but whose attach record survives holds no
    // browser to close and no stored settings a daemon would enforce, so it is
    // closed in place: the record and the tab binding go (#2780). Both happen
    // under the spawn lock that decided the session was idle.
    let mut closed: Vec<String> = Vec::new();
    for session in native::attach_record::recorded_sessions() {
        if sessions.iter().any(|(name, _)| *name == session) {
            continue;
        }
        let idle = connection::close_without_daemon(&session, || {
            native::tab_binding::clear(&session);
            native::attach_record::clear(&session);
        });
        if idle == Ok(true) {
            closed.push(session);
        }
    }

    if sessions.is_empty() && closed.is_empty() {
        if flags.json {
            print_json_value(json!({
                "success": true,
                "data": { "closed": 0, "sessions": [] },
            }));
        } else {
            println!("No active sessions");
        }
        return;
    }

    let mut failed: Vec<(String, String)> = Vec::new();

    for (session, pid) in &sessions {
        let started = if pid.is_none() {
            match ensure_daemon_for(session, &DaemonOptions::bare(), true) {
                Ok(result) => !result.already_running,
                Err(e) => {
                    failed.push((session.clone(), e));
                    continue;
                }
            }
        } else {
            false
        };
        let cmd = json!({ "id": gen_id(), "action": "close" });
        // A close whose response was lost leaves the daemon in an unknown
        // state; force-kill it like an unreachable one.
        let result = send_command(cmd, session).and_then(|resp| {
            if resp.code.as_deref() == Some("outcome_unknown") {
                Err(resp.error.unwrap_or_default())
            } else {
                Ok(resp)
            }
        });
        match result {
            Ok(resp) if close_completed(&resp) => {
                // The session is over, so the record that says it drives a
                // browser it did not launch must not survive it.
                native::attach_record::clear(session);
                clear_closed_session(session);
                closed.push(session.clone());
            }
            Ok(resp) => {
                // Denied, waiting for confirmation or failed: still running.
                let waiting = resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("confirmation_required"))
                    .and_then(|v| v.as_bool())
                    == Some(true);
                let mut err = match (resp.error, waiting) {
                    (Some(err), _) => err,
                    (None, true) => "close is waiting for confirmation".to_string(),
                    (None, false) => "Unknown error".to_string(),
                };
                if started {
                    // The daemon was started only to close this session; stop
                    // it so the session is left as it was found, with its
                    // stored settings. A parked confirmation goes with it.
                    connection::stop_daemon(session);
                    if waiting {
                        err = format!(
                            "close needs confirmation; run `agent-browser --session {s} close`, then `agent-browser --session {s} confirm <id>` with the id it prints",
                            s = session
                        );
                    }
                }
                failed.push((session.clone(), err));
            }
            Err(error) => {
                let Some(pid) = *pid else {
                    if started {
                        connection::stop_daemon(session);
                    }
                    failed.push((session.clone(), error));
                    continue;
                };
                match finish_unanswered_close(session, pid) {
                    Ok(()) => closed.push(session.clone()),
                    Err(reason) => failed.push((session.clone(), format!("{error}: {reason}"))),
                }
            }
        }
    }

    if flags.json {
        print_json_value(json!({
            "success": failed.is_empty(),
            "data": {
                "closed": closed.len(),
                "sessions": closed,
                "failed": failed.iter().map(|(s, e)| json!({"session": s, "error": e})).collect::<Vec<_>>(),
            },
        }));
    } else {
        for s in &closed {
            println!("{} Closed session: {}", color::green("✓"), s);
        }
        for (s, e) in &failed {
            eprintln!("{} Failed to close {}: {}", color::error_indicator(), s, e);
        }
        if closed.is_empty() && !failed.is_empty() {
            exit(1);
        }
    }

    if !failed.is_empty() {
        exit(1);
    }
}

/// An allowlist from a flag, env var or config file that holds no domain is an
/// error; an absent one means no containment was requested. The message names
/// where the empty list came from.
fn validate_allowed_domains_flag(flags: &Flags, args: &[String]) -> Result<(), String> {
    if matches!(
        env::var("AGENT_BROWSER_ALLOWED_DOMAINS"),
        Err(env::VarError::NotUnicode(_))
    ) {
        return Err("AGENT_BROWSER_ALLOWED_DOMAINS: the value is not valid UTF-8".to_string());
    }
    let Some(domains) = flags.allowed_domains.as_deref() else {
        return Ok(());
    };
    native::network::ensure_allowed_domains_not_empty(domains).map_err(|error| {
        let source = if flags::before_end_of_options(args)
            .iter()
            .any(|a| a == "--allowed-domains")
        {
            "--allowed-domains"
        } else if env::var_os("AGENT_BROWSER_ALLOWED_DOMAINS").is_some() {
            "AGENT_BROWSER_ALLOWED_DOMAINS"
        } else {
            "allowedDomains in the config file"
        };
        format!("{source}: {error}")
    })
}

/// Chat runs each tool call as a child CLI that sees only the environment, so
/// the security flags given to `chat` are passed on that way.
fn forward_security_globals(flags: &Flags) {
    if let Some(domains) = flags.allowed_domains.as_deref() {
        env::set_var("AGENT_BROWSER_ALLOWED_DOMAINS", domains.join(","));
    }
    if let Some(policy) = flags.action_policy.as_deref() {
        env::set_var("AGENT_BROWSER_ACTION_POLICY", policy);
    }
    if let Some(actions) = flags.confirm_actions.as_deref() {
        env::set_var("AGENT_BROWSER_CONFIRM_ACTIONS", actions);
    }
}

/// The most a daemon exit waits for the runtime's worker and blocking-pool
/// threads. `Runtime::drop` waits with no limit, so an exit-path await that
/// never finishes, such as a Chrome child's `wait()` or a CDP websocket send,
/// would keep the process alive after `run_daemon` has already removed the
/// session's sidecar files, leaving a daemon that nothing can see or stop
/// (issue #2994).
const DAEMON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Ends the daemon's runtime once `run_daemon` has returned, bounding the wait
/// for threads that may never finish instead of leaving it to `Runtime::drop`.
fn shutdown_daemon_runtime(rt: tokio::runtime::Runtime) {
    rt.shutdown_timeout(DAEMON_SHUTDOWN_TIMEOUT);
}

fn main() {
    // Rust ignores SIGPIPE by default, causing println! to panic on broken pipes.
    // Reset to SIG_DFL so the OS terminates the process cleanly instead.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    // Prevent MSYS/Git Bash path translation from mangling arguments
    #[cfg(windows)]
    {
        env::set_var("MSYS_NO_PATHCONV", "1");
        env::set_var("MSYS2_ARG_CONV_EXCL", "*");
    }

    // Native daemon mode: when AGENT_BROWSER_DAEMON is set, run as the daemon process
    if env::var("AGENT_BROWSER_DAEMON").is_ok() {
        // Ignore SIGPIPE so the daemon isn't killed when the parent drops
        // the piped stderr handle after confirming the daemon is ready.
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let session = env::var("AGENT_BROWSER_SESSION").unwrap_or_else(|_| "default".to_string());
        if !validation::is_valid_session_name(&session) {
            let msg = validation::session_name_error(&session);
            eprintln!("{} {}", color::error_indicator(), msg);
            exit(1);
        }
        tls::configure_process_from_env();
        let rt = match try_build_daemon_runtime("daemon") {
            Ok(rt) => rt,
            Err(error) => {
                eprintln!("{error}");
                exit(1);
            }
        };
        rt.block_on(native::daemon::run_daemon(&session));
        // The exit path has already removed this session's sidecars, so a
        // stuck await on the way out must not keep the process alive in a
        // state no CLI command can find or stop.
        shutdown_daemon_runtime(rt);
        return;
    }

    // Standalone dashboard server mode
    if env::var("AGENT_BROWSER_DASHBOARD").is_ok() {
        let port: u16 = env::var("AGENT_BROWSER_DASHBOARD_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4848);
        let rt = match try_build_daemon_runtime("dashboard") {
            Ok(rt) => rt,
            Err(error) => {
                eprintln!("{error}");
                exit(1);
            }
        };
        rt.block_on(native::stream::run_dashboard_server(port));
        shutdown_daemon_runtime(rt);
        return;
    }

    let args: Vec<String> = env::args().skip(1).collect();
    let runs_browser = flags::command_runs_browser(&args);
    if !runs_browser {
        flags::allow_unusable_security_config();
    }
    let mut flags = parse_flags(&args);
    if flags.restore_uses_session {
        flags.restore = Some(flags.session.clone());
    }
    if let Some(ref namespace) = flags.namespace {
        env::set_var("AGENT_BROWSER_NAMESPACE", namespace);
    }
    let mut clean = clean_args(&args);
    tls::configure_process(&flags);

    let options = flags::before_end_of_options(&clean);
    let has_help = options.iter().any(|a| a == "--help" || a == "-h");
    let has_version = options.iter().any(|a| a == "--version" || a == "-V");

    if has_help {
        clean.retain(|arg| arg != "--help" && arg != "-h");
        if clean.is_empty() || clean.iter().all(|arg| arg.starts_with('-')) {
            print_help();
            return;
        }
        if let Some(cmd) = clean.first() {
            if commands::is_top_level_command(cmd) {
                if !print_command_help(cmd) {
                    print_help();
                }
                return;
            }
        }
    }

    if has_version {
        print_version();
        return;
    }

    if clean.is_empty() {
        print_help();
        return;
    }

    // Handle install separately
    if clean.first().map(|s| s.as_str()) == Some("install") {
        let with_deps = args.iter().any(|a| a == "--with-deps" || a == "-d");
        run_install(with_deps);
        return;
    }

    // Handle upgrade separately
    if clean.first().map(|s| s.as_str()) == Some("upgrade") {
        run_upgrade();
        return;
    }

    // Handle doctor separately (doesn't need daemon; spawns its own scratch
    // session for the live launch test).
    if clean.first().map(|s| s.as_str()) == Some("doctor") {
        let opts = doctor::DoctorOptions {
            offline: args.iter().any(|a| a == "--offline"),
            quick: args.iter().any(|a| a == "--quick"),
            fix: args.iter().any(|a| a == "--fix"),
            json: flags.json,
            // Explicit CLI opt-in only: a global AGENT_BROWSER_WEBGPU/config
            // "webgpu": true must not make every doctor run launch the extra
            // Chrome probe (and fail on hosts missing Vulkan deps).
            webgpu: flags.cli_webgpu && flags.webgpu,
            debug: flags.debug,
            // Merged (env/config included) so the probe reflects how the
            // user's sessions actually launch.
            headed: flags.headed,
        };
        exit(doctor::run_doctor(opts));
    }

    // Handle dashboard subcommand
    if clean.first().map(|s| s.as_str()) == Some("dashboard") {
        let dashboard_args = &clean[1..];
        let command = match parse_dashboard_command(dashboard_args) {
            Ok(command) => command,
            Err(error) => {
                if flags.json {
                    print_json_error(error);
                } else {
                    eprintln!("{} {}", color::error_indicator(), error);
                }
                exit(1);
            }
        };

        // Serialize the check, bind, and publication of the dashboard sidecars.
        // Otherwise a failed concurrent start can erase the winner's ready file.
        let _lock = connection::SpawnLock::acquire("dashboard.server")
            .unwrap_or_else(|error| exit_with_error(error, flags.json));
        match command {
            DashboardCommand::Stop => {
                run_dashboard_stop(flags.json);
                return;
            }
            DashboardCommand::Start {
                port,
                allowed_origins,
            } => {
                let env_allowed_origins = env::var("AGENT_BROWSER_DASHBOARD_ALLOWED_ORIGINS").ok();
                let configured_origins = allowed_origins
                    .as_deref()
                    .or(env_allowed_origins.as_deref());
                let allowed_origins =
                    match native::stream::normalize_dashboard_allowed_origins(configured_origins) {
                        Ok(origins) => origins,
                        Err(error) => {
                            if flags.json {
                                print_json_error(error);
                            } else {
                                eprintln!("{} {}", color::error_indicator(), error);
                            }
                            exit(1);
                        }
                    };
                run_dashboard_start(port, allowed_origins, flags.json);
                return;
            }
        }
    }

    // Handle pip subcommand
    if clean.first().map(|s| s.as_str()) == Some("pip") {
        let command = pip::parse_pip_command(&clean[1..])
            .unwrap_or_else(|error| exit_with_error(error, flags.json));
        // Opening PiP can start the dashboard, so its singleton needs a separate lock.
        let _lock = connection::SpawnLock::acquire("pip.window")
            .unwrap_or_else(|error| exit_with_error(error, flags.json));
        match command {
            pip::PipCommand::Stop => run_pip_stop(flags.json),
            pip::PipCommand::Open { port } => run_pip_open(port, flags.json),
        }
        return;
    }

    // Handle profiles command (doesn't need daemon)
    if clean.first().map(|s| s.as_str()) == Some("profiles") {
        run_profiles(flags.json);
        return;
    }

    // Handle skills command (doesn't need daemon)
    if clean.first().map(|s| s.as_str()) == Some("skills") {
        skills::run_skills(&clean, flags.json);
        return;
    }

    // Handle plugin registry commands (doesn't need daemon)
    if matches!(
        clean.first().map(|s| s.as_str()),
        Some("plugin") | Some("plugins")
    ) {
        let mut clean = clean;
        commands::strip_operand_marker(&mut clean);
        plugins::run_plugin_command(&clean, &flags.plugins, flags.json);
        return;
    }

    // Handle MCP stdio server mode. This must never share stdout with normal
    // CLI output because stdout is reserved for JSON-RPC protocol messages.
    if clean.first().map(|s| s.as_str()) == Some("mcp") {
        if let Some(Some(path)) = flags::extract_config_path(&args) {
            env::set_var("AGENT_BROWSER_CONFIG", path);
        }
        if clean.get(1).map(|s| s.as_str()) == Some("call") {
            exit(mcp::run_mcp_call(&clean[2..], &flags));
        }
        if let Err(err) = mcp::run_mcp(&clean[1..], &flags) {
            eprintln!("{} {}", color::error_indicator(), err);
            exit(1);
        }
        return;
    }

    if !validation::is_valid_session_name(&flags.session) {
        let msg = format!(
            "{} Source: {}.",
            validation::session_name_error(&flags.session),
            flags.session_source
        );
        if flags.json {
            print_json_error_with_type(msg, "invalid_session_name");
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    // Handle session separately (doesn't need daemon)
    if clean.first().map(|s| s.as_str()) == Some("session") {
        run_session(&clean, &flags.session, flags.json);
        return;
    }

    // Commands that start a browser or apply settings refuse an empty allowlist.
    // Commands that cannot run a browser only warn. The list itself is left as
    // given, so anything that does reach a browser still refuses it.
    if let Err(error) = validate_allowed_domains_flag(&flags, &args) {
        if !runs_browser {
            eprintln!("{} {}", color::warning_indicator(), error);
        } else {
            if flags.json {
                print_json_error(error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    }

    // Handle chat command
    if clean.first().map(|s| s.as_str()) == Some("chat") {
        let message = if clean.len() > 1 {
            Some(clean[1..].join(" "))
        } else {
            None
        };
        forward_security_globals(&flags);
        chat::run_chat(&flags, message);
        return;
    }

    let mut cmd = match parse_command(&clean, &flags) {
        Ok(c) => c,
        Err(e) => {
            if flags.json {
                let error_type = match &e {
                    ParseError::UnknownCommand { .. } => "unknown_command",
                    ParseError::UnknownSubcommand { .. } => "unknown_subcommand",
                    ParseError::MissingArguments { .. } => "missing_arguments",
                    ParseError::InvalidValue { .. } => "invalid_value",
                    ParseError::InvalidSessionName { .. } => "invalid_session_name",
                };
                print_json_error_with_type(e.format(), error_type);
            } else {
                eprintln!("{}", color::red(&e.format()));
            }
            exit(1);
        }
    };
    // Handle close --all: close all active sessions
    if close_all_requested(&clean) {
        run_close_all(&flags);
        return;
    }
    attach_input_mode(&mut cmd, &flags);
    if flags.observe && native::observe::is_observable_command(&cmd) {
        cmd["observe"] = json!(true);
    }
    if cmd.get("action").and_then(|v| v.as_str()) == Some("poppy_join") {
        cmd["cwd"] = json!(std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default());
    }
    // Stdin batches are read before launch decisions so a batch of `read`
    // commands is recognized as browserless, like one given as arguments.
    if cmd.get("action").and_then(|v| v.as_str()) == Some("batch") && cmd.get("commands").is_none()
    {
        cmd["argv"] = json!(read_batch_stdin(&flags));
    }
    if cmd.get("action").and_then(|v| v.as_str()) == Some("close") {
        forget_before_close(&flags.session);
    } else {
        attach_tls_to_command(&mut cmd, &flags);
    }
    // Handle --password-stdin for auth save
    if cmd.get("action").and_then(|v| v.as_str()) == Some("auth_save") {
        if cmd.get("password").is_some() {
            eprintln!(
                "{} Passwords on the command line may be visible in process listings and shell history. Use --password-stdin instead.",
                color::warning_indicator()
            );
        }
        if cmd
            .get("passwordStdin")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let mut pass = String::new();
            if std::io::stdin().read_line(&mut pass).is_err() || pass.is_empty() {
                eprintln!(
                    "{} Failed to read password from stdin",
                    color::error_indicator()
                );
                exit(1);
            }
            let pass = pass.trim_end_matches('\n').trim_end_matches('\r');
            if pass.is_empty() {
                eprintln!("{} Password from stdin is empty", color::error_indicator());
                exit(1);
            }
            cmd["password"] = json!(pass);
            cmd.as_object_mut().unwrap().remove("passwordStdin");
        }
    }

    // Send plugin config with commands so an already-running daemon can use
    // current config without a restart. The daemon strips this from stream
    // broadcasts before observers see the command payload.
    attach_plugins_to_command(&mut cmd, &flags.plugins);
    attach_capabilities_to_command(&mut cmd, &flags);

    // Validate the settings before a daemon starts: a bad restore key or save
    // policy must not leave one behind.
    if let Err((error_type, message)) = validate_restore_settings(&flags) {
        if flags.json {
            print_json_error_with_type(message, error_type);
        } else {
            eprintln!("{} {}", color::error_indicator(), message);
        }
        exit(1);
    }

    // Handle state management commands locally — these are pure file operations
    // that don't need a daemon, avoiding an unnecessary daemon startup that
    // would lack runtime config like session_name. With an action policy or a
    // confirmation gate configured here or kept by the session, or with a
    // daemon already running, they go to the daemon instead so the gate covers
    // their file access as it covers every other command. A relative path the
    // caller named is resolved here first: the daemon never runs in the
    // caller's directory.
    let state_needs_daemon = state_commands_need_daemon(&flags, &cmd);
    let state_runs_on_daemon = state_needs_daemon
        || matches!(
            cmd.get("action").and_then(serde_json::Value::as_str),
            Some("state_save" | "state_load")
        );
    if state_runs_on_daemon {
        absolutize_state_paths(&mut cmd);
    }
    if !state_needs_daemon {
        if let Some(result) = native::state::dispatch_state_command(&cmd) {
            let action = cmd.get("action").and_then(|v| v.as_str());
            let resp = match result {
                Ok(data) => connection::Response {
                    success: true,
                    data: Some(data),
                    error: None,
                    code: None,
                    warning: None,
                    recorded: None,
                },
                Err(e) => connection::Response {
                    success: false,
                    data: None,
                    error: Some(e),
                    code: None,
                    warning: None,
                    recorded: None,
                },
            };
            let output_opts = OutputOptions::from_flags(&flags);
            output::print_response_with_opts(&resp, action, &output_opts);
            if !resp.success {
                exit(1);
            }
            return;
        }
    }

    let launch_mode_error = if command_is_browserless(&cmd) {
        let ca_cert = flags.ca_cert.take();
        let clear_ca_cert = std::mem::take(&mut flags.clear_ca_cert);
        let error = incompatible_launch_mode_error(&flags);
        flags.ca_cert = ca_cert;
        flags.clear_ca_cert = clear_ca_cert;
        error
    } else {
        incompatible_launch_mode_error(&flags)
    };
    if let Some(msg) = launch_mode_error {
        if flags.json {
            print_json_error(msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    if let Some(ref ca_path) = flags.ca_cert {
        if let Err(msg) = ca_bundle::load(ca_path) {
            if flags.json {
                print_json_error(&msg);
            } else {
                eprintln!("{} {}", color::error_indicator(), msg);
            }
            exit(1);
        }
        let canonical = std::path::Path::new(ca_path)
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from(ca_path));
        flags.ca_cert = Some(canonical.display().to_string());
    }

    let restore_key = restore_key_from_flags(&flags);

    let plugin_registry_json =
        serde_json::to_string(&flags.plugins).unwrap_or_else(|_| "[]".to_string());
    let command_action = cmd.get("action").and_then(|v| v.as_str());
    let is_close = command_action == Some("close");
    // `confirm` and `deny` answer a close that parked for a confirmation, and
    // the exempt daemon that parked it is the only one that can finish it. A
    // full cap must not refuse that daemon, or the cleanup the close started
    // could never complete, so these start exempt like the `close` itself while
    // the session is exempt. Any other command for the session is still
    // admitted like any other.
    let answers_parked_close = matches!(command_action, Some("confirm" | "deny"))
        && session_files::SessionFile::Exempt
            .path_in(&get_socket_dir(), &flags.session)
            .exists();
    let starts_exempt = is_close || answers_parked_close;
    let daemon_opts = DaemonOptions {
        headed: flags.headed,
        debug: flags.debug,
        executable_path: flags.executable_path.as_deref(),
        extensions: &flags.extensions,
        init_scripts: &flags.init_scripts,
        enable: &flags.enable,
        args: flags.args.as_deref(),
        user_agent: flags.user_agent.as_deref(),
        proxy: flags.proxy.as_ref().map(|p| p.server.as_str()),
        proxy_bypass: flags.proxy_bypass.as_deref(),
        proxy_username: flags.proxy.as_ref().and_then(|p| p.username.as_deref()),
        proxy_password: flags.proxy.as_ref().and_then(|p| p.password.as_deref()),
        ignore_https_errors: flags.ignore_https_errors,
        allow_file_access: flags.allow_file_access,
        hide_scrollbars: flags.hide_scrollbars,
        webgpu: flags.webgpu,
        smooth_scrolling: flags.smooth_scrolling,
        profile: flags.profile.as_deref(),
        state: flags.state.as_deref(),
        device: flags.device.as_deref(),
        session_name: restore_key,
        restore_save: flags.restore_save.as_deref(),
        restore_check_url: flags.restore_check_url.as_deref(),
        restore_check_text: flags.restore_check_text.as_deref(),
        restore_check_fn: flags.restore_check_fn.as_deref(),
        download_path: flags.download_path.as_deref(),
        allowed_domains: flags
            .allowed_domains
            .as_deref()
            .filter(|d| native::network::ensure_allowed_domains_not_empty(d).is_ok()),
        action_policy: flags.action_policy.as_deref(),
        confirm_actions: flags.confirm_actions.as_deref(),
        engine: flags.engine.as_deref(),
        pin_tab: flags.pin_tab,
        idle_timeout: flags.idle_timeout.as_deref(),
        default_timeout: flags.default_timeout,
        background: flags.background,
        no_auto_dialog: flags.no_auto_dialog,
        plugins: Some(plugin_registry_json.as_str()),
        // A close must always reach its daemon: refusing it at the ceiling
        // would block the cleanup that frees a slot. A parked close's
        // confirmation is the same cleanup one step later, so it starts the
        // same way. `close --all` already starts daemons with
        // `DaemonOptions::bare()`.
        max_sessions: if starts_exempt {
            None
        } else {
            flags.max_sessions
        },
        // The daemon records the exemption it started with, so a later
        // command cannot keep using an uncapped daemon for this session.
        close_exempt: starts_exempt,
    };

    // A `close` with no daemon to answer it and no stored settings to enforce
    // is a no-op: answer it here instead of starting a daemon only to shut it
    // down again (issue #2709). An action policy or confirmation rule
    // configured for this command keeps it on the daemon path: only the daemon
    // evaluates those before the session's state is cleared.
    if is_close && !close_needs_daemon(&flags, &cmd) {
        // The session is over: its persisted tab binding and attach record go
        // with it, as an answered close would drop them. That cleanup runs
        // under the same spawn lock as the decision, so a daemon starting at
        // the same moment cannot find the session already picked clean.
        let idle = connection::close_without_daemon(&flags.session, || {
            native::tab_binding::clear(&flags.session);
            native::attach_record::clear(&flags.session);
        });
        match idle {
            Ok(true) => {
                let resp = connection::Response {
                    success: true,
                    data: Some(json!({ "closed": false })),
                    error: None,
                    code: None,
                    warning: None,
                    recorded: None,
                };
                print_response_with_opts(&resp, Some("close"), &OutputOptions::from_flags(&flags));
                return;
            }
            Ok(false) => {}
            Err(e) => {
                if flags.json {
                    print_json_error(e);
                } else {
                    eprintln!("{} {}", color::error_indicator(), e);
                }
                exit(1);
            }
        }
    }
    let daemon_result = match ensure_daemon_for(&flags.session, &daemon_opts, is_close) {
        Ok(result) => result,
        Err(e) => {
            print_daemon_start_error(&flags, &e);
            exit(1);
        }
    };
    let _daemon_was_already_running = daemon_result.already_running;
    let daemon_restarted = daemon_result.restarted;
    if flags.default_timeout.is_none() {
        commands::inherit_wait_timeout(
            &mut cmd,
            connection::running_daemon_default_timeout(&flags.session),
        );
    }

    let launch_flags =
        validate_cdp_flags(&flags, &cmd).and_then(|()| validate_capabilities_flag(&flags, &cmd));
    if let Err(msg) = launch_flags {
        if flags.json {
            print_json_error(&msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    // The settings this invocation set ride on the command. The daemon plans
    // them against the running session and reports what changed.
    if let Some(wire) = command_settings(&flags, &cmd).to_wire() {
        cmd["settings"] = wire;
    }

    // Handle batch command: from args or stdin
    if cmd.get("action").and_then(|v| v.as_str()) == Some("batch") {
        let bail = cmd.get("bail").and_then(|v| v.as_bool()).unwrap_or(false);
        let omit_command = cmd
            .get("omitCommand")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let arg_commands = cmd
            .get("commands")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(commands::shell_words_split)
                    .collect::<Vec<Vec<String>>>()
            })
            .or_else(|| serde_json::from_value(cmd.get("argv")?.clone()).ok());
        run_batch(&flags, &daemon_opts, bail, omit_command, arg_commands);
        return;
    }

    let output_opts = OutputOptions::from_flags(&flags);
    // The daemon this close started exists only to answer it. When the close
    // does not complete, stop it, so the exemption does not leave a daemon and
    // a browser running. A close parked for a later `confirm` is the
    // exception: only that daemon can answer the confirmation.
    let close_started_daemon = is_close && !daemon_result.already_running;

    match send_command_with_respawn(cmd.clone(), &flags.session, &daemon_opts) {
        Ok(mut resp) => {
            if daemon_restarted {
                mark_restarted_background(&mut resp);
            }
            if flags.confirm_interactive && confirmation_prompt_from_response(&resp).is_some() {
                resp = run_interactive_confirmations(resp, &flags, &output_opts);
                if daemon_restarted {
                    mark_restarted_background(&mut resp);
                }
                if !resp.success {
                    if close_daemon_should_stop(close_started_daemon, &resp) {
                        connection::stop_daemon(&flags.session);
                    }
                    exit(1);
                }
                if close_daemon_should_stop(close_started_daemon, &resp) {
                    connection::stop_daemon(&flags.session);
                }
                return;
            }
            let success = resp.success;
            // Extract action for context-specific output handling
            let action = cmd.get("action").and_then(|v| v.as_str());
            if action == Some("close") && close_completed(&resp) {
                clear_closed_session(&flags.session);
            }
            if close_daemon_should_stop(close_started_daemon, &resp) {
                connection::stop_daemon(&flags.session);
            }
            print_response_with_opts(&resp, action, &output_opts);
            if !success {
                exit(1);
            }
        }
        Err(e) => {
            if close_started_daemon {
                connection::stop_daemon(&flags.session);
            }
            print_daemon_start_error(&flags, &e);
            exit(1);
        }
    }
}

/// send_command plus the daemon-shutdown-race recovery: ensure_daemon no
/// longer pays a settle-sleep on every invocation, so a daemon that exited
/// right after its liveness check surfaces as an unreachable socket on the
/// request itself. Respawn once and retry before reporting failure.
fn send_command_with_respawn(
    cmd: serde_json::Value,
    session: &str,
    daemon_opts: &DaemonOptions,
) -> Result<connection::Response, String> {
    let first_attempt = send_command(cmd.clone(), session);
    match first_attempt {
        Err(ref e) if daemon_unreachable(e) => match ensure_daemon(session, daemon_opts) {
            Ok(_) => send_command(cmd, session),
            // The replacement was refused by admission. That refusal is the
            // useful error, not the socket that just went away.
            Err(e) if admission::is_session_limit(&e) || admission::is_admission_timeout(&e) => {
                Err(e)
            }
            Err(_) => first_attempt,
        },
        other => other,
    }
}

/// Read batch commands given on stdin as a JSON array of string arrays.
fn read_batch_stdin(flags: &Flags) -> Vec<Vec<String>> {
    use std::io::Read as _;

    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        if flags.json {
            print_json_error(format!("Failed to read stdin: {}", e));
        } else {
            eprintln!("{} Failed to read stdin: {}", color::error_indicator(), e);
        }
        exit(1);
    }

    match serde_json::from_str(&input) {
        Ok(c) => c,
        Err(e) => {
            if flags.json {
                print_json_error(format!(
                    "Invalid JSON input: {}. Expected an array of string arrays, e.g. [[\"open\", \"https://example.com\"], [\"snapshot\"]]",
                    e
                ));
            } else {
                eprintln!(
                    "{} Invalid JSON input: {}. Expected an array of string arrays.",
                    color::error_indicator(),
                    e
                );
            }
            exit(1);
        }
    }
}

/// Index of the batch item whose reply carries the observation: the last item
/// that parses to a page-changing command, unless a later `snapshot` shows the
/// change itself. Items are parsed without reading stdin or import files and
/// without printing notices, so planning cannot block on input or report on a
/// command the run has not reached. An item that fails to parse fills neither
/// role: the run reports its error and the observation stays where it was.
fn observe_index(commands: &[Vec<String>], flags: &Flags) -> Option<usize> {
    let parsed: Vec<Option<Result<serde_json::Value, ParseError>>> = commands::dry_parse(|| {
        commands
            .iter()
            .map(|item| (!item.is_empty()).then(|| commands::parse_batch_command(item, flags)))
            .collect()
    });
    let last = parsed.iter().rposition(
        |item| matches!(item, Some(Ok(cmd)) if native::observe::is_observable_command(cmd)),
    )?;
    let later_snapshot = parsed[last + 1..].iter().any(|item| {
        matches!(
            item,
            Some(Ok(cmd))
                if cmd.get("action").and_then(serde_json::Value::as_str) == Some("snapshot")
        )
    });
    (!later_snapshot).then_some(last)
}

/// Runs a batch, optionally omitting command arrays without redacting errors or response data.
fn run_batch(
    flags: &Flags,
    daemon_opts: &DaemonOptions,
    bail: bool,
    omit_command: bool,
    arg_commands: Option<Vec<Vec<String>>>,
) {
    let commands: Vec<Vec<String>> = arg_commands.unwrap_or_else(|| read_batch_stdin(flags));

    if commands.is_empty() {
        if flags.json {
            println!("[]");
        }
        return;
    }

    let output_opts = OutputOptions::from_flags(flags);

    let observe_at = flags
        .observe
        .then(|| observe_index(&commands, flags))
        .flatten();

    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut had_error = false;
    let mut relaunch_applied = false;

    for (i, cmd_args) in commands.iter().enumerate() {
        if cmd_args.is_empty() {
            continue;
        }

        let mut parsed = match commands::parse_batch_command(cmd_args, flags) {
            Ok(mut c) => {
                if flags.default_timeout.is_none() {
                    commands::inherit_wait_timeout(
                        &mut c,
                        connection::running_daemon_default_timeout(&flags.session),
                    );
                }
                c
            }
            Err(e) => {
                had_error = true;
                if flags.json {
                    results.push(batch_parse_error_result(i, cmd_args, &e, omit_command));
                    if bail {
                        break;
                    }
                } else {
                    eprintln!(
                        "{} Command {}: {}",
                        color::error_indicator(),
                        i + 1,
                        batch_error_text(&e.format())
                    );
                    if bail {
                        exit(1);
                    }
                }
                continue;
            }
        };
        attach_input_mode(&mut parsed, flags);
        if parsed.get("action").and_then(|v| v.as_str()) == Some("close") {
            tls::clear_session(&flags.session);
        } else {
            attach_tls_to_command(&mut parsed, flags);
        }

        let action = parsed
            .get("action")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        attach_plugins_to_command(&mut parsed, &flags.plugins);
        attach_capabilities_to_command(&mut parsed, flags);
        let settings = batch_item_settings(flags, &parsed, relaunch_applied);
        if let Some(wire) = settings.to_wire() {
            parsed["settings"] = wire;
        }
        if Some(i) == observe_at {
            parsed["observe"] = json!(true);
        }

        match send_command_with_respawn(parsed, &flags.session, daemon_opts) {
            Ok(resp) => {
                if action.as_deref() == Some("close") && close_completed(&resp) {
                    clear_closed_session(&flags.session);
                }
                relaunch_applied |= response_applied_relaunch(&resp);
                if flags.json {
                    let mut result = batch_result_identity(i, cmd_args, omit_command);
                    attach_batch_response(&mut result, &resp);
                    results.push(result);
                } else {
                    if i > 0 {
                        println!();
                    }
                    print_response_with_opts(&resp, action.as_deref(), &output_opts);
                }
                if !resp.success {
                    had_error = true;
                    if bail {
                        if !flags.json {
                            exit(1);
                        }
                        break;
                    }
                }
            }
            Err(e) => {
                had_error = true;
                if flags.json {
                    let mut result = batch_result_identity(i, cmd_args, omit_command);
                    result["success"] = json!(false);
                    result["error"] = json!(batch_error_text(&e));
                    results.push(result);
                    if bail {
                        break;
                    }
                } else {
                    eprintln!(
                        "{} Command {}: {}",
                        color::error_indicator(),
                        i + 1,
                        batch_error_text(&e)
                    );
                    if bail {
                        exit(1);
                    }
                }
            }
        }
    }

    if flags.json {
        println!(
            "{}",
            serde_json::to_string(&results).unwrap_or_else(|_| "[]".to_string())
        );
    }

    if had_error {
        exit(1);
    }
}

const REDACTED_COMMAND_ARG: &str = "[redacted]";

/// Replaces every operand from `start` onward, keeping `--` separators so the
/// echoed argv still shows where the header value began.
fn redact_command_operands(command: &mut [String], start: usize) {
    for argument in command.iter_mut().skip(start) {
        if argument != "--" {
            *argument = REDACTED_COMMAND_ARG.to_string();
        }
    }
}

/// The `--flag=` prefix of a `--flag=<value>` argument that carries a secret-bearing payload.
fn header_equals_form_flag(argument: &str) -> Option<&'static str> {
    ["--headers=", "--cdp-headers=", "--capabilities="]
        .into_iter()
        .find(|flag| {
            argument
                .strip_prefix(flag)
                .is_some_and(|value| !value.is_empty())
        })
}

/// Header and capability payloads can carry tokens, and batch errors echo the
/// command array. Replace every operand after `set headers`, `--headers`,
/// `--cdp-headers`, or `--capabilities` before that echo.
fn redact_batch_command(command: &[String]) -> Vec<String> {
    let mut redacted = command.to_vec();
    let mut index = 0;
    while index < redacted.len() {
        if matches!(
            redacted[index].as_str(),
            "--headers" | "--cdp-headers" | "--capabilities"
        ) {
            redact_command_operands(&mut redacted, index + 1);
            break;
        }
        if let Some(flag) = header_equals_form_flag(&redacted[index]) {
            redacted[index] = format!("{flag}{REDACTED_COMMAND_ARG}");
        } else if redacted[index] == "set"
            && redacted.get(index + 1).map(String::as_str) == Some("headers")
        {
            redact_command_operands(&mut redacted, index + 2);
            break;
        }
        index += 1;
    }
    redacted
}

fn batch_result_identity(
    index: usize,
    command: &[String],
    omit_command: bool,
) -> serde_json::Value {
    if omit_command {
        json!({ "index": index })
    } else {
        json!({ "command": redact_batch_command(command) })
    }
}

/// Header payloads can carry tokens, so a diagnostic copied into a batch
/// result must not echo a `--headers=` or `--cdp-headers=` value either.
fn redact_header_payloads(message: &str) -> String {
    const FLAGS: [&str; 2] = ["--headers=", "--cdp-headers="];
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    loop {
        let next = FLAGS
            .iter()
            .filter_map(|flag| rest.find(flag).map(|at| (at, flag.len())))
            .min_by_key(|(at, _)| *at);
        let Some((at, flag_len)) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..at + flag_len]);
        let payload = &rest[at + flag_len..];
        // A JSON object payload can hold quotes and braces, so skip a balanced
        // object whole; any other payload ends at its delimiter.
        let end = if payload.starts_with('{') {
            balanced_object_len(payload)
        } else {
            payload
                .find(|ch: char| {
                    ch.is_whitespace() || matches!(ch, '\'' | '"' | ')' | ']' | '}' | '\n')
                })
                .unwrap_or(payload.len())
        };
        out.push_str(REDACTED_COMMAND_ARG);
        rest = &payload[end..];
    }
}

/// Length of the balanced `{...}` at the start of `payload`, or all of it when
/// the object never closes.
fn balanced_object_len(payload: &str) -> usize {
    let mut depth = 0_i64;
    let mut quote = None;
    for (index, ch) in payload.char_indices() {
        match quote {
            Some(expected) if ch == expected => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '{' => depth += 1,
            None if ch == '}' => {
                depth -= 1;
                if depth == 0 {
                    return index + 1;
                }
            }
            None => {}
        }
    }
    payload.len()
}

/// The diagnostic recorded for a batch item, with header payloads redacted.
/// Copies the daemon response fields a batch result mirrors, including the
/// machine-readable code the single-command serialization also emits.
fn attach_batch_response(result: &mut serde_json::Value, resp: &crate::connection::Response) {
    result["success"] = json!(resp.success);
    result["result"] = json!(resp.data);
    result["error"] = json!(resp.error);
    if let Some(ref code) = resp.code {
        result["code"] = json!(code);
    }
    if let Some(ref warning) = resp.warning {
        result["warning"] = json!(warning);
    }
}

fn batch_error_text(message: &str) -> String {
    redact_header_payloads(message)
}

/// The JSON failure record for a batch item that failed to parse.
fn batch_parse_error_result(
    index: usize,
    command: &[String],
    error: &ParseError,
    omit_command: bool,
) -> serde_json::Value {
    let mut result = batch_result_identity(index, command, omit_command);
    result["success"] = json!(false);
    result["error"] = json!(batch_error_text(&error.format()));
    result
}

/// Bounded Tokio runtime for long-lived daemon and dashboard processes.
/// Avoids spawning one worker thread per CPU core (16-20+ on Apple Silicon)
/// when each daemon only services a handful of local IPC/CDP tasks.
const DAEMON_WORKER_THREADS: usize = 2;
const DAEMON_MAX_BLOCKING_THREADS: usize = 4;

fn try_build_daemon_runtime(role: &str) -> std::io::Result<tokio::runtime::Runtime> {
    // Reserve stdio before Tokio can use a vacant slot for its reactor.
    #[cfg(unix)]
    native::daemon::fill_closed_stdio().map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("Failed to initialize {role} stdio: {error}"),
        )
    })?;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(DAEMON_WORKER_THREADS)
        .max_blocking_threads(DAEMON_MAX_BLOCKING_THREADS)
        .enable_all()
        .build()
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Failed to create {role} tokio runtime: {error}"),
            )
        })
}

#[cfg(test)]
fn build_daemon_runtime() -> tokio::runtime::Runtime {
    try_build_daemon_runtime("daemon").expect("Failed to create tokio runtime")
}

#[cfg(test)]
#[path = "main/tests/mod.rs"]
mod tests;
