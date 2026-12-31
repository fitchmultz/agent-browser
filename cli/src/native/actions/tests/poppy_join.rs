use super::super::*;
use super::support::{setup_test_target, spawn_recording_cdp_server};
use tokio::net::TcpListener;

#[test]
fn auto_connect_is_refused_for_a_poppy_join() {
    let mut state = DaemonState::new();
    assert!(state.refuse_auto_connect().is_ok());
    state.settings.set(Key::AutoConnect, json!(true));
    assert!(state.refuse_auto_connect().is_err());

    let mut state = DaemonState::new();
    state.attached_target = Some(AttachedTarget::AutoConnect);
    assert!(state.refuse_auto_connect().is_err());

    let mut state = DaemonState::new();
    state.attached_target = Some(AttachedTarget::CdpPort(9222));
    assert!(state.refuse_auto_connect().is_ok());
}

#[test]
fn external_browsers_are_refused_for_a_poppy_join() {
    let state = DaemonState::new();
    assert!(state.require_owned_browser().is_ok());

    let mut state = DaemonState::new();
    state.attached_target = Some(AttachedTarget::CdpPort(9222));
    assert!(state.require_owned_browser().is_err());

    let mut state = DaemonState::new();
    state.settings.set(Key::Cdp, json!("http://127.0.0.1:9222"));
    assert!(state.require_owned_browser().is_err());

    let mut state = DaemonState::new();
    state.settings.set(Key::Provider, json!("browser-use"));
    assert!(state.require_owned_browser().is_err());
}

#[test]
fn a_poppy_error_carries_its_code() {
    let resp = poppy_error_response(
        "1",
        "poppy:invalid_request: The authorizer reported an error",
    );
    assert_eq!(resp["code"], "invalid_request");
    assert_eq!(resp["error"], "The authorizer reported an error");
    assert_eq!(
        resp["data"],
        json!({ "experimental": true, "joined": false })
    );
}

/// Fake CDP endpoint that records every command and answers none until the
/// returned flag is set, so a test can keep an auto-attach setup in flight.
async fn spawn_held_cdp_server() -> (
    String,
    Arc<std::sync::Mutex<Vec<String>>>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_by_server = seen.clone();
    let open_by_server = open.clone();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(command) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            seen_by_server.lock().unwrap().push(format!(
                "{}@{}",
                command["method"].as_str().unwrap_or_default(),
                command["sessionId"].as_str().unwrap_or_default()
            ));
            while !open_by_server.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let reply = json!({ "id": command["id"], "result": {} });
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, seen, open)
}

#[tokio::test]
async fn a_setup_that_sees_teardown_holds_the_target_and_never_resumes() {
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard.begin_teardown().await;

    let target = setup_test_target("T-LATE", "page");
    let outcome = setup_auto_attached_session(
        &client,
        "S-LATE",
        Some(&target),
        true,
        None,
        false,
        Some(&guard),
    )
    .await;

    assert_eq!(outcome, AutoAttachedSetup::Held);
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.is_empty(),
        "a held target is left paused with nothing sent to it: {seen:?}"
    );
}

/// The next command retries the quarantine. When the retained process dies,
/// the quarantine and the guard go, and the command runs.
#[cfg(unix)]
#[tokio::test]
async fn a_quarantined_failed_join_clears_once_the_process_dies() {
    let mut state = DaemonState::new();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard.begin_teardown().await;
    *state.poppy_guard.write().await = Some(guard.clone());
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    state.quarantined_poppy_process = Some(crate::native::browser::BrowserProcess::Chrome(
        crate::native::cdp::chrome::ChromeProcess::for_test(child),
    ));
    state.poppy_quarantine_error = Some("the process would not die".to_string());
    // Browser-scoped state left over from the quarantined browser must not
    // survive into the replacement.
    state.network_auto_attach_installed = true;
    state.webmcp_enabled = true;
    state.screencasting = true;

    let resp = execute_command(&json!({ "id": "1", "action": "close" }), &mut state).await;

    assert!(
        !crate::connection::is_pid_alive(pid),
        "the quarantined process must be dead"
    );
    assert!(state.quarantined_poppy_process.is_none());
    assert_eq!(guard.phase(), crate::native::poppy::GuardPhase::Released);
    assert!(
        state.poppy_guard.read().await.is_none(),
        "a confirmed kill lifts the quarantine"
    );
    assert!(
        !state.network_auto_attach_installed,
        "a replacement browser must install its own auto-attach"
    );
    assert!(!state.webmcp_enabled);
    assert!(!state.screencasting);
    assert_eq!(resp["success"], json!(true), "{resp}");
}

/// A confirmed quarantine recovery must clear every browser-scoped field, so
/// the replacement browser installs fresh auto-attach and starts clean.
#[cfg(unix)]
#[tokio::test]
async fn quarantine_recovery_resets_browser_scoped_state() {
    let mut state = DaemonState::new();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard.begin_teardown().await;
    *state.poppy_guard.write().await = Some(guard.clone());
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    state.quarantined_poppy_process = Some(crate::native::browser::BrowserProcess::Chrome(
        crate::native::cdp::chrome::ChromeProcess::for_test(child),
    ));
    state.poppy_quarantine_error = Some("the process would not die".to_string());
    state.network_auto_attach_installed = true;
    state.webmcp_enabled = true;
    state.screencasting = true;

    assert!(resolve_poppy_quarantine(&mut state).await.is_ok());

    assert!(
        !crate::connection::is_pid_alive(pid),
        "the quarantined process must be dead"
    );
    assert!(state.quarantined_poppy_process.is_none());
    assert!(state.poppy_guard.read().await.is_none());
    assert_eq!(guard.phase(), crate::native::poppy::GuardPhase::Released);
    assert!(
        !state.network_auto_attach_installed,
        "a replacement browser must install its own auto-attach"
    );
    assert!(!state.webmcp_enabled);
    assert!(!state.screencasting);
}

/// The domain filter enables Fetch on the worker session too, so the Network
/// domain has to be on before that first Fetch.enable.
#[tokio::test]
async fn a_service_worker_with_a_domain_filter_enables_network_first() {
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let target = setup_test_target("T-SW", "service_worker");
    let filter = crate::native::network::DomainFilter::new("example.com");
    let outcome = setup_auto_attached_session(
        &client,
        "S-SW",
        Some(&target),
        true,
        Some(&filter),
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Resumed);
    let seen = seen.lock().unwrap().clone();
    let index = |method: &str| {
        seen.iter()
            .position(|(what, _)| what.starts_with(method))
            .unwrap_or_else(|| panic!("{method} was never sent: {seen:?}"))
    };
    assert!(
        index("Network.enable@S-SW") < index("Fetch.enable@S-SW"),
        "Network.enable must come before the filtered Fetch.enable: {seen:?}"
    );
}

/// Raw launch switches can undo the checks a join depends on, so they are
/// refused like the flags that set them.
#[test]
fn raw_launch_switches_that_bypass_the_join_are_refused() {
    let mut state = DaemonState::new();
    for args in [
        vec!["--ignore-certificate-errors"],
        vec!["--ignore-certificate-errors-spki-list=abc"],
        vec!["--allow-insecure-localhost"],
        vec!["--disable-web-security"],
        vec!["--proxy-server=http://127.0.0.1:9"],
        vec!["--proxy-pac-url=http://example.com/pac"],
        vec!["--proxy-auto-detect"],
        vec!["--host-resolver-rules=MAP a 127.0.0.1"],
        vec!["--no-first-run", "--ignore-certificate-errors"],
        vec!["-ignore-certificate-errors"],
        vec!["-proxy-server=http://127.0.0.1:9"],
        vec!["-host-resolver-rules=MAP a 127.0.0.1"],
    ] {
        state.settings.set(Key::Args, json!(args));
        let refused = state.raw_launch_bypass();
        assert!(refused.is_some(), "{args:?} is refused");
    }
    for args in [
        vec!["--no-first-run"],
        vec!["--window-size=1280,720"],
        vec!["--disable-gpu"],
    ] {
        state.settings.set(Key::Args, json!(args));
        assert!(state.raw_launch_bypass().is_none(), "{args:?} is allowed");
    }
}

/// The response-stage address check needs the Network domain, which the
/// worker controls never enable, so a joined service worker gets it first.
#[tokio::test]
async fn a_service_worker_during_a_join_enables_network_before_fetch() {
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let target = setup_test_target("T-SW", "service_worker");
    let outcome = setup_auto_attached_session(
        &client,
        "S-SW",
        Some(&target),
        true,
        None,
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Resumed);
    let seen = seen.lock().unwrap().clone();
    let index = |method: &str| {
        seen.iter()
            .position(|(what, _)| what.starts_with(method))
            .unwrap_or_else(|| panic!("{method} was never sent: {seen:?}"))
    };
    assert!(
        index("Network.enable@S-SW") < index("Fetch.enable@S-SW"),
        "Network.enable must come before Fetch.enable: {seen:?}"
    );
}

/// Without a retained handle the kill can never be confirmed, so close keeps
/// the guard and refuses instead of clearing it.
#[tokio::test]
async fn a_quarantine_without_a_handle_keeps_the_guard_through_close() {
    let mut state = DaemonState::new();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard.begin_teardown().await;
    *state.poppy_guard.write().await = Some(guard.clone());
    state.poppy_quarantine_error = Some("the process handle was lost".to_string());

    let resp = execute_command(
        &json!({ "id": "1", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_eq!(resp["code"], json!("browser_quarantine"), "{resp}");

    let error = handle_close(&mut state).await.unwrap_err();
    assert!(error.contains("still unconfirmed"), "{error}");
    assert!(error.contains("the process handle was lost"), "{error}");
    assert_eq!(guard.phase(), crate::native::poppy::GuardPhase::TearingDown);
    assert!(
        state.poppy_guard.read().await.is_some(),
        "close must not clear the guard while death is unconfirmed"
    );
}

/// A dedicated or shared worker that attaches during a join cannot be held to
/// the join's request rules, so it stays paused. A service worker can, so it
/// still resumes.
#[tokio::test]
async fn a_worker_during_a_join_stays_paused_and_never_runs() {
    for target_type in ["worker", "shared_worker"] {
        let (url, seen) = spawn_recording_cdp_server(&[]).await;
        let client = CdpClient::connect(&url).await.unwrap();
        let guard = crate::native::poppy::JoinGuard::for_test("s1");
        let target = setup_test_target("T-WORKER", target_type);
        let outcome = setup_auto_attached_session(
            &client,
            "S-WORKER",
            Some(&target),
            true,
            None,
            false,
            Some(&guard),
        )
        .await;
        assert_eq!(outcome, AutoAttachedSetup::Held, "{target_type}");
        assert!(
            guard.blocked().is_some(),
            "{target_type}: held unguardable target must block the join"
        );
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.is_empty(),
            "{target_type}: an uncontrolled target is never prepared or resumed: {seen:?}"
        );
    }

    // An attachment without target metadata is also held and blocks the join.
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let outcome =
        setup_auto_attached_session(&client, "S-UNKNOWN", None, true, None, false, Some(&guard))
            .await;
    assert_eq!(outcome, AutoAttachedSetup::Held);
    assert!(guard.blocked().is_some());
    assert!(seen.lock().unwrap().is_empty());

    // `other` targets (NoStatePrefetch from `<link rel="prerender">`) get
    // Network.enable + Fetch.enable before resume so forbidden URLs fail
    // closed through the Fetch guard.
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let target = setup_test_target("T-OTHER", "other");
    let outcome = setup_auto_attached_session(
        &client,
        "S-OTHER",
        Some(&target),
        true,
        None,
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Resumed);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|(m, _)| m.starts_with("Runtime.runIfWaitingForDebugger"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("other target should resume after Fetch.enable");
    let methods: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    let fetch_pos = methods
        .iter()
        .position(|m| m.starts_with("Fetch.enable"))
        .expect("Fetch.enable must run on other target");
    let resume_pos = methods
        .iter()
        .position(|m| m.starts_with("Runtime.runIfWaitingForDebugger"))
        .expect("resume must follow Fetch.enable");
    assert!(fetch_pos < resume_pos, "{methods:?}");
    assert!(guard.is_blocked_other_session("S-OTHER"));

    // If Fetch.enable fails on an `other` target (even when it attached
    // already running), the join fails closed instead of only logging.
    let (url, _seen) = spawn_recording_cdp_server(&["Fetch.enable"]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let target = setup_test_target("T-OTHER-FAIL", "other");
    let outcome = setup_auto_attached_session(
        &client,
        "S-OTHER-FAIL",
        Some(&target),
        false,
        None,
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Failed);
    assert!(
        guard.blocked().is_some(),
        "failed Fetch.enable on an other target must block the join"
    );

    // A service worker answers Fetch, so the join can keep it running.
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let target = setup_test_target("T-SW", "service_worker");
    let outcome = setup_auto_attached_session(
        &client,
        "S-SW",
        Some(&target),
        true,
        None,
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Resumed);
    // The resume is fire-and-forget, so wait for the endpoint to read it.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|(what, _)| what.starts_with("Runtime.runIfWaitingForDebugger"))
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a service worker is resumed");
}

/// The landing page runs without the script guard, so a worker it starts is
/// only held paused and resumes after the join, never failing it.
#[tokio::test]
async fn a_landing_worker_is_deferred_instead_of_failing_the_join() {
    for target_type in ["worker", "shared_worker"] {
        let (url, seen) = spawn_recording_cdp_server(&[]).await;
        let client = CdpClient::connect(&url).await.unwrap();
        let guard = crate::native::poppy::JoinGuard::for_test("s1");
        guard.set_landing_for_test(crate::native::poppy::LandingState::Unguarded);
        let target = setup_test_target("T-W", target_type);
        let outcome = setup_auto_attached_session(
            &client,
            "S-W",
            Some(&target),
            true,
            None,
            false,
            Some(&guard),
        )
        .await;
        assert_eq!(outcome, AutoAttachedSetup::Held, "{target_type}");
        assert!(
            guard.blocked().is_none(),
            "{target_type}: a landing worker must not fail the join"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "{target_type}: a deferred worker is left paused: {:?}",
            seen.lock().unwrap()
        );
        let deferred = guard.take_deferred_workers();
        assert_eq!(deferred.len(), 1, "{target_type}");
        assert_eq!(deferred[0].0, "S-W");
        assert_eq!(deferred[0].1.target_type, target_type);
        assert_eq!(guard.deferred_worker_count(), 0);
    }
}

/// Deferral only applies to the unguarded landing page; a worker started
/// before the landing, or one that attached already running, still fails.
#[tokio::test]
async fn a_worker_still_fails_the_join_before_the_landing_or_when_already_running() {
    let (url, _seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    let target = setup_test_target("T-W", "worker");
    let outcome = setup_auto_attached_session(
        &client,
        "S-W",
        Some(&target),
        true,
        None,
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Held);
    assert!(guard.blocked().is_some());
    assert_eq!(guard.deferred_worker_count(), 0);

    let (url, _seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard.set_landing_for_test(crate::native::poppy::LandingState::Unguarded);
    let target = setup_test_target("T-W", "worker");
    let outcome = setup_auto_attached_session(
        &client,
        "S-W",
        Some(&target),
        false,
        None,
        false,
        Some(&guard),
    )
    .await;
    assert_eq!(outcome, AutoAttachedSetup::Held);
    assert!(guard.blocked().is_some());
    assert_eq!(guard.deferred_worker_count(), 0);
}

fn landing_response_params() -> Value {
    json!({
        "frameId": "F1",
        "resourceType": "Document",
        "request": { "url": "https://example.com/done" },
        "responseStatusCode": 200,
    })
}

/// The landing document is unguarded exactly once, with the script removed
/// before its response is continued and the WebSocket block lifted after.
#[tokio::test]
async fn maybe_unguard_landing_withdraws_the_script_then_the_ws_block_once() {
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard
        .install_session_guard(&client, "s1", false)
        .await
        .unwrap();
    guard.arm_landing("s1", "F1", "https://example.com/join");
    seen.lock().unwrap().clear();

    let params = landing_response_params();
    guard.maybe_unguard_landing(&client, "s1", &params).await;
    // Mirrors the production response-stage caller: a synchronous
    // Fetch.continueRequest on the same session acts as a FIFO barrier so
    // the mock has processed both queued writes in order before we assert.
    client
        .send_command(
            "Fetch.continueRequest",
            Some(json!({ "requestId": "req-1" })),
            Some("s1"),
        )
        .await
        .unwrap();
    assert_eq!(
        guard.landing_state(),
        crate::native::poppy::LandingState::Unguarded
    );
    let sent = seen.lock().unwrap().clone();
    let methods: Vec<String> = sent.iter().map(|(method, _)| method.clone()).collect();
    assert_eq!(
        methods,
        vec![
            "Page.removeScriptToEvaluateOnNewDocument@s1".to_string(),
            "Network.setBlockedURLs@s1".to_string(),
            "Fetch.continueRequest@s1".to_string(),
        ]
    );
    assert_eq!(sent[1].1, json!({ "urls": [] }));

    seen.lock().unwrap().clear();
    guard.maybe_unguard_landing(&client, "s1", &params).await;
    client
        .send_command(
            "Fetch.continueRequest",
            Some(json!({ "requestId": "req-2" })),
            Some("s1"),
        )
        .await
        .unwrap();
    let second: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(method, _)| method.clone())
        .collect();
    assert_eq!(
        second,
        vec!["Fetch.continueRequest@s1".to_string()],
        "a second landing response sends no guard-removal commands"
    );
}

/// A join that is already tearing down never withdraws the guard.
#[tokio::test]
async fn unguard_landing_sends_nothing_while_tearing_down() {
    let (url, seen) = spawn_recording_cdp_server(&[]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    let guard = crate::native::poppy::JoinGuard::for_test("s1");
    guard
        .install_session_guard(&client, "s1", false)
        .await
        .unwrap();
    guard.arm_landing("s1", "F1", "https://example.com/join");
    guard.begin_teardown().await;
    seen.lock().unwrap().clear();

    guard
        .maybe_unguard_landing(&client, "s1", &landing_response_params())
        .await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "teardown must keep the guard in place"
    );
    assert!(
        matches!(
            guard.landing_state(),
            crate::native::poppy::LandingState::Armed { .. }
        ),
        "teardown must keep the landing armed"
    );
}

#[tokio::test]
async fn begin_teardown_waits_for_an_in_flight_setup() {
    let (url, seen, open) = spawn_held_cdp_server().await;
    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let guard = crate::native::poppy::JoinGuard::for_test("s1");

    let setup_guard = guard.clone();
    let setup_client = client.clone();
    let setup = tokio::spawn(async move {
        let target = setup_test_target("T-LIVE", "page");
        setup_auto_attached_session(
            &setup_client,
            "S-LIVE",
            Some(&target),
            true,
            None,
            false,
            Some(&setup_guard),
        )
        .await
    });
    // The setup holds the join gate while the endpoint stalls its replies.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let teardown_guard = guard.clone();
    let teardown = tokio::spawn(async move { teardown_guard.begin_teardown().await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !teardown.is_finished(),
        "teardown must wait for the in-flight setup to finish"
    );

    open.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(setup.await.unwrap(), AutoAttachedSetup::Resumed);
    teardown.await.unwrap();

    assert_eq!(
        guard.phase(),
        crate::native::poppy::GuardPhase::TearingDown,
        "teardown wins once the setup is done"
    );
    // The resume is fire-and-forget, so wait for the endpoint to read it.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|what| what.starts_with("Runtime.runIfWaitingForDebugger"))
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the setup resumed its target before teardown began");
}
