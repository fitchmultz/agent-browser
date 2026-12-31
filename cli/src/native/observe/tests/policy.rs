use super::*;
use crate::native::policy::ConfirmActions;

#[tokio::test]
async fn snapshot_policy_gates_observation_without_parking_confirmation() {
    let mut denied = DaemonState::new();
    denied.policy = Some(action_policy(json!({ "deny": ["snapshot"] })));
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach(&commands("click"), &mut denied, &mut resp, None).await;
    assert_eq!(resp["data"]["observation"]["skipped"], "policy", "{resp}");
    assert!(
        resp["data"]["observation"].get("snapshot").is_none(),
        "{resp}"
    );
    assert_eq!(resp["data"]["clicked"], "#go");
    assert!(denied.pending_confirmation.is_none());
    assert!(denied.pending_action_warning().is_none());

    let mut confirm_policy = DaemonState::new();
    confirm_policy.policy = Some(action_policy(json!({ "confirm": ["snapshot"] })));
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach(&commands("click"), &mut confirm_policy, &mut resp, None).await;
    assert_eq!(
        resp["data"]["observation"]["skipped"], "confirmation_required",
        "{resp}"
    );
    assert!(
        resp["data"]["observation"].get("snapshot").is_none(),
        "{resp}"
    );
    assert!(
        confirm_policy.pending_confirmation.is_none(),
        "an observation never parks a confirmation"
    );

    let mut confirm_category = DaemonState::new();
    confirm_category.confirm_actions = ConfirmActions::parse("snapshot");
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach(&commands("click"), &mut confirm_category, &mut resp, None).await;
    assert_eq!(
        resp["data"]["observation"]["skipped"], "confirmation_required",
        "{resp}"
    );
    assert!(confirm_category.pending_confirmation.is_none());

    let mut allowed = DaemonState::new();
    allowed.policy = Some(action_policy(json!({ "allow": ["click", "snapshot"] })));
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    attach(&commands("click"), &mut allowed, &mut resp, None).await;
    assert!(
        resp["data"]["observation"].get("skipped").is_none(),
        "{resp}"
    );
    assert!(resp["data"]["observation"]["error"].is_string(), "{resp}");
}

#[tokio::test]
async fn denied_network_or_requests_policy_hides_request_signals() {
    tokio::time::pause();

    let mut deny_network = DaemonState::new();
    deny_network.policy = Some(action_policy(json!({ "deny": ["network"] })));
    let resp = attach_with_tap_state(
        &mut deny_network,
        vec![
            request_started(
                "POST",
                "Fetch",
                "https://app.example/api/comment?token=secret",
                "1",
            ),
            loading_finished("1"),
            exception_thrown("Error: boom"),
        ],
    )
    .await;
    let observation = &resp["data"]["observation"];
    assert!(observation["error"].is_string(), "{resp}");
    assert_eq!(
        observation["network"],
        json!({ "pageErrors": ["Error: boom"] }),
        "{resp}"
    );
    assert!(!resp.to_string().contains("app.example"), "{resp}");
    assert!(!resp.to_string().contains("token=secret"), "{resp}");

    let mut deny_requests = DaemonState::new();
    deny_requests.policy = Some(action_policy(json!({ "deny": ["requests"] })));
    let quiet = attach_with_tap_state(
        &mut deny_requests,
        vec![
            request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
            loading_finished("1"),
        ],
    )
    .await;
    assert!(
        quiet["data"]["observation"].get("network").is_none(),
        "{quiet}"
    );
    assert!(quiet["data"]["observation"]["error"].is_string(), "{quiet}");
}

#[tokio::test]
async fn denied_errors_policy_hides_page_errors() {
    tokio::time::pause();
    let mut state = DaemonState::new();
    state.policy = Some(action_policy(json!({ "deny": ["errors"] })));
    let resp = attach_with_tap_state(
        &mut state,
        vec![
            request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
            loading_finished("1"),
            exception_thrown("Error: boom https://alice:s3cr3t@api.example.com/x?token=abc"),
        ],
    )
    .await;
    let network = &resp["data"]["observation"]["network"];
    assert_eq!(network["requests"], 1, "{resp}");
    assert_eq!(network["pageErrors"], json!([]), "{resp}");
    assert!(!resp.to_string().contains("s3cr3t"), "{resp}");
}

#[tokio::test]
async fn confirm_or_deny_signal_policies_preserve_dialogs_without_parking_confirmation() {
    tokio::time::pause();

    let mut confirm = DaemonState::new();
    confirm.policy = Some(action_policy(json!({ "confirm": ["requests", "errors"] })));
    let resp = attach_with_tap_state(
        &mut confirm,
        vec![
            request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
            loading_finished("1"),
            exception_thrown("Error: boom"),
        ],
    )
    .await;
    assert!(
        resp["data"]["observation"].get("network").is_none(),
        "{resp}"
    );
    assert!(confirm.pending_confirmation.is_none());
    assert!(confirm.pending_action_warning().is_none());

    let mut denied = DaemonState::new();
    denied.policy = Some(action_policy(json!({ "deny": ["requests", "errors"] })));
    let resp = attach_with_tap_state(&mut denied, vec![dialog_opening()]).await;
    assert_eq!(resp["data"]["observation"], json!({ "skipped": "dialog" }));
}
