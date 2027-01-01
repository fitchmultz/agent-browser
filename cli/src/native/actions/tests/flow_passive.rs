use super::super::*;
use crate::native::flow::{FieldTraits, FlowRecorder};

fn facts() -> PassiveFacts {
    PassiveFacts {
        cdp_session: true,
        local_connection: true,
        carries_user_sessions: false,
        busy: false,
        policy_allows: true,
        confirmation_free: true,
    }
}

fn entry(id: &str, url: &str, rtype: &str) -> HarEntry {
    HarEntry {
        request_id: id.to_string(),
        url: url.to_string(),
        resource_type: rtype.to_string(),
        status: Some(200),
        mime_type: "application/json".to_string(),
        ..HarEntry::default()
    }
}

/// A passive recording that has run one fill and nothing else.
fn recording() -> FlowRecorder {
    let mut flow = FlowRecorder::default();
    flow.begin_passive(None);
    flow.begin(
        "navigate",
        &json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        &RefMap::new(),
        None,
        None,
        0,
    );
    flow
}

#[test]
fn the_session_setting_decides_the_mode_before_the_environment() {
    // A session the last command told to stop stays stopped even though
    // the daemon's own environment still asks for the default: the setting
    // is what a running session follows.
    let guard = crate::test_utils::EnvGuard::new(&[FLOW_AUTO_ENV]);
    guard.remove(FLOW_AUTO_ENV);
    let mut state = ready_passive_session();
    let setting = crate::session_settings::Key::FlowAuto;
    state.settings.set(setting, json!("0"));
    assert_eq!(flow_auto_mode(&state), None);
    assert_eq!(should_enable_passive_flow(&state), None);

    state.settings.set(setting, json!("read"));
    assert_eq!(flow_auto_mode(&state), Some(FlowAutoMode::Read));
    assert!(FlowAutoMode::Read.read_only());

    // The daemon's own environment decides only for a session it started
    // without a setting.
    guard.set(FLOW_AUTO_ENV, "1");
    state.settings = crate::session_settings::Running::defaults();
    assert_eq!(flow_auto_mode(&state), Some(FlowAutoMode::Always));
    state.settings.set(setting, json!("off"));
    assert_eq!(flow_auto_mode(&state), None);
}

#[test]
fn the_mode_comes_from_the_environment() {
    let guard = crate::test_utils::EnvGuard::new(&[FLOW_AUTO_ENV]);
    for off in ["0", "false", "off", "OFF"] {
        guard.set(FLOW_AUTO_ENV, off);
        assert_eq!(FlowAutoMode::from_env(), None, "{off}");
    }
    guard.set(FLOW_AUTO_ENV, "1");
    assert_eq!(FlowAutoMode::from_env(), Some(FlowAutoMode::Always));
    guard.set(FLOW_AUTO_ENV, "read");
    assert_eq!(FlowAutoMode::from_env(), Some(FlowAutoMode::Read));
    assert!(FlowAutoMode::Read.read_only());
    // `no` is how the other flags say off, and a value this build does not
    // know may be a typo for one: neither may leave recording on.
    for off in ["no", "NO", "nope", "disabled", "readonly", "2"] {
        guard.set(FLOW_AUTO_ENV, off);
        assert_eq!(FlowAutoMode::from_env(), None, "{off}");
    }
    guard.set(FLOW_AUTO_ENV, "");
    assert_eq!(FlowAutoMode::from_env(), Some(FlowAutoMode::Default));
    guard.set(FLOW_AUTO_ENV, "default");
    assert_eq!(FlowAutoMode::from_env(), Some(FlowAutoMode::Default));
    guard.remove(FLOW_AUTO_ENV);
    assert_eq!(FlowAutoMode::from_env(), Some(FlowAutoMode::Default));
}

#[test]
fn the_gate_refuses_every_session_it_could_not_record_safely() {
    let mode = FlowAutoMode::Default;
    assert_eq!(passive_gate(mode, facts()), Some(mode));
    for (label, facts) in [
        (
            "a browser the session did not launch",
            PassiveFacts {
                local_connection: false,
                ..facts()
            },
        ),
        (
            "a backend that is not CDP",
            PassiveFacts {
                cdp_session: false,
                ..facts()
            },
        ),
        (
            "a manual capture or the user's HAR recording",
            PassiveFacts {
                busy: true,
                ..facts()
            },
        ),
        (
            "a policy that denies har_start",
            PassiveFacts {
                policy_allows: false,
                ..facts()
            },
        ),
        (
            "a confirmation on the network",
            PassiveFacts {
                confirmation_free: false,
                ..facts()
            },
        ),
        (
            "a profile, state, or restore key",
            PassiveFacts {
                carries_user_sessions: true,
                ..facts()
            },
        ),
    ] {
        assert_eq!(passive_gate(mode, facts), None, "{label}");
    }
    // The explicit opt-in records a session that carries the user's state.
    assert_eq!(
        passive_gate(
            FlowAutoMode::Always,
            PassiveFacts {
                carries_user_sessions: true,
                ..facts()
            }
        ),
        Some(FlowAutoMode::Always)
    );
}

#[test]
fn a_policy_denying_the_network_keeps_passive_recording_off() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");
    std::fs::write(&policy_path, r#"{"deny":["network"]}"#).unwrap();
    let mut state = DaemonState::new();
    state.policy = Some(ActionPolicy::from_path(policy_path.to_str().unwrap()));
    state.confirm_actions = None;
    assert_eq!(
        should_enable_passive_flow(&state),
        None,
        "no browser, so nothing is recorded anyway"
    );
    // The same policy read through the gate says why.
    assert!(!matches!(
        state.policy.as_ref().unwrap().check("har_start"),
        PolicyResult::Allow
    ));

    let mut confirm = DaemonState::new();
    confirm.policy = None;
    confirm.confirm_actions = ConfirmActions::parse("network");
    assert!(confirm
        .confirm_actions
        .as_ref()
        .unwrap()
        .requires_confirmation("har_start"));
}

#[test]
fn a_passive_recording_keeps_only_a_late_first_party_json_answer() {
    let mut entries = Vec::new();
    let mut bytes = 0usize;
    let mut overflow = false;
    let page = Some("https://shop.test/table/");

    // Nothing before the user acts on the page.
    assert!(!keep_passive_request(
        true,
        false,
        &mut PassiveSink {
            page,
            entries: &mut entries,
            body_bytes: &mut bytes,
            overflow: &mut overflow,
        },
        entry("early", "https://shop.test/table/api/rows", "Fetch")
    ));

    // Documents, scripts, and images never reach a flow.
    for (id, rtype) in [
        ("doc", "Document"),
        ("js", "Script"),
        ("css", "Stylesheet"),
        ("img", "Image"),
        ("font", "Font"),
        ("other", "Other"),
    ] {
        assert!(
            !keep_passive_request(
                true,
                true,
                &mut PassiveSink {
                    page,
                    entries: &mut entries,
                    body_bytes: &mut bytes,
                    overflow: &mut overflow,
                },
                entry(id, "https://shop.test/table/x", rtype)
            ),
            "{rtype}"
        );
    }

    // Third-party traffic is not first-party data.
    assert!(!keep_passive_request(
        true,
        true,
        &mut PassiveSink {
            page,
            entries: &mut entries,
            body_bytes: &mut bytes,
            overflow: &mut overflow,
        },
        entry("ga", "https://www.google-analytics.com/collect", "XHR")
    ));

    // Off, nothing is kept at all.
    assert!(!keep_passive_request(
        false,
        true,
        &mut PassiveSink {
            page,
            entries: &mut entries,
            body_bytes: &mut bytes,
            overflow: &mut overflow,
        },
        entry("rows", "https://shop.test/table/api/rows", "Fetch")
    ));
    assert!(!overflow, "a skipped request is not a budget overflow");

    assert!(keep_passive_request(
        true,
        true,
        &mut PassiveSink {
            page,
            entries: &mut entries,
            body_bytes: &mut bytes,
            overflow: &mut overflow,
        },
        entry("rows", "https://shop.test/table/api/rows", "Fetch")
    ));
    assert_eq!(entries.len(), 1);

    // The buffer stops at its cap, and the recording says so.
    let mut full: Vec<HarEntry> = (0..PASSIVE_MAX_ENTRIES)
        .map(|i| entry(&format!("r{i}"), "https://shop.test/table/api/rows", "XHR"))
        .collect();
    let mut full_overflow = false;
    let mut full_bytes = 0usize;
    assert!(!keep_passive_request(
        true,
        true,
        &mut PassiveSink {
            page,
            entries: &mut full,
            body_bytes: &mut full_bytes,
            overflow: &mut full_overflow,
        },
        entry("extra", "https://shop.test/table/api/rows", "XHR")
    ));
    assert_eq!(full.len(), PASSIVE_MAX_ENTRIES);
    assert!(full_overflow, "the cap is a budget overflow");
}

#[test]
fn a_secret_or_a_login_wall_keeps_the_session_out_of_a_flow() {
    let flow = recording();
    assert!(flow.passive());
    assert!(!passive_recording_ready(&flow, false), "no user action yet");

    let mut typed = recording();
    let traits = FieldTraits {
        input_type: "search".to_string(),
        autocomplete: String::new(),
        hint: "search items".to_string(),
    };
    typed.begin(
        "fill",
        &json!({ "action": "fill", "selector": "#search", "value": "Kettle" }),
        &RefMap::new(),
        None,
        Some(&traits),
        0,
    );
    assert!(!typed.touched_secret());
    assert!(passive_recording_ready(&typed, false));
    assert!(!passive_recording_ready(&typed, true), "a login wall");

    let mut secret = recording();
    let password = FieldTraits {
        input_type: "password".to_string(),
        autocomplete: "current-password".to_string(),
        hint: "password".to_string(),
    };
    secret.begin(
        "fill",
        &json!({ "action": "fill", "selector": "#password", "value": "hunter2" }),
        &RefMap::new(),
        None,
        Some(&password),
        0,
    );
    assert!(secret.touched_secret());
    assert!(!passive_recording_ready(&secret, false));

    // A session that is not recording passively is never distilled.
    let manual = FlowRecorder::default();
    assert!(!passive_recording_ready(&manual, false));
}

#[tokio::test]
async fn a_har_recording_takes_the_recorder_without_refusing() {
    let mut state = DaemonState::new();
    state.flow_passive = true;
    state.flow.begin_passive(None);
    state
        .passive_entries
        .push(entry("rows", "https://shop.test/table/api/rows", "Fetch"));
    state.passive_body_bytes = 4;
    state.passive_page = Some("https://shop.test/table/".to_string());

    // No browser is launched in a unit test, so the call stops there. What
    // matters is that it never answers `har_in_use`: the passive recording
    // yielded before the recording it stands in for was checked.
    let refused = handle_har_start(&json!({}), &mut state).await.unwrap_err();
    assert_eq!(refused, "Browser not launched", "{refused}");
    assert!(!state.flow_passive);
    assert!(state.passive_entries.is_empty());
    assert_eq!(state.passive_body_bytes, 0);
    assert!(state.passive_page.is_none());
    assert!(!state.flow.passive());
}

/// A passive recording that would save, so a skipped save says which gate
/// stopped it.
fn ready_passive_session() -> DaemonState {
    passive_session_at("https://shop.test/table/")
}

/// A passive recording on `page`, with one typed search fill and the JSON
/// rows request it made.
fn passive_session_at(page: &str) -> DaemonState {
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    state.flow_passive = true;
    state.flow.begin_passive(None);
    state.flow.begin(
        "navigate",
        &json!({ "action": "navigate", "url": page }),
        &RefMap::new(),
        None,
        None,
        0,
    );
    let seq = state
        .flow
        .begin(
            "fill",
            &json!({ "action": "fill", "selector": "#search", "value": "Kettle" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("a passive step");
    state.flow.tag("rows", 0.0);
    // The field is read after the step, as a live session would: a search
    // box is no secret, so the recording may become a flow.
    state.flow.end(
        seq,
        true,
        None,
        None,
        Some(FieldTraits {
            input_type: "search".to_string(),
            autocomplete: String::new(),
            hint: "search items".to_string(),
        }),
    );
    let mut rows = entry("rows", &format!("{page}api/rows?q=Kettle"), "Fetch");
    rows.request_id = "rows".to_string();
    rows.method = "GET".to_string();
    rows.response_body = Some(r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1}"#.to_string());
    state.passive_entries.push(rows);
    state.passive_page = Some(page.to_string());
    state
}

fn watch_flows() -> (crate::test_utils::EnvGuard<'static>, tempfile::TempDir) {
    let guard =
        crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR", "AGENT_BROWSER_FLOW_AUTO"]);
    guard.remove("AGENT_BROWSER_FLOW_AUTO");
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    (guard, dir)
}

fn files_under(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path.to_string_lossy().to_string());
        }
    }
    out
}

fn policy_denying(actions: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("policy.json"),
        json!({ "deny": actions }).to_string(),
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn a_policy_that_guards_flow_save_keeps_the_recording_out_of_a_file() {
    let (_guard, flows) = watch_flows();
    let policy = policy_denying(&["flow_save"]);
    let mut state = ready_passive_session();
    state.policy = Some(ActionPolicy::from_path(
        policy.path().join("policy.json").to_str().unwrap(),
    ));
    let (policy_allows, confirmation_free) = passive_clearances(&state);
    assert!(
        !policy_allows,
        "a policy on flow save covers the same write"
    );
    assert!(confirmation_free);
    assert_eq!(should_enable_passive_flow(&state), None);
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());

    // A confirmation on the flow commands stops it the same way.
    let mut confirming = ready_passive_session();
    confirming.confirm_actions = ConfirmActions::parse("flow_save");
    let (policy_allows, confirmation_free) = passive_clearances(&confirming);
    assert!(policy_allows);
    assert!(!confirmation_free);
    assert_eq!(should_enable_passive_flow(&confirming), None);
    assert!(auto_compile_flow(&mut confirming).await.is_none());
    assert!(files_under(flows.path()).is_empty());
}

#[tokio::test]
async fn a_session_that_logged_in_saves_no_flow() {
    let (guard, flows) = watch_flows();
    for (action, cmd) in [
        (
            "cookies_set",
            json!({ "action": "cookies_set", "cookies": [] }),
        ),
        (
            "auth_login",
            json!({ "action": "auth_login", "name": "shop", "url": "https://shop.test/" }),
        ),
        (
            "headers",
            json!({ "action": "headers", "headers": { "Authorization": "Bearer t" } }),
        ),
    ] {
        assert!(command_uses_credentials(action, &cmd), "{action}");
    }
    for (action, cmd) in [
        ("click", json!({ "action": "click", "selector": "#search" })),
        (
            "headers",
            json!({ "action": "headers", "headers": { "Accept-Language": "en" } }),
        ),
    ] {
        assert!(!command_uses_credentials(action, &cmd), "{action}");
    }

    let mut state = ready_passive_session();
    assert!(passive_recording_ready(&state.flow, false));
    note_credentials(
        "cookies_set",
        &json!({ "action": "cookies_set", "cookies": [] }),
        &mut state,
    );
    assert!(state.session_touched_auth);
    assert!(!state.flow_passive, "the recording stops at the login");
    assert!(!state.flow.passive());
    assert_eq!(should_enable_passive_flow(&state), None);
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());

    // The explicit opt-in keeps recording a session the user chose.
    guard.set("AGENT_BROWSER_FLOW_AUTO", "1");
    let mut kept = ready_passive_session();
    note_credentials(
        "auth_login",
        &json!({ "action": "auth_login", "name": "shop" }),
        &mut kept,
    );
    assert!(
        kept.flow_passive,
        "AGENT_BROWSER_FLOW_AUTO=1 records anyway"
    );
    assert!(kept.session_touched_auth);
}

/// A session that loaded a saved state file holds the account the file was
/// written for: its cookies and storage are the ones a signed-in session
/// keeps, so it is no longer the anonymous throwaway a passive recording
/// stands behind.
#[tokio::test]
async fn a_session_that_loaded_a_saved_state_saves_no_flow() {
    let (guard, flows) = watch_flows();
    let load = json!({ "action": "state_load", "path": "/tmp/auth.json" });
    assert!(
        command_uses_credentials("state_load", &load),
        "loading a state file signs the session in"
    );

    let mut state = ready_passive_session();
    assert!(passive_recording_ready(&state.flow, false));
    assert!(!state.passive_entries.is_empty());
    note_credentials("state_load", &load, &mut state);
    assert!(state.session_touched_auth);
    assert!(
        !state.flow_passive,
        "the recording ends at the load, and what it kept goes with it"
    );
    assert!(!state.flow.passive());
    assert!(state.passive_entries.is_empty());
    assert_eq!(should_enable_passive_flow(&state), None);
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(
        files_under(flows.path()).is_empty(),
        "no flow of a signed-in session is written without the opt-in"
    );

    // Read mode speaks for a session with no account at all, so it refuses
    // as well.
    guard.set(FLOW_AUTO_ENV, "read");
    let mut read = ready_passive_session();
    note_credentials("state_load", &load, &mut read);
    assert!(auto_compile_flow(&mut read).await.is_none());
    assert!(files_under(flows.path()).is_empty());
}

/// A native form POST is a `Document` navigation, which a passive recording
/// keeps no request for. Replaying the click that submitted it sends the
/// form again, so the flow has to list the write: a read-only session saves
/// no such flow, and a saved one demands approval for the step.
/// A header that carries an API key is a credential, so a command that
/// sets one signs the session in, the same as an authorization header.
#[test]
fn an_api_key_header_is_a_credential_too() {
    for name in ["X-Api-Key", "x-apikey", "X-API-KEY"] {
        assert!(is_credential_header(name), "{name}");
    }
    for name in ["X-Key-Id", "sec-ch-ua", "Accept-Language"] {
        assert!(!is_credential_header(name), "{name}");
    }
    let cmd = json!({ "action": "headers", "headers": { "X-Api-Key": "k-123" } });
    assert!(command_uses_credentials("headers", &cmd));
}

/// A request body is held in memory like a response body: an upload the
/// caps refuse is not kept, and the session says so instead of saving a
/// flow whose request it cannot send whole.
#[test]
fn a_request_body_over_the_cap_leaves_the_recording_overflowing() {
    let page = Some("https://shop.test/table/");
    let mut entries: Vec<HarEntry> = Vec::new();
    let mut bytes = 0usize;
    let mut overflow = false;
    let mut upload = entry("up", "https://shop.test/table/api/import", "XHR");
    upload.method = "POST".to_string();
    upload.post_data = Some("x".repeat(PASSIVE_MAX_BODY_BYTES + 1));
    assert!(!keep_passive_request(
        true,
        true,
        &mut PassiveSink {
            page,
            entries: &mut entries,
            body_bytes: &mut bytes,
            overflow: &mut overflow,
        },
        upload
    ));
    assert!(entries.is_empty());
    assert!(overflow, "a body the cap refuses is a budget overflow");
    assert_eq!(bytes, 0);

    // A body that fits is kept and counted against the same budget.
    let mut overflow = false;
    let mut small = entry("small", "https://shop.test/table/api/save", "XHR");
    small.method = "POST".to_string();
    small.post_data = Some("q=Kettle".to_string());
    assert!(keep_passive_request(
        true,
        true,
        &mut PassiveSink {
            page,
            entries: &mut entries,
            body_bytes: &mut bytes,
            overflow: &mut overflow,
        },
        small
    ));
    assert!(!overflow);
    assert_eq!(bytes, "q=Kettle".len());
}

/// A response body the recording needed and could not read leaves the
/// session saving nothing: a flow written without it would be checked
/// against an answer nobody saw, and a failure could hide in the gap.
#[tokio::test]
async fn a_response_body_the_daemon_could_not_read_saves_nothing() {
    let mut entries = vec![entry("rows", "https://shop.test/table/api/rows", "Fetch")];
    entries[0].response_body_size = 12;
    let mut bytes = 0usize;
    let mut overflow = false;
    // No browser to ask, which is the same shape as a read that fails.
    fetch_passive_bodies(
        None,
        &mut entries,
        &mut bytes,
        &mut overflow,
        &[("rows".to_string(), None)],
    )
    .await;
    assert!(
        overflow,
        "a body that never arrived is not a healthy answer"
    );
    assert!(entries[0].response_body.is_none());
    assert_eq!(bytes, 0);
}

/// The passive recorder reads the field a selector names before the step
/// runs, so a password inside a frame is recognized without focus. A step
/// that types into whatever has focus keeps failing closed after the step.
#[test]
fn only_a_selector_addressed_write_is_read_before_its_step() {
    for action in ["fill", "type", "setvalue"] {
        assert!(passive_reads_selector_field(action), "{action}");
    }
    for action in [
        "press",
        "keydown",
        "keyup",
        "inserttext",
        "keyboard",
        "clipboard",
        "click",
    ] {
        assert!(!passive_reads_selector_field(action), "{action}");
    }
}

#[tokio::test]
async fn a_form_a_click_submits_makes_the_flow_a_write() {
    let (guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    let seq = state
        .flow
        .begin(
            "click",
            &json!({ "action": "click", "selector": "#place-order" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("a passive step");
    state.flow.end(seq, true, None, None, None);
    let form = HarEntry {
        request_id: "order".to_string(),
        method: "POST".to_string(),
        url: "https://shop.test/orders".to_string(),
        resource_type: "Document".to_string(),
        post_data: Some("q=Kettle".to_string()),
        ..HarEntry::default()
    };
    let interactive = state.flow.has_interactive_step();
    let kept = record_passive_request(
        &mut state.flow,
        interactive,
        &mut PassiveSink {
            page: state.passive_page.as_deref(),
            entries: &mut state.passive_entries,
            body_bytes: &mut state.passive_body_bytes,
            overflow: &mut state.passive_overflow,
        },
        "order",
        form,
    );
    assert!(!kept, "a form post is not a request a flow replays");
    assert_eq!(
        state.flow.unkept_writes().len(),
        1,
        "the write is kept even though no entry stands for it"
    );
    assert_eq!(state.flow.unkept_writes()[0].1, "POST");
    assert_eq!(state.flow.unkept_writes()[0].2, "https://shop.test/orders");

    // Read mode saves no flow that writes.
    guard.set(FLOW_AUTO_ENV, "read");
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());

    // A session that allows writes keeps it, with the form listed.
    guard.remove(FLOW_AUTO_ENV);
    assert_eq!(
        auto_compile_flow(&mut state).await,
        Some("table-rows".to_string())
    );
    let written: Vec<String> = files_under(flows.path());
    assert_eq!(written.len(), 1, "{written:?}");
    let flow: Value = serde_json::from_str(&std::fs::read_to_string(&written[0]).unwrap()).unwrap();
    let writes = flow["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0]["method"], "POST");
    assert_eq!(writes[0]["url"], "https://shop.test/orders");
    assert_eq!(writes[0]["kind"], "explicit");
    assert_eq!(writes[0]["id"], "s3w1");
    assert_eq!(writes[0]["step"], 3);
}

#[tokio::test]
async fn a_recording_that_hit_its_budget_saves_no_flow() {
    let (_guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    assert!(passive_recording_ready(&state.flow, false));
    // Fill the buffer to the cap and let the recording see it overflow.
    while state.passive_entries.len() < PASSIVE_MAX_ENTRIES {
        state.passive_entries.push(entry(
            "more",
            "https://shop.test/table/api/rows?q=Kettle",
            "Fetch",
        ));
    }
    assert!(!keep_passive_request(
        true,
        true,
        &mut PassiveSink {
            page: state.passive_page.as_deref(),
            entries: &mut state.passive_entries,
            body_bytes: &mut state.passive_body_bytes,
            overflow: &mut state.passive_overflow,
        },
        entry(
            "extra",
            "https://shop.test/table/api/rows?q=Kettle",
            "Fetch"
        ),
    ));
    assert!(state.passive_overflow);
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());
}

/// A page posts to its own origin on a timer, with no user action: no such
/// write is a request a flow replays, so each one is only noted. The list
/// is bounded, and a write the bound refuses leaves the session saving
/// nothing rather than a flow that lists fewer writes than it sends.
#[tokio::test]
async fn a_page_that_keeps_posting_saves_no_flow() {
    let (_guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    assert!(passive_recording_ready(&state.flow, false));
    let seq = state
        .flow
        .begin(
            "click",
            &json!({ "action": "click", "selector": "#refresh" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("a passive step");
    state.flow.end(seq, true, None, None, None);
    let interactive = state.flow.has_interactive_step();
    for index in 0..500 {
        let url = format!("https://shop.test/orders/{index}");
        let form = HarEntry {
            request_id: format!("order{index}"),
            method: "POST".to_string(),
            url,
            resource_type: "Document".to_string(),
            post_data: Some("q=Kettle".to_string()),
            ..HarEntry::default()
        };
        let kept = record_passive_request(
            &mut state.flow,
            interactive,
            &mut PassiveSink {
                page: state.passive_page.as_deref(),
                entries: &mut state.passive_entries,
                body_bytes: &mut state.passive_body_bytes,
                overflow: &mut state.passive_overflow,
            },
            "order",
            form,
        );
        assert!(!kept, "a form post is not a request a flow replays");
    }
    assert_eq!(
        state.flow.unkept_writes().len(),
        PASSIVE_MAX_ENTRIES,
        "the noted writes stop at the passive budget"
    );
    assert!(
        state.passive_overflow,
        "a write the recording could not note overflows it"
    );
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());
}

#[tokio::test]
async fn an_oversized_json_response_marks_overflow_and_saves_no_flow() {
    let (_guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    let mut entry = HarEntry {
        request_id: "big-json".to_string(),
        method: "GET".to_string(),
        url: "https://shop.test/api/big".to_string(),
        resource_type: "Fetch".to_string(),
        status: Some(200),
        mime_type: "application/json".to_string(),
        ..HarEntry::default()
    };
    let wanted = finish_passive_entry(
        &mut entry,
        Some(1.0),
        Some(PASSIVE_MAX_BODY_BYTES as i64 + 1),
        &mut state.passive_overflow,
    );
    assert!(!wanted, "oversized JSON body is not fetched");
    assert!(
        state.passive_overflow,
        "discarding an oversized JSON answer marks the recording incomplete"
    );
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());
}

#[tokio::test]
async fn a_cross_domain_api_write_is_inventoried_blocked_in_read_only_and_gated_on_replay() {
    let (guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    let seq = state
        .flow
        .begin(
            "click",
            &json!({ "action": "click", "selector": "#sync" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("a passive step");
    state.flow.end(seq, true, None, None, None);
    let external_write = HarEntry {
        request_id: "ext-order".to_string(),
        method: "POST".to_string(),
        url: "https://api.external.net/v1/orders".to_string(),
        resource_type: "Fetch".to_string(),
        post_data: Some(r#"{"sku":"kettle"}"#.to_string()),
        ..HarEntry::default()
    };
    let interactive = state.flow.has_interactive_step();
    let kept = record_passive_request(
        &mut state.flow,
        interactive,
        &mut PassiveSink {
            page: state.passive_page.as_deref(),
            entries: &mut state.passive_entries,
            body_bytes: &mut state.passive_body_bytes,
            overflow: &mut state.passive_overflow,
        },
        "ext-order",
        external_write,
    );
    assert!(!kept, "cross-domain fetch is not kept as a flow entry");
    assert_eq!(state.flow.unkept_writes().len(), 1);
    assert_eq!(
        state.flow.unkept_writes()[0].2,
        "https://api.external.net/v1/orders"
    );

    // Read-only auto mode refuses to save a flow with external writes.
    guard.set(FLOW_AUTO_ENV, "read");
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());

    // Default auto mode records the external write in `flow.writes`, so
    // command replay requires approval via `replay_only_writes()`.
    guard.remove(FLOW_AUTO_ENV);
    assert_eq!(
        auto_compile_flow(&mut state).await,
        Some("table-rows".to_string())
    );
    let written = files_under(flows.path());
    assert_eq!(written.len(), 1, "{written:?}");
    let saved: crate::native::flow::Flow =
        serde_json::from_str(&std::fs::read_to_string(&written[0]).unwrap()).unwrap();
    assert_eq!(saved.writes.len(), 1);
    assert_eq!(saved.writes[0].method, "POST");
    assert_eq!(saved.writes[0].url, "https://api.external.net/v1/orders");
    assert_eq!(saved.replay_only_writes().len(), 1);
}

#[tokio::test]
async fn an_auto_flow_retains_document_peer_addr_and_refuses_unconfirmed_private_host() {
    let (_guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    let private_addr: std::net::SocketAddr = "10.0.0.5:443".parse().unwrap();
    assert!(!state
        .flow
        .note_peer_addr(None, 0.0, "https://shop.test/table/", private_addr));
    let (host, port, addrs) = state
        .flow
        .start_host_addresses(Some(1), None, &state.passive_entries)
        .expect("domain host addresses recorded");
    assert_eq!(host, "shop.test");
    assert_eq!(port, 443);
    assert_eq!(addrs, vec![private_addr]);

    // Unconfirmed private peer (e.g. DNS unavailable or rebounded) refuses
    // to silently save an unclassified public flow.
    assert_eq!(
        auto_classify_reach(&host, &addrs, crate::native::flow::RecordedReach::Unknown),
        AutoReachDecision::Refuse
    );
    assert_eq!(
        auto_classify_reach(
            &host,
            &addrs,
            crate::native::flow::RecordedReach::Unconfirmed("proxy".to_string())
        ),
        AutoReachDecision::Refuse
    );
    assert_eq!(
        auto_classify_reach(
            &host,
            &addrs,
            crate::native::flow::RecordedReach::Local(crate::native::flow::Reach::Local)
        ),
        AutoReachDecision::Local(crate::native::flow::Reach::Local)
    );
    assert!(auto_compile_flow(&mut state).await.is_none());
    assert!(files_under(flows.path()).is_empty());

    // Validated local reach passed per-candidate into `auto_save` is
    // persisted on disk for that candidate only.
    let mut candidate_local_names = HashMap::new();
    candidate_local_names.insert(
        1,
        vec![("shop.test".to_string(), crate::native::flow::Reach::Local)],
    );
    let (name, path) = crate::native::flow::auto_save(crate::native::flow::AutoInput {
        recorder: &state.flow,
        entries: &state.passive_entries,
        created_at: "2026-12-18T00:00:00Z".to_string(),
        login_wall: false,
        read_only: false,
        candidate_local_names: &candidate_local_names,
    })
    .expect("local flow saves with its recorded reach");
    assert_eq!(name, "table-rows");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(saved["reach"], "local");
}

#[tokio::test]
async fn an_auto_flow_saves_a_localhost_session_as_loopback() {
    let (_guard, flows) = watch_flows();
    let mut state = passive_session_at("http://localhost:3000/table/");
    let loopback: std::net::SocketAddr = "127.0.0.1:3000".parse().unwrap();
    assert!(!state
        .flow
        .note_peer_addr(None, 0.0, "http://localhost:3000/table/", loopback));

    // A `localhost` start host carries no reach of its own, so only the
    // recorded loopback peer proves the recording is a local one.
    assert_eq!(
        auto_classify_reach(
            "localhost",
            &[loopback],
            crate::native::flow::RecordedReach::Unknown
        ),
        AutoReachDecision::Local(crate::native::flow::Reach::Loopback)
    );

    let name = auto_compile_flow(&mut state)
        .await
        .expect("a local development workflow is saved");
    assert_eq!(name, "table-rows");
    let written = files_under(flows.path());
    assert_eq!(written.len(), 1, "{written:?}");
    let saved: crate::native::flow::Flow =
        serde_json::from_str(&std::fs::read_to_string(&written[0]).unwrap()).unwrap();
    // The name already marks the flow loopback, so the file needs no reach
    // field and `flow run` still sends it only to this machine.
    assert!(saved.reach.is_none());
    assert_eq!(
        crate::native::flow::Reach::of_start(&saved.start_url),
        crate::native::flow::Reach::Loopback
    );

    // A `localhost` name the browser reached at a private address stays
    // refused: a loopback flow would never reach the recorded target.
    let mut elsewhere = passive_session_at("http://localhost:3000/table/");
    let private: std::net::SocketAddr = "10.0.0.5:3000".parse().unwrap();
    elsewhere
        .flow
        .note_peer_addr(None, 0.0, "http://localhost:3000/table/", private);
    assert!(auto_compile_flow(&mut elsewhere).await.is_none());
    assert_eq!(files_under(flows.path()).len(), 1);
}

#[tokio::test]
async fn a_later_local_navigation_never_authorizes_an_earlier_public_candidate() {
    let (_guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    // Earlier parameterized JSON traffic hit a public IP.
    let public_addr: std::net::SocketAddr = "93.184.216.34:443".parse().unwrap();
    state.passive_entries[0].remote_addr = Some(public_addr);
    // A later navigation to the same host:port resolves to loopback.
    let nav2 = state
        .flow
        .begin(
            "navigate",
            &json!({ "action": "navigate", "url": "https://shop.test/local" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("second navigation");
    state.flow.end(
        nav2,
        true,
        Some("https://shop.test/local".to_string()),
        None,
        None,
    );
    let loopback_addr: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
    assert!(!state
        .flow
        .note_peer_addr(None, 0.0, "https://shop.test/local", loopback_addr));

    let candidates = crate::native::flow::auto_candidate_starts(&state.flow);
    assert_eq!(candidates, vec![nav2, 1]);

    let (_, _, narrow_addrs) = state
        .flow
        .start_host_addresses(Some(nav2), None, &state.passive_entries)
        .unwrap();
    let (_, _, wide_addrs) = state
        .flow
        .start_host_addresses(Some(1), None, &state.passive_entries)
        .unwrap();
    assert_eq!(narrow_addrs, vec![loopback_addr]);
    assert!(wide_addrs.contains(&public_addr) && wide_addrs.contains(&loopback_addr));

    // Even if DNS currently resolves `shop.test` to loopback, the wider
    // range's mixed public+loopback peers classify as Unconfirmed -> Refuse.
    let resolved = vec!["127.0.0.1".parse().unwrap()];
    let narrow_reach =
        crate::native::flow::net::recorded_reach_of("shop.test", 443, &narrow_addrs, &resolved);
    let wide_reach =
        crate::native::flow::net::recorded_reach_of("shop.test", 443, &wide_addrs, &resolved);
    assert_eq!(
        auto_classify_reach("shop.test", &narrow_addrs, narrow_reach),
        AutoReachDecision::Local(crate::native::flow::Reach::Loopback)
    );
    assert_eq!(
        auto_classify_reach("shop.test", &wide_addrs, wide_reach),
        AutoReachDecision::Refuse
    );

    // Passing only `nav2`'s local reach never attaches `loopback` to the
    // wider candidate (`from = 1`) when `auto_save` selects `from = 1`.
    let mut only_narrow = HashMap::new();
    only_narrow.insert(
        nav2,
        vec![(
            "shop.test".to_string(),
            crate::native::flow::Reach::Loopback,
        )],
    );
    let (_name, path) = crate::native::flow::auto_save(crate::native::flow::AutoInput {
        recorder: &state.flow,
        entries: &state.passive_entries,
        created_at: "2026-12-18T00:00:00Z".to_string(),
        login_wall: false,
        read_only: false,
        candidate_local_names: &only_narrow,
    })
    .unwrap();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(
        saved.get("reach").is_none() || saved["reach"].is_null(),
        "wider candidate must not inherit narrower candidate's loopback reach: {saved}"
    );

    // And `auto_compile_flow` refuses saving the rebound session outright.
    assert!(auto_compile_flow(&mut state).await.is_none());
    let _ = flows;
}

#[tokio::test]
async fn a_fill_and_a_submit_key_still_save_a_flow() {
    let (_guard, flows) = watch_flows();
    let mut state = ready_passive_session();
    // The user searches and presses Enter: the key types nothing, so the
    // step is no reason to drop the recording.
    let seq = state
        .flow
        .begin(
            "press",
            &json!({ "action": "press", "key": "Enter" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("a passive step");
    state.flow.end(seq, true, None, None, None);
    assert!(!state.flow.touched_secret(), "Enter types nothing");
    assert!(passive_recording_ready(&state.flow, false));
    assert_eq!(
        auto_compile_flow(&mut state).await.as_deref(),
        Some("table-rows")
    );
    assert_eq!(
        files_under(flows.path())
            .iter()
            .filter(|path| path.ends_with("table-rows.json"))
            .count(),
        1,
        "{:?}",
        files_under(flows.path())
    );
}

/// The standard passive recording plus the POST the fill made, so the flow
/// it distils writes and a read-only mode has something to exclude.
fn recording_with_a_write() -> DaemonState {
    let mut state = ready_passive_session();
    let mut order = entry("order", "https://shop.test/table/api/order", "Fetch");
    order.method = "POST".to_string();
    order.post_data = Some(r#"{"q":"Kettle"}"#.to_string());
    order.response_body = Some(r#"{"ok":true}"#.to_string());
    state.passive_entries.push(order);
    state.flow.tag("order", 0.0);
    state
}

#[tokio::test]
async fn a_close_carrying_an_explicit_off_discards_the_recording() {
    let (guard, flows) = watch_flows();
    // What this recording saves when the mode allows it, so the opt-out
    // below is the reason nothing reaches a file.
    let mut allowed = ready_passive_session();
    assert_eq!(
        auto_compile_flow(&mut allowed).await.as_deref(),
        Some("table-rows")
    );
    assert!(!files_under(flows.path()).is_empty());

    // A session that started recording, closed by a command that opts out:
    // the mode has to land before the close decides what to save.
    let off_dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", off_dir.path().to_str().unwrap());
    let mut off = ready_passive_session();
    let closed = execute_command(
        &json!({
            "id": "c",
            "action": "close",
            "settings": { "flow-auto": "0" },
        }),
        &mut off,
    )
    .await;
    assert_eq!(closed["success"], true, "{closed}");
    assert_eq!(off.settings.flow_auto().as_deref(), Some("0"), "{closed}");
    assert_eq!(flow_auto_mode(&off), None, "the close took the opt-out");
    assert!(!off.flow_passive, "the recording was dropped, not saved");
    assert!(
        closed["data"].get("autoSavedFlow").is_none(),
        "a close that opts out saves nothing: {closed}"
    );
    assert!(
        files_under(off_dir.path()).is_empty(),
        "no flow reached a file: {:?}",
        files_under(off_dir.path())
    );
}

#[tokio::test]
async fn a_close_carrying_read_compiles_with_the_write_exclusion() {
    let (_guard, flows) = watch_flows();
    // The recording's flow carries a write, so it saves under the default
    // mode and is refused under `read`.
    let mut writing = recording_with_a_write();
    assert_eq!(
        auto_compile_flow(&mut writing).await.as_deref(),
        Some("table-rows")
    );
    let read_dir = tempfile::tempdir().unwrap();
    let saved = files_under(flows.path()).len();
    assert!(saved > 0);

    let mut read = recording_with_a_write();
    let closed = execute_command(
        &json!({
            "id": "c",
            "action": "close",
            "settings": { "flow-auto": "read" },
        }),
        &mut read,
    )
    .await;
    assert_eq!(closed["success"], true, "{closed}");
    assert_eq!(
        read.settings.flow_auto().as_deref(),
        Some("read"),
        "{closed}"
    );
    assert_eq!(
        flow_auto_mode(&read),
        Some(FlowAutoMode::Read),
        "the close took its mode"
    );
    let mut read_only = recording_with_a_write();
    read_only
        .settings
        .set(crate::session_settings::Key::FlowAuto, json!("read"));
    assert!(
        auto_compile_flow(&mut read_only).await.is_none(),
        "a read mode saves no flow that writes"
    );
    let _ = read_dir;
}

#[tokio::test]
async fn a_close_takes_its_recording_mode_and_no_other_setting() {
    let (_guard, _flows) = watch_flows();
    let mut state = ready_passive_session();
    let closed = execute_command(
        &json!({
            "id": "c",
            "action": "close",
            "settings": { "flow-auto": "read", "user-agent": "Close/9" },
        }),
        &mut state,
    )
    .await;
    assert_eq!(
        state.settings.flow_auto().as_deref(),
        Some("read"),
        "the close took its mode: {closed}"
    );
    assert_eq!(
        state.settings.user_agent(),
        None,
        "a close takes no other setting: {closed}"
    );
    let options: Vec<&str> = closed["data"]["lifecycle"]["settings"]["changes"]
        .as_array()
        .map(|changes| {
            changes
                .iter()
                .filter_map(|change| change["option"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(options, vec!["flow-auto"], "{closed}");
}

#[tokio::test]
async fn a_close_carrying_a_reset_returns_the_mode_to_the_environment() {
    let (guard, _flows) = watch_flows();
    guard.set(FLOW_AUTO_ENV, "1");
    let mut state = ready_passive_session();
    state
        .settings
        .set(crate::session_settings::Key::FlowAuto, json!("0"));
    assert_eq!(flow_auto_mode(&state), None);
    // A reset on the close clears the session's mode, so the daemon's own
    // environment decides again.
    let closed = execute_command(
        &json!({
            "id": "c",
            "action": "close",
            "settings": { "flow-auto": null },
        }),
        &mut state,
    )
    .await;
    assert_eq!(closed["success"], true, "{closed}");
    assert_eq!(
        state.settings.flow_auto(),
        None,
        "the reset cleared the session's mode: {closed}"
    );
    assert_eq!(
        flow_auto_mode(&state),
        Some(FlowAutoMode::Always),
        "the daemon's environment decides again"
    );
}

#[tokio::test]
async fn a_keystroke_or_a_paste_it_could_not_read_saves_no_flow() {
    let (_guard, flows) = watch_flows();

    // A printable key pressed into whatever has focus: a password field
    // would look like any other field to a passive recording.
    let mut pressed = ready_passive_session();
    pressed.flow.begin(
        "press",
        &json!({ "action": "press", "key": "h" }),
        &RefMap::new(),
        None,
        None,
        0,
    );
    assert!(pressed.flow.touched_secret(), "an unread key fails closed");
    assert!(!passive_recording_ready(&pressed.flow, false));
    assert!(auto_compile_flow(&mut pressed).await.is_none());

    // A chord that types no character is not a keystroke into the field.
    for chord in [
        "Control+a",
        "Control+c",
        "Enter",
        "Tab",
        "Escape",
        "ArrowDown",
    ] {
        let mut chorded = ready_passive_session();
        chorded.flow.begin(
            "press",
            &json!({ "action": "press", "key": chord }),
            &RefMap::new(),
            None,
            None,
            0,
        );
        assert!(!chorded.flow.touched_secret(), "{chord} types nothing");
    }

    // A paste whose field was never read.
    let mut pasted = ready_passive_session();
    pasted.flow.begin(
        "clipboard",
        &json!({ "action": "clipboard", "operation": "paste" }),
        &RefMap::new(),
        None,
        None,
        0,
    );
    assert!(pasted.flow.touched_secret(), "an unread paste fails closed");
    assert!(!passive_recording_ready(&pasted.flow, false));
    assert!(auto_compile_flow(&mut pasted).await.is_none());

    // A fill whose field could not be read afterwards.
    let mut unread = ready_passive_session();
    let seq = unread
        .flow
        .begin(
            "fill",
            &json!({ "action": "fill", "selector": "#password", "value": "hunter2" }),
            &RefMap::new(),
            None,
            None,
            0,
        )
        .expect("a passive step");
    unread.flow.end(seq, true, None, None, None);
    assert!(unread.flow.touched_secret(), "an unread field fails closed");
    assert!(!passive_recording_ready(&unread.flow, false));
    assert!(auto_compile_flow(&mut unread).await.is_none());

    assert!(files_under(flows.path()).is_empty());
}

#[tokio::test]
async fn script_bearing_commands_fail_closed_across_every_auto_mode() {
    let (guard, flows) = watch_flows();
    for (action, cmd) in [
        (
            "evaluate",
            json!({ "action": "evaluate", "script": "fetch('/api', { headers: { Authorization: 'Bearer tok' } })" }),
        ),
        (
            "evalhandle",
            json!({ "action": "evalhandle", "script": "() => 1" }),
        ),
        (
            "waitforfunction",
            json!({ "action": "waitforfunction", "expression": "window.ready" }),
        ),
        (
            "addscript",
            json!({ "action": "addscript", "content": "window.__k = 'secret'" }),
        ),
        (
            "addinitscript",
            json!({ "action": "addinitscript", "script": "window.__k = 'secret'" }),
        ),
        (
            "setcontent",
            json!({ "action": "setcontent", "html": "<script>1</script>" }),
        ),
        (
            "addstyle",
            json!({ "action": "addstyle", "content": "body { color: red; }" }),
        ),
        ("expose", json!({ "action": "expose", "name": "cb" })),
        (
            "wait",
            json!({ "action": "wait", "function": "window.token === 'x'" }),
        ),
        (
            "route",
            json!({ "action": "route", "url": "**/api", "body": "{\"token\":\"secret\"}" }),
        ),
        (
            "route",
            json!({ "action": "route", "url": "**/api", "response": { "body": "secret" } }),
        ),
        (
            "navigate",
            json!({ "action": "navigate", "url": "javascript:fetch('/x')" }),
        ),
        (
            "navigate",
            json!({ "action": "navigate", "url": "  DATA:text/html,<script>1</script>" }),
        ),
    ] {
        assert!(command_carries_script(action, &cmd), "{action}");
    }
    assert!(command_uses_credentials(
        "route",
        &json!({
            "action": "route",
            "url": "**/login",
            "response": { "headers": { "Set-Cookie": "sid=abc" } }
        })
    ));
    // Caller-supplied API-key headers always taint the session, even for
    // header names that pages commonly use with publishable keys.
    assert!(command_uses_credentials(
        "navigate",
        &json!({
            "action": "navigate",
            "url": "https://shop.test/",
            "headers": { "X-Algolia-API-Key": "private-admin-key" }
        })
    ));
    for (action, cmd) in [
        ("wait", json!({ "action": "wait", "timeout": 200 })),
        ("wait", json!({ "action": "wait", "selector": "#rows" })),
        ("wait", json!({ "action": "wait", "text": "Done" })),
        ("wait", json!({ "action": "wait", "url": "/results" })),
        ("click", json!({ "action": "click", "selector": "#go" })),
    ] {
        assert!(!command_carries_script(action, &cmd), "{action}");
    }

    let eval_cmd = json!({
        "action": "evaluate",
        "script": "window.__apiKey = 'sk_live_abc123'"
    });
    for mode in [None, Some("read"), Some("1")] {
        match mode {
            Some(v) => guard.set(FLOW_AUTO_ENV, v),
            None => guard.remove(FLOW_AUTO_ENV),
        }
        let mut state = ready_passive_session();
        note_credentials("evaluate", &eval_cmd, &mut state);
        assert!(state.session_ran_script, "mode={mode:?}");
        assert!(state.session_touched_auth, "mode={mode:?}");
        assert!(
            !state.flow_passive,
            "passive recording stops in every automatic mode: mode={mode:?}"
        );
        assert!(state.passive_entries.is_empty(), "mode={mode:?}");
        assert_eq!(should_enable_passive_flow(&state), None, "mode={mode:?}");
        assert!(
            auto_compile_flow(&mut state).await.is_none(),
            "mode={mode:?}"
        );
    }

    // Defense in depth: `auto_save` itself refuses any recording containing
    // a script-bearing step even if called directly.
    let mut direct = ready_passive_session();
    let seq = direct
        .flow
        .begin("evaluate", &eval_cmd, &RefMap::new(), None, None, 0)
        .expect("passive step");
    direct.flow.end(seq, true, None, None, None);
    assert!(
        crate::native::flow::auto_save(crate::native::flow::AutoInput {
            recorder: &direct.flow,
            entries: &direct.passive_entries,
            created_at: "2026-12-19T00:00:00Z".to_string(),
            login_wall: false,
            read_only: false,
            candidate_local_names: &HashMap::new(),
        })
        .is_none()
    );
    assert!(files_under(flows.path()).is_empty());
}

#[tokio::test]
async fn network_observed_cookies_and_credential_headers_stop_default_and_read_passive_recording() {
    let (guard, flows) = watch_flows();
    for (method, params) in [
        (
            "Network.responseReceivedExtraInfo",
            json!({ "requestId": "doc-1", "headers": { "Set-Cookie": "sid=abc; HttpOnly" } }),
        ),
        (
            "Network.responseReceivedExtraInfo",
            json!({ "requestId": "doc-2", "headersText": "HTTP/1.1 302 Found\r\nset-cookie: sid=abc\r\n\r\n" }),
        ),
        (
            "Network.responseReceived",
            json!({ "requestId": "doc-3", "response": { "headers": { "set-cookie": "sid=abc" } } }),
        ),
        (
            "Network.requestWillBeSent",
            json!({
                "requestId": "redir-1",
                "request": { "url": "https://shop.test/account", "method": "GET", "headers": {} },
                "redirectResponse": { "headers": { "Set-Cookie": "sid=magic" } }
            }),
        ),
        (
            "Network.requestWillBeSent",
            json!({
                "requestId": "api-1",
                "request": { "url": "https://shop.test/api/me", "method": "GET", "headers": { "Authorization": "Bearer secret" } }
            }),
        ),
        (
            "Network.requestWillBeSentExtraInfo",
            json!({ "requestId": "api-2", "headers": { "cookie": "sid=abc" } }),
        ),
        (
            "Network.requestWillBeSentExtraInfo",
            json!({
                "requestId": "api-3",
                "headers": {},
                "associatedCookies": [{ "blockedReasons": [], "cookie": { "name": "sid" } }]
            }),
        ),
        (
            "Network.webSocketWillSendHandshakeRequest",
            json!({
                "requestId": "ws-1",
                "request": { "headers": { "Authorization": "Bearer secret" } }
            }),
        ),
        (
            "Network.webSocketHandshakeResponseReceived",
            json!({
                "requestId": "ws-2",
                "response": { "headers": { "Set-Cookie": "sid=ws" } }
            }),
        ),
    ] {
        assert!(network_event_touches_auth(method, &params), "{method}");
    }
    for (method, params) in [
        (
            "Network.responseReceivedExtraInfo",
            json!({ "requestId": "ok-1", "headers": { "content-type": "application/json" } }),
        ),
        (
            "Network.requestWillBeSent",
            json!({
                "requestId": "ok-2",
                "request": {
                    "url": "https://shop.test/api/rows",
                    "method": "GET",
                    "headers": {
                        "Accept": "application/json",
                        "X-Algolia-API-Key": "public-search-key"
                    }
                }
            }),
        ),
        (
            "Network.requestWillBeSentExtraInfo",
            json!({
                "requestId": "ok-3",
                "headers": { "Accept": "application/json" },
                "associatedCookies": [{ "blockedReasons": ["DomainMismatch"], "cookie": { "name": "sid" } }]
            }),
        ),
    ] {
        assert!(!network_event_touches_auth(method, &params), "{method}");
    }

    // Default and `read` modes stop and discard passive recording on a
    // document-level Set-Cookie event excluded from `passive_entries`.
    for mode in [None, Some("read")] {
        match mode {
            Some(v) => guard.set(FLOW_AUTO_ENV, v),
            None => guard.remove(FLOW_AUTO_ENV),
        }
        let mut state = ready_passive_session();
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        state.event_rx = Some(rx);
        tx.send(crate::native::cdp::types::CdpEvent {
            method: "Network.responseReceivedExtraInfo".to_string(),
            params: json!({
                "requestId": "doc-magic-link",
                "headers": { "set-cookie": "session=abc; Path=/; HttpOnly" }
            }),
            session_id: Some("other-tab".to_string()),
        })
        .unwrap();
        let _ = state.drain_cdp_events();
        assert!(state.session_touched_auth, "mode={mode:?}");
        assert!(!state.flow_passive, "mode={mode:?}");
        assert!(state.passive_entries.is_empty(), "mode={mode:?}");
        assert!(
            auto_compile_flow(&mut state).await.is_none(),
            "mode={mode:?}"
        );
    }

    // Explicit `AGENT_BROWSER_FLOW_AUTO=1` still marks auth touched while
    // preserving opt-in recording.
    guard.set(FLOW_AUTO_ENV, "1");
    let mut opt_in = ready_passive_session();
    let (tx, rx) = tokio::sync::broadcast::channel(8);
    opt_in.event_rx = Some(rx);
    tx.send(crate::native::cdp::types::CdpEvent {
        method: "Network.responseReceivedExtraInfo".to_string(),
        params: json!({
            "requestId": "doc-magic-link",
            "headers": { "set-cookie": "session=abc; Path=/; HttpOnly" }
        }),
        session_id: None,
    })
    .unwrap();
    let _ = opt_in.drain_cdp_events();
    assert!(opt_in.session_touched_auth);
    assert!(
        opt_in.flow_passive,
        "AGENT_BROWSER_FLOW_AUTO=1 retains opt-in recording"
    );
    assert!(files_under(flows.path()).is_empty());
}

#[tokio::test]
async fn excluded_responses_do_not_spend_the_passive_cookie_budget() {
    use super::support::{mock_cdp_browser, tab_page, NetworkEvents};

    let mut state = ready_passive_session();
    state.settings.set(Key::FlowAuto, json!("1"));
    state.browser = Some(mock_cdp_browser(tab_page(1, "shop")).await);
    let events = NetworkEvents::subscribe(&mut state);
    let headers = json!({ "Set-Cookie": "sid=abc; Path=/", "Cache-Control": "no-store" });

    // A busy renderer can flush the whole gallery's request events after
    // the network service has already delivered the response headers.
    events.extra_info("palette", headers.clone());
    for i in 0..PASSIVE_MAX_ENTRIES {
        events.extra_info(&i.to_string(), headers.clone());
        let _ = state.drain_cdp_events();
    }
    events.extra_info("layout", headers);
    let _ = state.drain_cdp_events();

    for i in 0..PASSIVE_MAX_ENTRIES {
        events.completed(
            &i.to_string(),
            "GET",
            "https://shop.test/image.png",
            "Image",
            "image/png",
            true,
        );
        let _ = state.drain_cdp_events();
    }
    for id in ["palette", "layout"] {
        events.completed(
            id,
            "POST",
            &format!("https://shop.test/{id}"),
            "Fetch",
            "text/plain",
            true,
        );
        let _ = state.drain_cdp_events();
    }

    assert!(state.session_touched_auth && state.flow_passive);
    assert!(!state.passive_overflow);
    assert_eq!(state.passive_entries.len(), 3);
    assert!(state
        .passive_entries
        .iter()
        .all(|e| e.response_headers.is_empty()));
    assert_eq!(
        state.flow.set_cookie_requests,
        HashSet::from(["palette".to_string(), "layout".to_string()])
    );
}
