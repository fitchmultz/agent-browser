use serde_json::{json, Value};

use crate::native::actions::DaemonState;
use crate::test_utils::EnvGuard;

use super::super::super::{assert_success, exec};
use super::{flow_fixture, FlowFixture};

#[tokio::test]
#[ignore]
async fn e2e_flow_save_includes_requests_still_in_flight() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "launch", "headless": true, "capture": ["flow"] }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", fx.site) }),
            &mut state,
        )
        .await,
    );
    // Save as soon as the server has the request, before its response is read.
    for i in 0..3 {
        let before = fx.hits("GET /api/slow");
        assert_success(
            &exec(
                &json!({ "id": format!("c{i}"), "action": "click", "selector": "#slow" }),
                &mut state,
            )
            .await,
        );
        fx.wait_until(|| fx.hits("GET /api/slow") > before).await;
        let saved = exec(
            &json!({ "id": format!("s{i}"), "action": "flow_save", "name": format!("stoves{i}") }),
            &mut state,
        )
        .await;
        assert_success(&saved);
        assert_eq!(
            saved["data"]["requests"].as_array().unwrap().len(),
            1,
            "{saved}"
        );
    }
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_does_not_wait_for_streaming_responses() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "launch", "headless": true, "capture": ["flow"] }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", fx.site) }),
            &mut state,
        )
        .await,
    );
    for (id, sel) in [("c1", "#stream"), ("c2", "#slow")] {
        assert_success(
            &exec(
                &json!({ "id": id, "action": "click", "selector": sel }),
                &mut state,
            )
            .await,
        );
    }
    fx.wait_until(|| fx.hits("GET /api/stream") > 0 && fx.hits("GET /api/slow") > 0)
        .await;
    let started = std::time::Instant::now();
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "streams" }),
        &mut state,
    )
    .await;
    let took = started.elapsed();
    assert_success(&saved);
    assert!(
        took < std::time::Duration::from_secs(5),
        "save took {took:?}"
    );
    assert_eq!(
        saved["data"]["requests"].as_array().unwrap().len(),
        1,
        "{saved}"
    );
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

async fn flow_fixture_session(fx: &FlowFixture, state: &mut DaemonState) {
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "launch", "headless": true, "capture": ["flow"] }),
            state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", fx.site) }),
            state,
        )
        .await,
    );
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_does_not_wait_on_redirected_requests() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    assert_success(
        &exec(
            &json!({ "id": "c1", "action": "click", "selector": "#moved" }),
            &mut state,
        )
        .await,
    );
    fx.wait_until(|| fx.hits("GET /api/target") > 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "moved", "timeout": 6000 }),
        &mut state,
    )
    .await;
    let took = started.elapsed();
    assert_success(&saved);
    assert!(
        took < std::time::Duration::from_secs(3),
        "save took {took:?}"
    );
    assert_eq!(
        saved["data"]["requests"].as_array().unwrap().len(),
        1,
        "{saved}"
    );
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_har_finalizes_a_redirect_hop() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    assert_success(
        &exec(
            &json!({ "id": "c1", "action": "click", "selector": "#moved" }),
            &mut state,
        )
        .await,
    );
    fx.wait_until(|| fx.hits("GET /api/target") > 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    state.drain_cdp_events_background().await.unwrap();
    let hop = state
        .har_entries
        .iter()
        .find(|e| e.url.ends_with("/api/moved"))
        .expect("redirect hop recorded");
    assert_eq!(hop.status, Some(302), "{:?}", hop.status);
    assert!(hop.loading_finished_timestamp.is_some());
    assert!(hop
        .response_headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("location") && v == "/api/target"));
    let target = state
        .har_entries
        .iter()
        .find(|e| e.url.ends_with("/api/target"))
        .expect("redirect target recorded");
    assert_eq!(target.status, Some(200));
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_does_not_wait_on_a_long_poll() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    for (id, sel) in [("c1", "#hang"), ("c2", "#slow")] {
        assert_success(
            &exec(
                &json!({ "id": id, "action": "click", "selector": sel }),
                &mut state,
            )
            .await,
        );
    }
    fx.wait_until(|| fx.hits("GET /api/hang") > 0 && fx.hits("GET /api/slow") > 0)
        .await;
    // The JSON long poll has its headers; only /api/slow is waited on.
    let started = std::time::Instant::now();
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "poll", "timeout": 10000 }),
        &mut state,
    )
    .await;
    let took = started.elapsed();
    assert_success(&saved);
    assert!(
        took < std::time::Duration::from_secs(3),
        "save took {took:?}"
    );
    assert_eq!(
        saved["data"]["requests"].as_array().unwrap().len(),
        1,
        "{saved}"
    );
    assert!(saved["data"]["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["reason"] == "still loading at save: GET /api/hang"));
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_does_not_wait_on_a_held_request_from_an_earlier_step() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    for (id, sel) in [("c1", "#hold"), ("c2", "#slow")] {
        assert_success(
            &exec(
                &json!({ "id": id, "action": "click", "selector": sel }),
                &mut state,
            )
            .await,
        );
    }
    fx.wait_until(|| fx.hits("GET /api/hold") > 0 && fx.hits("GET /api/slow") > 0)
        .await;
    // The held request has no headers, but a later step ran while it hung.
    let started = std::time::Instant::now();
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "held", "timeout": 10000 }),
        &mut state,
    )
    .await;
    let took = started.elapsed();
    assert_success(&saved);
    assert!(
        took < std::time::Duration::from_secs(3),
        "save took {took:?}"
    );
    assert_eq!(
        saved["data"]["requests"].as_array().unwrap().len(),
        1,
        "{saved}"
    );
    assert!(saved["data"]["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["reason"] == "still loading at save: GET /api/hold"));
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_failure_names_the_request_still_loading() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    assert_success(
        &exec(
            &json!({ "id": "c1", "action": "click", "selector": "#hang" }),
            &mut state,
        )
        .await,
    );
    fx.wait_until(|| fx.hits("GET /api/hang") > 0).await;
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "only-hang", "timeout": 400 }),
        &mut state,
    )
    .await;
    let err = saved["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("still loading at save: GET /api/hang"),
        "{saved}"
    );
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_reports_requests_still_loading_at_the_deadline() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    for (id, sel) in [("c1", "#hang"), ("c2", "#slow")] {
        assert_success(
            &exec(
                &json!({ "id": id, "action": "click", "selector": sel }),
                &mut state,
            )
            .await,
        );
    }
    fx.wait_until(|| fx.hits("GET /api/hang") > 0 && fx.hits("GET /api/slow") > 0)
        .await;
    let started = std::time::Instant::now();
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "hang", "timeout": 1500 }),
        &mut state,
    )
    .await;
    let took = started.elapsed();
    assert_success(&saved);
    assert!(
        took < std::time::Duration::from_secs(5),
        "save took {took:?}"
    );
    assert_eq!(
        saved["data"]["requests"].as_array().unwrap().len(),
        1,
        "{saved}"
    );
    let gaps = saved["data"]["gaps"].as_array().unwrap();
    // The step that started the request owns the gap, and nothing else is
    // said about that step.
    let for_step_2: Vec<&Value> = gaps.iter().filter(|g| g["step"] == 2).collect();
    assert_eq!(for_step_2.len(), 1, "{saved}");
    assert_eq!(for_step_2[0]["command"], "click #hang", "{saved}");
    assert_eq!(
        for_step_2[0]["reason"], "still loading at save: GET /api/hang",
        "{saved}"
    );
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_gap_for_a_loading_request_does_not_print_a_secret() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    for cmd in [
        json!({ "id": "f", "action": "fill", "selector": "#pw", "value": "tk-91ab-77" }),
        json!({ "id": "c1", "action": "click", "selector": "#hangs" }),
        json!({ "id": "c2", "action": "click", "selector": "#slow" }),
    ] {
        assert_success(&exec(&cmd, &mut state).await);
    }
    fx.wait_until(|| fx.hits("GET /api/hangs/") > 0 && fx.hits("GET /api/slow") > 0)
        .await;
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "secret", "timeout": 1500 }),
        &mut state,
    )
    .await;
    assert_success(&saved);
    assert!(!saved.to_string().contains("91ab"), "{saved}");
    let text = crate::output::format_flow_text(Some("flow_save"), &saved["data"]).unwrap();
    assert!(!text.contains("91ab"), "{text}");
    assert!(text.contains("still loading at save"), "{text}");
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_requests_finalizes_a_redirect_hop() {
    let fx = flow_fixture().await;
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    assert_success(&exec(&json!({ "id": "r0", "action": "requests" }), &mut state).await);
    assert_success(
        &exec(
            &json!({ "id": "c1", "action": "click", "selector": "#moved" }),
            &mut state,
        )
        .await,
    );
    fx.wait_until(|| fx.hits("GET /api/target") > 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    state.drain_cdp_events_background().await.unwrap();
    let listed = exec(&json!({ "id": "r1", "action": "requests" }), &mut state).await;
    assert_success(&listed);
    let requests = listed["data"]["requests"].as_array().unwrap();
    let hop = requests
        .iter()
        .find(|r| r["url"].as_str().unwrap().ends_with("/api/moved"))
        .expect("hop listed");
    assert_eq!(hop["status"], 302, "{listed}");
    let target = requests
        .iter()
        .find(|r| r["url"].as_str().unwrap().ends_with("/api/target"))
        .expect("target listed");
    assert_eq!(target["status"], 200, "{listed}");
    assert_eq!(target["mimeType"], "application/json", "{listed}");
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_save_keeps_the_secret_gap_next_to_the_loading_gap() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    for cmd in [
        json!({ "id": "f1", "action": "fill", "selector": "#email", "value": "ana@example.com" }),
        json!({ "id": "f2", "action": "fill", "selector": "#pw", "value": "tk-91ab-77" }),
        json!({ "id": "c1", "action": "click", "selector": "#both" }),
        json!({ "id": "c2", "action": "click", "selector": "#slow" }),
    ] {
        assert_success(&exec(&cmd, &mut state).await);
    }
    fx.wait_until(|| {
        fx.hits("POST /login") > 0 && fx.hits("GET /api/hang") > 0 && fx.hits("GET /api/slow") > 0
    })
    .await;
    let saved = exec(
        &json!({ "id": "s", "action": "flow_save", "name": "both", "timeout": 1500 }),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let gaps = saved["data"]["gaps"].as_array().unwrap();
    let on_step: Vec<String> = gaps
        .iter()
        .filter(|g| g["command"] == "click #both")
        .map(|g| g["reason"].as_str().unwrap().to_string())
        .collect();
    assert!(
        on_step.iter().any(|r| r.contains("secret field")),
        "{saved}"
    );
    assert!(
        on_step.iter().any(|r| r.contains("still loading at save")),
        "{saved}"
    );
    assert!(!saved.to_string().contains("91ab"), "{saved}");
    assert!(gaps.iter().all(|g| g.get("kind").is_none()), "{saved}");
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_request_detail_returns_the_final_redirect_hop() {
    let fx = flow_fixture().await;
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    flow_fixture_session(&fx, &mut state).await;
    assert_success(&exec(&json!({ "id": "r0", "action": "requests" }), &mut state).await);
    assert_success(
        &exec(
            &json!({ "id": "c1", "action": "click", "selector": "#moved" }),
            &mut state,
        )
        .await,
    );
    fx.wait_until(|| fx.hits("GET /api/target") > 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    state.drain_cdp_events_background().await.unwrap();
    let id = state
        .tracked_requests
        .iter()
        .find(|r| r.url.ends_with("/api/moved"))
        .unwrap()
        .request_id
        .clone();
    let detail = exec(
        &json!({ "id": "d", "action": "request_detail", "requestId": id }),
        &mut state,
    )
    .await;
    assert_success(&detail);
    assert_eq!(detail["data"]["status"], 200, "{detail}");
    assert!(
        detail["data"]["url"]
            .as_str()
            .unwrap()
            .ends_with("/api/target"),
        "{detail}"
    );
    assert!(
        detail["data"]["responseBody"].to_string().contains("stove"),
        "{detail}"
    );
    let _ = exec(&json!({ "id": "99", "action": "close" }), &mut state).await;
}
