use super::*;
use crate::native::actions::{
    diff_snapshot_response, diff_snapshot_scope, snapshot_options, snapshot_response, PendingDialog,
};
use crate::native::element::RefMap;
use crate::native::snapshot::SnapshotOutput;
use crate::native::webdriver::backend::WebDriverSession;
use crate::native::webdriver::client::WebDriverClient;

async fn assert_unchanged(state: &mut DaemonState, cmd: &Value, resp: &mut Value) {
    let before = serde_json::to_string(resp).unwrap();
    attach(cmd, state, resp, None).await;
    assert_eq!(serde_json::to_string(resp).unwrap(), before);
}

#[test]
fn observable_commands_classify_actions_find_subactions_and_reads() {
    for action in [
        "click",
        "fill",
        "navigate",
        "wait",
        "waitforfunction",
        "waitforurl",
        "waitforloadstate",
    ] {
        assert!(
            is_observable_command(&json!({ "action": action })),
            "{action}"
        );
    }

    for action in FIND_SUBACTION_COMMANDS {
        assert!(
            is_observable_command(&json!({ "action": action })),
            "{action}"
        );
        for subaction in ["click", "fill", "check", "hover"] {
            assert!(
                is_observable_command(&json!({ "action": action, "subaction": subaction })),
                "{action} {subaction}"
            );
        }
        for subaction in ["text", "press", "select"] {
            assert!(
                !is_observable_command(&json!({ "action": action, "subaction": subaction })),
                "{action} {subaction}"
            );
        }
    }

    for action in [
        "snapshot",
        "gettext",
        "evaluate",
        "screenshot",
        "tab_new",
        "tab_switch",
        "dialog",
        "confirm",
        "deny",
        "launch",
        "close",
        "find",
        "waitfordownload",
    ] {
        assert!(
            !is_observable_command(&json!({ "action": action })),
            "{action}"
        );
    }
    assert!(!is_observable_command(&json!({})));
    assert!(!is_observable_command(&json!({ "action": 7 })));
}

#[tokio::test]
async fn attach_leaves_ineligible_replies_unchanged_and_promotes_null_data() {
    let mut state = DaemonState::new();
    let mut click_resp = json!({ "success": true, "data": { "clicked": "@e1" } });
    for cmd in [
        json!({ "action": "click" }),
        json!({ "action": "click", "observe": false }),
        json!({ "action": "click", "observe": "yes" }),
    ] {
        assert_unchanged(&mut state, &cmd, &mut click_resp).await;
    }

    for (cmd, mut resp) in [
        (
            commands("snapshot"),
            json!({ "success": true, "data": { "snapshot": "tree" } }),
        ),
        (
            commands("click"),
            json!({ "success": false, "error": "no such ref" }),
        ),
        (
            commands("navigate"),
            json!({ "success": true, "data": "https://example.com" }),
        ),
        (
            commands("click"),
            json!({
                "success": true,
                "data": { "confirmation_required": true, "action": "click" }
            }),
        ),
    ] {
        assert_unchanged(&mut state, &cmd, &mut resp).await;
    }

    let mut null_data = json!({ "success": true, "data": null });
    let before = serde_json::to_string(&null_data).unwrap();
    attach(&commands("navigate"), &mut state, &mut null_data, None).await;
    assert_ne!(serde_json::to_string(&null_data).unwrap(), before);
    assert!(null_data["data"]["observation"].is_object());
}

#[tokio::test]
async fn open_or_pending_dialog_skips_observation() {
    let mut state = DaemonState::new();
    let mut opened = json!({
        "success": true,
        "data": { "clicked": "@e1", "dialogOpened": true }
    });
    attach(&commands("click"), &mut state, &mut opened, None).await;
    assert_eq!(opened["data"]["observation"]["skipped"], "dialog");
    assert!(opened["data"]["observation"].get("snapshot").is_none());
    assert_eq!(opened["success"], true);
    assert_eq!(opened["data"]["clicked"], "@e1");

    state.pending_dialog = Some(PendingDialog {
        dialog_type: "confirm".to_string(),
        message: "leave?".to_string(),
        url: "https://example.com/".to_string(),
        default_prompt: None,
        session_id: None,
        owner_context: None,
    });
    let mut pending = json!({ "success": true, "data": null });
    attach(&commands("click"), &mut state, &mut pending, None).await;
    assert_eq!(pending["data"]["observation"]["skipped"], "dialog");
    assert!(pending["data"]["observation"].get("snapshot").is_none());
}

#[tokio::test]
async fn browserless_observation_reports_error_without_network_or_primary_mutation() {
    let mut state = DaemonState::new();
    let mut resp = json!({ "success": true, "data": null, "warning": "STILL_SCROLLING" });
    attach(&commands("click"), &mut state, &mut resp, None).await;
    let observation = &resp["data"]["observation"];
    assert!(
        observation["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{resp}"
    );
    assert!(observation.get("network").is_none(), "{resp}");
    assert_eq!(resp["success"], true);
    assert_eq!(resp["warning"], "STILL_SCROLLING");
    assert!(resp.get("code").is_none());
    assert!(state.pending_action_warning().is_none());
}

#[test]
fn baseline_snapshot_command_replays_options_and_adjusts_for_frames() {
    for raw in [None, Some("not json"), Some("[1, 2]")] {
        assert_eq!(
            baseline_snapshot_command(raw, false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
    }

    let stored = json!({
        "selector": "#main",
        "interactive": true,
        "compact": true,
        "depth": 4,
        "urls": true,
    })
    .to_string();
    assert_eq!(
        baseline_snapshot_command(Some(&stored), false),
        json!({
            "action": "snapshot",
            "delta": true,
            "selector": "#main",
            "interactive": true,
            "compact": true,
            "maxDepth": 4,
            "urls": true,
        })
    );

    let bare = json!({
        "selector": null,
        "interactive": false,
        "compact": false,
        "depth": null,
        "urls": false,
    })
    .to_string();
    assert_eq!(
        baseline_snapshot_command(Some(&bare), false),
        json!({ "action": "snapshot", "delta": true })
    );

    for raw in [None, Some("not json")] {
        let cmd = baseline_snapshot_command(raw, true);
        assert_eq!(cmd["delta"], false, "{cmd}");
        assert!(cmd.get("full").is_none(), "{cmd}");
    }
    assert_eq!(
        baseline_snapshot_command(Some(&stored), true),
        json!({
            "action": "snapshot",
            "delta": false,
            "interactive": true,
            "compact": true,
            "maxDepth": 4,
            "urls": true,
        })
    );
}

fn selector_free_frame_runner<'a>(
    cmd: &'a Value,
    _state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    Box::pin(async move {
        assert!(cmd.get("selector").is_none(), "{cmd}");
        Ok(json!({ "snapshot": "- frame tree" }))
    })
}

fn frame_snapshot_runner<'a>(
    cmd: &'a Value,
    state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    Box::pin(async move {
        let options = snapshot_options(cmd);
        snapshot_response(
            cmd,
            state,
            "tab-session".to_string(),
            &options,
            Default::default(),
            SnapshotOutput {
                tree: "- nested frame tree".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
    })
}

/// A tab baseline taken with `-s "#app"` continues on the main frame and must
/// not be replayed inside a selected child frame.
#[tokio::test]
async fn frame_observation_does_not_replay_tab_baseline_selector() {
    let session = "tab-session".to_string();
    let mut state = DaemonState::new();
    let tab_command = json!({ "action": "snapshot", "delta": true, "selector": "#app" });
    snapshot_response(
        &tab_command,
        &mut state,
        session.clone(),
        &snapshot_options(&tab_command),
        Default::default(),
        SnapshotOutput {
            tree: "- main tab tree".to_string(),
            refs: Vec::new(),
        },
        "https://example.test/".to_string(),
    )
    .expect("tab snapshot");
    state.session_key_override = Some(session);

    let main = observation_command(&state, false);
    assert_eq!(main["selector"], "#app", "{main}");
    assert_eq!(main["delta"], true, "{main}");

    state.active_frame_id = Some("frame-1".to_string());
    let framed = observation_command(&state, true);
    assert!(framed.get("selector").is_none(), "{framed}");
    assert_eq!(framed["delta"], false, "{framed}");

    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach_with(
        &commands("click"),
        &mut state,
        &mut resp,
        None,
        OBSERVE_TIMEOUT,
        selector_free_frame_runner,
    )
    .await;
    assert_eq!(
        resp["data"]["observation"]["snapshot"],
        json!("- frame tree"),
        "{resp}"
    );
}

/// Full-tab snapshot, frame-scoped observation, then bare `diff snapshot` after
/// returning to the main frame must keep the tab baseline intact.
#[tokio::test]
async fn frame_scoped_observation_keeps_tab_diff_snapshot_baseline() {
    let session = "tab-session".to_string();
    let mut state = DaemonState::new();

    let tab_command = json!({ "action": "snapshot", "delta": true });
    let tab_options = snapshot_options(&tab_command);
    let tab_snapshot = snapshot_response(
        &tab_command,
        &mut state,
        session.clone(),
        &tab_options,
        Default::default(),
        SnapshotOutput {
            tree: "- main tab tree".to_string(),
            refs: Vec::new(),
        },
        "https://example.test/".to_string(),
    )
    .expect("tab snapshot");
    assert_eq!(tab_snapshot["snapshot"]["kind"], "full", "{tab_snapshot}");

    state.active_frame_id = Some("frame-1".to_string());
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach_with(
        &commands("click"),
        &mut state,
        &mut resp,
        None,
        OBSERVE_TIMEOUT,
        frame_snapshot_runner,
    )
    .await;
    assert_eq!(
        resp["data"]["observation"]["snapshot"],
        json!("- nested frame tree"),
        "{resp}"
    );

    state.active_frame_id = None;
    let scope = diff_snapshot_scope(&json!({}), &state, &session).expect("tab baseline");
    assert_eq!(scope.options().interactive, tab_options.interactive);
    let diff = diff_snapshot_response(
        &json!({}),
        &mut state,
        session.clone(),
        scope,
        SnapshotOutput {
            tree: "- main tab tree".to_string(),
            refs: Vec::new(),
        },
        RefMap::new(),
    )
    .expect("bare diff snapshot");
    assert_eq!(diff["changed"], false, "{diff}");
    assert_eq!(diff["additions"], 0, "{diff}");
    assert_eq!(diff["removals"], 0, "{diff}");

    // An explicit `snapshot` carrying `preserveBaseline` still moves the baseline.
    snapshot_response(
        &json!({ "action": "snapshot", "delta": true, "preserveBaseline": true }),
        &mut state,
        session.clone(),
        &snapshot_options(&json!({})),
        Default::default(),
        SnapshotOutput {
            tree: "- tab after reload".to_string(),
            refs: Vec::new(),
        },
        "https://example.test/".to_string(),
    )
    .expect("explicit snapshot");
    let scope = diff_snapshot_scope(&json!({}), &state, &session).expect("explicit baseline");
    let moved = diff_snapshot_response(
        &json!({}),
        &mut state,
        session,
        scope,
        SnapshotOutput {
            tree: "- tab after reload".to_string(),
            refs: Vec::new(),
        },
        RefMap::new(),
    )
    .expect("diff after explicit snapshot");
    assert_eq!(moved["changed"], false, "{moved}");
}

fn polluting_stalled_snapshot<'a>(
    _cmd: &'a Value,
    state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    state.pollute_observation_state();
    Box::pin(std::future::pending())
}

fn polluting_failed_snapshot<'a>(
    _cmd: &'a Value,
    state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    state.pollute_observation_state();
    Box::pin(async { Err("snapshot failed".to_string()) })
}

#[tokio::test]
async fn failed_or_timed_out_observation_rolls_back_state_and_preserves_reply() {
    tokio::time::pause();

    // Ensure the polluting runner actually changes checkpointed state.
    let mut probe = DaemonState::new();
    let probe_before = probe.observation_state_fingerprint();
    probe.pollute_observation_state();
    assert_ne!(probe.observation_state_fingerprint(), probe_before);

    let mut state = DaemonState::new();
    let before = state.observation_state_fingerprint();
    let mut timed_out =
        json!({ "success": true, "data": { "clicked": "#go" }, "warning": "STILL_SCROLLING" });
    attach_with(
        &commands("click"),
        &mut state,
        &mut timed_out,
        None,
        Duration::from_millis(5),
        polluting_stalled_snapshot,
    )
    .await;
    assert_eq!(timed_out["success"], true, "{timed_out}");
    assert_eq!(timed_out["warning"], "STILL_SCROLLING", "{timed_out}");
    assert_eq!(timed_out["data"]["clicked"], "#go", "{timed_out}");
    assert_eq!(
        timed_out["data"]["observation"]["error"], OBSERVATION_TIMED_OUT,
        "{timed_out}"
    );
    assert!(state.pending_action_warning().is_none());
    assert_eq!(
        state.observation_state_fingerprint(),
        before,
        "a timed-out observation must not move refs or baselines"
    );

    let mut failed = json!({ "success": true, "data": { "clicked": "#go" } });
    attach_with(
        &commands("click"),
        &mut state,
        &mut failed,
        None,
        OBSERVE_TIMEOUT,
        polluting_failed_snapshot,
    )
    .await;
    assert_eq!(failed["success"], true, "{failed}");
    assert_eq!(
        failed["data"]["observation"]["error"], "snapshot failed",
        "{failed}"
    );
    assert_eq!(
        state.observation_state_fingerprint(),
        before,
        "a failed observation must not move refs or baselines"
    );
}

#[tokio::test]
async fn webdriver_session_skips_observation_without_touching_backend() {
    let mut state = DaemonState::new();
    state.webdriver = Some(WebDriverSession::new(
        WebDriverClient::new_stub_with_session(9, "obs-wd".to_string()),
    ));
    let before = state.observation_state_fingerprint();
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach_with(
        &commands("click"),
        &mut state,
        &mut resp,
        None,
        OBSERVE_TIMEOUT,
        polluting_stalled_snapshot,
    )
    .await;
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(
        resp["data"]["observation"]["skipped"], "unsupported_engine",
        "{resp}"
    );
    assert_eq!(state.observation_state_fingerprint(), before);
}
