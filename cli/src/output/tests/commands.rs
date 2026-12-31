use crate::color;
use crate::output::{
    format_auth_result_text, format_flow_hint, format_flow_text, format_get_attribute_text,
    format_ios_device_line, format_started_text, format_state_modified_date,
    format_state_show_text, format_tab_or_navigation_text, shell_quote, split_ios_devices,
};

use serde_json::json;

#[test]
fn flow_save_text_shows_why_a_flow_is_not_local() {
    let data = serde_json::json!({
        "name": "items",
        "origin": "lvh.me",
        "path": "/tmp/items.json",
        "requests": [],
        "params": [],
        "reachNote": "lvh.me resolves to 127.0.0.1 on port 4719, but the browser reached it at 127.0.0.1:4720"
    });
    let text = format_flow_text(Some("flow_save"), &data).unwrap();
    assert!(
        text.contains("Not marked local: lvh.me resolves to 127.0.0.1"),
        "{text}"
    );
    let mut plain = data;
    plain.as_object_mut().unwrap().remove("reachNote");
    assert!(!format_flow_text(Some("flow_save"), &plain)
        .unwrap()
        .contains("Not marked local"));
}

#[test]
fn tab_switch_text_keeps_the_tab_id_and_warnings() {
    let url = "https://example.com/docs";
    for (data, expected) in [
        (json!({ "tabId": "t2", "title": "Docs", "url": url }), "Switched to tab [t2] (https://example.com/docs)"),
        (json!({ "tabId": "t4", "url": url, "revived": true }), "Switched to tab [t4] (https://example.com/docs) (revived, page may have reloaded)"),
        (json!({ "tabId": "t5", "url": url, "dialogBlocked": true }), "Switched to tab [t5] (https://example.com/docs) (dialog open, resolve it with `dialog accept`/`dialog dismiss`)"),
        (json!({ "tabId": "t1" }), "Switched to tab [t1]"),
    ] {
        let text = format_tab_or_navigation_text(Some("tab_switch"), &data).unwrap();
        assert_eq!(text, format!("{} {expected}", color::success_indicator()));
    }
}

#[test]
fn tab_and_window_open_text_keeps_the_tab_metadata() {
    for (action, data, expected) in [
        (
            "tab_new",
            json!({ "tabId": "t3", "label": "docs", "url": "https://example.com/docs", "total": 2 }),
            "Tab opened [t3] docs (https://example.com/docs) (2 total)",
        ),
        // The daemon reports the redirected URL, not the URL sent with the command.
        (
            "tab_new",
            json!({ "tabId": "t4", "url": "https://example.com/login", "total": 3 }),
            "Tab opened [t4] (https://example.com/login) (3 total)",
        ),
        (
            "window_new",
            json!({ "tabId": "t7", "url": "about:blank", "total": 1 }),
            "Window opened [t7] (about:blank) (1 total)",
        ),
        (
            "window_new",
            json!({ "tabId": "t7", "total": 1 }),
            "Window opened [t7] (1 total)",
        ),
    ] {
        let text = format_tab_or_navigation_text(Some(action), &data).unwrap();
        assert_eq!(text, format!("{} {expected}", color::success_indicator()));
    }
}

#[test]
fn tab_keep_text_names_the_tab_and_its_state() {
    for (keep, expected) in [
        ("live", "stays live in the background"),
        ("frozen", "is frozen until you switch to it"),
        ("throttled", "is throttled in the background"),
    ] {
        let data = json!({ "tabId": "t2", "keep": keep });
        let text = format_tab_or_navigation_text(Some("tab_keep"), &data).unwrap();
        assert!(text.ends_with(&format!("Tab [t2] {expected}")), "{text}");
    }
}

#[test]
fn closing_a_tab_is_not_reported_as_opening_one() {
    let closed = json!({ "tabId": "t2", "targetId": "T2", "label": null, "closed": true });
    assert_eq!(
        format_tab_or_navigation_text(Some("tab_close"), &closed),
        None
    );
}

#[test]
fn ios_device_line_omits_an_empty_runtime() {
    assert_eq!(
        format_ios_device_line("●", "John's iPhone", "iOS 18.0"),
        "  ● John's iPhone (iOS 18.0)"
    );
    assert_eq!(
        format_ios_device_line("●", "John's iPhone", ""),
        "  ● John's iPhone"
    );
}

#[test]
fn navigation_text_formats_the_title_above_the_url() {
    let url = "https://example.com/docs";
    let data = json!({ "url": url, "title": "Docs" });
    let text = format_tab_or_navigation_text(Some("goto"), &data).unwrap();
    let (title, address) = text.split_once('\n').unwrap();
    assert!(title.ends_with(&color::bold("Docs")), "{text}");
    assert_eq!(address.trim_start(), color::dim(url));
}

#[test]
fn navigation_text_marks_valid_refs_for_back_and_forward() {
    let url = "https://example.com/a";
    for (action, refs_valid, expected) in [
        ("back", true, "https://example.com/a (refs valid)"),
        ("forward", true, "https://example.com/a (refs valid)"),
        ("back", false, url),
        ("goto", true, url),
    ] {
        let data = json!({ "url": url, "refsValid": refs_valid });
        let text = format_tab_or_navigation_text(Some(action), &data);
        assert_eq!(text.as_deref(), Some(expected), "{action}: {data}");
    }
}

#[test]
fn ios_devices_split_on_the_is_real_field_the_daemon_emits() {
    let devices = [
        json!({ "udid": "A", "isReal": true }),
        json!({ "udid": "B", "isReal": false }),
        json!({ "udid": "C" }),
    ];
    let (real, simulators) = split_ios_devices(&devices);
    assert_eq!(real, [&devices[0]]);
    assert_eq!(simulators, [&devices[1], &devices[2]]);
}

#[test]
fn auth_result_text_keeps_native_string_names_and_boolean_responses() {
    for (action, data, expected) in [
        (
            Some("auth_save"),
            json!({ "saved": "demo" }),
            "Auth profile 'demo' saved",
        ),
        (
            Some("credentials_set"),
            json!({ "saved": "demo" }),
            "Auth profile 'demo' saved",
        ),
        (
            Some("auth_delete"),
            json!({ "deleted": "demo" }),
            "Auth profile 'demo' deleted",
        ),
        (
            Some("credentials_delete"),
            json!({ "deleted": "demo" }),
            "Auth profile 'demo' deleted",
        ),
        (
            None,
            json!({ "saved": true, "name": "demo" }),
            "Auth profile 'demo' saved",
        ),
        (
            Some("auth_delete"),
            json!({ "deleted": true, "name": "demo" }),
            "Auth profile 'demo' deleted",
        ),
    ] {
        assert_eq!(
            format_auth_result_text(action, &data).as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn auth_result_text_leaves_state_clear_responses_to_the_generic_line() {
    for data in [
        json!({ "deleted": "/tmp/state.json" }),
        json!({ "deleted": 2 }),
    ] {
        assert_eq!(format_auth_result_text(Some("state_clear"), &data), None);
    }
    assert_eq!(
        format_auth_result_text(None, &json!({ "deleted": "demo" })),
        None
    );
    assert_eq!(
        format_auth_result_text(Some("auth_save"), &json!({ "saved": false })),
        None
    );
}

#[test]
fn started_text_gives_trace_start_its_own_message() {
    let success = color::success_indicator();
    assert_eq!(
        format_started_text(Some("trace_start"), &json!({ "started": true })),
        format!("{success} Tracing started")
    );
    assert_eq!(
        format_started_text(Some("profiler_start"), &json!({ "started": true })),
        format!("{success} Profiling started")
    );
    assert_eq!(
        format_started_text(Some("har_start"), &json!({ "started": true })),
        format!("{success} HAR recording started")
    );
    assert_eq!(
        format_started_text(None, &json!({ "started": true })),
        format!("{success} Recording started")
    );
    assert_eq!(
        format_started_text(
            Some("recording_start"),
            &json!({ "started": true, "path": "clip.webm", "fps": 30 })
        ),
        format!("{success} Recording started: clip.webm (30 fps)")
    );
}

#[test]
fn get_attr_text_prints_a_missing_attribute_as_an_empty_line() {
    for (value, expected) in [(json!(null), ""), (json!("null"), "null")] {
        let text = format_get_attribute_text(Some("getattribute"), &json!({ "value": value }));
        assert_eq!(text.as_deref(), Some(expected));
    }
    assert_eq!(
        format_get_attribute_text(Some("eval"), &json!({ "value": null })),
        None
    );
}

#[test]
fn test_flow_hint_quotes_recorded_values_for_the_shell() {
    let data = json!({ "flows": [{
        "name": "search",
        "examples": { "q": "kettle; rm -rf ~", "id": "401" },
        "verifiedAt": "now",
    }] });
    let hint = format_flow_hint(&data).unwrap();
    assert!(hint.contains("--param 'q=kettle; rm -rf ~'"));
    assert!(hint.contains("--param id=401"));
    assert_eq!(shell_quote("it's"), "'it'\\''s'");
}

#[test]
fn test_flow_hint_hides_pii_param_values() {
    let data = json!({ "flows": [{
        "name": "signup",
        "examples": { "email": "alice@example.com", "phone": "555-0100", "q": "kettle" },
        "recordedOn": "https://site.test/signup?email=alice@example.com&q=tea",
        "verifiedAt": "now",
    }] });
    let hint = format_flow_hint(&data).unwrap();
    assert!(!hint.contains("alice@example.com"), "{hint}");
    assert!(!hint.contains("555-0100"), "{hint}");
    assert!(hint.contains("--param 'email=<value>'"), "{hint}");
    assert!(hint.contains("--param 'phone=<value>'"), "{hint}");
    assert!(hint.contains("--param q=kettle"), "{hint}");
    assert!(
        hint.contains("recorded on https://site.test/signup?email=<value>&q=tea"),
        "{hint}"
    );
}

#[test]
fn test_format_state_modified_date_handles_unix_seconds_and_iso_strings() {
    assert_eq!(
        format_state_modified_date(Some(&serde_json::json!(1764000000))),
        "2025-11-24"
    );
    assert_eq!(
        format_state_modified_date(Some(&serde_json::json!(0))),
        "1970-01-01"
    );
    assert_eq!(
        format_state_modified_date(Some(&serde_json::json!("2026-05-01T12:34:56Z"))),
        "2026-05-01"
    );
    assert_eq!(format_state_modified_date(None), "");
    assert_eq!(
        format_state_modified_date(Some(&serde_json::json!(null))),
        ""
    );
}

#[test]
fn test_format_state_show_text_formats_counts_and_legacy_strings() {
    let payload = serde_json::json!({
        "filename": "demo-default.json",
        "path": "/tmp/demo-default.json",
        "encrypted": false,
        "summary": "3 cookies, 2 origins",
        "cookieCount": 3,
        "originCount": 2
    });
    assert_eq!(
        format_state_show_text(&payload).as_deref(),
        Some("State file summary:\n  Cookies: 3\n  Origins with localStorage: 2\n")
    );

    let encrypted = serde_json::json!({
        "filename": "sec.json",
        "path": "/tmp/sec.json",
        "encrypted": true,
        "summary": "1 cookies, 0 origins",
        "cookieCount": 1,
        "originCount": 0
    });
    assert_eq!(
        format_state_show_text(&encrypted).as_deref(),
        Some("State file summary (encrypted):\n  Cookies: 1\n  Origins with localStorage: 0\n")
    );

    let legacy = serde_json::json!({
        "filename": "old.json",
        "path": "/tmp/old.json",
        "summary": "4 cookies, 1 origins"
    });
    assert_eq!(
        format_state_show_text(&legacy).as_deref(),
        Some("State file summary:\n  4 cookies, 1 origins\n")
    );

    let download = serde_json::json!({
        "filename": "report.pdf",
        "path": "/tmp/report.pdf"
    });
    assert!(format_state_show_text(&download).is_none());
}
