use serde_json::{json, Value};

use super::super::spec::redact_url;
use super::super::{parse_proxy, Change, Connection, Effect, Key, Patch, Requested, Running};
use super::{blank_flags, changed_keys, is, patch_of, running_with, seeded};

#[test]
fn plan_table_running_by_patch() {
    struct Case {
        name: &'static str,
        running: Vec<(Key, Value)>,
        patch: Vec<(Key, Requested)>,
        changed: Vec<Key>,
        relaunch: bool,
    }

    let cases = vec![
        Case {
            name: "empty patch changes nothing",
            running: vec![(Key::Profile, json!("/a"))],
            patch: vec![],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "unnamed running keys are preserved",
            running: vec![(Key::Profile, json!("/a")), (Key::Headed, json!(true))],
            patch: vec![is(Key::Args, json!(["--x"]))],
            changed: vec![Key::Args],
            relaunch: true,
        },
        Case {
            name: "equal value is free",
            running: vec![(Key::Profile, json!("/a"))],
            patch: vec![is(Key::Profile, json!("/a"))],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "different launch value relaunches",
            running: vec![(Key::Profile, json!("/a"))],
            patch: vec![is(Key::Profile, json!("/b"))],
            changed: vec![Key::Profile],
            relaunch: true,
        },
        Case {
            name: "live value applies without relaunch",
            running: vec![(Key::DefaultTimeout, json!(5000))],
            patch: vec![is(Key::DefaultTimeout, json!(9000))],
            changed: vec![Key::DefaultTimeout],
            relaunch: false,
        },
        Case {
            name: "defaults equal nothing running",
            running: vec![],
            patch: vec![
                is(Key::Headed, json!(false)),
                is(Key::HideScrollbars, json!(true)),
                is(Key::Webmcp, json!(true)),
                is(Key::SmoothScrolling, json!(false)),
                is(Key::RestoreSave, json!("auto")),
            ],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "turning default-true hide_scrollbars off relaunches",
            running: vec![],
            patch: vec![is(Key::HideScrollbars, json!(false))],
            changed: vec![Key::HideScrollbars],
            relaunch: true,
        },
        Case {
            name: "enabling smooth_scrolling relaunches a local session",
            running: vec![],
            patch: vec![is(Key::SmoothScrolling, json!(true))],
            changed: vec![Key::SmoothScrolling],
            relaunch: true,
        },
        Case {
            name: "turning off no_xvfb relaunches",
            running: vec![(Key::NoXvfb, json!(true))],
            patch: vec![is(Key::NoXvfb, json!(false))],
            changed: vec![Key::NoXvfb],
            relaunch: true,
        },
        Case {
            name: "explicit reset of a set value relaunches",
            running: vec![(Key::ProxyBypass, json!("localhost"))],
            patch: vec![(Key::ProxyBypass, Requested::Default)],
            changed: vec![Key::ProxyBypass],
            relaunch: true,
        },
        Case {
            name: "auto-connect reset of an attached session relaunches locally",
            running: vec![(Key::AutoConnect, json!(true))],
            patch: vec![(Key::AutoConnect, Requested::Default)],
            changed: vec![Key::AutoConnect],
            relaunch: true,
        },
        Case {
            name: "reset of a key displaced by another target is reported once",
            running: vec![(Key::AutoConnect, json!(true))],
            patch: vec![
                is(Key::Cdp, json!("9447")),
                (Key::AutoConnect, Requested::Default),
            ],
            changed: vec![Key::Cdp, Key::AutoConnect],
            relaunch: true,
        },
        Case {
            name: "explicit resets of unset values are free",
            running: vec![],
            patch: vec![
                (Key::AutoConnect, Requested::Default),
                (Key::ProxyBypass, Requested::Default),
            ],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "live and launch changes together relaunch once",
            running: vec![
                (Key::Profile, json!("/a")),
                (Key::NoAutoDialog, json!(false)),
            ],
            patch: vec![
                is(Key::Profile, json!("/b")),
                is(Key::NoAutoDialog, json!(true)),
            ],
            changed: vec![Key::Profile, Key::NoAutoDialog],
            relaunch: true,
        },
        Case {
            name: "allowed-domains relaunches while policy and confirm stay live",
            running: vec![],
            patch: vec![
                is(Key::AllowedDomains, json!(["a.test"])),
                is(Key::ActionPolicy, json!("/policy.json")),
                is(Key::ConfirmActions, json!("click")),
            ],
            changed: vec![Key::AllowedDomains, Key::ActionPolicy, Key::ConfirmActions],
            relaunch: true,
        },
        Case {
            name: "only live settings leave the browser running",
            running: vec![],
            patch: vec![
                is(Key::ActionPolicy, json!("/policy.json")),
                is(Key::ConfirmActions, json!("click")),
                is(Key::IdleTimeout, json!("60000")),
                is(Key::PinTab, json!(true)),
            ],
            changed: vec![
                Key::ActionPolicy,
                Key::ConfirmActions,
                Key::IdleTimeout,
                Key::PinTab,
            ],
            relaunch: false,
        },
    ];

    for case in cases {
        let plan = running_with(&case.running).plan(&patch_of(&case.patch));
        assert_eq!(changed_keys(&plan), case.changed, "{}", case.name);
        assert_eq!(plan.relaunch, case.relaunch, "{}", case.name);
        assert_eq!(plan.is_empty(), case.changed.is_empty() && !case.relaunch);
    }
}

#[test]
fn plan_is_pure_and_keeps_shims_in_step() {
    let running = running_with(&[(Key::Profile, json!("/a")), (Key::Args, json!(["--x"]))]);
    let before = running.clone();
    let plan = running.plan(&patch_of(&[
        is(Key::Profile, json!("/b")),
        (Key::Args, Requested::Default),
    ]));

    assert_eq!(running, before, "planning must not mutate running values");
    assert_eq!(plan.next.get(Key::Profile), Some(&json!("/b")));
    assert_eq!(plan.next.get(Key::Args), None);
    assert_eq!(
        plan.changes[0],
        Change {
            key: Key::Profile,
            requested: Requested::Set(json!("/b")),
            running: Some(json!("/a")),
            effect: Effect::Launch,
            in_place: false,
        }
    );

    let shimmed = Running::defaults().plan(&patch_of(&[
        is(Key::Extensions, json!(["/a", "/b"])),
        is(Key::Headed, json!(true)),
    ]));
    assert_eq!(shimmed.next.extensions_file_contents(), Some("/a,/b"));
    assert!(shimmed.next.plugin_provider_headed());
}

#[test]
fn forced_relaunch_and_in_place_change_marker() {
    let mut flags = blank_flags();
    flags.relaunch = true;
    let patch = Patch::from_flags(&flags);
    assert!(!patch.is_noop());

    let plan = running_with(&[(Key::Profile, json!("/a"))]).plan(&patch);
    assert!(plan.changes.is_empty());
    assert!(plan.relaunch);
    assert!(!plan.is_empty());

    let wire = patch.to_wire().unwrap();
    assert_eq!(wire, json!({"relaunch": true}));
    assert_eq!(Patch::from_wire(Some(&wire)).unwrap(), patch);

    // A file edited in place (CA cert) forces a relaunch even when the path is unchanged.
    let running = running_with(&[(Key::CaCert, json!("/ca.pem"))]);
    let mut ca_patch = patch_of(&[is(Key::CaCert, json!("/ca.pem"))]);
    assert!(running.plan(&ca_patch).is_empty());
    ca_patch.mark_changed_in_place(Key::CaCert);
    let plan = running.plan(&ca_patch);
    assert_eq!(changed_keys(&plan), vec![Key::CaCert]);
    assert!(plan.relaunch);
}

#[test]
fn changing_proxy_drops_only_inherited_credentials() {
    let running = running_with(&[
        (Key::Proxy, json!("http://old-proxy:8080")),
        (Key::ProxyUsername, json!("old-user")),
        (Key::ProxyPassword, json!("old-password")),
    ]);
    assert_eq!(running.plan(&Patch::default()).next, running);

    let mut flags = blank_flags();
    for (proxy, username, password) in [
        ("http://new-proxy:8080", None, None),
        ("http://new-user@new-proxy:8080", Some("new-user"), None),
        (
            "http://new-user:new-password@new-proxy:8080",
            Some("new-user"),
            Some("new-password"),
        ),
    ] {
        flags.proxy = Some(parse_proxy(proxy));
        let wire = Patch::from_flags(&flags).to_wire().unwrap();
        let patch = Patch::from_wire(Some(&wire)).unwrap();
        let plan = running.plan(&patch);
        let options = plan.next.launch_options();
        assert!(plan.relaunch);
        assert!(plan.ignored.is_empty());
        assert_eq!(options.proxy.as_deref(), Some("http://new-proxy:8080"));
        assert_eq!(options.proxy_username.as_deref(), username);
        assert_eq!(options.proxy_password.as_deref(), password);
        assert!(plan.next.plan(&patch).is_empty());
    }
}

#[test]
fn target_displacement_and_empty_provider_reset() {
    let running = running_with(&[
        (Key::Cdp, json!("9222")),
        (Key::CdpHeaders, json!(r#"{"Authorization":"x"}"#)),
    ]);
    let plan = running.plan(&patch_of(&[is(Key::Provider, json!("browserless"))]));
    assert_eq!(
        changed_keys(&plan),
        vec![Key::Provider, Key::Cdp, Key::CdpHeaders]
    );
    assert!(plan.relaunch);
    assert_eq!(
        plan.next.connection(),
        Connection::Provider("browserless".to_string())
    );
    assert_eq!(plan.next.get(Key::CdpHeaders), None);

    let reset =
        running_with(&[(Key::Cdp, json!("9222"))]).plan(&patch_of(&[is(Key::Provider, json!(""))]));
    assert_eq!(reset.next.connection(), Connection::Local);
    assert!(reset.relaunch);
}

#[test]
fn cdp_headers_endpoint_isolation() {
    // Moving to a new CDP endpoint drops the old endpoint's headers unless replaced.
    let running = running_with(&[
        (Key::Cdp, json!("wss://a.example/cdp")),
        (Key::CdpHeaders, json!(r#"{"Authorization":"Bearer a"}"#)),
    ]);
    let moved = running.plan(&patch_of(&[is(Key::Cdp, json!("wss://b.example/cdp"))]));
    assert_eq!(changed_keys(&moved), vec![Key::Cdp, Key::CdpHeaders]);
    assert_eq!(moved.next.cdp_headers(), None);

    let same = running.plan(&patch_of(&[is(Key::Cdp, json!("wss://a.example/cdp"))]));
    assert!(same.is_empty());
    assert!(same.next.cdp_headers().is_some());

    let with_headers = running.plan(&patch_of(&[
        is(Key::Cdp, json!("wss://b.example/cdp")),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer b"}"#)),
    ]));
    assert_eq!(
        with_headers.next.cdp_headers().as_deref(),
        Some(r#"{"Authorization":"Bearer b"}"#)
    );

    // Repeating headers alongside a provider or auto-connect target is free on the next command.
    for target in [
        is(Key::Provider, json!("browserbox")),
        is(Key::AutoConnect, json!(true)),
    ] {
        let patch = patch_of(&[target.clone(), is(Key::CdpHeaders, json!(r#"{"A":"b"}"#))]);
        let first = Running::defaults().plan(&patch);
        assert!(first.relaunch, "{:?}", target.0);
        let second = first.next.plan(&patch);
        assert!(
            second.is_empty(),
            "{:?}: {:?}",
            target.0,
            changed_keys(&second)
        );
    }
}

#[test]
fn clear_ca_cert_drops_trust_as_one_shot() {
    let running = running_with(&[(Key::CaCert, json!("/ca.pem"))]);
    let plan = running.plan(&patch_of(&[is(Key::ClearCaCert, json!(true))]));
    assert_eq!(changed_keys(&plan), vec![Key::ClearCaCert]);
    assert!(plan.relaunch);
    assert_eq!(plan.next.get(Key::CaCert), None);
    assert_eq!(
        plan.next.get(Key::ClearCaCert),
        None,
        "one-shot is not kept"
    );

    assert!(Running::defaults()
        .plan(&patch_of(&[is(Key::ClearCaCert, json!(true))]))
        .is_empty());
}

#[test]
fn storage_state_and_profile_displacement() {
    let running = running_with(&[
        (Key::Profile, json!("/p")),
        (Key::Extensions, json!(["/e"])),
    ]);
    let plan = running.plan(&patch_of(&[is(Key::StorageState, json!("/s.json"))]));
    assert_eq!(
        changed_keys(&plan),
        vec![Key::StorageState, Key::Profile, Key::Extensions]
    );
    assert_eq!(plan.next.get(Key::Profile), None);
    assert_eq!(plan.next.get(Key::Extensions), None);
    assert!(plan.relaunch);

    // Setting profile again displaces storage state.
    let back = plan.next.plan(&patch_of(&[is(Key::Profile, json!("/p"))]));
    assert_eq!(back.next.get(Key::StorageState), None);

    // A conflict inside one patch is preserved so launch validation can reject it.
    let conflict = Running::defaults().plan(&patch_of(&[
        is(Key::Profile, json!("/p")),
        is(Key::StorageState, json!("/s.json")),
    ]));
    assert_eq!(conflict.next.get(Key::Profile), Some(&json!("/p")));
    assert_eq!(
        conflict.next.get(Key::StorageState),
        Some(&json!("/s.json"))
    );
}

#[test]
fn change_json_format_and_redaction() {
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Profile, json!("/b")),
        is(Key::DefaultTimeout, json!(9000)),
    ]));
    let launch = plan.changes[0].to_json(false);
    assert_eq!(launch["option"], json!("profile"));
    assert_eq!(launch["requested"], json!("/b"));
    assert_eq!(launch["running"], Value::Null);
    assert_eq!(launch["effect"], json!("relaunch"));
    assert_eq!(launch["applied"], json!(false));
    assert_eq!(plan.changes[1].to_json(true)["effect"], json!("live"));

    // Secret keys and proxy URLs redact credentials in reported JSON.
    let running = running_with(&[(Key::ProxyPassword, json!("old-secret"))]);
    let secret_plan = running.plan(&patch_of(&[
        is(Key::ProxyPassword, json!("new-secret")),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer t"}"#)),
        is(Key::Proxy, json!("http://user:pw@proxy.example:8080")),
    ]));
    let reported: Vec<Value> = secret_plan
        .changes
        .iter()
        .map(|c| c.to_json(true))
        .collect();
    let text = serde_json::to_string(&reported).unwrap();
    for secret in ["old-secret", "new-secret", "Bearer t", "user:pw"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let password = reported
        .iter()
        .find(|c| c["option"] == "proxy-password")
        .unwrap();
    assert_eq!(password["requested"], json!("<redacted>"));
    assert_eq!(password["running"], json!("<redacted>"));
    assert_eq!(password["effect"], json!("relaunch"));
    assert_eq!(password["applied"], json!(true));

    // CDP URLs strip userinfo, query, and fragment everywhere; bare ports and clean URLs stay.
    let url = "wss://user:pw@host.example:9222/devtools/browser/abc?token=SECRET#frag";
    let cdp_patch = patch_of(&[is(Key::Cdp, json!(url))]);
    let cdp_plan = Running::defaults().plan(&cdp_patch);
    let cdp_reported = cdp_plan.changes[0].to_json(true);
    assert_eq!(
        cdp_reported["requested"],
        json!("wss://host.example:9222/devtools/browser/abc?<redacted>")
    );
    for leaked in ["SECRET", "user:pw", "frag"] {
        assert!(!cdp_reported.to_string().contains(leaked), "{cdp_reported}");
    }
    assert!(!format!("{:?}", cdp_plan.next).contains("SECRET"));
    assert!(!format!("{cdp_patch:?}").contains("SECRET"));
    assert_eq!(redact_url("9222"), "9222");
    assert_eq!(
        redact_url("http://127.0.0.1:9222/json/version"),
        "http://127.0.0.1:9222/json/version"
    );
}

#[test]
fn launch_identity_follows_launch_settings_only() {
    let base = running_with(&[(Key::Profile, json!("/a"))]);
    let live_change = base
        .plan(&patch_of(&[is(Key::DefaultTimeout, json!(9000))]))
        .next;
    let launch_change = base.plan(&patch_of(&[is(Key::Profile, json!("/b"))])).next;

    assert_eq!(base.launch_identity(), live_change.launch_identity());
    assert_ne!(base.launch_identity(), launch_change.launch_identity());
}

#[test]
fn session_seeded_from_same_settings_plans_nothing() {
    let mut flags = blank_flags();
    flags.profile = Some("/work/profile".to_string());
    flags.args = Some("--lang=en-US,--no-first-run".to_string());
    flags.headed = true;
    flags.cli_headed = true;
    flags.default_timeout = Some(7000);
    flags.idle_timeout = Some("120000".to_string());

    let started = seeded(&[
        ("AGENT_BROWSER_PROFILE", "/work/profile"),
        ("AGENT_BROWSER_ARGS", "--lang=en-US,--no-first-run"),
        ("AGENT_BROWSER_HEADED", "1"),
        ("AGENT_BROWSER_DEFAULT_TIMEOUT", "7000"),
        ("AGENT_BROWSER_IDLE_TIMEOUT_MS", "120000"),
    ]);

    assert!(started.plan(&Patch::from_flags(&flags)).is_empty());
}
