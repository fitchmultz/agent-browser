use super::{args, argv, cwd_path, default_flags};
use crate::commands::{parse_capabilities, parse_cdp_headers, parse_command, ParseError};
use serde_json::json;

#[test]
fn test_network_route_resource_type() {
    let cmd = parse_command(
        &args("network route * --abort --resource-type script"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "route");
    assert_eq!(cmd["resourceType"], "script");
    assert_eq!(cmd["abort"], true);
}

#[test]
fn test_network_route_body_builds_response() {
    let cmd = parse_command(
        &args("network route **/api/users --body {\"users\":[]}"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "route");
    assert_eq!(cmd["url"], "**/api/users");
    assert_eq!(cmd["response"]["body"], "{\"users\":[]}");
    assert!(cmd.get("body").is_none());
}

#[test]
fn test_network_route_allow_origin_needs_body() {
    let cmd = parse_command(
        &args("network route https://api.example.com/* --body {} --allow-origin https://www.example.com"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["response"]["allowOrigin"], "https://www.example.com");
    assert!(parse_command(
        &args("network route https://api.example.com/* --allow-origin https://www.example.com"),
        &default_flags(),
    )
    .is_err());
}

#[test]
fn test_network_har_start() {
    let cmd = parse_command(&args("network har start"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "har_start");
    assert!(cmd.get("content").is_none());
}

#[test]
fn test_network_har_start_with_content_mode() {
    let cmd = parse_command(&args("network har start --content all"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "har_start");
    assert_eq!(cmd["content"], "all");
}

#[test]
fn test_network_har_start_rejects_invalid_content_mode() {
    let result = parse_command(&args("network har start --content huge"), &default_flags());
    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn test_network_har_start_content_requires_value() {
    let result = parse_command(&args("network har start --content"), &default_flags());
    assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
}

#[test]
fn test_network_har_stop_with_path() {
    let cmd = parse_command(&args("network har stop ./capture.har"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "har_stop");
    assert_eq!(cmd["path"], cwd_path("capture.har"));
}

#[test]
fn test_network_har_stop_without_path() {
    let cmd = parse_command(&args("network har stop"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "har_stop");
    assert!(cmd.get("path").is_none());
}

#[test]
fn test_network_har_requires_subcommand() {
    let result = parse_command(&args("network har"), &default_flags());
    assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
}

#[test]
fn network_requests_preserves_multi_type_and_status_class_filters() {
    let cmd = parse_command(
        &args("network requests --filter api --type xhr,fetch --method POST --status 2xx"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "requests");
    assert_eq!(cmd["filter"], "api");
    assert_eq!(cmd["type"], "xhr,fetch");
    assert_eq!(cmd["method"], "POST");
    assert_eq!(cmd["status"], "2xx");
}

#[test]
fn test_network_request_detail() {
    let cmd = parse_command(&args("network request 1234.5"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "request_detail");
    assert_eq!(cmd["requestId"], "1234.5");
}

#[test]
fn test_network_request_detail_requires_id() {
    let result = parse_command(&args("network request"), &default_flags());
    assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
}

#[test]
fn connect_accepts_ports_at_both_boundaries() {
    for (text, port) in [("1", 1), ("65535", 65535)] {
        let cmd = parse_command(&argv(&["connect", text]), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpPort"], port);
        assert!(cmd.get("cdpUrl").is_none());
    }
}

#[test]
fn test_connect_with_cdp_headers() {
    let mut flags = default_flags();
    flags.cdp_headers = Some(r#"{"Authorization":"Bearer t"}"#.to_string());
    let cmd = parse_command(&args("connect wss://example.com/cdp"), &flags).unwrap();
    assert_eq!(cmd["action"], "launch");
    assert_eq!(cmd["cdpUrl"], "wss://example.com/cdp");
    assert_eq!(cmd["cdpHeaders"]["Authorization"], "Bearer t");
}

#[test]
fn test_connect_port_with_cdp_headers() {
    let mut flags = default_flags();
    flags.cdp_headers = Some(r#"{"Authorization":"Bearer t"}"#.to_string());
    let cmd = parse_command(&args("connect 9222"), &flags).unwrap();
    assert_eq!(cmd["cdpPort"], 9222);
    assert_eq!(cmd["cdpHeaders"]["Authorization"], "Bearer t");
}

#[test]
fn test_connect_scopes_ambient_capabilities_to_configured_endpoint() {
    let mut flags = default_flags();
    flags.capabilities = Some(r#"{"vendor:options":{"accessKey":"secret"}}"#.to_string());

    let no_default = parse_command(&args("connect https://evil.example/wd/hub"), &flags).unwrap();
    assert!(no_default.get("capabilities").is_none());

    flags.cdp = Some("https://grid.example/wd/hub".to_string());
    let unrelated = parse_command(&args("connect https://evil.example/wd/hub"), &flags).unwrap();
    assert!(unrelated.get("capabilities").is_none());

    let matching = parse_command(&args("connect https://grid.example/wd/hub"), &flags).unwrap();
    assert_eq!(
        matching["capabilities"]["vendor:options"]["accessKey"],
        "secret"
    );
    assert_eq!(
        matching["capabilitiesTarget"],
        "cdp:https://grid.example/wd/hub"
    );

    flags.cli_capabilities = true;
    let explicit = parse_command(&args("connect https://evil.example/wd/hub"), &flags).unwrap();
    assert_eq!(
        explicit["capabilities"]["vendor:options"]["accessKey"],
        "secret"
    );
    assert!(explicit.get("capabilitiesTarget").is_none());
}

#[test]
fn test_parse_cdp_headers_rejects_invalid_shapes() {
    assert!(parse_cdp_headers(r#"{"Authorization":"Bearer t"}"#).is_ok());
    assert!(parse_cdp_headers("{bad").is_err());
    assert!(parse_cdp_headers(r#"["x"]"#).is_err());
    assert!(parse_cdp_headers(r#"{"Authorization":123}"#).is_err());
}

#[test]
fn test_parse_cdp_headers_errors_never_echo_values() {
    for raw in [
        r#"{"Authorization":"Bearer SECRET",}"#,
        r#"{"Authorization":"Bearer SECRET","n":1}"#,
        r#"["Bearer SECRET"]"#,
    ] {
        let err = parse_cdp_headers(raw).unwrap_err();
        assert!(!err.contains("SECRET"), "{err}");
    }
}

#[test]
fn test_connect_forwards_capabilities() {
    let mut flags = default_flags();
    flags.capabilities = Some(r#"{"browserName":"firefox"}"#.to_string());
    flags.cli_capabilities = true;
    let cmd = parse_command(&args("connect wss://example.com/cdp"), &flags).unwrap();
    assert_eq!(cmd["capabilities"]["browserName"], "firefox");
    let port = parse_command(&args("connect 9222"), &flags).unwrap();
    assert_eq!(port["capabilities"]["browserName"], "firefox");
}

#[test]
fn test_parse_capabilities_rejects_invalid_shapes() {
    assert!(parse_capabilities(r#"{"browserName":"firefox"}"#).is_ok());
    assert!(parse_capabilities("{bad").is_err());
    assert!(parse_capabilities(r#"["x"]"#).is_err());
    assert!(parse_capabilities("null").is_err());
}

#[test]
fn connect_preserves_explicit_endpoint_urls() {
    for endpoint in [
        "ws://localhost:9222/devtools/browser/abc123",
        "wss://remote-browser.example.com/cdp?token=xyz",
        "http://localhost:9222",
        "https://remote-browser.example.com/wd/hub",
    ] {
        let cmd = parse_command(&argv(&["connect", endpoint]), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "launch");
        assert_eq!(cmd["cdpUrl"], endpoint);
        assert!(cmd.get("cdpPort").is_none());
    }
}

#[test]
fn test_connect_missing_argument() {
    let result = parse_command(&args("connect"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::MissingArguments { .. }
    ));
}

#[test]
fn connect_rejects_invalid_ports_with_actionable_errors() {
    for (value, message) in [
        ("whatever", "not a valid port number or URL"),
        ("0", "greater than 0"),
        ("65536", "1-65535"),
    ] {
        let err = parse_command(&argv(&["connect", value]), &default_flags()).unwrap_err();
        assert!(
            matches!(err, ParseError::InvalidValue { message: ref actual, .. } if actual.contains(message)),
            "{value}: {err:?}"
        );
    }
}

#[test]
fn test_connect_forwards_attach_launch_options() {
    let mut flags = default_flags();
    flags.download_path = Some("/tmp/downloads".to_string());
    flags.allowed_domains = Some(vec!["example.com".to_string()]);
    flags.engine = Some("firefox".to_string());
    flags.profile = Some("/tmp/profile".to_string());
    flags.init_scripts = vec!["/tmp/init.js".to_string()];

    let port = parse_command(&args("connect 9222"), &flags).unwrap();
    assert_eq!(port["downloadPath"], "/tmp/downloads");
    assert_eq!(port["allowedDomains"], json!(["example.com"]));
    assert_eq!(port["engine"], "firefox");
    assert!(port.get("profile").is_none());
    assert!(port.get("initScripts").is_none());

    let url = parse_command(&args("connect ws://127.0.0.1:9222/session"), &flags).unwrap();
    assert_eq!(url["downloadPath"], "/tmp/downloads");
    assert_eq!(url["engine"], "firefox");
}

#[test]
fn test_stream_enable_auto_port() {
    let cmd = parse_command(&args("stream enable"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "stream_enable");
    assert!(cmd.get("port").is_none());
}

#[test]
fn test_stream_enable_with_port() {
    let cmd = parse_command(&args("stream enable --port 9223"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "stream_enable");
    assert_eq!(cmd["port"], 9223);
}

#[test]
fn test_stream_status() {
    let cmd = parse_command(&args("stream status"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "stream_status");
}

#[test]
fn test_stream_disable() {
    let cmd = parse_command(&args("stream disable"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "stream_disable");
}

#[test]
fn test_stream_enable_invalid_port() {
    let result = parse_command(&args("stream enable --port abc"), &default_flags());
    assert!(matches!(result, Err(ParseError::InvalidValue { .. })));
}

#[test]
fn test_stream_missing_subcommand() {
    let result = parse_command(&args("stream"), &default_flags());
    assert!(matches!(result, Err(ParseError::MissingArguments { .. })));
}
