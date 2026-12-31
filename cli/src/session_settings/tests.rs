use std::collections::HashMap;

use serde_json::{json, Value};

use super::plan::Plan;
use super::{parse_proxy, Key, Patch, Requested, Running};
use crate::flags::{try_parse_flags, Flags};
use crate::test_utils::EnvGuard;

mod ambient_targets;
mod external_attach;
mod patch_wire;
mod planning;
mod running_views;

const PROXY_ENV_VARS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// Parses `args` with the given environment and an empty config file.
fn parse_with_env(env: &[(&str, &str)], args: &[&str]) -> Flags {
    let mut extra: Vec<&str> = PROXY_ENV_VARS.to_vec();
    extra.extend(env.iter().map(|(k, _)| *k));
    let guard = EnvGuard::clear_prefix("AGENT_BROWSER_", &extra);
    for (k, v) in env {
        guard.set(k, v);
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    std::fs::write(&config, "{}").unwrap();
    let mut argv = vec![
        "--config".to_string(),
        config.to_string_lossy().into_owned(),
    ];
    argv.extend(args.iter().copied().map(str::to_string));
    try_parse_flags(&argv).unwrap()
}

/// Flags with no environment and an empty config file, so nothing is set.
fn blank_flags() -> Flags {
    parse_with_env(&[], &[])
}

/// Every option set to a distinct value.
pub(crate) fn full_flags() -> Flags {
    let mut f = blank_flags();
    f.headed = true;
    f.cli_headed = true;
    f.debug = true;
    f.executable_path = Some("/bin/chrome".to_string());
    f.cdp = Some("ws://127.0.0.1:9333/devtools".to_string());
    f.cli_cdp = true;
    f.cdp_headers = Some(r#"{"Authorization":"Bearer x"}"#.to_string());
    f.extensions = vec!["/ext/a".to_string(), "/ext/b".to_string()];
    f.init_scripts = vec!["/init/a.js".to_string()];
    f.enable = vec!["react-devtools".to_string()];
    f.profile = Some("/profile".to_string());
    f.state = Some("/state.json".to_string());
    f.proxy = Some(parse_proxy("http://user:pw@proxy.example:8080"));
    f.proxy_bypass = Some("localhost".to_string());
    f.args = Some("--no-first-run,--window-size=1280,720".to_string());
    f.user_agent = Some("ua/1".to_string());
    f.provider = Some("browserless".to_string());
    f.cli_provider = true;
    f.ignore_https_errors = true;
    f.ca_cert = Some("/ca.pem".to_string());
    f.clear_ca_cert = true;
    f.allow_file_access = true;
    f.hide_scrollbars = false;
    f.cli_hide_scrollbars = true;
    f.webgpu = true;
    f.cli_webgpu = true;
    f.smooth_scrolling = true;
    f.cli_smooth_scrolling = true;
    f.no_webmcp = true;
    f.cli_no_webmcp = true;
    f.no_xvfb = true;
    f.device = Some("iPhone 15".to_string());
    f.auto_connect = true;
    f.cli_auto_connect = true;
    f.pin_tab = true;
    f.cli_pin_tab = true;
    f.restore = Some("work".to_string());
    f.restore_save = Some("always".to_string());
    f.restore_check_url = Some("https://x.test/".to_string());
    f.restore_check_text = Some("Welcome".to_string());
    f.restore_check_fn = Some("() => true".to_string());
    f.color_scheme = Some("dark".to_string());
    f.download_path = Some("/downloads".to_string());
    f.capture = Some(vec!["flow".to_string()]);
    f.flow_auto = Some("read".to_string());
    f.allowed_domains = Some(vec!["a.test".to_string(), "*.b.test".to_string()]);
    f.action_policy = Some("/policy.json".to_string());
    f.confirm_actions = Some("click,fill".to_string());
    f.engine = Some("chrome".to_string());
    f.idle_timeout = Some("120000".to_string());
    f.default_timeout = Some(7000);
    f.background = Some(false);
    f.no_auto_dialog = true;
    f.plugins = vec![serde_json::from_value(json!({"name": "p", "path": "/p"})).unwrap()];
    f
}

fn patch_of(entries: &[(Key, Requested)]) -> Patch {
    Patch::from_entries(entries.iter().cloned())
}

fn is(key: Key, value: Value) -> (Key, Requested) {
    (key, Requested::Set(value))
}

fn running_with(entries: &[(Key, Value)]) -> Running {
    let mut r = Running::defaults();
    for (key, value) in entries {
        r.set(*key, value.clone());
    }
    r
}

fn seeded(pairs: &[(&str, &str)]) -> Running {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    Running::from_lookup(|name| map.get(name).cloned())
}

fn changed_keys(plan: &Plan) -> Vec<Key> {
    plan.changes.iter().map(|c| c.key).collect()
}
