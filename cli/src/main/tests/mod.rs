use crate::flags::Flags;

mod batch;
mod contracts;
mod launch_modes;
mod lifecycle;
mod settings;

pub(super) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

pub(super) fn isolated_parse_flags(args: &[&str]) -> Flags {
    let home = tempfile::tempdir().expect("create temporary HOME");
    let env = crate::test_utils::EnvGuard::clear_prefix(
        "AGENT_BROWSER_",
        &[
            "HOME",
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ],
    );
    env.set("HOME", home.path().to_str().expect("UTF-8 tempdir path"));
    let owned = strings(args);
    crate::flags::parse_flags(&owned)
}

pub(super) fn flags_and_command(args: &[&str]) -> (Flags, serde_json::Value) {
    let owned = strings(args);
    let flags = isolated_parse_flags(args);
    let cmd = crate::commands::parse_command(&crate::flags::clean_args(&owned), &flags)
        .unwrap_or_else(|_| serde_json::json!({ "action": "url" }));
    (flags, cmd)
}

/// Flags as parsed with `AGENT_BROWSER_*` values for the connection targets,
/// which are session defaults.
pub(super) fn flags_with_defaults(
    args: &[&str],
    cdp: Option<&str>,
    provider: Option<&str>,
    auto_connect: bool,
) -> (Flags, serde_json::Value) {
    let (mut flags, cmd) = flags_and_command(args);
    if !flags.cli_cdp {
        flags.cdp = cdp.map(str::to_string).or(flags.cdp);
    } else {
        flags.default_cdp = cdp.map(str::to_string);
    }
    if !flags.cli_provider {
        flags.provider = provider.map(str::to_string).or(flags.provider);
    }
    if !flags.cli_auto_connect {
        flags.auto_connect = auto_connect || flags.auto_connect;
    }
    (flags, cmd)
}

pub(super) fn launch_mode_flags(
    auto_connect: bool,
    cdp: bool,
    provider: bool,
    extensions: bool,
) -> Flags {
    let mut flags = isolated_parse_flags(&[]);
    flags.auto_connect = auto_connect;
    flags.cli_auto_connect = auto_connect;
    flags.cdp = cdp.then(|| "9222".to_string());
    flags.cli_cdp = cdp;
    flags.provider = provider.then(|| "ios".to_string());
    flags.cli_provider = provider;
    flags.extensions = if extensions {
        vec!["/tmp/ext".to_string()]
    } else {
        Vec::new()
    };
    flags
}
