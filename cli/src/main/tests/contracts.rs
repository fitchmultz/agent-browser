use crate::session_settings::parse_proxy;

#[test]
fn parse_proxy_extracts_server_and_credentials() {
    let cases = [
        ("http://proxy.com:8080", "http://proxy.com:8080", None, None),
        (
            "http://user:pass@proxy.com:8080",
            "http://proxy.com:8080",
            Some("user"),
            Some("pass"),
        ),
        (
            "http://user@proxy.com:8080",
            "http://proxy.com:8080",
            Some("user"),
            None,
        ),
        ("proxy.com:8080", "proxy.com:8080", None, None),
        (
            "socks5://proxy.com:1080",
            "socks5://proxy.com:1080",
            None,
            None,
        ),
        (
            "socks5://admin:secret@proxy.com:1080",
            "socks5://proxy.com:1080",
            Some("admin"),
            Some("secret"),
        ),
        (
            "http://user:p@ss:w0rd@proxy.com:8080",
            "http://proxy.com:8080",
            Some("user"),
            Some("p@ss:w0rd"),
        ),
        (
            "http://user%40name+tag:p%3Ass%40word%252F+tail@proxy.com:8080",
            "http://proxy.com:8080",
            Some("user@name+tag"),
            Some("p:ss@word%2F+tail"),
        ),
        (
            "http://user%3Aname@proxy.com:8080",
            "http://proxy.com:8080",
            Some("user:name"),
            None,
        ),
        (
            "http://user:pass%FF@proxy.com:8080",
            "http://proxy.com:8080",
            Some("user"),
            Some("pass%FF"),
        ),
    ];

    for (raw, expected_server, expected_user, expected_pass) in cases {
        let parsed = parse_proxy(raw);
        assert_eq!(parsed.server, expected_server, "proxy: {raw}");
        assert_eq!(parsed.username.as_deref(), expected_user, "proxy: {raw}");
        assert_eq!(parsed.password.as_deref(), expected_pass, "proxy: {raw}");
    }
}

#[test]
fn published_schemas_define_matching_option_properties() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("cli should have a repository parent");
    let root_schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root.join("agent-browser.schema.json")).unwrap(),
    )
    .unwrap();
    let docs_schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root.join("docs/public/schema.json")).unwrap(),
    )
    .unwrap();

    for (key, expected_type) in [
        ("pinTab", "boolean"),
        ("background", "boolean"),
        ("caCert", "string"),
        ("clearCaCert", "boolean"),
        ("noWebmcp", "boolean"),
        ("smoothScrolling", "boolean"),
    ] {
        let root_def = &root_schema["properties"][key];
        assert_eq!(root_def["type"], expected_type, "{key}");
        assert_eq!(root_def, &docs_schema["properties"][key], "{key}");
    }
}
