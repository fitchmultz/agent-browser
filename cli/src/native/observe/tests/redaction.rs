use super::*;
use crate::output::{
    format_observation, format_observation_with_nonce, ObservationText, OutputOptions,
};

fn render_text(text: ObservationText) -> String {
    format!(
        "{}{}",
        text.stdout.unwrap_or_default(),
        text.stderr.unwrap_or_default()
    )
}

#[tokio::test]
async fn settle_strips_queries_fragments_and_foreign_origins() {
    tokio::time::pause();
    let settle = settle_script(
        vec![
            request_started(
                "GET",
                "Fetch",
                "https://app.example/api/comments?token=secret#frag",
                "1",
            ),
            request_started(
                "GET",
                "Fetch",
                "https://api.example.com:8443/v1/x?key=secret",
                "2",
            ),
            request_started("GET", "Fetch", "data:text/html,secret", "3"),
            request_started("GET", "Fetch", "blob:https://app.example/abc", "4"),
            request_started(
                "GET",
                "Fetch",
                "https://app.example/quote/%E2%9C%93?token=secret",
                "5",
            ),
        ],
        Vec::new(),
        &sessions(&["top"]),
        Some("https://app.example/page"),
    )
    .await;
    let urls: Vec<&str> = settle
        .pending
        .iter()
        .map(|pending| pending["url"].as_str().unwrap())
        .collect();
    assert_eq!(
        urls,
        vec![
            "/api/comments",
            "api.example.com:8443/v1/x",
            "data:",
            "blob:",
            "/quote/%E2%9C%93",
        ]
    );
}

#[tokio::test]
async fn observation_redacts_urls_across_json_cli_and_mcp_output() {
    tokio::time::pause();
    let creds_url = "https://alice:s3cr3t@api.example.com/secret?token=abc#frag";
    let upper_matrix = "HTTPS://alice:s3cr3t@api.example.com/p;a=1?token=xyz#frag";
    let scheme_rel = "//user:sample@host.test/path;m=1?token=sample#frag";

    let resp = attach_with_tap(vec![
        request_started("POST", "Fetch", creds_url, "1"),
        response_received("1", 500),
        loading_finished("1"),
        request_started("GET", "Fetch", "https://app.example/api/blocked", "2"),
        loading_failed(
            "2",
            &format!("net::ERR_BLOCKED ({upper_matrix}). {creds_url}"),
            false,
        ),
        request_started("GET", "Fetch", "https://app.example/api/rel", "3"),
        loading_failed(
            "3",
            &format!("net::ERR_BLOCKED ({scheme_rel}) url={scheme_rel}"),
            false,
        ),
        exception_thrown(&format!("Error: failed on {creds_url}\n    at app.js:1:1")),
        exception_thrown(&format!("Error: failed at {upper_matrix}; retry")),
        exception_thrown(&format!(
            "Error: failed loading {scheme_rel} url={scheme_rel}"
        )),
    ])
    .await;

    let observation = &resp["data"]["observation"];
    let rendered = render_text(format_observation(observation, &OutputOptions::default()));
    // MCP tool text runs through the same renderer with boundaries enabled.
    let mcp_text = render_text(format_observation_with_nonce(
        observation,
        &OutputOptions {
            content_boundaries: true,
            ..OutputOptions::default()
        },
        "mcpnonce",
    ));
    let json = resp.to_string();

    for haystack in [&json, &rendered, &mcp_text] {
        for forbidden in [
            "s3cr3t",
            "token=abc",
            "token=xyz",
            "frag",
            "alice",
            "a=1",
            "user:sample",
            "token=sample",
            "m=1",
        ] {
            assert!(!haystack.contains(forbidden), "{forbidden} in {haystack}");
        }
    }

    assert!(json.contains("api.example.com/secret"), "{json}");
    for expected in [
        "network: failed POST api.example.com/secret 500",
        "network: failed GET app.example/api/blocked net::ERR_BLOCKED (api.example.com/p). api.example.com/secret",
        "network: failed GET app.example/api/rel net::ERR_BLOCKED (host.test/path) url=host.test/path",
        "page error: Error: failed on api.example.com/secret",
        "page error: Error: failed at api.example.com/p;",
        "page error: Error: failed loading host.test/path url=host.test/path",
    ] {
        assert!(rendered.contains(expected), "missing {expected:?} in {rendered}");
    }
}

#[tokio::test]
async fn observation_redacts_scheme_less_urls_and_ports_in_transport_and_page_errors() {
    tokio::time::pause();
    let relative = "/api/x?token=secret#frag";
    let bare = "api.example.com/x?token=secret#frag";
    let bare_port = "host:8080/path?q=1";
    let dotted_port = "api.example.com:8443/x?token=secret";
    let signed_port = "host:+8080/path?q=secret1";
    let root_slash = "host:8080/?q=secret2";
    let bare_root = "api.example.com/";
    let nested_query = "/api/redirect?next=https://evil.example/secret3";

    let resp = attach_with_tap(vec![
        request_started("GET", "Fetch", "https://app.example/api/blocked", "1"),
        loading_failed("1", &format!("net::ERR_BLOCKED {relative} {bare}"), false),
        request_started("GET", "Fetch", "https://app.example/api/ports", "2"),
        loading_failed(
            "2",
            &format!("net::ERR_BLOCKED {bare_port} {dotted_port}"),
            false,
        ),
        exception_thrown(&format!("Error: failed on {relative} and {bare}")),
        exception_thrown(&format!("Error: failed on {bare_port} and {dotted_port}")),
        exception_thrown(&format!(
            "Error: {signed_port} {root_slash} {bare_root} {nested_query}"
        )),
    ])
    .await;

    let json = resp.to_string();
    for forbidden in [
        "token=secret",
        "frag",
        "q=1",
        "secret1",
        "secret2",
        "secret3",
    ] {
        assert!(!json.contains(forbidden), "{forbidden} in {json}");
    }
    let network = &resp["data"]["observation"]["network"];
    assert_eq!(
        network["failed"][0]["error"], "net::ERR_BLOCKED /api/x api.example.com/x",
        "{resp}"
    );
    assert_eq!(
        network["failed"][1]["error"], "net::ERR_BLOCKED host:8080/path api.example.com:8443/x",
        "{resp}"
    );
    assert_eq!(
        network["pageErrors"],
        json!([
            "Error: failed on /api/x and api.example.com/x",
            "Error: failed on host:8080/path and api.example.com:8443/x",
            "Error: [redacted-url] host:8080/ api.example.com/ /api/redirect",
        ]),
        "{resp}"
    );
}

#[tokio::test]
async fn denied_network_policy_replaces_all_page_error_url_forms_with_placeholder() {
    tokio::time::pause();
    let scheme_rel = "//user:sample@host.test/path;m=1?token=sample#frag";
    let relative = "/api/x?token=secret#frag";
    let bare = "api.example.com/x?token=secret#frag";
    let bare_port = "host:8080/path?q=1";
    let dotted_port = "api.example.com:8443/x?token=secret";

    let mut denied = DaemonState::new();
    denied.policy = Some(action_policy(json!({ "deny": ["network"] })));
    let resp = attach_with_tap_state(
        &mut denied,
        vec![
            exception_thrown(
                "Error: failed on https://alice:s3cr3t@api.example.com/secret?token=abc",
            ),
            exception_thrown(&format!(
                "Error: failed loading {scheme_rel} url={scheme_rel}"
            )),
            exception_thrown(&format!(
                "Error: failed on {relative} {bare} {bare_port} {dotted_port}"
            )),
        ],
    )
    .await;
    assert_eq!(
        resp["data"]["observation"]["network"],
        json!({
            "pageErrors": [
                "Error: failed on [redacted-url]",
                "Error: failed loading [redacted-url] url=[redacted-url]",
                "Error: failed on [redacted-url] [redacted-url] [redacted-url] [redacted-url]",
            ]
        }),
        "{resp}"
    );
    let json = resp.to_string();
    for forbidden in [
        "api.example.com",
        "host.test",
        "s3cr3t",
        "token=abc",
        "8080",
        "8443",
    ] {
        assert!(!json.contains(forbidden), "{forbidden} in {json}");
    }

    let edge_resp = attach_with_tap_state(
        &mut denied,
        vec![exception_thrown(
            "Error: host:+8080/path?q=secret1 host:8080/?q=secret2 api.example.com/ /api/redirect?next=https://evil.example/secret3",
        )],
    )
    .await;
    assert_eq!(
        edge_resp["data"]["observation"]["network"],
        json!({
            "pageErrors": ["Error: [redacted-url] [redacted-url] [redacted-url] [redacted-url]"]
        }),
        "{edge_resp}"
    );
    let edge_json = edge_resp.to_string();
    for forbidden in [
        "8080",
        "api.example.com",
        "evil.example",
        "secret1",
        "secret2",
        "secret3",
    ] {
        assert!(!edge_json.contains(forbidden), "{forbidden} in {edge_json}");
    }
}

#[test]
fn page_error_message_redacts_scheme_less_malformed_ports_and_deep_nesting() {
    let page_origin = page_origin_of(Some("https://app.example/"));
    let params = |description: &str| {
        json!({
            "exceptionDetails": {
                "text": "Uncaught",
                "exception": { "description": description },
            },
        })
    };

    for (description, allowed, denied) in [
        (
            "Error: request to /api/x?token=secret#frag failed",
            "Error: request to /api/x failed",
            "Error: request to [redacted-url] failed",
        ),
        (
            "Error: request to api.example.com/x?token=secret#frag failed",
            "Error: request to api.example.com/x failed",
            "Error: request to [redacted-url] failed",
        ),
        (
            "Error: request to api.example.com:8443/x?token=secret failed",
            "Error: request to api.example.com:8443/x failed",
            "Error: request to [redacted-url] failed",
        ),
        (
            "Error: request to host:8080/path?q=1 failed",
            "Error: request to host:8080/path failed",
            "Error: request to [redacted-url] failed",
        ),
        (
            "Error: request to localhost:3000/api?token=secret failed",
            "Error: request to localhost:3000/api failed",
            "Error: request to [redacted-url] failed",
        ),
    ] {
        assert_eq!(
            page_error_message(&params(description), page_origin.as_ref(), true).as_deref(),
            Some(allowed),
            "{description}"
        );
        assert_eq!(
            page_error_message(&params(description), page_origin.as_ref(), false).as_deref(),
            Some(denied),
            "{description}"
        );
    }

    // Malformed ports still cannot let a query through.
    for description in [
        "Error: at host:99999/x?token=secret",
        "Error: at host:abc/x?token=secret",
        "Error: at host:/x?token=secret",
    ] {
        for allow_url_host in [true, false] {
            let message =
                page_error_message(&params(description), page_origin.as_ref(), allow_url_host)
                    .expect("message");
            assert!(!message.contains("token=secret"), "{message}");
            assert!(message.contains("Error: at "), "{message}");
        }
    }

    // Paths without URL payloads and dotted identifiers stay untouched.
    for text in ["Error: open /usr/bin/foo failed", "Error: foo.bar is set"] {
        assert_eq!(
            page_error_message(&params(text), page_origin.as_ref(), false).as_deref(),
            Some(text),
            "{text}"
        );
    }

    // Deeply nested `k1=k2=...=//secret` prefixes must terminate iteratively
    // without overflowing the stack or preserving any secret.
    let nested = format!(
        "Error: {}//user:sample@host.test/path;m=1?token=sample#frag",
        "k=".repeat(5_000)
    );
    let nested_msg =
        page_error_message(&params(&nested), page_origin.as_ref(), true).expect("nested message");
    assert!(!nested_msg.contains("user:sample"), "{nested_msg}");
    assert!(!nested_msg.contains("token=sample"), "{nested_msg}");
    assert!(nested_msg.contains("[redacted-url]"), "{nested_msg}");
}
