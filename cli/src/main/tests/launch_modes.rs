use crate::flags::Flags;

use super::{flags_with_defaults, isolated_parse_flags, launch_mode_flags};

fn with_ca(mut flags: Flags) -> Flags {
    flags.ca_cert = Some("/tmp/ca.pem".to_string());
    flags
}

fn with_webgpu(mut flags: Flags) -> Flags {
    flags.webgpu = true;
    flags
}

#[test]
fn default_targets_never_conflict_with_each_other_or_with_cli_flags() {
    type TargetDefaults<'a> = (&'a [&'a str], Option<&'a str>, Option<&'a str>, bool);
    let cases: &[TargetDefaults<'_>] = &[
        // A default cdp plus -p, --auto-connect or a blank -p.
        (&["-p", "nope", "get", "url"], Some("9222"), None, false),
        (&["-p", "", "get", "url"], Some("9222"), None, false),
        (&["--auto-connect", "get", "url"], Some("9222"), None, false),
        // A default provider plus --cdp.
        (&["--cdp", "9222", "get", "url"], None, Some("ios"), false),
        // Two defaults resolve by precedence.
        (&["get", "url"], Some("9222"), Some("ios"), false),
        (&["get", "url"], None, Some("ios"), true),
        (&["get", "url"], Some("9222"), None, true),
    ];

    for &(args, cdp, provider, auto) in cases {
        let (flags, _) = flags_with_defaults(args, cdp, provider, auto);
        assert_eq!(
            crate::incompatible_launch_mode_error(&flags),
            None,
            "args={args:?} cdp={cdp:?} provider={provider:?} auto={auto}"
        );
    }
}

#[test]
fn incompatible_launch_mode_rejects_conflicting_combinations() {
    let mut no_auto_conflict = launch_mode_flags(true, false, false, false);
    no_auto_conflict.no_auto_connect = true;

    let mut ca_clear = with_ca(launch_mode_flags(false, false, false, false));
    ca_clear.clear_ca_cert = true;

    let mut ca_ignore_errors = with_ca(launch_mode_flags(false, false, false, false));
    ca_ignore_errors.ignore_https_errors = true;

    let mut ca_profile = with_ca(launch_mode_flags(false, false, false, false));
    ca_profile.profile = Some("/tmp/profile".to_string());

    let mut ca_lightpanda = with_ca(launch_mode_flags(false, false, false, false));
    ca_lightpanda.engine = Some("lightpanda".to_string());

    let cases = [
        (
            launch_mode_flags(false, true, true, false),
            "Cannot use --cdp and -p/--provider together",
        ),
        (
            launch_mode_flags(true, true, false, false),
            "Cannot use --auto-connect and --cdp together",
        ),
        (
            launch_mode_flags(true, false, true, false),
            "Cannot use --auto-connect and -p/--provider together",
        ),
        (
            launch_mode_flags(false, false, true, true),
            "Cannot use --extension with -p/--provider (extensions require local browser)",
        ),
        (
            no_auto_conflict,
            "Cannot use --auto-connect and --no-auto-connect together",
        ),
        (
            with_webgpu(launch_mode_flags(false, false, true, false)),
            "Cannot use --webgpu with -p/--provider (the WebGPU preset requires a local browser launch; pass --webgpu false to override env/config)",
        ),
        (
            with_webgpu(launch_mode_flags(true, false, false, false)),
            "Cannot use --webgpu with --auto-connect (the WebGPU preset requires a local browser launch; pass --webgpu false to override env/config)",
        ),
        (
            with_ca(launch_mode_flags(false, true, false, false)),
            "Cannot use --ca-cert with --cdp (--ca-cert requires a locally launched Chromium browser on Linux)",
        ),
        (
            with_ca(launch_mode_flags(true, false, false, false)),
            "Cannot use --ca-cert with --auto-connect (--ca-cert requires a locally launched Chromium browser on Linux)",
        ),
        (
            ca_ignore_errors,
            "Cannot use --ca-cert with --ignore-https-errors",
        ),
        (
            ca_profile,
            "Cannot use --ca-cert with --profile because isolated CA trust would change the profile's NSS environment",
        ),
        (
            ca_lightpanda,
            "--ca-cert is supported only with the Chrome engine on Linux",
        ),
        (ca_clear, "Cannot use --ca-cert with --no-ca-cert"),
    ];

    for (flags, expected) in cases {
        assert_eq!(
            crate::incompatible_launch_mode_error(&flags),
            Some(expected)
        );
    }
}

#[test]
fn compatible_launch_modes_are_allowed() {
    let mut no_auto_reset = launch_mode_flags(false, false, false, false);
    no_auto_reset.no_auto_connect = true;

    let attach_with_launch_only = |engine: Option<&str>| {
        let mut flags = with_webgpu(launch_mode_flags(false, true, false, true));
        flags.engine = engine.map(str::to_string);
        flags
    };

    let mut provider_with_ca = launch_mode_flags(false, false, true, false);
    provider_with_ca.ca_cert = Some("/tmp/proxy-ca.pem".to_string());

    let cases = [
        launch_mode_flags(true, false, false, false),
        launch_mode_flags(false, true, false, false),
        launch_mode_flags(false, false, true, false),
        no_auto_reset,
        with_webgpu(launch_mode_flags(false, false, false, false)),
        attach_with_launch_only(None),
        attach_with_launch_only(Some("firefox")),
        provider_with_ca,
    ];

    for flags in cases {
        assert_eq!(crate::incompatible_launch_mode_error(&flags), None);
    }
}

#[test]
fn docs_proxy_ca_config_uses_compatible_options() {
    let docs = include_str!("../../../../docs/content/docs/configuration.mdx");
    let marker = "### Behind a Proxy";
    let example = docs
        .split_once(marker)
        .and_then(|(_, rest)| rest.split_once("```json"))
        .and_then(|(_, rest)| rest.split_once("```"))
        .map(|(json, _)| json.trim())
        .expect("docs proxy CA configuration example");
    let config: crate::flags::Config = serde_json::from_str(example).unwrap();
    let mut flags = isolated_parse_flags(&[]);
    flags.profile = config.profile;
    flags.ignore_https_errors = config.ignore_https_errors.unwrap_or(false);
    flags.ca_cert = config.ca_cert;
    flags.clear_ca_cert = config.clear_ca_cert.unwrap_or(false);
    flags.cdp = config.cdp;
    flags.auto_connect = config.auto_connect.unwrap_or(false);
    flags.provider = config.provider;
    flags.engine = config.engine;

    let error = crate::incompatible_launch_mode_error(&flags);
    assert!(
        error.is_none()
            || error
                == Some(
                    "--ca-cert browser trust is currently supported only on Linux (read, install, upgrade, and doctor accept it on every platform)"
                ),
        "docs proxy CA configuration is incompatible: {error:?}"
    );
}
