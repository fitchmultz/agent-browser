use super::{args, argv, default_flags};
use crate::commands::{parse_command, parse_curl_cookies, ParseError};
use serde_json::{json, Value};

#[test]
fn cookie_reads_and_clear_use_distinct_actions() {
    for (command, action) in [
        ("cookies", "cookies_get"),
        ("cookies get", "cookies_get"),
        ("cookies clear", "cookies_clear"),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], action, "{command}");
    }
}

#[test]
fn cookie_settings_preserve_scope_and_security_attributes() {
    for (command, cookie) in [
        ("cookies set session value --url https://example.com --httpOnly --secure --sameSite Lax", json!({
            "name": "session", "value": "value", "url": "https://example.com", "httpOnly": true, "secure": true, "sameSite": "Lax"
        })),
        ("cookies set session value --domain example.com --path /api --http-only --secure --same-site None --expires 9999999999", json!({
            "name": "session", "value": "value", "domain": "example.com", "path": "/api", "httpOnly": true, "secure": true, "sameSite": "None", "expires": 9999999999i64
        })),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "cookies_set");
        assert_eq!(cmd["cookies"], json!([cookie]), "{command}");
    }
}

#[test]
fn test_cookies_set_missing_value() {
    let result = parse_command(&args("cookies set mycookie"), &default_flags());
    assert!(result.is_err());
}

#[test]
fn test_parse_curl_cookies_json_array() {
    let input = r#"[{"name":"a","value":"1"},{"name":"b","value":"2"}]"#;
    let out = parse_curl_cookies(input).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["name"], "a");
    assert_eq!(out[0]["value"], "1");
    assert_eq!(out[1]["name"], "b");
    assert_eq!(out[1]["value"], "2");
}

#[test]
fn test_parse_curl_cookies_bare_header() {
    let input = "sid=abc; token=xyz; other=";
    let out = parse_curl_cookies(input).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0]["name"], "sid");
    assert_eq!(out[0]["value"], "abc");
    assert_eq!(out[2]["name"], "other");
    assert_eq!(out[2]["value"], "");
}

#[test]
fn test_parse_curl_cookies_from_curl_bash() {
    let input = "curl 'https://example.com/api' \\\n  -H 'accept: application/json' \\\n  -H 'cookie: sid=abc; token=xyz'";
    let out = parse_curl_cookies(input).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["name"], "sid");
    assert_eq!(out[1]["name"], "token");
}

#[test]
fn test_parse_curl_cookies_from_curl_b_flag() {
    let input = "curl 'https://example.com/api' -b 'sid=abc; token=xyz'";
    let out = parse_curl_cookies(input).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["name"], "sid");
}

#[test]
fn test_parse_curl_cookies_empty_error() {
    assert!(parse_curl_cookies("").is_err());
    assert!(parse_curl_cookies("   ").is_err());
}

#[test]
fn test_parse_curl_cookies_never_echoes_values_in_errors() {
    // Error messages must never echo cookie values or any bytes from the
    // input that could be a secret. Use a distinct recognizable token per
    // case so a regression surfaces the leaking code path clearly.

    // JSON array with a missing `name` field.
    let name_secret = "LEAK_VIA_MISSING_NAME_xY9zQ";
    let input = format!(r#"[{{"value":"{}"}}]"#, name_secret);
    let err = parse_curl_cookies(&input).unwrap_err();
    assert!(
        !err.contains(name_secret),
        "missing-name error leaked secret value: {}",
        err
    );

    // Truncated / malformed JSON containing a secret. Depends on
    // serde_json's Display impl to report position only, not payload.
    let parse_secret = "LEAK_VIA_JSON_PARSE_aA1bB2";
    let input = format!(r#"[{{"name":"sid","value":"{}"#, parse_secret);
    let err = parse_curl_cookies(&input).unwrap_err();
    assert!(
        !err.contains(parse_secret),
        "malformed-JSON error leaked secret value: {}",
        err
    );

    // Valid cURL dump with no Cookie header but a secret in another
    // header. Should error on "no Cookie header found" without echoing.
    let curl_secret = "LEAK_VIA_CURL_NO_COOKIE_pP7qQ";
    let input = format!("curl 'https://example.com/' -H 'x-token: {}'", curl_secret);
    let err = parse_curl_cookies(&input).unwrap_err();
    assert!(
        !err.contains(curl_secret),
        "cURL-without-cookie error leaked secret value: {}",
        err
    );
}

#[test]
fn test_cookies_set_invalid_samesite() {
    let result = parse_command(
        &args("cookies set mycookie myvalue --sameSite Invalid"),
        &default_flags(),
    );
    assert!(result.is_err());
}

#[test]
fn cookie_setting_errors_name_unknown_options_without_echoing_extra_values() {
    let flags = default_flags();
    let unknown = parse_command(
        &args("cookies set session value --unknown-cookie-flag"),
        &flags,
    )
    .unwrap_err()
    .format();
    assert!(unknown.contains("--unknown-cookie-flag"), "{unknown}");

    let extra = parse_command(
        &args("cookies set session value private-cookie-value"),
        &flags,
    )
    .unwrap_err()
    .format();
    assert!(extra.contains("unexpected argument"), "{extra}");
    assert!(!extra.contains("private-cookie-value"), "{extra}");
}

#[test]
fn storage_get_keeps_the_namespace_and_distinguishes_literal_keys_from_operations() {
    for (command, scope, key) in [
        ("storage local", "local", None),
        ("storage session", "session", None),
        ("storage local get greeting", "local", Some("greeting")),
        ("storage local delete", "local", Some("delete")),
        ("storage session remove", "session", Some("remove")),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "storage_get");
        assert_eq!(cmd["type"], scope);
        assert_eq!(cmd.get("key"), key.map(Value::from).as_ref(), "{command}");
    }
}

#[test]
fn test_storage_operations_reject_extra_operands() {
    for (command, extra) in [
        ("storage local get greeting extra", "extra"),
        ("storage session remove extra", "extra"),
        ("storage local set greeting hello world", "world"),
        ("storage local clear greeting", "greeting"),
    ] {
        let error = parse_command(&args(command), &default_flags()).unwrap_err();
        match error {
            ParseError::InvalidValue { message, .. } => {
                assert_eq!(message, format!("Unexpected argument: {}", extra));
            }
            other => panic!("expected InvalidValue, got {:?}", other),
        }
    }
}

#[test]
fn storage_writes_keep_the_namespace_and_payload() {
    for scope in ["local", "session"] {
        let set = parse_command(
            &argv(&["storage", scope, "set", "greeting", "hello world"]),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(set["action"], "storage_set");
        assert_eq!(set["type"], scope);
        assert_eq!(set["key"], "greeting");
        assert_eq!(set["value"], "hello world");

        let clear = parse_command(&argv(&["storage", scope, "clear"]), &default_flags()).unwrap();
        assert_eq!(clear["action"], "storage_clear");
        assert_eq!(clear["type"], scope);
    }
}

#[test]
fn test_storage_set_missing_value() {
    let result = parse_command(&args("storage local set mykey"), &default_flags());
    assert!(result.is_err());
}

#[test]
fn test_storage_invalid_type() {
    let result = parse_command(&args("storage invalid"), &default_flags());
    assert!(result.is_err());
}

#[test]
fn clipboard_selects_the_requested_operation_and_defaults_to_read() {
    for (command, operation) in [
        ("clipboard", "read"),
        ("clipboard read", "read"),
        ("clipboard copy", "copy"),
        ("clipboard paste", "paste"),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "clipboard");
        assert_eq!(cmd["operation"], operation, "{command}");
    }
}

#[test]
fn test_clipboard_write_multi_word() {
    let cmd = parse_command(&args("clipboard write hello world"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "clipboard");
    assert_eq!(cmd["operation"], "write");
    assert_eq!(cmd["text"], "hello world");
}

#[test]
fn test_clipboard_write_missing_text() {
    let result = parse_command(&args("clipboard write"), &default_flags());
    assert!(result.is_err());
}

#[test]
fn test_clipboard_unknown_subcommand() {
    let result = parse_command(&args("clipboard clear"), &default_flags());
    assert!(result.is_err());
}
