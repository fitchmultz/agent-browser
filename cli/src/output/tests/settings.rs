use crate::output::{lifecycle_note_parts, settings_notices};
use serde_json::json;

#[test]
fn settings_notice_names_applied_changes_and_their_effects() {
    let data = json!({ "lifecycle": {
        "relaunchedBrowser": true,
        "settings": { "changes": [
            {"option": "default-timeout", "requested": 9000, "running": null,
             "effect": "live", "applied": true},
            {"option": "proxy-bypass", "requested": null, "running": "localhost",
             "effect": "relaunch", "applied": true},
            {"option": "args", "requested": ["--a", "--b"], "running": ["--a"],
             "effect": "relaunch", "applied": true},
            {"option": "profile", "requested": "/b", "running": "/a",
             "effect": "relaunch", "applied": false},
        ] }
    }});
    let lines = settings_notices(&data);
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, suffix) in lines.iter().zip([
        "default-timeout: default → 9000 (--default-timeout), applied",
        "proxy-bypass: localhost → default (--proxy-bypass), relaunched browser",
        "args: --a → --a,--b (--args), relaunched browser",
    ]) {
        assert!(line.ends_with(suffix), "{line}");
    }
    assert!(
        lifecycle_note_parts(&data).is_empty(),
        "the notices already explain the relaunch"
    );
}

#[test]
fn settings_notice_distinguishes_launch_close_relaunch_and_legacy_reports() {
    for (flags, effect) in [
        (
            json!({"launched": true, "relaunchedBrowser": false}),
            "launched browser",
        ),
        (
            json!({"launched": true, "relaunchedBrowser": true}),
            "relaunched browser",
        ),
        (
            json!({"launched": false, "relaunchedBrowser": false}),
            "closed browser",
        ),
        (json!({}), "applied"),
    ] {
        let mut lifecycle = flags;
        lifecycle["settings"] = json!({"changes": [{
            "option": "restore-key", "running": "old", "requested": "new",
            "effect": "relaunch", "applied": true,
        }]});
        let data = json!({"lifecycle": lifecycle});
        let lines = settings_notices(&data);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!("restore-key: old → new (--restore), {effect}")),
            "{lines:?}"
        );
        assert!(lifecycle_note_parts(&data).is_empty(), "{data}");
    }
}

#[test]
fn settings_notice_explains_only_a_completed_forced_relaunch() {
    let mut data = json!({"lifecycle": {
        "relaunchedBrowser": true, "settings": {"forcedRelaunch": true}
    }});
    let lines = settings_notices(&data);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with("browser: relaunched (--relaunch)"),
        "{lines:?}"
    );
    assert!(lifecycle_note_parts(&data).is_empty());

    data["lifecycle"]["relaunchedBrowser"] = json!(false);
    assert!(settings_notices(&data).is_empty());
}

#[test]
fn relaunch_without_a_settings_report_keeps_the_generic_note() {
    let data = json!({"lifecycle": {"relaunchedBrowser": true}});
    assert!(settings_notices(&data).is_empty());
    assert_eq!(lifecycle_note_parts(&data), ["relaunched browser"]);
}
