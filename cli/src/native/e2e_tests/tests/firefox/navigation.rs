use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_history_step,
    firefox_open, firefox_processes_using, firefox_test_environment, firefox_title, launch_firefox,
    required_firefox_binary,
};

/// History and reload report the document they land on, like Chrome's handlers.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_history_and_reload_land_on_the_traversed_document() {
    required_firefox_binary();
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    _env.set("HOME", home.path().to_str().unwrap());
    let fixture = firefox_fixture().await;
    let first = format!("{}history/a", fixture.url);
    let second = format!("{}history/b", fixture.url);
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    for action in ["back", "forward"] {
        firefox_history_step(&mut state, action, "about:blank").await;
    }

    firefox_open(&mut state, &first).await;
    firefox_eval(&mut state, "window.__doc = 'a'; true").await;
    firefox_open(&mut state, &second).await;
    firefox_eval(&mut state, "window.__doc = 'b'; true").await;
    firefox_history_step(&mut state, "back", &first).await;
    assert_eq!(
        firefox_eval(
            &mut state,
            "window.__doc === 'a' && window.__historyPageshow === true"
        )
        .await,
        json!(true)
    );
    firefox_history_step(&mut state, "forward", &second).await;
    assert_eq!(firefox_eval(&mut state, "window.__doc").await, json!("b"));

    firefox_history_step(&mut state, "reload", &second).await;
    assert_eq!(
        firefox_eval(&mut state, "typeof window.__doc === 'undefined'").await,
        json!(true)
    );
    firefox_eval(
        &mut state,
        "window.__doc = 'same'; history.pushState({ step: 1 }, ''); history.pushState({ step: 2 }, ''); true",
    )
    .await;
    firefox_history_step(&mut state, "back", &second).await;
    assert_eq!(
        firefox_eval(
            &mut state,
            "[history.state && history.state.step, window.__doc]"
        )
        .await,
        json!([1, "same"])
    );
    firefox_history_step(&mut state, "back", &second).await;
    assert_eq!(
        firefox_eval(&mut state, "[history.state, window.__doc]").await,
        json!([null, "same"])
    );
    for step in [1, 2] {
        firefox_history_step(&mut state, "forward", &second).await;
        assert_eq!(
            firefox_eval(&mut state, "history.state.step").await,
            json!(step)
        );
    }
    firefox_history_step(&mut state, "forward", &second).await;
    assert_eq!(
        firefox_eval(&mut state, "history.state.step").await,
        json!(2)
    );

    let slow = format!("{}slow", fixture.url);
    firefox_open(&mut state, &slow).await;
    firefox_eval(&mut state, "window.__doc = 'slow'; true").await;
    firefox_open(&mut state, &second).await;
    let started = tokio::time::Instant::now();
    let back = firefox_command(&mut state, json!({ "id": "back", "action": "back" })).await;
    let elapsed = started.elapsed();
    assert_success(&back);
    assert_eq!(get_data(&back)["url"], slow);
    assert!(
        elapsed >= tokio::time::Duration::from_millis(900),
        "{elapsed:?}"
    );
    assert_eq!(
        firefox_eval(&mut state, "typeof window.__doc === 'undefined'").await,
        json!(true)
    );

    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_read_active_page() {
    required_firefox_binary();
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    _env.set("HOME", home.path().to_str().unwrap());
    _env.remove("AGENT_BROWSER_ENCRYPTION_KEY");
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "document.body.innerHTML = '<h1>Active page read marker</h1>'",
    )
    .await;
    let resp = firefox_command(&mut state, json!({ "id": "read", "action": "read" })).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["finalUrl"], fixture.url);
    assert_eq!(get_data(&resp)["source"], "active-tab-html");
    assert!(get_data(&resp)["content"]
        .as_str()
        .unwrap()
        .contains("Active page read marker"));
    firefox_close(&mut state).await;
}

/// PR1: open, title, evaluate, Chrome-only error, and close leaves no process or profile.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_smoke() {
    required_firefox_binary();
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    _env.set("HOME", home.path().to_str().unwrap());
    _env.remove("AGENT_BROWSER_ENCRYPTION_KEY");
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({ "userAgent": "AgentBrowserTest/2.0" })).await;
    assert!(
        firefox_processes_using(tmp.path()),
        "Firefox verification must own a Firefox process with a profile under the temp dir"
    );
    firefox_open(&mut state, &fixture.url).await;
    assert_eq!(firefox_title(&mut state).await, "Firefox adapter probe");
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));
    assert_eq!(
        firefox_eval(&mut state, "navigator.userAgent").await,
        json!("AgentBrowserTest/2.0")
    );
    let resp = firefox_command(&mut state, json!({ "id": "t", "action": "trace_start" })).await;
    assert_eq!(resp["success"], false, "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .is_some_and(|error| error.contains("Chrome")),
        "{resp}"
    );
    for (script, token) in [
        ("undefined", "undefined"),
        ("NaN", "NaN"),
        ("Infinity", "Infinity"),
        ("-Infinity", "-Infinity"),
        ("-0", "-0"),
        ("10n", "10n"),
    ] {
        let resp = firefox_command(
            &mut state,
            json!({ "id": "eval", "action": "evaluate", "script": script }),
        )
        .await;
        assert_success(&resp);
        assert_eq!(get_data(&resp)["result"], Value::Null, "{script}");
        assert_eq!(get_data(&resp)["unserializable"], token, "{script}");
    }
    firefox_eval(
        &mut state,
        "setTimeout(() => { document.body.innerHTML = '<p id=ready>Done</p>'; }, 300); 0",
    )
    .await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "w", "action": "wait", "function": "document.querySelector('#ready').textContent === 'Done'", "timeout": 5000 }),
    )
    .await;
    assert_success(&resp);
    firefox_eval(
        &mut state,
        "document.body.innerHTML = '<h1>Active page read marker</h1>'",
    )
    .await;
    let resp = firefox_command(&mut state, json!({ "id": "read", "action": "read" })).await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["finalUrl"], fixture.url);
    assert_eq!(get_data(&resp)["source"], "active-tab-html");
    assert!(get_data(&resp)["content"]
        .as_str()
        .unwrap()
        .contains("Active page read marker"));
    let resp = firefox_command(
        &mut state,
        json!({ "id": "l", "action": "launch", "headless": true, "engine": "firefox", "initScripts": ["x.js"] }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .is_some_and(|e| e.contains("--init-script")),
        "{resp}"
    );
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(&mut state, "localStorage.setItem('visited', 'from-a')").await;
    let saved_path = {
        let ff = state.bidi.as_mut().unwrap();
        let path = crate::native::bidi::storage::save_auto_state(ff, "firefox-smoke", "autosave")
            .await
            .unwrap();
        let block = "Object.defineProperty(window,'localStorage',{get(){throw 0}})";
        ff.eval(block).await.unwrap();
        crate::native::bidi::storage::save_auto_state(ff, "firefox-smoke", "autosave")
            .await
            .unwrap();
        path
    };
    firefox_open(&mut state, &fixture.other).await;
    let ff = state.bidi.as_mut().unwrap();
    let first_path = crate::native::bidi::storage::save_auto_state(ff, "firefox-first", "autosave")
        .await
        .unwrap();
    let first: Value =
        serde_json::from_str(&std::fs::read_to_string(&first_path).unwrap()).unwrap();
    assert!(first["origins"]
        .as_array()
        .unwrap()
        .iter()
        .any(|origin| origin["localStorage"] == json!([{"name": "visited", "value": "from-a"}])));
    crate::native::bidi::storage::save_auto_state(ff, "firefox-smoke", "autosave")
        .await
        .unwrap();
    let state_data: Value =
        serde_json::from_str(&std::fs::read_to_string(&saved_path).unwrap()).unwrap();
    assert!(state_data["origins"]
        .as_array()
        .unwrap()
        .iter()
        .any(|origin| origin["localStorage"] == json!([{"name": "visited", "value": "from-a"}])));
    let current = firefox_command(&mut state, json!({"id": "url", "action": "url"})).await;
    assert_eq!(
        url::Url::parse(get_data(&current)["url"].as_str().unwrap()).unwrap(),
        url::Url::parse(&fixture.other).unwrap()
    );
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(&mut state, "localStorage.clear()").await;
    firefox_open(&mut state, &fixture.other).await;
    let saved = firefox_command(
        &mut state,
        json!({ "id": "save-b", "action": "state_save", "path": saved_path }),
    )
    .await;
    assert_success(&saved);
    let state_data: Value =
        serde_json::from_str(&std::fs::read_to_string(&saved_path).unwrap()).unwrap();
    assert_eq!(state_data["origins"], json!([]));
    firefox_close(&mut state).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    assert!(
        !firefox_processes_using(tmp.path()),
        "close must leave no Firefox process"
    );
    assert_eq!(
        std::fs::read_dir(tmp.path()).unwrap().count(),
        0,
        "close must remove the temp profile"
    );
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_review_session_page_count() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    for (expected, action) in [(1, Some("tab_new")), (2, Some("tab_close")), (1, None)] {
        let info = firefox_command(&mut state, json!({"id":"info", "action":"session_info"})).await;
        assert_success(&info);
        assert_eq!(get_data(&info)["browserLaunched"], true);
        assert_eq!(get_data(&info)["pageCount"], expected, "{info}");
        if let Some(action) = action {
            let result = firefox_command(&mut state, json!({"id":"tab", "action":action})).await;
            assert_success(&result);
        }
    }
    firefox_close(&mut state).await;
}
