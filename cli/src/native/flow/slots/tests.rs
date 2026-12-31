use super::super::tests::{build_flow_value, entry, traits};
use super::super::{FlowRecorder, HarEntry, SaveInput};
use super::*;
use serde_json::json;

fn post_entry(id: &str, url: &str, body: &str, response: &str) -> HarEntry {
    HarEntry {
        method: "POST".to_string(),
        post_data: Some(body.to_string()),
        ..entry(id, url, "Fetch", "application/json", response)
    }
}

fn save_fill(
    start_url: &str,
    hint: &str,
    value: &str,
    entries: &[HarEntry],
) -> Result<serde_json::Value, String> {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": start_url }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#q", "value": value }),
        None,
        Some(&traits("text", "", hint)),
    );
    for item in entries {
        r.tag_now(&item.request_id);
    }
    build_flow_value(SaveInput {
        name: "search",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .map(|(flow, _)| flow)
}

#[test]
fn url_host_and_placeholders_are_excluded_without_hiding_free_text() {
    assert_eq!(
        drop_url_host(&drop_placeholders(
            "https://news.app.test/api/search?q={{news}}&page=2"
        )),
        "/api/search?q=&page=2"
    );
    assert_eq!(
        drop_url_host("call 555-0199 see https://x.test/help"),
        "call 555-0199 see https://x.test/help"
    );
    assert_eq!(
        drop_url_host("5550199+https://x.test/help"),
        "5550199+https://x.test/help"
    );
}

#[test]
fn a_header_carries_a_param_only_as_its_whole_value() {
    let params = vec![
        ("q".to_string(), "json".to_string()),
        ("tenant".to_string(), "acme-corp".to_string()),
    ];
    assert_eq!(
        templatize_header("accept", "application/json", &params),
        "application/json"
    );
    assert_eq!(templatize_header("content-type", "json", &params), "json");
    assert_eq!(
        templatize_header("x-tenant", "acme-corp", &params),
        "{{tenant}}"
    );
    assert_eq!(
        templatize_header("x-note", "acme-corp ltd", &params),
        "acme-corp ltd"
    );
}

#[test]
fn structural_matches_do_not_falsely_reject_saves() {
    // Value equal to its own placeholder name.
    let flow = save_fill(
        "https://app.test/",
        "news",
        "news",
        &[entry(
            "search",
            "https://app.test/api/search?q=news",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        )],
    )
    .expect("value matching placeholder name saves");
    assert!(flow.to_string().contains("?q={{news}}"), "{flow}");

    // Value matching a label in the request host.
    let flow = save_fill(
        "https://news.app.test/",
        "news",
        "news",
        &[entry(
            "search",
            "https://news.app.test/api/search?q=news&page=2",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        )],
    )
    .expect("request host label is not residual data");
    assert!(flow.to_string().contains("?q={{news}}&page=2"), "{flow}");

    // Value reading like a media type stays out of the Accept header.
    let flow = save_fill(
        "https://app.test/",
        "q",
        "json",
        &[entry(
            "search",
            "https://app.test/api/search?q=json",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        )],
    )
    .expect("media type is not a field");
    let request = &flow["steps"][1]["requests"][0];
    assert_eq!(request["headers"]["Accept"], "application/json");
    assert!(
        request["url"].as_str().unwrap().contains("q={{q}}"),
        "{flow}"
    );
}

#[test]
fn residual_typed_values_in_bodies_and_custom_headers_refuse_to_save() {
    // Value surviving inside a longer JSON string.
    let err = save_fill(
        "https://app.test/",
        "news",
        "news",
        &[
            entry(
                "search",
                "https://app.test/api/search?q=news",
                "Fetch",
                "application/json",
                r#"{"items":[]}"#,
            ),
            post_entry(
                "audit",
                "https://app.test/api/audit",
                r#"{"note":"news desk"}"#,
                r#"{"ok":true}"#,
            ),
        ],
    )
    .unwrap_err();
    assert!(err.contains("typed param news"), "{err}");
    assert!(err.contains("would remain literal"), "{err}");

    // Compound custom header carrying a typed value.
    let mut custom = entry(
        "search",
        "https://app.test/api/search?q=555-0199",
        "Fetch",
        "application/json",
        r#"{"items":[]}"#,
    );
    custom
        .request_headers
        .push(("X-Search".to_string(), "phone:555-0199".to_string()));
    let err = save_fill("https://app.test/", "q", "555-0199", &[custom]).unwrap_err();
    assert!(err.contains("typed param q"), "{err}");
    assert!(err.contains("would remain literal"), "{err}");
    assert!(!err.contains("555-0199"), "{err}");

    // Value before an embedded URL, with alphanumeric affixes, or JSON-escaped form encodings.
    let cases = [
        (
            "555-0199",
            "https://app.test/api/search?q=555-0199",
            r#"{"note":"call 555-0199 https://app.test/help"}"#,
        ),
        (
            "5550199",
            "https://app.test/api/search?q=5550199",
            r#"{"ref":"tel5550199"}"#,
        ),
        (
            "5550199",
            "https://app.test/api/search?q=5550199",
            r#"{"ref":"5550199acct"}"#,
        ),
        (
            "5550199",
            "https://app.test/api/search?q=5550199",
            r#"{"ref":"id5550199x"}"#,
        ),
        ("Jane Doe", "", r#"{"params":"q=Jane\u002bDoe&hits=20"}"#),
        ("Jane Doe", "", r#"{"params":"q=Jane\u002520Doe&hits=20"}"#),
        (
            "Jane Doe",
            "",
            r#"{"q":"Jane Doe","params":"filter=Jane\u002bDoe"}"#,
        ),
    ];
    for (value, search_url, body) in cases {
        let mut entries = Vec::new();
        if !search_url.is_empty() {
            entries.push(entry(
                "search",
                search_url,
                "Fetch",
                "application/json",
                r#"{"items":[]}"#,
            ));
        }
        entries.push(post_entry(
            "audit",
            "https://app.test/api/audit",
            body,
            r#"{"ok":true}"#,
        ));
        let err = save_fill("https://app.test/", "q", value, &entries).unwrap_err();
        assert!(err.contains("typed param q"), "{body}: {err}");
        assert!(err.contains("would remain literal"), "{body}: {err}");
        assert!(!err.contains(value), "{body}: {err}");
    }
}

#[test]
fn residual_typed_values_in_dynamic_keys_and_unreached_paths_refuse_to_save() {
    for form_body in ["filter[555-0199]=1", "filter%5B555%2D0199%5D=1"] {
        let mut post = post_entry(
            "post",
            "https://app.test/api/submit",
            form_body,
            r#"{"ok":true}"#,
        );
        post.request_headers.push((
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ));
        let err = save_fill("https://app.test/", "q", "555-0199", &[post]).unwrap_err();
        assert!(err.contains("typed param q"), "{form_body}: {err}");
        assert!(!err.contains("555-0199"), "{form_body}: {err}");
    }

    let query_key = entry(
        "get",
        "https://app.test/api/search?filter%5B555-0199%5D=1",
        "Fetch",
        "application/json",
        r#"{"items":[]}"#,
    );
    let err = save_fill("https://app.test/", "q", "555-0199", &[query_key]).unwrap_err();
    assert!(err.contains("typed param q"), "{err}");
    assert!(!err.contains("555-0199"), "{err}");

    let affixed_path = entry(
        "profile",
        "https://app.test/api/users/useralice/profile",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    let err = save_fill("https://app.test/", "q", "alice", &[affixed_path]).unwrap_err();
    assert!(err.contains("typed param q"), "{err}");
    assert!(err.contains("would remain literal"), "{err}");
    assert!(!err.contains("alice"), "{err}");
}
