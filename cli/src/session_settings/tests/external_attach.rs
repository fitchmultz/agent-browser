use serde_json::json;

use super::super::plan::Plan;
use super::super::{Connection, Effect, Engine, Key, Patch, Requested, Running, Transition};
use super::{blank_flags, changed_keys, is, parse_with_env, patch_of, running_with};

fn ignored_keys(plan: &Plan) -> Vec<Key> {
    plan.ignored.iter().map(|c| c.key).collect()
}

#[test]
fn attached_placement_and_in_place_split() {
    let attached_firefox = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    let plan = attached_firefox.plan(&patch_of(&[
        is(Key::UserAgent, json!("AttachedUA/1")),
        is(Key::Profile, json!("/profile")),
    ]));
    assert_eq!(changed_keys(&plan), vec![Key::UserAgent]);
    assert_eq!(plan.changes[0].effect, Effect::Live);
    assert!(!plan.relaunch);
    assert_eq!(plan.next.user_agent().as_deref(), Some("AttachedUA/1"));
    assert_eq!(ignored_keys(&plan), vec![Key::Profile]);

    let cleared = plan
        .next
        .plan(&patch_of(&[(Key::UserAgent, Requested::Default)]));
    assert_eq!(changed_keys(&cleared), vec![Key::UserAgent]);
    assert_eq!(cleared.changes[0].effect, Effect::Live);
    assert_eq!(cleared.next.user_agent(), None);

    let launch_only = attached_firefox.plan(&patch_of(&[is(Key::Args, json!(["--x"]))]));
    assert!(launch_only.is_empty());
    assert_eq!(ignored_keys(&launch_only), vec![Key::Args]);

    // Attached Firefox splits session-level live changes from in-place browser changes.
    let split = attached_firefox.plan(&patch_of(&[
        is(Key::UserAgent, json!("AttachedUA/1")),
        is(Key::DownloadPath, json!("/tmp/downloads")),
        is(Key::ColorScheme, json!("dark")),
        is(Key::DefaultTimeout, json!(5000)),
    ]));
    let live = split.live_only(&attached_firefox);
    assert_eq!(changed_keys(&live), vec![Key::DefaultTimeout]);
    assert_eq!(live.next.user_agent(), None);
    assert_eq!(live.next.launch_options().download_path, None);
    assert_eq!(live.next.color_scheme(), None);
    assert_eq!(live.next.default_timeout_ms(), 5000);
    assert!(!live.relaunch);

    let in_place = split.in_place_only(&attached_firefox);
    assert_eq!(
        changed_keys(&in_place),
        vec![Key::UserAgent, Key::DownloadPath]
    );
    assert_eq!(in_place.next.user_agent().as_deref(), Some("AttachedUA/1"));
    assert_eq!(
        in_place.next.launch_options().download_path.as_deref(),
        Some("/tmp/downloads")
    );
    assert!(!in_place.relaunch);

    // Attached CDP Chrome ignores BiDi-only UserAgent, but takes AttachInPlace SmoothScrolling.
    let attached_chrome =
        running_with(&[(Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x"))]);
    let ua_plan = attached_chrome.plan(&patch_of(&[is(Key::UserAgent, json!("AttachedUA/1"))]));
    assert!(ua_plan.is_empty());
    assert_eq!(ignored_keys(&ua_plan), vec![Key::UserAgent]);
    assert_eq!(ua_plan.next, attached_chrome);

    let smooth = attached_chrome.plan(&patch_of(&[is(Key::SmoothScrolling, json!(true))]));
    assert!(smooth.ignored.is_empty());
    assert_eq!(changed_keys(&smooth), vec![Key::SmoothScrolling]);
    assert!(!smooth.relaunch);
    assert!(smooth.changes[0].in_place);
    assert_eq!(smooth.changes[0].effect, Effect::Live);
    assert!(smooth.next.smooth_scrolling());
}

#[test]
fn capture_and_flow_auto_apply_in_place() {
    let capture = patch_of(&[is(Key::Capture, json!(["flow"]))]);

    // Local reuse and attached CDP take capture in place after policy gates.
    for running in [
        Running::defaults(),
        running_with(&[(Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x"))]),
    ] {
        let plan = running.plan(&capture);
        assert!(!plan.relaunch);
        assert_eq!(changed_keys(&plan), vec![Key::Capture]);
        assert_eq!(plan.changes[0].effect, Effect::Live);
        assert!(plan.changes[0].in_place);
        assert!(plan.next.captures_flow());
        assert!(plan.ignored.is_empty());
        assert!(plan.live_only(&running).changes.is_empty());
        assert_eq!(
            changed_keys(&plan.in_place_only(&running)),
            vec![Key::Capture]
        );
    }

    // New target, attached Firefox, or forced relaunch still go through relaunch/attach.
    assert!(
        Running::defaults()
            .plan(&patch_of(&[
                is(Key::Cdp, json!("9550")),
                is(Key::Capture, json!(["flow"])),
            ]))
            .relaunch
    );
    assert!(
        running_with(&[
            (Key::Cdp, json!("http://127.0.0.1:9333")),
            (Key::Engine, json!("firefox")),
        ])
        .plan(&capture)
        .relaunch
    );
    let forced = Patch::from_wire(Some(&json!({"capture": ["flow"], "relaunch": true}))).unwrap();
    assert!(Running::defaults().plan(&forced).relaunch);

    // FlowAuto applies in place and propagates from AGENT_BROWSER_FLOW_AUTO without relaunch.
    let plan = Running::defaults().plan(&patch_of(&[is(Key::FlowAuto, json!("0"))]));
    assert!(!plan.relaunch);
    assert_eq!(changed_keys(&plan), vec![Key::FlowAuto]);
    assert_eq!(plan.changes[0].effect, Effect::Live);
    assert!(plan.changes[0].in_place);
    assert_eq!(plan.next.flow_auto().as_deref(), Some("0"));

    let recording = running_with(&[(Key::FlowAuto, json!("1"))]);
    for val in ["0", "read"] {
        let from_env = Patch::from_flags(&parse_with_env(&[("AGENT_BROWSER_FLOW_AUTO", val)], &[]));
        assert_eq!(from_env.to_wire().unwrap()["flow-auto"], val);
        assert_eq!(
            recording.plan(&from_env).next.flow_auto().as_deref(),
            Some(val)
        );
    }
    assert!(Patch::from_flags(&parse_with_env(&[], &[])).is_noop());
    assert_eq!(recording.flow_auto().as_deref(), Some("1"));
}

#[test]
fn awaiting_engine_and_probed_engine_resolution() {
    let effect_of = |plan: &Plan, key: Key| {
        plan.changes
            .iter()
            .find(|change| change.key == key)
            .map(|change| change.effect)
    };
    let awaiting_keys =
        |plan: &Plan| -> Vec<Key> { plan.awaiting_engine.iter().map(|c| c.key).collect() };

    // New CDP target defers BiDi-only UserAgent until engine detection.
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Cdp, json!("9550")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    assert!(plan.relaunch);
    assert_eq!(changed_keys(&plan), vec![Key::Cdp, Key::UserAgent]);
    assert!(plan.ignored.is_empty());
    assert_eq!(awaiting_keys(&plan), vec![Key::UserAgent]);
    assert_eq!(plan.next.user_agent().as_deref(), Some("ProbeUA/5"));

    // Provider and AutoConnect never wait for engine detection; UserAgent is ignored immediately.
    for target in [
        is(Key::Provider, json!("browserbase")),
        is(Key::AutoConnect, json!(true)),
    ] {
        let plan =
            Running::defaults().plan(&patch_of(&[target, is(Key::UserAgent, json!("ProbeUA/5"))]));
        assert!(plan.awaiting_engine.is_empty());
        assert_eq!(ignored_keys(&plan), vec![Key::UserAgent]);
        assert_eq!(plan.next.user_agent(), None);
    }

    // Moving from attached Firefox to a new CDP endpoint awaits engine unless Firefox is named.
    let attached = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    let moved_patch = patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]);
    let moved = attached.plan(&moved_patch);
    assert_eq!(effect_of(&moved, Key::UserAgent), Some(Effect::Launch));
    assert_eq!(awaiting_keys(&moved), vec![Key::UserAgent]);
    assert_eq!(moved.next.engine(), None);

    let named = attached.plan(&patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    assert_eq!(effect_of(&named, Key::UserAgent), Some(Effect::Live));
    assert!(named.awaiting_engine.is_empty());

    // Probing the new endpoint resolves awaiting UserAgent for BiDi or drops/ignores for Other.
    let probed_bidi = attached.plan_with_engine(&moved_patch, Engine::Bidi);
    assert!(probed_bidi.awaiting_engine.is_empty());
    assert_eq!(probed_bidi.next.engine().as_deref(), Some("firefox"));
    assert!(probed_bidi.ignored.is_empty());
    assert!(
        probed_bidi
            .changes
            .iter()
            .find(|c| c.key == Key::UserAgent)
            .expect("user-agent planned")
            .in_place
    );

    let probed_other = attached.plan_with_engine(&moved_patch, Engine::Other);
    assert_eq!(probed_other.next.engine(), None);
    assert_eq!(probed_other.next.user_agent(), None);
    assert!(ignored_keys(&probed_other).contains(&Key::UserAgent));
    assert!(probed_other
        .ignored
        .iter()
        .any(|c| c.key == Key::Engine && c.requested == Requested::Default));
}

#[test]
fn replaced_target_reapplies_equal_in_place_settings() {
    let attached = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
        (Key::UserAgent, json!("ProbeUA/5")),
        (Key::DownloadPath, json!("/tmp/downloads")),
    ]);

    let moved = attached.plan(&patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
        is(Key::DownloadPath, json!("/tmp/downloads")),
    ]));
    assert_eq!(
        changed_keys(&moved),
        vec![Key::Cdp, Key::UserAgent, Key::DownloadPath]
    );
    assert!(moved.changes[1..].iter().all(|c| c.in_place));

    let reused = attached.plan(&patch_of(&[
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
        is(Key::DownloadPath, json!("/tmp/downloads")),
    ]));
    assert!(reused.is_empty());
    assert_eq!(reused.next, attached);

    let same_target = patch_of(&[is(Key::UserAgent, json!("ProbeUA/5"))]);
    assert_eq!(
        attached.destination(&same_target).transition,
        Transition::Reuse
    );
    let recovered = attached.plan_with_transition(&same_target, Engine::Bidi, Transition::Replace);
    assert_eq!(changed_keys(&recovered), vec![Key::UserAgent]);
    assert!(recovered.changes[0].in_place);

    let mut flags = blank_flags();
    flags.relaunch = true;
    let forced = Patch::from_flags(&flags).with_envelope(&patch_of(&[
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    let replaced = attached.plan(&forced);
    assert_eq!(changed_keys(&replaced), vec![Key::UserAgent]);
    assert!(replaced.changes[0].in_place);
    assert!(replaced.relaunch);
}

#[test]
fn external_sessions_ignore_and_drop_local_only_settings() {
    // Local sessions apply and keep local-only settings.
    let local_plan = Running::defaults().plan(&patch_of(&[is(Key::Args, json!(["--x"]))]));
    assert!(local_plan.relaunch && local_plan.ignored.is_empty());

    let local_kept = running_with(&[
        (Key::StorageState, json!("/s.json")),
        (Key::ProxyUsername, json!("user")),
    ])
    .plan(&patch_of(&[is(Key::DefaultTimeout, json!(5000))]));
    assert_eq!(
        local_kept.next.get(Key::StorageState),
        Some(&json!("/s.json"))
    );
    assert_eq!(
        local_kept.next.get(Key::ProxyUsername),
        Some(&json!("user"))
    );
    assert!(local_kept.ignored.is_empty());

    // Setting an external target in the same patch makes local-only keys inert.
    let same_patch = Running::defaults().plan(&patch_of(&[
        is(Key::Provider, json!("browserbase")),
        is(Key::Args, json!(["--x"])),
    ]));
    assert_eq!(ignored_keys(&same_patch), vec![Key::Args]);

    let inherited_local = [
        (Key::StorageState, json!("/s.json")),
        (Key::Profile, json!("/p")),
        (Key::Extensions, json!(["/e"])),
        (Key::Proxy, json!("http://proxy:1")),
        (Key::ProxyUsername, json!("user")),
        (Key::ProxyPassword, json!("pw")),
        (Key::ExecutablePath, json!("/chrome")),
        (Key::Args, json!(["--x"])),
        (Key::AllowFileAccess, json!(true)),
        (Key::Webgpu, json!(true)),
    ];
    let external_targets = [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserbase")),
        (Key::AutoConnect, json!(true)),
    ];

    for target in external_targets {
        // Requesting local-only keys on an external session ignores them; external-compatible keys apply.
        let running = running_with(std::slice::from_ref(&target));
        let plan = running.plan(&patch_of(&[
            is(Key::Args, json!(["--x"])),
            is(Key::Profile, json!("/p")),
            is(Key::ExecutablePath, json!("/chrome")),
            is(Key::Extensions, json!(["/e"])),
            is(Key::Proxy, json!("http://proxy:1")),
            is(Key::UserAgent, json!("ua")),
            is(Key::AllowFileAccess, json!(true)),
            is(Key::Webgpu, json!(true)),
            is(Key::IgnoreHttpsErrors, json!(true)),
        ]));
        assert_eq!(changed_keys(&plan), vec![Key::IgnoreHttpsErrors]);
        assert_eq!(
            ignored_keys(&plan),
            vec![
                Key::Profile,
                Key::Args,
                Key::ExecutablePath,
                Key::Extensions,
                Key::Proxy,
                Key::UserAgent,
                Key::AllowFileAccess,
                Key::Webgpu,
            ]
        );
        assert_eq!(plan.next.get(Key::Args), None);
        assert!(plan.ignored[0].to_ignored_json()["reason"].is_string());

        let only_local = running.plan(&patch_of(&[is(Key::Args, json!(["--x"]))]));
        assert!(only_local.is_empty() && !only_local.relaunch);

        // Switching from local to external drops all inherited local-only settings into ignored.
        let switched =
            running_with(&inherited_local).plan(&patch_of(&[is(target.0, target.1.clone())]));
        for (key, _) in &inherited_local {
            assert_eq!(
                switched.next.get(*key),
                None,
                "{key:?} survives {:?}",
                target.0
            );
        }
        let dropped = ignored_keys(&switched);
        assert!(dropped.contains(&Key::StorageState) && dropped.contains(&Key::ProxyPassword));
        assert_eq!(changed_keys(&switched), vec![target.0]);

        // Inherited launch-only flags on an already-external session are stripped on live updates.
        let stripped = running_with(&[
            target,
            (Key::AllowFileAccess, json!(true)),
            (Key::Webgpu, json!(true)),
        ])
        .plan(&patch_of(&[is(Key::DefaultTimeout, json!(5000))]));
        assert_eq!(
            ignored_keys(&stripped),
            vec![Key::AllowFileAccess, Key::Webgpu]
        );
        assert_eq!(stripped.next.get(Key::AllowFileAccess), None);
        assert_eq!(stripped.next.get(Key::Webgpu), None);
    }
}

#[test]
fn attach_only_launch_flags_dropped_for_cdp_not_provider() {
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserbase")),
    ] {
        let mut running = Running::defaults();
        running.set(target.0, target.1);
        running.assign(Key::Headed, json!(true));
        running.assign(Key::NoXvfb, json!(true));
        running.assign(Key::HideScrollbars, json!(false));

        let plan = running.plan(&patch_of(&[is(Key::DefaultTimeout, json!(5000))]));
        if target.0 == Key::Provider {
            assert!(plan.ignored.is_empty(), "{:?}", plan.ignored);
            assert_eq!(plan.next.get(Key::Headed), Some(&json!(true)));
            assert_eq!(plan.next.get(Key::NoXvfb), Some(&json!(true)));
            assert_eq!(plan.next.get(Key::HideScrollbars), Some(&json!(false)));
            assert!(plan.next.plugin_provider_headed());
        } else {
            assert_eq!(
                ignored_keys(&plan),
                vec![Key::Headed, Key::NoXvfb, Key::HideScrollbars]
            );
            assert_eq!(plan.next.get(Key::Headed), None);
            assert_eq!(plan.next.get(Key::NoXvfb), None);
            assert_eq!(plan.next.get(Key::HideScrollbars), None);
            assert!(!plan.next.plugin_provider_headed());
        }
    }
}

#[test]
fn external_engine_selection_and_reset() {
    let targets = [
        (
            Key::Cdp,
            json!("ws://127.0.0.1:9999/devtools/browser/x"),
            Key::Cdp,
            json!("ws://127.0.0.1:9999/devtools/browser/y"),
        ),
        (
            Key::AutoConnect,
            json!(true),
            Key::Cdp,
            json!("ws://127.0.0.1:9999/devtools/browser/y"),
        ),
        (
            Key::Provider,
            json!("browserbase"),
            Key::Provider,
            json!("lambdatest"),
        ),
    ];

    for (key, target, next_key, next_target) in targets {
        // Explicit firefox is kept; inherited firefox is dropped when switching targets.
        let explicit = Running::defaults().plan(&patch_of(&[
            is(key, target.clone()),
            is(Key::Engine, json!("firefox")),
        ]));
        assert_eq!(explicit.next.get(Key::Engine), Some(&json!("firefox")));
        assert!(!ignored_keys(&explicit).contains(&Key::Engine));

        let from_local = running_with(&[(Key::Engine, json!("firefox"))])
            .plan(&patch_of(&[is(key, target.clone())]));
        assert_eq!(from_local.next.get(Key::Engine), None);
        assert!(from_local
            .ignored
            .iter()
            .any(|c| c.key == Key::Engine && c.requested == Requested::Default));

        // Reusing the same target preserves attached firefox; switching targets drops it unless re-named.
        let attached = running_with(&[(key, target.clone()), (Key::Engine, json!("firefox"))]);
        assert_eq!(attached.plan(&Patch::default()).next, attached);
        assert_eq!(attached.plan(&patch_of(&[is(key, target)])).next, attached);

        let moved = attached.plan(&patch_of(&[is(next_key, next_target.clone())]));
        assert_eq!(moved.next.get(Key::Engine), None);
        assert!(moved
            .ignored
            .iter()
            .any(|c| c.key == Key::Engine && c.requested == Requested::Default));

        let moved_firefox = attached.plan(&patch_of(&[
            is(next_key, next_target),
            is(Key::Engine, json!("firefox")),
        ]));
        assert_eq!(moved_firefox.next.get(Key::Engine), Some(&json!("firefox")));
        assert!(!ignored_keys(&moved_firefox).contains(&Key::Engine));
    }

    // Non-firefox requests on a provider never keep inherited firefox.
    for requested in [
        Requested::Set(json!("chrome")),
        Requested::Set(json!("lightpanda")),
        Requested::Default,
    ] {
        let plan = running_with(&[(Key::Engine, json!("firefox"))]).plan(&patch_of(&[
            is(Key::Provider, json!("browserbase")),
            (Key::Engine, requested),
        ]));
        assert_ne!(plan.next.engine().as_deref(), Some("firefox"));
    }

    // Inherited non-firefox engines are dropped when attaching over CDP or AutoConnect.
    for (key, target) in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::AutoConnect, json!(true)),
    ] {
        for engine in ["chrome", "lightpanda"] {
            let plan = running_with(&[(Key::Engine, json!(engine))])
                .plan(&patch_of(&[is(key, target.clone())]));
            assert_eq!(plan.next.get(Key::Engine), None, "{key:?} {engine}");
            assert!(
                plan.ignored
                    .iter()
                    .any(|c| c.key == Key::Engine && c.requested == Requested::Default),
                "{key:?} {engine}"
            );
        }
    }

    // External Firefox can switch back to the default engine (same or new endpoint); generic CDP ignores chrome.
    let endpoint = "http://127.0.0.1:9333";
    let attached_firefox =
        running_with(&[(Key::Cdp, json!(endpoint)), (Key::Engine, json!("firefox"))]);
    for requested in [Requested::Set(json!("chrome")), Requested::Default] {
        for target in [endpoint, "http://127.0.0.1:9444"] {
            let patch = patch_of(&[
                is(Key::Cdp, json!(target)),
                (Key::Engine, requested.clone()),
            ]);
            let plan = attached_firefox.plan(&patch);
            assert!(plan.relaunch);
            assert_eq!(plan.next.engine(), None);
            assert_eq!(plan.next.connection(), Connection::Cdp(target.to_string()));
            assert!(changed_keys(&plan).contains(&Key::Engine));
            assert!(plan.next.plan(&patch).is_empty());
        }
    }
    let same = attached_firefox.plan(&patch_of(&[is(Key::Engine, json!("firefox"))]));
    assert!(same.is_empty() && same.next == attached_firefox);

    let generic = running_with(&[(Key::Cdp, json!(endpoint))]);
    let ignored = generic.plan(&patch_of(&[is(Key::Engine, json!("chrome"))]));
    assert!(ignored.is_empty() && ignored.next == generic);
    assert_eq!(ignored_keys(&ignored), vec![Key::Engine]);
}
