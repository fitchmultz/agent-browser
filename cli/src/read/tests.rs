use super::*;
use crate::native::test_wire::{spawn_scripted_http, HttpReply};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[test]
fn read_decode_bom_header_meta_precedence() {
    // 0x93/0x94 are curly quotes only in windows-1252.
    let cp1252 = b"\x93Hi\x94";

    assert_eq!(
        decode_read_body(cp1252, "text/html; charset=windows-1252"),
        "\u{201c}Hi\u{201d}"
    );

    assert_eq!(
        decode_read_body(
            b"\xef\xbb\xbfcaf\xc3\xa9",
            "text/html; charset=windows-1252"
        ),
        "café"
    );

    let meta_content = br#"<html><head><meta http-equiv="Content-Type" content="text/html; charset=windows-1252"><title>x</title></head><body>"#;
    let mut html = meta_content.to_vec();
    html.extend_from_slice(cp1252);
    html.extend_from_slice(b"</body></html>");
    assert!(
        decode_read_body(&html, "text/html").contains("\u{201c}Hi\u{201d}"),
        "http-equiv meta declares windows-1252"
    );
    assert!(
        !decode_read_body(&html, "text/plain").contains('\u{201c}'),
        "meta prescan only applies to HTML"
    );

    let charset_attr = b"<meta charset=windows-1252><p>\x93Hi\x94</p>";
    assert!(decode_read_body(charset_attr, "text/html").contains('\u{201c}'));

    let commented = b"<!-- <meta charset=windows-1252> --><p>\x93Hi\x94</p>";
    assert!(!decode_read_body(commented, "text/html").contains('\u{201c}'),);
    let lookalike = b"<metadata charset=windows-1252><p>\x93Hi\x94</p>";
    assert!(!decode_read_body(lookalike, "text/html").contains('\u{201c}'));
    let no_http_equiv = b"<meta content=\"charset=windows-1252\"><p>\x93Hi\x94</p>";
    assert!(!decode_read_body(no_http_equiv, "text/html").contains('\u{201c}'));

    assert!(
        !decode_read_body(&html, "text/html; charset=utf-8").contains('\u{201c}'),
        "the HTTP header charset wins over the meta declaration"
    );
    assert_eq!(decode_read_body(b"\xff", "text/html"), "\u{fffd}");
}

#[test]
fn content_type_and_html_meta_charset_parsing_ignore_quoted_lookalikes() {
    let cp1252 = b"\x93Hi\x94";

    assert!(
        !decode_read_body(cp1252, "text/html; note=\";charset=windows-1252\"").contains('\u{201c}')
    );
    assert!(
        !decode_read_body(cp1252, "text/html; note='x;charset=windows-1252'").contains('\u{201c}')
    );
    assert!(decode_read_body(
        cp1252,
        "text/html; note=\"x;charset=windows-1252\"; charset=windows-1252"
    )
    .contains('\u{201c}'));
    assert!(decode_read_body(cp1252, r#"text/html; charset="windows-1252""#).contains('\u{201c}'));

    // A meta tag inside another tag's quoted attribute is not a tag.
    let quoted = b"<div title=\"<meta charset=windows-1252>\"><p>\x93Hi\x94</p></div>";
    assert!(!decode_read_body(quoted, "text/html").contains('\u{201c}'));

    // A meta tag whose `>` falls outside the 4 KB window is ignored.
    let mut truncated = vec![b' '; META_PRESCAN_LIMIT - 6];
    truncated.extend_from_slice(b"<meta charset=windows-1252>\x93Hi\x94</p>");
    assert!(!decode_read_body(&truncated, "text/html").contains('\u{201c}'));

    // The same tag just inside the window still applies.
    let mut inside = vec![b' '; META_PRESCAN_LIMIT - 40];
    inside.extend_from_slice(b"<meta charset=windows-1252><p>\x93Hi\x94</p>");
    assert!(decode_read_body(&inside, "text/html").contains('\u{201c}'));
}

#[test]
fn utf16_meta_declarations_decode_ascii_html_as_utf8() {
    for label in ["UTF-16", "utf-16le", "utf-16be"] {
        let html = format!("<meta charset='{label}'>café");
        assert_eq!(decode_read_body(html.as_bytes(), "text/html"), html);
    }

    // A real BOM still selects UTF-16 decoding over the label rule.
    let mut little_endian = vec![0xFF, 0xFE];
    for unit in "hello".encode_utf16() {
        little_endian.extend_from_slice(&unit.to_le_bytes());
    }
    assert!(decode_read_body(&little_endian, "text/html; charset=utf-16").contains("hello"));

    let mut big_endian = vec![0xFE, 0xFF];
    for unit in "hello".encode_utf16() {
        big_endian.extend_from_slice(&unit.to_be_bytes());
    }
    assert!(decode_read_body(&big_endian, "text/html").contains("hello"));
}

#[test]
fn meta_prescan_skips_script_and_style_bodies() {
    let html = br#"<script type="module">const s = '<meta charset=latin1>'; if (a < b) {}</script><style>/* <meta charset=latin1> */</style><meta charset=shift_jis>"#;
    assert_eq!(charset_from_html_meta(html).as_deref(), Some("shift_jis"));

    // An unclosed raw-text element aborts the prescan instead of reading
    // its body as markup.
    assert_eq!(
        charset_from_html_meta(br#"<script><meta charset="shift_jis">"#),
        None
    );
}

#[test]
fn normalize_url_adds_https() {
    let url = normalize_url("example.com/docs").unwrap();
    assert_eq!(url.as_str(), "https://example.com/docs");
}

#[test]
fn html_to_markdownish_skips_head_and_preserves_readable_body() {
    let html = "<head><style>.x{}</style></head><body><header><a href='/'>Home</a></header><h1>Docs &amp; API</h1><p>Hello <strong>world</strong>.</p><ul><li>One</li></ul></body>";
    let text = html_to_markdownish(html);
    assert!(text.contains("# Docs & API"));
    assert!(text.contains("Hello world."));
    assert!(text.contains("- One"));
    assert!(text.contains("Home"));
    assert!(!text.contains(".x{}"));
}

#[test]
fn options_from_command_allowed_domains_absent_ok_empty_rejected() {
    let options = options_from_command(&json!({ "action": "read" })).unwrap();
    assert!(options.allowed_domains.is_empty());
    for value in [json!([]), json!(["", "  "]), json!("")] {
        let cmd = json!({ "action": "read", "allowedDomains": value });
        assert_eq!(
            options_from_command(&cmd).unwrap_err(),
            crate::native::network::EMPTY_ALLOWED_DOMAINS_ERROR
        );
    }
}

#[test]
fn options_from_command_includes_headers_and_allowed_domains() {
    let cmd = json!({
        "action": "read",
        "timeout": 2500,
        "headers": { "X-Trace": "abc" },
        "allowedDomains": ["example.com", "*.example.org"]
    });

    let options = options_from_command(&cmd).unwrap();

    assert_eq!(options.timeout_ms, 2500);
    assert_eq!(
        options.headers.get("X-Trace").map(String::as_str),
        Some("abc")
    );
    assert_eq!(
        options.allowed_domains,
        vec!["example.com".to_string(), "*.example.org".to_string()]
    );
}

#[test]
fn read_json_from_active_html_uses_current_dom() {
    let options = ReadOptions {
        filter: Some("Account".to_string()),
        ..ReadOptions::default()
    };
    let html =
        "<html><body><h1>Home</h1><p>Welcome.</p><h2>Account</h2><p>Signed in.</p></body></html>";

    let data = read_json_from_active_html("https://example.com/app", html.to_string(), &options);

    assert_eq!(data["source"], "active-tab-html-filtered");
    assert_eq!(data["finalUrl"], "https://example.com/app");
    let content = data["content"].as_str().unwrap();
    assert!(content.contains("## Account"));
    assert!(content.contains("Signed in."));
    assert!(!content.contains("# Home"));
}

#[test]
fn content_from_fetch_require_md_checks_raw_response() {
    let fetch = ReadFetch {
        final_url: "https://example.com".to_string(),
        status: 200,
        content_type: "text/html; charset=utf-8".to_string(),
        success: true,
        body: "<h1>HTML</h1>".to_string(),
        truncated: false,
    };
    let options = ReadOptions {
        raw: true,
        require_md: true,
        ..ReadOptions::default()
    };

    let err = content_from_fetch(&fetch, &options).unwrap_err();
    assert_eq!(err, "Expected text/markdown, got text/html");
}

#[tokio::test]
async fn run_read_blocks_disallowed_initial_url() {
    let server = spawn_scripted_http([]).await;
    let url = format!("http://127.0.0.1:{}/docs", server.port);
    let allowed = vec!["example.com".to_string()];
    for options in [
        ReadOptions {
            allowed_domains: allowed.clone(),
            ..ReadOptions::default()
        },
        ReadOptions {
            enforced_allowed_domains: vec![allowed],
            ..ReadOptions::default()
        },
    ] {
        let err = run_read(&url, options).await.unwrap_err();
        assert!(
            err.contains("127.0.0.1") && err.contains("allowed domains"),
            "{err}"
        );
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn run_read_checks_requested_and_enforced_allowlists_on_redirects() {
    for check_enforced in [false, true] {
        let allowed = vec!["127.0.0.1".to_string()];
        let mut options = ReadOptions {
            allowed_domains: allowed.clone(),
            ..ReadOptions::default()
        };
        if check_enforced {
            options.allowed_domains.push("localhost".to_string());
            options.enforced_allowed_domains.push(allowed);
        }
        let target = spawn_scripted_http([]).await;
        let server = spawn_scripted_http([HttpReply::redirect(format!(
            "http://localhost:{}/docs",
            target.port
        ))])
        .await;
        let err = run_read(&format!("http://127.0.0.1:{}", server.port), options)
            .await
            .unwrap_err();
        assert!(
            err.contains("localhost") && err.contains("allowed domains"),
            "{err}"
        );
        assert_eq!(server.requests().len(), 1);
        assert!(target.requests().is_empty());
    }
}

#[test]
fn check_allowed_url_matches_wildcard_like_domain_filter() {
    let allowed = vec!["*.example.com".to_string()];
    for (host, permitted) in [
        ("example.com", true),
        ("api.example.com", true),
        ("badexample.com", false),
    ] {
        let url = normalize_url(&format!("https://{host}/docs")).unwrap();
        assert_eq!(
            check_allowed_url(&url, &allowed).is_ok(),
            permitted,
            "{host}"
        );
    }
}

#[test]
fn check_allowed_active_url_uses_requested_and_enforced_allowlists() {
    let allowed = vec!["example.com".to_string()];
    for options in [
        ReadOptions {
            allowed_domains: allowed.clone(),
            ..ReadOptions::default()
        },
        ReadOptions {
            enforced_allowed_domains: vec![allowed],
            ..ReadOptions::default()
        },
    ] {
        let err = check_allowed_active_url_for_options("https://blocked.test/docs", &options)
            .unwrap_err();
        assert!(
            err.contains("blocked.test") && err.contains("allowed domains"),
            "{err}"
        );
        let err = check_allowed_active_url_for_options("about:blank", &options).unwrap_err();
        assert!(
            err.contains("about") && err.contains("domain filter"),
            "{err}"
        );
    }
}

struct Request {
    path: String,
    accept: Vec<String>,
}

// The shared JSON mock only sends application/json. Read needs content negotiation.
async fn read_from_fixture(
    path: &str,
    options: ReadOptions,
    responses: &[(&str, &str, &str)],
) -> (String, Result<Value, String>, Vec<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{base}{path}");
    let mut requests = Vec::new();
    let serve = async {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let mut request_line = line.split_whitespace();
            assert_eq!(request_line.next(), Some("GET"));
            let path = request_line.next().unwrap().to_string();
            let mut accept = Vec::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("accept") {
                        accept.push(value.trim().to_string());
                    }
                }
            }
            let (status, content_type, body) = responses
                .iter()
                .find(|(target, _, _)| *target == path)
                .map_or(
                    ("404 Not Found", "text/plain", ""),
                    |&(_, content_type, body)| ("200 OK", content_type, body),
                );
            requests.push(Request { path, accept });
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .into_inner()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    };
    let result = tokio::select! {
        result = run_read(&url, options) => result,
        () = serve => unreachable!(),
    };
    (base, result, requests)
}

fn request_paths(requests: &[Request]) -> Vec<&str> {
    requests
        .iter()
        .map(|request| request.path.as_str())
        .collect()
}

#[tokio::test]
async fn run_read_prefers_primary_markdown_without_fallbacks() {
    let (_, result, requests) = read_from_fixture(
        "/docs/intro",
        ReadOptions::default(),
        &[("/docs/intro", "text/markdown", "# Primary markdown\n")],
    )
    .await;
    let data = result.unwrap();
    assert_eq!(data["source"], "accept-markdown");
    assert_eq!(data["content"], "# Primary markdown\n");
    assert_eq!(request_paths(&requests), ["/docs/intro"]);
    assert!(requests[0].accept[0].starts_with("text/markdown"));
}

#[tokio::test]
async fn run_read_tries_md_suffix_before_query_after_html() {
    let (base, result, requests) = read_from_fixture(
        "/docs/intro?lang=en",
        ReadOptions::default(),
        &[
            ("/docs/intro?lang=en", "text/html", "<h1>HTML</h1>"),
            (
                "/docs/intro.md?lang=en",
                "text/plain",
                "# Markdown fallback\n",
            ),
        ],
    )
    .await;
    let data = result.unwrap();
    assert_eq!(data["url"], format!("{base}/docs/intro?lang=en"));
    assert_eq!(data["finalUrl"], format!("{base}/docs/intro.md?lang=en"));
    assert_eq!(data["source"], "path-markdown");
    assert_eq!(data["content"], "# Markdown fallback\n");
    assert_eq!(
        request_paths(&requests),
        ["/docs/intro?lang=en", "/docs/intro.md?lang=en"]
    );
    assert!(requests
        .iter()
        .all(|r| r.accept[0].starts_with("text/markdown")));
}

#[tokio::test]
async fn run_read_walks_to_root_for_llms_link_after_direct_fallbacks() {
    let (base, result, requests) = read_from_fixture(
        "/docs/organize/intro?lang=en",
        ReadOptions::default(),
        &[
            ("/docs/organize/intro?lang=en", "text/html", "<h1>HTML</h1>"),
            (
                "/llms.txt",
                "text/markdown",
                "- [Intro](/markdown/intro.md)\n",
            ),
            ("/markdown/intro.md", "text/markdown", "# Intro via llms\n"),
        ],
    )
    .await;
    let data = result.unwrap();
    assert_eq!(data["source"], "llms-link");
    assert_eq!(data["finalUrl"], format!("{base}/markdown/intro.md"));
    assert_eq!(data["content"], "# Intro via llms\n");
    assert_eq!(
        request_paths(&requests),
        [
            "/docs/organize/intro?lang=en",
            "/docs/organize/intro.md?lang=en",
            "/docs/organize/intro/llms.txt",
            "/docs/organize/llms.txt",
            "/docs/llms.txt",
            "/llms.txt",
            "/markdown/intro.md",
        ]
    );
}

#[tokio::test]
async fn run_read_llms_index_filters_and_dedupes_list_links() {
    let options = ReadOptions {
        llms: Some(LlmsMode::Index),
        filter: Some("auth".to_string()),
        ..ReadOptions::default()
    };
    let (base, result, requests) = read_from_fixture(
        "/docs/intro",
        options,
        &[
            ("/docs/intro/llms.txt", "text/html", "<h1>Not docs</h1>"),
            (
                "/docs/llms.txt",
                "text/markdown",
                "Inline [Authentication](/inline-auth) is not a TOC item.\n\n- [Authentication](/docs/auth)\n- [Authentication](/docs/auth)\n1. [Introduction](/docs/intro)\n",
            ),
        ],
    )
    .await;
    let data = result.unwrap();
    let content = data["content"].as_str().unwrap();
    assert_eq!(data["source"], "llms-index");
    assert_eq!(data["finalUrl"], format!("{base}/docs/llms.txt"));
    assert!(content.contains(&format!("[Authentication]({base}/docs/auth)")));
    assert_eq!(content.matches("Authentication").count(), 1);
    assert!(!content.contains("inline-auth"));
    assert!(!content.contains("Introduction"));
    assert_eq!(
        request_paths(&requests),
        ["/docs/intro/llms.txt", "/docs/llms.txt"]
    );
}

#[tokio::test]
async fn run_read_llms_full_filters_sections() {
    let options = ReadOptions {
        llms: Some(LlmsMode::Full),
        filter: Some("token".to_string()),
        ..ReadOptions::default()
    };
    let (base, result, requests) = read_from_fixture(
        "/docs/intro",
        options,
        &[(
            "/docs/llms-full.txt",
            "text/markdown",
            "# Intro\nWelcome.\n\n## Auth\nUse token auth.\n\n## Other\nNo match.\n",
        )],
    )
    .await;
    let data = result.unwrap();
    let content = data["content"].as_str().unwrap();
    assert_eq!(data["source"], "llms-full");
    assert_eq!(data["finalUrl"], format!("{base}/docs/llms-full.txt"));
    assert!(content.contains("## Auth\nUse token auth."));
    assert!(!content.contains("# Intro"));
    assert!(!content.contains("## Other"));
    assert_eq!(
        request_paths(&requests),
        ["/docs/intro/llms-full.txt", "/docs/llms-full.txt"]
    );
}

#[tokio::test]
async fn run_read_llms_full_require_md_rejects_text_plain() {
    let options = ReadOptions {
        llms: Some(LlmsMode::Full),
        require_md: true,
        ..ReadOptions::default()
    };
    let (_, result, requests) = read_from_fixture(
        "/docs/intro",
        options,
        &[("/docs/intro/llms-full.txt", "text/plain", "# Full docs\n")],
    )
    .await;
    assert_eq!(
        result.unwrap_err(),
        "Expected text/markdown, got text/plain"
    );
    assert_eq!(request_paths(&requests), ["/docs/intro/llms-full.txt"]);
}

#[tokio::test]
async fn run_read_outline_extracts_selected_page_headings() {
    let options = ReadOptions {
        outline: true,
        filter: Some("auth".to_string()),
        ..ReadOptions::default()
    };
    let (base, result, _) = read_from_fixture(
        "/docs/intro",
        options,
        &[(
            "/docs/intro",
            "text/markdown",
            "# Intro\n\n## Install\n\n### Token auth\n\n## Usage\n",
        )],
    )
    .await;
    let data = result.unwrap();
    assert_eq!(data["source"], "accept-markdown-outline");
    assert_eq!(
        data["content"],
        format!("# Outline\n\nSource: {base}/docs/intro\n\n    - Token auth")
    );
}

#[tokio::test]
async fn run_read_filter_extracts_matching_section_with_subsections() {
    let options = ReadOptions {
        filter: Some("Response rendering".to_string()),
        ..ReadOptions::default()
    };
    let (_, result, _) = read_from_fixture(
        "/docs/intro",
        options,
        &[(
            "/docs/intro",
            "text/markdown",
            "# Intro\n\n## Setup\n\nInstall.\n\n## Response rendering\n\nRender JSON.\n\n### Custom renderer\n\nUse a component.\n\n## Further reading\n\nNext.\n",
        )],
    )
    .await;
    let data = result.unwrap();
    assert_eq!(data["source"], "accept-markdown-filtered");
    assert_eq!(
        data["content"],
        "## Response rendering\n\nRender JSON.\n\n### Custom renderer\n\nUse a component."
    );
}

#[tokio::test]
async fn run_read_allows_accept_override() {
    let mut options = ReadOptions::default();
    options
        .headers
        .insert("Accept".to_string(), "application/json".to_string());
    let server = spawn_scripted_http([HttpReply::json("{\"ok\":true}\n")]).await;
    let data = run_read(&format!("http://127.0.0.1:{}", server.port), options)
        .await
        .unwrap();
    assert_eq!(data["source"], "raw");
    assert_eq!(data["content"], "{\"ok\":true}\n");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("accept"), Some("application/json"));
}
