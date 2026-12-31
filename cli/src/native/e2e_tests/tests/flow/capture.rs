use serde_json::{json, Value};

use crate::native::actions::DaemonState;
use crate::test_utils::EnvGuard;

use super::super::super::{assert_success, exec, start_standalone_chrome};
use super::super::snapshot_ref;
use super::flow_fixture;

#[tokio::test]
#[ignore]
async fn e2e_flow_capture_save_run_and_guards() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
    ]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("f{}", n));
        cmd
    }

    let launch = run(
        &mut n,
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
    );
    assert_success(&exec(&launch, &mut state).await);
    assert!(state.flow.active());
    // Turning capture on for a session that has none relaunches it with capture.
    let mut plain = DaemonState::new();
    assert_success(
        &exec(
            &json!({ "id": "p1", "action": "launch", "headless": true }),
            &mut plain,
        )
        .await,
    );
    assert!(!plain.flow.active());
    let plain_pid = plain
        .browser
        .as_ref()
        .expect("a launched browser")
        .process_id()
        .expect("an owned Chrome");
    let late = exec(
        &json!({ "id": "p2", "action": "launch", "headless": true, "capture": ["flow"] }),
        &mut plain,
    )
    .await;
    assert_success(&late);
    // Turning capture on for a running session starts it in place: the same
    // browser keeps running.
    assert_eq!(
        late["data"]["lifecycle"]["relaunchedBrowser"], false,
        "{late}"
    );
    assert_eq!(
        plain.browser.as_ref().expect("browser").process_id(),
        Some(plain_pid),
        "the browser must not relaunch"
    );
    assert!(plain.flow.active());
    let _ = exec(&json!({ "id": "p3", "action": "close" }), &mut plain).await;

    let first = exec(
        &run(
            &mut n,
            json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        ),
        &mut state,
    )
    .await;
    assert_success(&first);
    assert_eq!(first["recorded"]["seq"], 1);
    for (action, selector, value) in [
        ("fill", "#email", Some("ana@example.com")),
        ("fill", "#code", Some("482913")),
        ("click", "#login", None),
        ("click", "#session", None),
        ("click", "#add", None),
        ("click", "#cartadd", None),
        ("click", "#pw", None),
    ] {
        let mut cmd = json!({ "action": action, "selector": selector });
        if let Some(v) = value {
            cmd["value"] = json!(v);
        }
        let resp = fx.run_settled(&mut state, &run(&mut n, cmd)).await;
        assert_success(&resp);
    }
    let typed = exec(
        &run(
            &mut n,
            json!({ "action": "keyboard", "subaction": "type", "text": "s3cret!" }),
        ),
        &mut state,
    )
    .await;
    assert_success(&typed);

    let failed = exec(
        &run(
            &mut n,
            json!({ "action": "click", "selector": "#missing", "timeout": 500 }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(failed["success"], false);
    assert!(
        failed["recorded"]["seq"].is_u64(),
        "failed commands are recorded: {failed}"
    );

    let steps = exec(&run(&mut n, json!({ "action": "flow_steps" })), &mut state).await;
    assert_success(&steps);
    assert_eq!(steps["data"]["steps"].as_array().unwrap().len(), 10);
    assert_eq!(steps["data"]["steps"][9]["ok"], false);

    // Save the first flow without the failed step, keep recording.
    let saved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "cart", "to": 9, "description": "Add to cart" }),
        ),
        &mut state,
    )
    .await;
    assert_success(&saved);
    assert_eq!(saved["data"]["from"], 1);
    assert_eq!(saved["data"]["to"], 9);
    assert!(state.flow.active(), "save keeps the capture running");
    // The flow answers with the cart write, picked by request id.
    let add_id = saved["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"].as_str().unwrap().ends_with("/api/cart"))
        .and_then(|r| r["id"].as_str())
        .unwrap()
        .to_string();
    let resaved = exec(
        &run(
            &mut n,
            json!({ "action": "flow_save", "name": "cart", "from": 1, "to": 9, "output": add_id }),
        ),
        &mut state,
    )
    .await;
    assert_success(&resaved);
    assert_eq!(resaved["data"]["output"], add_id.as_str());
    let writes = saved["data"]["writes"].as_array().unwrap();
    assert!(writes.iter().any(|w| w["method"] == "POST"
        && w["url"].as_str().unwrap().ends_with("/api/cart")
        && w["kind"] == "explicit"));
    assert!(writes
        .iter()
        .any(|w| w["method"] == "POST" && w["url"].as_str().unwrap().ends_with("/login")));
    assert!(writes.iter().any(|w| w["method"] == "GET"
        && w["url"].as_str().unwrap().contains("/cart/remove?id=7")
        && w["kind"] == "suspected"));

    // A second flow in the same session, from the step after the first save.
    for selector in ["#items", "#gql"] {
        let resp = fx
            .run_settled(
                &mut state,
                &run(&mut n, json!({ "action": "click", "selector": selector })),
            )
            .await;
        assert_success(&resp);
    }
    let saved2 = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "browse" })),
        &mut state,
    )
    .await;
    assert_success(&saved2);
    assert_eq!(saved2["data"]["from"], 10);
    assert_eq!(
        saved2["data"]["writes"],
        json!([]),
        "a GraphQL query and a data GET are reads: {}",
        saved2["data"]
    );

    // Files: no typed secret, the email is a param, the CSRF value is a reference.
    let cart_path = dir.path().join("127.0.0.1").join("cart.json");
    let cart_text = std::fs::read_to_string(&cart_path).unwrap();
    assert!(!cart_text.contains("482913"));
    assert!(
        !cart_text.contains("s3cret!"),
        "keyboard text into a password field is redacted"
    );
    assert!(
        !cart_text.contains("ana@example.com"),
        "typed values are not stored as examples"
    );
    assert!(cart_text.contains(r#""source": "typed""#));
    assert!(cart_text.contains("{{email}}"));
    assert!(cart_text.contains("<redacted>"));
    assert!(dir.path().join("127.0.0.1").join("browse.json").exists());

    // Runs: a read flow needs no confirmation; a write flow asks first.
    let browse = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "browse", "params": {} }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(browse["data"]["ok"], true, "{browse}");
    let ask = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "cart", "params": { "email": "ana@example.com" } }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(ask["data"]["confirmation_required"], true, "{ask}");
    assert!(ask["data"]["action"]
        .as_str()
        .unwrap()
        .starts_with("flow_write:"));

    let posts_before = fx.hits("POST /api/cart");
    let sent = exec(
        &run(
            &mut n,
            json!({ "action": "flow_run", "name": "cart", "params": { "email": "ana@example.com" }, "allowWrite": "all" }),
        ),
        &mut state,
    )
    .await;
    assert_eq!(sent["data"]["ok"], true, "{sent}");
    assert_eq!(
        fx.hits("POST /api/cart"),
        posts_before + 1,
        "the write is sent once: {sent}\n{:#?}",
        fx.log.lock().unwrap()
    );

    // An edited flow cannot reach another host, directly or by redirect.
    let browse_path = dir.path().join("127.0.0.1").join("browse.json");
    let original = std::fs::read_to_string(&browse_path).unwrap();
    let other_hits = fx.hits("other ");
    for target in [format!("{}/data", fx.other), format!("{}/go", fx.site)] {
        let mut flow: Value = serde_json::from_str(&original).unwrap();
        let at = flow["steps"]
            .as_array()
            .unwrap()
            .iter()
            .position(|s| !s["requests"].as_array().unwrap().is_empty())
            .unwrap();
        flow["steps"][at]["requests"][0]["url"] = json!(target);
        flow["steps"][at]["requests"][0]["tier"] = json!("http");
        std::fs::write(&browse_path, serde_json::to_string(&flow).unwrap()).unwrap();
        let resp = exec(
            &run(
                &mut n,
                json!({ "action": "flow_run", "name": "browse", "params": {} }),
            ),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], false, "{target}: {resp}");
        if target.starts_with(&fx.other) {
            assert!(
                resp["error"]
                    .as_str()
                    .unwrap()
                    .contains("outside the hosts"),
                "{resp}"
            );
        }
    }
    assert_eq!(
        fx.hits("other "),
        other_hits,
        "no request reached the other host"
    );

    // Runs are not recorded, and close reports nothing unsaved after the last save.
    let steps = exec(&run(&mut n, json!({ "action": "flow_steps" })), &mut state).await;
    assert_eq!(steps["data"]["steps"].as_array().unwrap().len(), 12);
    let closed = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
    assert_success(&closed);
    assert!(closed["data"].get("unsaved").is_none(), "{closed}");
}

#[tokio::test]
#[ignore]
async fn e2e_flow_capture_in_place_local() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
        "AGENT_BROWSER_SESSION",
    ]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    guard.set("AGENT_BROWSER_SESSION", "e2e-flow-capture-in-place-local");
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;

    let launch =
        json!({ "id": "1", "action": "launch", "headless": true, "args": ["--no-sandbox"] });
    assert_success(&exec(&launch, &mut state).await);
    let pid = state
        .browser
        .as_ref()
        .expect("a launched browser")
        .process_id()
        .expect("an owned Chrome");
    assert_success(
        &exec(
            &json!({ "id": "2", "action": "navigate", "url": format!("{}/", fx.site) }),
            &mut state,
        )
        .await,
    );
    assert_success(&exec(&json!({ "id": "3", "action": "snapshot" }), &mut state).await);
    let target = state
        .browser
        .as_ref()
        .expect("browser")
        .active_target_id()
        .expect("an active tab")
        .to_string();
    assert!(!state.flow.active());

    // Enabling capture on the running session starts it in place: same PID,
    // same target.
    let capture = exec(
        &json!({
            "id": "4",
            "action": "click",
            "selector": "#session",
            "settings": { "capture": ["flow"] },
        }),
        &mut state,
    )
    .await;
    assert_success(&capture);
    assert_eq!(
        state.browser.as_ref().expect("browser").process_id(),
        Some(pid),
        "capture must not relaunch the local browser"
    );
    assert_eq!(
        state
            .browser
            .as_ref()
            .expect("browser")
            .active_target_id()
            .expect("an active tab"),
        target,
        "capture must not reattach to another tab"
    );
    assert!(state.flow.active());
    assert!(state.settings.captures_flow());
    assert_eq!(
        capture["recorded"]["seq"], 1,
        "the command that enabled capture is its first step: {capture}"
    );

    // The next command is recorded too, and a save starts at the open page.
    let step = fx
        .run_settled(
            &mut state,
            &json!({ "id": "5", "action": "click", "selector": "#login" }),
        )
        .await;
    assert_success(&step);
    assert_eq!(step["recorded"]["seq"], 2, "{step}");
    let steps = exec(&json!({ "id": "6", "action": "flow_steps" }), &mut state).await;
    assert_eq!(
        steps["data"]["steps"].as_array().unwrap().len(),
        2,
        "{steps}"
    );
    let saved = exec(
        &json!({ "id": "7", "action": "flow_save", "name": "inplace" }),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let flow_path = dir.path().join("127.0.0.1").join("inplace.json");
    let flow: Value = serde_json::from_str(&std::fs::read_to_string(&flow_path).unwrap()).unwrap();
    assert_eq!(
        flow["startUrl"],
        json!(format!("{}/", fx.site)),
        "a save with no navigate step starts at the page capture began on"
    );
    let _ = exec(&json!({ "id": "8", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_capture_in_place_attached_cdp() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_SESSION_NAME",
        "AGENT_BROWSER_SESSION",
    ]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    guard.set(
        "AGENT_BROWSER_SESSION",
        "e2e-flow-capture-in-place-attached",
    );
    for key in [
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_SESSION_NAME",
    ] {
        guard.remove(key);
    }
    let mut chrome = start_standalone_chrome().await;
    let ws_url = chrome.ws_url.clone();

    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "launch", "cdpUrl": ws_url }),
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
    let target = state
        .browser
        .as_ref()
        .expect("attached browser")
        .active_target_id()
        .expect("an active tab")
        .to_string();
    let session = state
        .browser
        .as_ref()
        .expect("attached browser")
        .active_session_id()
        .expect("an active CDP session")
        .to_string();
    assert!(!state.flow.active());

    // #2854: enabling capture on an attached session must not reconnect.
    let capture = exec(
        &json!({
            "id": "3",
            "action": "click",
            "selector": "#session",
            "settings": { "capture": ["flow"] },
        }),
        &mut state,
    )
    .await;
    assert_success(&capture);
    assert_eq!(
        chrome.child.try_wait().unwrap(),
        None,
        "the attached Chrome must stay alive"
    );
    assert_eq!(
        state
            .browser
            .as_ref()
            .expect("attached browser")
            .active_target_id()
            .expect("an active tab"),
        target,
        "capture must not reattach to another tab"
    );
    assert_eq!(
        state
            .browser
            .as_ref()
            .expect("attached browser")
            .active_session_id()
            .expect("an active CDP session"),
        session,
        "capture must not reattach to another CDP session"
    );
    assert!(
        !state
            .browser
            .as_ref()
            .expect("attached browser")
            .owns_browser(),
        "the browser must stay the one it attached to"
    );
    assert!(state.flow.active());
    assert!(state.settings.captures_flow());
    assert_eq!(
        capture["recorded"]["seq"], 1,
        "the command that enabled capture is its first step: {capture}"
    );

    let step = fx
        .run_settled(
            &mut state,
            &json!({ "id": "4", "action": "click", "selector": "#login" }),
        )
        .await;
    assert_success(&step);
    let steps = exec(&json!({ "id": "5", "action": "flow_steps" }), &mut state).await;
    assert_eq!(
        steps["data"]["steps"].as_array().unwrap().len(),
        2,
        "{steps}"
    );
    let saved = exec(
        &json!({ "id": "6", "action": "flow_save", "name": "attached" }),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let flow_path = dir.path().join("127.0.0.1").join("attached.json");
    let flow: Value = serde_json::from_str(&std::fs::read_to_string(&flow_path).unwrap()).unwrap();
    assert_eq!(flow["startUrl"], json!(format!("{}/", fx.site)));
    let _ = exec(&json!({ "id": "7", "action": "close" }), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_capture_records_the_enabling_command() {
    let fx = flow_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_FLOWS_DIR",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
        "AGENT_BROWSER_SESSION",
    ]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    guard.set("AGENT_BROWSER_SESSION", "e2e-flow-capture-enabling-fill");
    guard.remove("AGENT_BROWSER_ACTION_POLICY");
    guard.remove("AGENT_BROWSER_CONFIRM_ACTIONS");

    // The fill that enables capture is step 1, and its password is tracked and
    // never reaches the saved flow.
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "1", "action": "launch", "headless": true, "args": ["--no-sandbox"] }),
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
    assert!(!state.flow.active());
    let fill = exec(
        &json!({
            "id": "3",
            "action": "fill",
            "selector": "#pw",
            "value": "s3cr3t",
            "settings": { "capture": ["flow"] },
        }),
        &mut state,
    )
    .await;
    assert_success(&fill);
    assert_eq!(fill["recorded"]["seq"], 1, "{fill}");
    assert!(state.flow.active());
    let click = fx
        .run_settled(
            &mut state,
            &json!({ "id": "4", "action": "click", "selector": "#flaky" }),
        )
        .await;
    assert_success(&click);
    assert_eq!(click["recorded"]["seq"], 2, "{click}");
    let steps = exec(&json!({ "id": "5", "action": "flow_steps" }), &mut state).await;
    assert_success(&steps);
    assert!(
        steps["data"]["steps"][0]["command"]
            .as_str()
            .is_some_and(|command| command.starts_with("fill")),
        "{steps}"
    );
    let saved = exec(
        &json!({ "id": "6", "action": "flow_save", "name": "enabling-fill" }),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let flow_text =
        std::fs::read_to_string(dir.path().join("127.0.0.1").join("enabling-fill.json"))
            .expect("the saved flow");
    assert!(
        !flow_text.contains("s3cr3t"),
        "the typed secret must never be saved: {flow_text}"
    );
    assert!(flow_text.contains("<redacted>"), "{flow_text}");
    let _ = exec(&json!({ "id": "7", "action": "close" }), &mut state).await;

    // A click that enables capture is recorded as step 1, ref and all.
    guard.set("AGENT_BROWSER_SESSION", "e2e-flow-capture-enabling-click");
    let mut state = DaemonState::new();
    state.policy = None;
    state.confirm_actions = None;
    assert_success(
        &exec(
            &json!({ "id": "9", "action": "launch", "headless": true, "args": ["--no-sandbox"] }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &exec(
            &json!({ "id": "10", "action": "navigate", "url": format!("{}/", fx.site) }),
            &mut state,
        )
        .await,
    );
    let snap = exec(&json!({ "id": "11", "action": "snapshot" }), &mut state).await;
    assert_success(&snap);
    let login = snapshot_ref(&snap, "\"Login\"");
    assert!(!state.flow.active());
    let click = fx
        .run_settled(
            &mut state,
            &json!({
                "id": "12",
                "action": "click",
                "selector": login,
                "settings": { "capture": ["flow"] },
            }),
        )
        .await;
    assert_success(&click);
    assert_eq!(click["recorded"]["seq"], 1, "{click}");
    let steps = exec(&json!({ "id": "13", "action": "flow_steps" }), &mut state).await;
    assert_success(&steps);
    assert_eq!(
        steps["data"]["steps"].as_array().unwrap().len(),
        1,
        "{steps}"
    );
    assert!(
        steps["data"]["steps"][0]["command"]
            .as_str()
            .is_some_and(|command| command.starts_with("click")),
        "{steps}"
    );
    let saved = exec(
        &json!({ "id": "14", "action": "flow_save", "name": "enabling-click" }),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let _ = exec(&json!({ "id": "15", "action": "close" }), &mut state).await;
}
