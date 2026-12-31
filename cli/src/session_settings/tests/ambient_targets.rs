use serde_json::{json, Value};

use super::super::{effective_targets, Connection, Key, Patch, Running};
use super::{blank_flags, changed_keys, is, parse_with_env, patch_of, running_with};
use crate::flags::Flags;

const ENV_HEADERS: &str = r#"{"Authorization":"env"}"#;
const OWN_HEADERS: &str = r#"{"Authorization":"own"}"#;

fn ambient_flags(cdp: Option<&str>, provider: Option<&str>, headers: Option<&str>) -> Flags {
    let mut f = blank_flags();
    f.cdp = cdp.map(str::to_string);
    f.provider = provider.map(str::to_string);
    f.cdp_headers = headers.map(str::to_string);
    f
}

#[test]
fn effective_targets_and_blank_ambient_precedence() {
    // Two defaults: cdp > auto-connect > provider.
    let both = ambient_flags(Some("9222"), Some("ios"), None);
    let t = effective_targets(&both);
    assert_eq!(t.cdp.as_deref(), Some("9222"));
    assert_eq!(t.provider, None);
    let p = Patch::from_flags(&both);
    assert!(p.get(Key::Cdp).is_some() && p.get(Key::Provider).is_none());

    let mut auto = ambient_flags(None, Some("ios"), None);
    auto.auto_connect = true;
    let t = effective_targets(&auto);
    assert!(t.auto_connect && t.provider.is_none());

    // Blank ambient values name nothing.
    let blank_ambient = Patch::from_flags(&ambient_flags(Some("  "), None, Some("  ")));
    assert!(blank_ambient.get(Key::Cdp).is_none());
    assert!(blank_ambient.get(Key::CdpHeaders).is_none());

    // Explicit target drops every default.
    let mut cli_provider = ambient_flags(Some("9222"), Some("ios"), None);
    cli_provider.cli_provider = true;
    let t = effective_targets(&cli_provider);
    assert_eq!((t.cdp, t.provider.as_deref()), (None, Some("ios")));

    let mut cli_cdp = ambient_flags(Some("9222"), Some("ios"), None);
    cli_cdp.cli_cdp = true;
    let t = effective_targets(&cli_cdp);
    assert_eq!((t.cdp.as_deref(), t.provider), (Some("9222"), None));

    // Explicit blank `-p ""` resets the session while keeping the ambient default for post-reset fallback.
    let mut reset = ambient_flags(Some("9222"), Some(""), None);
    reset.cli_provider = true;
    let t = effective_targets(&reset);
    assert_eq!(t.cdp.as_deref(), Some("9222"));
    assert_eq!(t.provider.as_deref(), Some(""));
}

#[test]
fn ambient_target_resolution_table() {
    struct Case {
        name: &'static str,
        running: Vec<(Key, Value)>,
        flags: Flags,
        expected: Connection,
        relaunch: bool,
    }

    let mut cli_provider_beats_ambient =
        ambient_flags(Some("ws://env.example/cdp"), Some("ios"), None);
    cli_provider_beats_ambient.cli_provider = true;

    let mut reset_auto_connect = ambient_flags(Some("ws://env.example/cdp"), None, None);
    reset_auto_connect.no_auto_connect = true;

    let mut reset_provider = ambient_flags(Some("ws://env.example/cdp"), Some(""), None);
    reset_provider.cli_provider = true;

    let mut reset_same_endpoint = ambient_flags(Some("ws://env.example/cdp"), Some(""), None);
    reset_same_endpoint.cli_provider = true;

    let cases = vec![
        Case {
            name: "ambient cdp does not replace running cdp",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: ambient_flags(Some("ws://b.example/cdp"), None, None),
            expected: Connection::Cdp("ws://a.example/cdp".into()),
            relaunch: false,
        },
        Case {
            name: "ambient provider does not replace running cdp",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: ambient_flags(None, Some("ios"), None),
            expected: Connection::Cdp("ws://a.example/cdp".into()),
            relaunch: false,
        },
        Case {
            name: "ambient target applies to a targetless session",
            running: vec![],
            flags: ambient_flags(Some("ws://b.example/cdp"), None, None),
            expected: Connection::Cdp("ws://b.example/cdp".into()),
            relaunch: true,
        },
        Case {
            name: "explicit target replaces running target and beats ambient",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: cli_provider_beats_ambient,
            expected: Connection::Provider("ios".into()),
            relaunch: true,
        },
        Case {
            name: "no-auto-connect reset lets ambient target apply",
            running: vec![(Key::AutoConnect, json!(true))],
            flags: reset_auto_connect,
            expected: Connection::Cdp("ws://env.example/cdp".into()),
            relaunch: true,
        },
        Case {
            name: "empty provider reset lets ambient target apply",
            running: vec![(Key::Provider, json!("ios"))],
            flags: reset_provider,
            expected: Connection::Cdp("ws://env.example/cdp".into()),
            relaunch: true,
        },
        Case {
            name: "empty provider reset reapplies same ambient target",
            running: vec![(Key::Cdp, json!("ws://env.example/cdp"))],
            flags: reset_same_endpoint,
            expected: Connection::Cdp("ws://env.example/cdp".into()),
            relaunch: true,
        },
    ];

    for case in cases {
        let plan = running_with(&case.running).plan(&Patch::from_flags(&case.flags));
        assert_eq!(plan.next.connection(), case.expected, "{}", case.name);
        assert_eq!(plan.relaunch, case.relaunch, "{}", case.name);
        if !case.relaunch {
            assert!(plan.changes.is_empty(), "{}", case.name);
        }
    }
}

#[test]
fn ambient_and_explicit_headers_isolation_table() {
    struct Case {
        name: &'static str,
        running: Vec<(Key, Value)>,
        flags: Flags,
        expected_connection: Connection,
        expected_headers: Option<&'static str>,
        expected_changes: Option<Vec<Key>>,
    }

    let with_cli_headers = |cdp, provider, headers| {
        let mut f = ambient_flags(cdp, provider, headers);
        f.cli_cdp_headers = true;
        f
    };

    let mut reset_with_cli_headers =
        with_cli_headers(Some("ws://b.example/cdp"), Some(""), Some(OWN_HEADERS));
    reset_with_cli_headers.cli_provider = true;

    let mut cli_cdp_with_env_headers =
        ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS));
    cli_cdp_with_env_headers.cli_cdp = true;

    let cases = vec![
        Case {
            name: "env headers for skipped ambient endpoint never reach running endpoint",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: ambient_flags(Some("ws://b.example/cdp"), None, Some(ENV_HEADERS)),
            expected_connection: Connection::Cdp("ws://a.example/cdp".into()),
            expected_headers: None,
            expected_changes: Some(vec![]),
        },
        Case {
            name: "cli headers for skipped ambient endpoint never reach running endpoint",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: with_cli_headers(Some("ws://b.example/cdp"), None, Some(OWN_HEADERS)),
            expected_connection: Connection::Cdp("ws://a.example/cdp".into()),
            expected_headers: None,
            expected_changes: Some(vec![]),
        },
        Case {
            name: "cli headers for skipped ambient endpoint do not overwrite running headers",
            running: vec![
                (Key::Cdp, json!("ws://a.example/cdp")),
                (Key::CdpHeaders, json!(r#"{"Authorization":"a"}"#)),
            ],
            flags: with_cli_headers(Some("ws://b.example/cdp"), None, Some(OWN_HEADERS)),
            expected_connection: Connection::Cdp("ws://a.example/cdp".into()),
            expected_headers: Some(r#"{"Authorization":"a"}"#),
            expected_changes: Some(vec![]),
        },
        Case {
            name: "cli headers alone update the attached endpoint",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: with_cli_headers(None, None, Some(OWN_HEADERS)),
            expected_connection: Connection::Cdp("ws://a.example/cdp".into()),
            expected_headers: Some(OWN_HEADERS),
            expected_changes: Some(vec![Key::CdpHeaders]),
        },
        Case {
            name: "cli headers with matching ambient endpoint update it",
            running: vec![(Key::Cdp, json!("ws://a.example/cdp"))],
            flags: with_cli_headers(Some("ws://a.example/cdp"), None, Some(OWN_HEADERS)),
            expected_connection: Connection::Cdp("ws://a.example/cdp".into()),
            expected_headers: Some(OWN_HEADERS),
            expected_changes: Some(vec![Key::CdpHeaders]),
        },
        Case {
            name: "cli headers join an attaching ambient endpoint",
            running: vec![],
            flags: with_cli_headers(Some("ws://b.example/cdp"), None, Some(OWN_HEADERS)),
            expected_connection: Connection::Cdp("ws://b.example/cdp".into()),
            expected_headers: Some(OWN_HEADERS),
            expected_changes: Some(vec![Key::Cdp, Key::CdpHeaders]),
        },
        Case {
            name: "cli headers join an ambient endpoint after explicit provider reset",
            running: vec![(Key::Provider, json!("ios"))],
            flags: reset_with_cli_headers,
            expected_connection: Connection::Cdp("ws://b.example/cdp".into()),
            expected_headers: Some(OWN_HEADERS),
            expected_changes: None,
        },
        Case {
            name: "env headers never replace connect-attached session headers",
            running: vec![
                (Key::Cdp, json!("wss://a.example/cdp")),
                (Key::CdpHeaders, json!(OWN_HEADERS)),
            ],
            flags: ambient_flags(Some("wss://env.example/cdp"), None, Some(ENV_HEADERS)),
            expected_connection: Connection::Cdp("wss://a.example/cdp".into()),
            expected_headers: Some(OWN_HEADERS),
            expected_changes: Some(vec![]),
        },
        Case {
            name: "orphan env headers without endpoint do not reach attached cdp",
            running: vec![(Key::Cdp, json!("wss://a.example/cdp"))],
            flags: ambient_flags(None, None, Some(ENV_HEADERS)),
            expected_connection: Connection::Cdp("wss://a.example/cdp".into()),
            expected_headers: None,
            expected_changes: Some(vec![]),
        },
        Case {
            name: "orphan env headers without endpoint do not reach provider session",
            running: vec![(Key::Provider, json!("ios"))],
            flags: ambient_flags(None, None, Some(ENV_HEADERS)),
            expected_connection: Connection::Provider("ios".into()),
            expected_headers: None,
            expected_changes: Some(vec![]),
        },
        Case {
            name: "env headers accompany explicit --cdp",
            running: vec![(Key::Cdp, json!("wss://a.example/cdp"))],
            flags: cli_cdp_with_env_headers,
            expected_connection: Connection::Cdp("wss://b.example/cdp".into()),
            expected_headers: Some(ENV_HEADERS),
            expected_changes: Some(vec![Key::Cdp, Key::CdpHeaders]),
        },
        Case {
            name: "env headers accompany attaching ambient endpoint",
            running: vec![],
            flags: ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS)),
            expected_connection: Connection::Cdp("wss://b.example/cdp".into()),
            expected_headers: Some(ENV_HEADERS),
            expected_changes: Some(vec![Key::Cdp, Key::CdpHeaders]),
        },
        Case {
            name: "rotated env headers reconnect on the same ambient endpoint",
            running: vec![
                (Key::Cdp, json!("wss://a.example/cdp")),
                (Key::CdpHeaders, json!(r#"{"A":"old"}"#)),
            ],
            flags: ambient_flags(Some("wss://a.example/cdp"), None, Some(ENV_HEADERS)),
            expected_connection: Connection::Cdp("wss://a.example/cdp".into()),
            expected_headers: Some(ENV_HEADERS),
            expected_changes: Some(vec![Key::CdpHeaders]),
        },
        Case {
            name: "rotated env headers for another endpoint are dropped",
            running: vec![
                (Key::Cdp, json!("wss://a.example/cdp")),
                (Key::CdpHeaders, json!(r#"{"A":"old"}"#)),
            ],
            flags: ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS)),
            expected_connection: Connection::Cdp("wss://a.example/cdp".into()),
            expected_headers: Some(r#"{"A":"old"}"#),
            expected_changes: Some(vec![]),
        },
    ];

    for case in cases {
        let plan = running_with(&case.running).plan(&Patch::from_flags(&case.flags));
        assert_eq!(
            plan.next.connection(),
            case.expected_connection,
            "{}",
            case.name
        );
        assert_eq!(
            plan.next.cdp_headers().as_deref(),
            case.expected_headers,
            "{}",
            case.name
        );
        let keys = changed_keys(&plan);
        match case.expected_changes {
            Some(expected) => assert_eq!(keys, expected, "{}", case.name),
            None => {
                assert!(plan.relaunch, "{}", case.name);
                assert!(
                    keys.contains(&Key::Cdp) && keys.contains(&Key::CdpHeaders),
                    "{}: {keys:?}",
                    case.name
                );
            }
        }
    }

    // `connect` strips ambient targets while promoting env headers to explicit for its endpoint.
    let f = ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS));
    let connect_patch = Patch::from_flags(&f).without_ambient_connection();
    assert!(connect_patch.get(Key::Cdp).is_none() && !connect_patch.is_ambient(Key::CdpHeaders));
    assert_eq!(
        Running::defaults()
            .plan(&connect_patch)
            .next
            .cdp_headers()
            .as_deref(),
        Some(ENV_HEADERS)
    );
}

#[test]
fn ambient_markers_wire_and_stripping() {
    let env_patch = Patch::from_flags(&ambient_flags(Some("9222"), None, Some(ENV_HEADERS)));
    assert!(env_patch.is_ambient(Key::Cdp));
    assert!(env_patch.is_ambient(Key::CdpHeaders));

    let mut cli = ambient_flags(Some("9222"), Some("ios"), Some(OWN_HEADERS));
    cli.cli_cdp = true;
    cli.cli_cdp_headers = true;
    cli.cli_provider = true;
    let cli_patch = Patch::from_flags(&cli);
    for key in [Key::Cdp, Key::Provider, Key::CdpHeaders] {
        assert!(!cli_patch.is_ambient(key), "{key:?}");
        assert!(cli_patch.get(key).is_some(), "{key:?}");
    }

    // Wire round-trips ambient marks, defaults absent ambient to explicit, and rejects invalid lists.
    let cdp_ambient = Patch::from_flags(&ambient_flags(Some("9222"), None, None));
    let wire = cdp_ambient.to_wire().unwrap();
    assert_eq!(wire["ambient"], json!(["cdp"]));
    let back = Patch::from_wire(Some(&wire)).unwrap();
    assert_eq!(back, cdp_ambient);
    assert!(back.is_ambient(Key::Cdp));

    let with_headers =
        json!({"cdp": "9222", "cdp-headers": "{}", "ambient": ["cdp", "cdp-headers"]});
    assert!(Patch::from_wire(Some(&with_headers))
        .unwrap()
        .is_ambient(Key::CdpHeaders));
    assert!(!Patch::from_wire(Some(&json!({"cdp": "9222"})))
        .unwrap()
        .is_ambient(Key::Cdp));

    for bad in [json!("cdp"), json!(["headed"]), json!([1]), json!(["nope"])] {
        assert!(
            Patch::from_wire(Some(&json!({"cdp": "9222", "ambient": bad}))).is_err(),
            "{bad}"
        );
    }

    // Stripping ambient connections keeps non-connection explicit entries and clears the wire marker.
    let mut mixed = ambient_flags(Some("9222"), None, None);
    mixed.headed = true;
    mixed.cli_headed = true;
    let stripped = Patch::from_flags(&mixed).without_ambient_connection();
    assert!(stripped.get(Key::Cdp).is_none());
    assert!(stripped.get(Key::Headed).is_some());
    assert!(stripped.to_wire().unwrap().get("ambient").is_none());
}

#[test]
fn cli_and_env_connection_markers_reach_wire() {
    let f = parse_with_env(&[], &["--cdp", "9222"]);
    assert!(f.cli_cdp && !f.cli_provider);
    let f = parse_with_env(&[], &["-p", "ios"]);
    assert!(f.cli_provider && !f.cli_cdp);
    assert!(parse_with_env(&[], &["--provider", "ios"]).cli_provider);

    let f = parse_with_env(
        &[
            ("AGENT_BROWSER_CDP", "9222"),
            ("AGENT_BROWSER_PROVIDER", "ios"),
        ],
        &[],
    );
    assert_eq!(f.cdp.as_deref(), Some("9222"));
    assert_eq!(f.provider.as_deref(), Some("ios"));
    assert!(!f.cli_cdp && !f.cli_provider);

    let env = [("AGENT_BROWSER_CDP", "9222")];
    let wire = Patch::from_flags(&parse_with_env(&env, &["get", "url"]))
        .to_wire()
        .unwrap();
    assert_eq!(wire["cdp"], "9222");
    assert_eq!(wire["ambient"], json!(["cdp"]));

    let wire = Patch::from_flags(&parse_with_env(&env, &["--cdp", "9333", "get", "url"]))
        .to_wire()
        .unwrap();
    assert_eq!(wire["cdp"], "9333");
    assert!(wire.get("ambient").is_none());

    let wire = Patch::from_flags(&parse_with_env(&env, &["-p", "ios", "get", "url"]))
        .to_wire()
        .unwrap();
    assert_eq!(wire["provider"], "ios");
    assert!(wire.get("cdp").is_none() && wire.get("ambient").is_none());
}

#[test]
fn patch_with_envelope_overrides_ambient_and_displaces_targets() {
    let mut flags = ambient_flags(Some("9222"), None, None);
    flags.relaunch = true;
    let wire = Patch::from_flags(&flags);
    assert!(wire.is_ambient(Key::Cdp));

    let merged = wire.with_envelope(&patch_of(&[
        is(Key::Cdp, json!("9333")),
        is(Key::DownloadPath, json!("/d")),
    ]));
    assert!(!merged.is_ambient(Key::Cdp));
    assert_eq!(merged.value(Key::Cdp), Some(&json!("9333")));
    assert!(merged.forces_relaunch());
    let plan = Running::defaults().plan(&merged);
    assert_eq!(changed_keys(&plan), vec![Key::Cdp, Key::DownloadPath]);
    assert_eq!(plan.next.connection(), Connection::Cdp("9333".to_string()));

    // Envelope CDP target drops Provider/AutoConnect while keeping CdpHeaders.
    let to_cdp = patch_of(&[
        is(Key::Provider, json!("browserbox")),
        is(Key::AutoConnect, json!(true)),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer x"}"#)),
    ])
    .with_envelope(&patch_of(&[is(Key::Cdp, json!("9333"))]));
    assert_eq!(to_cdp.value(Key::Provider), None);
    assert_eq!(to_cdp.value(Key::AutoConnect), None);
    assert!(to_cdp.get(Key::CdpHeaders).is_some());
    assert_eq!(
        Running::defaults().plan(&to_cdp).next.connection(),
        Connection::Cdp("9333".to_string())
    );

    // Envelope Provider target drops Cdp and CdpHeaders.
    let to_provider = patch_of(&[
        is(Key::Cdp, json!("9333")),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer x"}"#)),
    ])
    .with_envelope(&patch_of(&[is(Key::Provider, json!("browserbox"))]));
    assert_eq!(to_provider.value(Key::Cdp), None);
    assert_eq!(to_provider.get(Key::CdpHeaders), None);
    assert_eq!(
        Running::defaults().plan(&to_provider).next.connection(),
        Connection::Provider("browserbox".to_string())
    );
}
