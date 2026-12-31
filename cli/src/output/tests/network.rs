use crate::output::{
    boundary_origin_for_url, format_network_request_line, format_request_detail_text,
    format_with_boundaries, OutputOptions,
};
use serde_json::json;

#[test]
fn request_detail_text_redacts_headers_and_labels_bodies() {
    let data = json!({
        "method": "POST",
        "url": "https://example.com/api",
        "requestId": "42",
        "resourceType": "Fetch",
        "status": 201,
        "mimeType": "application/json",
        "headers": {
            "Authorization": "Bearer sekret",
            "cookie": "sid=1",
            "Accept": "application/json"
        },
        "responseHeaders": {
            "Set-Cookie": "sid=2",
            "content-type": "application/json"
        },
        "postData": "{\"x\":1}",
        "responseBody": ""
    });

    let text = format_request_detail_text(&data).unwrap();
    assert!(text.starts_with("POST https://example.com/api"), "{text}");
    assert!(text.contains("request id: 42"), "{text}");
    assert!(text.contains("resource type: Fetch"), "{text}");
    assert!(text.contains("status: 201"), "{text}");
    assert!(text.contains("mime type: application/json"), "{text}");
    assert!(text.contains("Accept: application/json"), "{text}");
    assert!(text.contains("response body: (empty)"), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    assert!(!text.contains("sekret"), "{text}");
    assert!(!text.contains("sid=1"), "{text}");
    assert!(!text.contains("sid=2"), "{text}");

    for (body, expected) in [
        (None, "response body: (not captured)"),
        (Some("[base64, 128 chars]"), "[base64, 128 chars]"),
    ] {
        let mut request = json!({ "method": "GET", "url": "https://example.com/api" });
        if let Some(body) = body {
            request["responseBody"] = json!(body);
        }
        let text = format_request_detail_text(&request).unwrap();
        assert!(text.contains(expected), "{text}");
    }

    let failed = json!({
        "method": "GET", "url": "https://example.com/api",
        "error": "net::ERR_BLOCKED_BY_CLIENT"
    });
    let text = format_request_detail_text(&failed).unwrap();
    assert!(text.contains("error: net::ERR_BLOCKED_BY_CLIENT"), "{text}");

    let mut controlled = data;
    controlled["headers"]["Accept"] = json!("text/html\u{1b}[2J");
    let text = format_request_detail_text(&controlled).unwrap();
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(text.contains("\\u{001b}"), "{text}");

    assert_eq!(
        format_request_detail_text(&json!({ "url": "https://example.com" })),
        None
    );
}

#[test]
fn request_detail_text_escapes_bidi_newlines_and_tabs_in_single_line_fields() {
    let data = json!({
        "method": "GET\u{202e}",
        "url": "https://example.com/\u{202e}gpj.exe",
        "requestId": "a\r\nb",
        "resourceType": "Doc\t",
        "mimeType": "text/html\u{2066}",
        "headers": {
            "X-Test": "a\r\nSet-Cookie: injected",
            "X-Bidi": "\u{2066}evil\u{2069}\u{200e}\u{200f}\u{061c}\u{202a}\u{202b}\u{202c}\u{202d}"
        },
        "postData": "line1\nline2",
        "responseBody": "body\r\nline"
    });

    let text = format_request_detail_text(&data).unwrap();
    for control in [
        '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
        '\u{202e}', '\u{2066}', '\u{2068}', '\u{2069}', '\r', '\t',
    ] {
        assert!(!text.contains(control), "{control:?} in {text}");
    }
    assert!(text.contains("GET\\u{202e}"), "{text}");
    assert!(text.contains("a\\u{000d}\\u{000a}b"), "{text}");
    assert!(text.contains("Doc\\u{0009}"), "{text}");
    assert!(
        text.contains("a\\u{000d}\\u{000a}Set-Cookie: injected"),
        "{text}"
    );
    assert!(text.contains("\\u{2066}evil\\u{2069}"), "{text}");
    // Bodies keep their newlines inside the boundary.
    assert!(text.contains("post data:\nline1\nline2"), "{text}");
    assert!(
        text.contains("response body:\nbody\\u{000d}\nline"),
        "{text}"
    );
}

#[test]
fn network_request_lines_escape_a_failure_reason() {
    let failed = json!({
        "requestId": "43", "method": "GET", "url": "https://example.com/dead",
        "resourceType": "Fetch", "error": "net::ERR_FAILED\r\nforged line"
    });
    assert_eq!(
        format_network_request_line(&failed),
        "[43] GET https://example.com/dead (Fetch) FAILED net::ERR_FAILED\\u{000d}\\u{000a}forged line"
    );
    let aborted_stream = json!({
        "requestId": "44", "method": "GET", "url": "https://example.com/stream",
        "resourceType": "Fetch", "status": 200, "error": "net::ERR_INCOMPLETE_CHUNKED_ENCODING"
    });
    assert_eq!(
        format_network_request_line(&aborted_stream),
        "[44] GET https://example.com/stream (Fetch) 200 FAILED net::ERR_INCOMPLETE_CHUNKED_ENCODING"
    );
}

#[test]
fn request_detail_boundary_origin_keeps_only_scheme_host_port() {
    for (url, origin) in [
        ("http://example.com/path", "http://example.com"),
        ("not a url", "unknown"),
        ("data:text/html,<b>x</b>", "unknown"),
    ] {
        assert_eq!(boundary_origin_for_url(url), origin, "{url}");
    }

    let data = json!({
        "method": "GET",
        "url": "https://user:secret@example.com:8443/path?token=1#frag\u{202e}",
        "responseBody": "ok"
    });
    let output = format_request_detail_text(&data).unwrap();
    let opts = OutputOptions {
        content_boundaries: true,
        ..OutputOptions::default()
    };
    let origin = boundary_origin_for_url(data["url"].as_str().unwrap());
    let rendered = format_with_boundaries(&output, Some(&origin), &opts);
    let marker = rendered.lines().next().unwrap();
    assert!(
        marker.contains("origin=https://example.com:8443 ---"),
        "{marker}"
    );
    assert!(!marker.contains("secret"), "{marker}");
    assert!(!marker.contains("token=1"), "{marker}");
    assert!(!marker.contains("/path"), "{marker}");
}
