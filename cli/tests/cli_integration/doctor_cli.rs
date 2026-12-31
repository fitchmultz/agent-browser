//! Integration tests for `agent-browser doctor`.
//!
//! These tests spawn the real CLI binary via `env!("CARGO_BIN_EXE_*")` and
//! verify the doctor command produces sane output in a throwaway environment.

use super::isolated_cli;
use serde_json::Value;
use std::process::{Command, Output};
use tempfile::TempDir;

fn build_doctor_cmd(tmp: &TempDir, args: &[&str]) -> Command {
    let socket_dir = tmp.path().join("sockets");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&socket_dir).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let mut cmd = isolated_cli(&home, &socket_dir);
    cmd.current_dir(tmp.path()).args(args);
    cmd
}

fn doctor_json(output: &Output) -> Value {
    let payload: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    let failed = payload["summary"]["fail"].as_u64().unwrap();
    assert_eq!(
        output.status.code(),
        Some(i32::from(failed > 0)),
        "{payload}"
    );
    assert_eq!(payload["success"], failed == 0, "{payload}");
    payload
}

#[test]
fn doctor_offline_quick_json_emits_valid_payload() {
    let tmp = TempDir::new().unwrap();

    let output = build_doctor_cmd(&tmp, &["doctor", "--offline", "--quick", "--json"])
        .output()
        .expect("failed to invoke agent-browser doctor");

    let payload = doctor_json(&output);
    assert_eq!(payload["fixed"], serde_json::json!([]), "{payload}");
    let checks = payload["checks"]
        .as_array()
        .expect("checks should be an array");
    assert!(!checks.is_empty(), "checks array should not be empty");

    let mut ids = std::collections::HashSet::new();
    for check in checks {
        let id = check["id"].as_str().expect("check must have an ID");
        assert!(
            !id.is_empty() && ids.insert(id),
            "empty or duplicate ID: {check}"
        );
        assert!(
            !id.starts_with("net."),
            "offline doctor ran a network check: {check}"
        );
        for field in ["category", "message"] {
            assert!(
                check[field].as_str().is_some_and(|value| !value.is_empty()),
                "check missing {field}: {check}"
            );
        }
        assert!(
            matches!(
                check["status"].as_str(),
                Some("pass" | "warn" | "fail" | "info")
            ),
            "invalid status: {check}"
        );
    }
    for status in ["pass", "warn", "fail"] {
        let actual = checks
            .iter()
            .filter(|check| check["status"] == status)
            .count();
        assert_eq!(payload["summary"][status], actual, "{payload}");
    }
}

#[test]
fn doctor_help_describes_flags_and_examples() {
    let tmp = TempDir::new().unwrap();

    let output = build_doctor_cmd(&tmp, &["doctor", "--help"])
        .output()
        .expect("failed to invoke agent-browser doctor --help");

    assert!(
        output.status.success(),
        "doctor --help should exit 0; got {:?}",
        output.status
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf8");

    for needle in [
        "agent-browser doctor",
        "--offline",
        "--quick",
        "--fix",
        "--json",
        "Exit codes",
    ] {
        assert!(
            stdout.contains(needle),
            "doctor --help output missing {:?}\n---\n{}",
            needle,
            stdout
        );
    }
}

fn doctor_check<'a>(payload: &'a Value, id: &str) -> &'a Value {
    payload["checks"]
        .as_array()
        .expect("checks should be an array")
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| {
            panic!(
                "missing {} in doctor output:\n{}",
                id,
                serde_json::to_string_pretty(payload).unwrap()
            )
        })
}

#[test]
fn doctor_fails_for_a_selected_provider_without_a_usable_key() {
    let tmp = TempDir::new().unwrap();
    for (provider, key_var, key_value, check_id) in [
        (
            "browser-use",
            "BROWSER_USE_API_KEY",
            None,
            "providers.browseruse",
        ),
        (
            "browserbase",
            "BROWSERBASE_API_KEY",
            Some(""),
            "providers.browserbase",
        ),
    ] {
        let mut cmd = build_doctor_cmd(&tmp, &["doctor", "--offline", "--quick", "--json"]);
        cmd.env("AGENT_BROWSER_PROVIDER", provider);
        if let Some(value) = key_value {
            cmd.env(key_var, value);
        }
        let output = cmd.output().unwrap();
        let payload = doctor_json(&output);
        let entry = doctor_check(&payload, check_id);
        assert_eq!(
            entry["status"].as_str(),
            Some("fail"),
            "{} without a usable key must fail:\n{}",
            check_id,
            serde_json::to_string_pretty(&payload).unwrap()
        );
        assert!(
            entry["message"]
                .as_str()
                .is_some_and(|m| m.contains("not set")),
            "unexpected message for {}: {}",
            check_id,
            entry["message"]
        );
        // The guidance names the variable the user set, not the check id.
        let expected_fix = format!("set {} (or unset AGENT_BROWSER_PROVIDER)", key_var);
        assert_eq!(
            entry["fix"].as_str(),
            Some(expected_fix.as_str()),
            "unexpected fix for {}",
            check_id
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "doctor must exit 1 for {check_id}"
        );
    }
}

#[test]
fn doctor_skips_the_gateway_probe_for_a_blank_key() {
    let tmp = TempDir::new().unwrap();
    // Keep both the mandatory CDN probe and any gateway probe on loopback.
    let mut cmd = build_doctor_cmd(&tmp, &["doctor", "--quick", "--json"]);
    cmd.env("AI_GATEWAY_API_KEY", "   ")
        .env("AI_GATEWAY_URL", "http://127.0.0.1:0/gateway")
        .env("HTTPS_PROXY", "http://127.0.0.1:0");

    let payload = doctor_json(&cmd.output().unwrap());
    doctor_check(&payload, "net.chrome_cdn");
    assert!(
        payload["checks"]
            .as_array()
            .expect("checks should be an array")
            .iter()
            .all(|c| c["id"] != "net.ai_gateway"),
        "a blank AI_GATEWAY_API_KEY must not schedule the gateway probe:\n{}",
        serde_json::to_string_pretty(&payload).unwrap()
    );

    let chat = doctor_check(&payload, "providers.chat");
    assert_eq!(
        chat["message"].as_str(),
        Some("AI_GATEWAY_API_KEY not set"),
        "unexpected message for providers.chat: {}",
        chat["message"]
    );
}
