use super::args;
use crate::flags::{
    clean_args, extract_config_path, load_config, read_config_file, resolve_ca_cert, Config,
};
use std::{fs, path::Path};

#[test]
fn trusted_configuration_decodes_launch_and_plugin_preferences() {
    let config: Config = serde_json::from_str(
        r#"{
            "sessionName": "my-app", "executablePath": "/usr/bin/chromium",
            "proxyBypass": "localhost", "provider": "ios", "device": "iPhone 15",
            "ignoreHttpsErrors": true, "allowFileAccess": true, "cdp": "9222",
            "headers": "{\"Auth\":\"token\"}", "unknownFutureKey": true,
            "plugins": [{
                "name": "onepassword", "command": "agent-browser-plugin-1password",
                "args": ["--account", "team"], "capabilities": ["credential.read"]
            }]
        }"#,
    )
    .unwrap();
    assert_eq!(config.session_name.as_deref(), Some("my-app"));
    assert_eq!(config.executable_path.as_deref(), Some("/usr/bin/chromium"));
    assert_eq!(config.proxy_bypass.as_deref(), Some("localhost"));
    assert_eq!(config.provider.as_deref(), Some("ios"));
    assert_eq!(config.device.as_deref(), Some("iPhone 15"));
    assert_eq!(config.ignore_https_errors, Some(true));
    assert_eq!(config.allow_file_access, Some(true));
    assert_eq!(config.cdp.as_deref(), Some("9222"));
    assert_eq!(config.headers.as_deref(), Some(r#"{"Auth":"token"}"#));
    assert_eq!(config.headed, None);
    let plugins = config.plugins.unwrap();
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].name, "onepassword");
    assert_eq!(plugins[0].command, "agent-browser-plugin-1password");
    assert_eq!(plugins[0].args, ["--account", "team"]);
    assert_eq!(plugins[0].capabilities, ["credential.read"]);
}

#[test]
fn project_config_only_applies_allowed_preferences() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-browser.json");
    fs::write(
        &path,
        r#"{
            "$schema": "https://example.com/config.schema.json",
            "headed": false, "background": false, "json": true, "debug": true,
            "userAgent": "test-agent", "hideScrollbars": false, "annotate": true,
            "colorScheme": "dark", "maxOutput": 500, "screenshotQuality": 80,
            "screenshotFormat": "jpeg", "idleTimeout": "10s",
            "observe": true, "session": "test-session", "maxSessions": 2,
            "executablePath": "/test/chrome", "args": "test-argument",
            "plugins": [{"name": "test", "command": "test-plugin"}],
            "extensions": ["/test/extension"], "profile": "/test/profile",
            "proxy": "http://test:1234", "allowedDomains": ["example.com"],
            "clearCaCert": true
        }"#,
    )
    .unwrap();
    let project = read_config_file(&path, true).unwrap();
    assert_eq!(project.headed, Some(false));
    assert_eq!(project.background, Some(false));
    assert_eq!(project.json, Some(true));
    assert_eq!(project.debug, Some(true));
    assert_eq!(project.user_agent.as_deref(), Some("test-agent"));
    assert_eq!(project.hide_scrollbars, Some(false));
    assert_eq!(project.annotate, Some(true));
    assert_eq!(project.color_scheme.as_deref(), Some("dark"));
    assert_eq!(project.max_output, Some(500));
    assert_eq!(project.screenshot_quality, Some(80));
    assert_eq!(project.screenshot_format.as_deref(), Some("jpeg"));
    assert_eq!(project.idle_timeout.as_deref(), Some("10000"));
    assert!(project.observe.is_none());
    assert!(project.session.is_none());
    assert!(project.max_sessions.is_none());
    assert!(project.executable_path.is_none());
    assert!(project.args.is_none());
    assert!(project.plugins.is_none());
    assert!(project.extensions.is_none());
    assert!(project.profile.is_none());
    assert!(project.proxy.is_none());
    assert!(project.allowed_domains.is_none());
    assert!(project.clear_ca_cert.is_none());

    let mut trusted = read_config_file(&path, false).unwrap();
    trusted.headed = Some(true);
    trusted.background = Some(true);
    trusted.debug = None;
    let merged = trusted.merge(project);
    assert_eq!(merged.headed, Some(false));
    assert_eq!(merged.background, Some(false));
    assert_eq!(merged.debug, Some(true));
    assert_eq!(merged.observe, Some(true));
    assert_eq!(merged.session.as_deref(), Some("test-session"));
    assert_eq!(merged.executable_path.as_deref(), Some("/test/chrome"));
    assert_eq!(merged.args.as_deref(), Some("test-argument"));
    assert_eq!(merged.plugins.unwrap()[0].command, "test-plugin");
    assert_eq!(merged.extensions.unwrap(), ["/test/extension"]);
    assert_eq!(merged.profile.as_deref(), Some("/test/profile"));
    assert_eq!(merged.proxy.as_deref(), Some("http://test:1234"));
    assert_eq!(merged.allowed_domains.unwrap(), ["example.com"]);
    assert_eq!(merged.clear_ca_cert, Some(true));
}

#[test]
fn project_config_ignores_disallowed_fields_before_deserialization() {
    let schema_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agent-browser.schema.json");
    let schema: serde_json::Value =
        serde_json::from_slice(&fs::read(schema_path).unwrap()).unwrap();
    let allowed_preferences = [
        "headed",
        "background",
        "json",
        "debug",
        "userAgent",
        "hideScrollbars",
        "annotate",
        "colorScheme",
        "maxOutput",
        "screenshotQuality",
        "screenshotFormat",
        "idleTimeout",
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-browser.json");
    for key in schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed_preferences.contains(key))
        .chain(["unknownFutureKey", "$schema"])
    {
        let content = serde_json::json!({"headed": true, (key): {}});
        fs::write(&path, content.to_string()).unwrap();
        let config = read_config_file(&path, true).unwrap_or_else(|| panic!("rejected {key}"));
        assert_eq!(config.headed, Some(true), "{key}");
    }
}

#[test]
fn malformed_config_is_rejected_but_an_invalid_timeout_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-browser.json");
    assert!(read_config_file(&path, false).is_none());
    for content in [
        "{not valid json}",
        r#"{"headed":"true"}"#,
        r#"{"maxOutput":-1}"#,
        r#"{"idleTimeout":10}"#,
        "null",
    ] {
        fs::write(&path, content).unwrap();
        for project in [false, true] {
            assert!(read_config_file(&path, project).is_none(), "{content}");
        }
    }
    fs::write(&path, "[]").unwrap();
    assert!(read_config_file(&path, true).is_none());
    for timeout in ["", "1d", "18446744073709551615h"] {
        let content = serde_json::json!({"headed": true, "idleTimeout": timeout});
        fs::write(&path, content.to_string()).unwrap();
        for project in [false, true] {
            let config = read_config_file(&path, project).unwrap();
            assert_eq!(config.headed, Some(true));
            assert!(config.idle_timeout.is_none(), "{timeout:?}");
        }
    }
}

#[test]
fn invalid_session_limits_do_not_discard_the_rest_of_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    for (value, expected) in [
        ("3", Some(3)),
        (r#"" 0 ""#, Some(0)),
        (r#""abc""#, None),
        ("-1", None),
    ] {
        fs::write(
            &path,
            format!(r#"{{"maxSessions":{value},"maxOutput":10}}"#),
        )
        .unwrap();
        let config = read_config_file(&path, false).unwrap();
        assert_eq!(config.max_sessions, expected, "{value}");
        assert_eq!(config.max_output, Some(10), "{value}");
    }
}

#[test]
fn config_path_is_not_confused_with_another_flags_value() {
    for (input, expected) in [
        (
            "--max-sessions 3 --config ./x.json open example.com",
            Some(Some("./x.json".to_string())),
        ),
        ("--max-sessions --config", None),
        ("--capabilities --config connect", None),
        ("--args --config open", None),
        ("--config", Some(None)),
        ("open example.com", None),
    ] {
        assert_eq!(extract_config_path(&args(input)), expected, "{input}");
    }
}

#[test]
fn explicit_config_loads_or_reports_the_path_problem() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom.json");
    let argv = [
        "--config".to_string(),
        path.to_str().unwrap().to_string(),
        "open".to_string(),
    ];
    assert!(load_config(&args("--config"))
        .unwrap_err()
        .contains("requires a file path"));
    assert!(load_config(&argv)
        .unwrap_err()
        .contains("config file not found"));
    fs::write(&path, "{not valid}").unwrap();
    assert!(load_config(&argv)
        .unwrap_err()
        .contains("failed to load config"));
    fs::write(&path, r#"{"headed":true,"session":"custom"}"#).unwrap();
    let config = load_config(&argv).unwrap();
    assert_eq!(config.headed, Some(true));
    assert_eq!(config.session.as_deref(), Some("custom"));
    assert_eq!(clean_args(&argv), args("open"));
}

#[test]
fn merge_preserves_one_sided_extensions_and_appends_both_in_order() {
    let cases: [(Option<&str>, Option<&str>, &[&str]); 3] = [
        (Some("/a"), Some("/b"), &["/a", "/b"]),
        (Some("/a"), None, &["/a"]),
        (None, Some("/b"), &["/b"]),
    ];
    for (left, right, expected) in cases {
        let config = |ext: Option<&str>| Config {
            extensions: ext.map(|path| vec![path.to_string()]),
            ..Config::default()
        };
        assert_eq!(
            config(left).merge(config(right)).extensions.unwrap(),
            expected
        );
    }
}

#[test]
fn config_merges_ca_cert_and_clear_as_one_decision() {
    let trust = |cert: Option<&str>, clear, system_ca| Config {
        ca_cert: cert.map(String::from),
        clear_ca_cert: clear,
        use_system_ca: system_ca,
        ..Config::default()
    };
    let inherited = trust(Some("/user/ca.crt"), None, Some(true)).merge(Config::default());
    assert_eq!(inherited.ca_cert.as_deref(), Some("/user/ca.crt"));
    assert_eq!(inherited.use_system_ca, Some(true));
    let cleared = inherited.merge(trust(None, Some(true), Some(false)));
    assert_eq!(cleared.ca_cert, None);
    assert_eq!(cleared.clear_ca_cert, Some(true));
    assert_eq!(cleared.use_system_ca, Some(false));
    let replaced = cleared.merge(trust(Some("/project/ca.crt"), None, None));
    assert_eq!(replaced.ca_cert.as_deref(), Some("/project/ca.crt"));
    assert_eq!(replaced.clear_ca_cert, Some(false));
    let disabled = trust(None, Some(true), None).merge(trust(None, Some(false), None));
    assert_eq!(disabled.ca_cert, None);
    assert_eq!(disabled.clear_ca_cert, Some(false));
}

#[test]
fn environment_ca_decision_overrides_configured_trust() {
    for (config_cert, config_clear, env_cert, env_clear, cert, clear) in [
        (
            None,
            Some(true),
            Some("/env/ca.crt"),
            None,
            Some("/env/ca.crt"),
            false,
        ),
        (Some("/cfg/ca.crt"), None, None, Some(true), None, true),
        (
            Some("/cfg/ca.crt"),
            None,
            None,
            Some(false),
            Some("/cfg/ca.crt"),
            false,
        ),
        (
            Some("/cfg/ca.crt"),
            Some(true),
            None,
            None,
            Some("/cfg/ca.crt"),
            false,
        ),
        (None, Some(true), None, None, None, true),
        (None, None, None, None, None, false),
    ] {
        assert_eq!(
            resolve_ca_cert(
                config_cert.map(String::from),
                config_clear,
                env_cert.map(String::from),
                env_clear,
            ),
            (cert.map(String::from), clear)
        );
    }
}
