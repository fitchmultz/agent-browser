use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    available_port, firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture,
    firefox_open, firefox_ref, firefox_switch_to_title, firefox_tab_list, firefox_test_environment,
    firefox_title, required_firefox_binary, start_running_firefox,
};

/// Attaching over WebDriver BiDi uses the running Firefox, keeps refs and snapshots working, and never owns the process.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_attach_to_running_firefox() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let forms_url = format!("{}forms.html", fixture.url);
    let mut firefox = start_running_firefox(&[&fixture.url, &forms_url]);
    let mut state = DaemonState::new();

    let target = format!("http://127.0.0.1:{}", firefox.bidi_port);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.engine, "firefox");

    for _ in 0..100 {
        let tabs = firefox_tab_list(&mut state).await;
        let titles: Vec<&str> = tabs
            .iter()
            .filter_map(|tab| tab["title"].as_str())
            .collect();
        if ["Firefox adapter probe", "Firefox forms"]
            .iter()
            .all(|title| titles.contains(title))
        {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    for title in ["Firefox forms", "Firefox adapter probe"] {
        firefox_switch_to_title(&mut state, title).await;
    }

    firefox_open(&mut state, &fixture.url).await;
    let name = firefox_ref(&mut state, "Name").await;
    let active_title = firefox_title(&mut state).await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "repeat-attach", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["reused"],
        true,
        "repeating the same Firefox target must reuse its live session: {resp}"
    );
    assert_eq!(firefox_title(&mut state).await, active_title);
    assert_success(&firefox_act(&mut state, "fill", &name, json!({ "value": "Ada" })).await);
    let go = firefox_ref(&mut state, "Go").await;
    assert_success(&firefox_act(&mut state, "click", &go, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "Hello Ada");

    firefox_close(&mut state).await;
    assert!(
        firefox.alive(),
        "close must not stop a Firefox the daemon attached to"
    );

    let ws_target = format!("ws://127.0.0.1:{}/session", firefox.bidi_port);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach-ws", "action": "launch", "cdpUrl": ws_target }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.engine, "firefox");
    firefox_switch_to_title(&mut state, "Hello Ada").await;
    firefox_close(&mut state).await;

    let wrong = available_port(Some(firefox.bidi_port));
    let target = format!("http://127.0.0.1:{}", wrong);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach-bad-target", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");

    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach-after-failure", "action": "launch", "cdpUrl": ws_target }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(state.engine, "firefox");
    firefox_switch_to_title(&mut state, "Hello Ada").await;
    firefox_close(&mut state).await;
}

/// Overrides and grants reach the page tab of an attached Firefox and are put back on close, even
/// with a privileged tab open that refuses every command naming it.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_attach_undoes_changes_with_a_privileged_tab_open() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut firefox = start_running_firefox(&["about:home", &fixture.url]);
    let mut state = DaemonState::new();

    let target = format!("http://127.0.0.1:{}", firefox.bidi_port);
    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_success(&resp);

    let bidi = state.bidi.as_ref().unwrap().bidi.clone();
    let tree = bidi
        .send("browsingContext.getTree", json!({"maxDepth": 0}))
        .await
        .unwrap();
    let contexts: Vec<Value> = tree["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|context| context["context"].clone())
        .collect();
    assert_eq!(
        contexts.len(),
        2,
        "the page must be open beside Firefox's own page: {tree}"
    );
    let refusal = bidi
        .send(
            "emulation.setUserAgentOverride",
            json!({ "userAgent": "Refused/1", "contexts": contexts }),
        )
        .await
        .expect_err("Firefox must refuse one user agent for every tab while about:home is open");
    assert!(refusal.contains("System access is required"), "{refusal}");

    firefox_switch_to_title(&mut state, "Firefox adapter probe").await;
    let own = firefox_eval(&mut state, "navigator.userAgent").await;
    assert!(
        own.as_str()
            .is_some_and(|user_agent| user_agent.contains("Firefox")),
        "the attached browser must report its own user agent: {own}"
    );
    let own_language = firefox_eval(&mut state, "navigator.language").await;
    let page =
        "[innerWidth, navigator.language, Intl.DateTimeFormat().resolvedOptions().timeZone].join()";
    let own_page = firefox_eval(&mut state, page).await;

    let resp = firefox_command(
        &mut state,
        json!({
            "id": "user-agent",
            "action": "launch",
            "cdpUrl": target,
            "settings": { "user-agent": "AttachedUA/1" },
        }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        get_data(&resp)["relaunchedBrowser"],
        false,
        "an in-place setting must not reconnect: {resp}"
    );
    assert_eq!(
        firefox_eval(&mut state, "navigator.userAgent").await,
        json!("AttachedUA/1")
    );

    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "locale", "action": "locale", "locale": "fr-FR" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "navigator.language").await,
        json!("fr-FR")
    );

    for step in [
        json!({ "id": "command", "action": "useragent", "userAgent": "CommandUA/1" }),
        json!({
            "id": "timeout",
            "action": "launch",
            "cdpUrl": target,
            "settings": { "default-timeout": 5000 },
        }),
    ] {
        assert_success(&firefox_command(&mut state, step).await);
    }
    assert_eq!(
        firefox_eval(&mut state, "navigator.userAgent").await,
        json!("CommandUA/1"),
        "changing an unrelated setting must keep the user agent a command set"
    );
    for step in [
        json!({ "id": "viewport", "action": "viewport", "width": 500, "height": 400 }),
        json!({ "id": "timezone", "action": "timezone", "timezoneId": "Asia/Tokyo" }),
    ] {
        assert_success(&firefox_command(&mut state, step).await);
    }
    assert_eq!(
        firefox_eval(&mut state, page).await,
        json!("500,fr-FR,Asia/Tokyo")
    );

    let permission_state = "navigator.permissions.query({name:'geolocation'}).then(p => p.state)";
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "permissions", "action": "permissions", "permissions": ["geolocation"] }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, permission_state).await,
        json!("granted")
    );

    firefox_close(&mut state).await;
    assert!(
        firefox.alive(),
        "close must leave the attached Firefox running"
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "clear", "action": "session_info", "settings": { "user-agent": null } }),
    )
    .await;
    assert_success(&resp);

    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach-again", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_success(&resp);
    firefox_switch_to_title(&mut state, "Firefox adapter probe").await;
    assert_eq!(
        firefox_eval(&mut state, "navigator.userAgent").await,
        own,
        "close must put Firefox's own user agent back"
    );
    assert_eq!(
        firefox_eval(&mut state, "navigator.language").await,
        own_language,
        "close must put Firefox's own locale back"
    );
    assert_eq!(
        firefox_eval(&mut state, page).await,
        own_page,
        "close must put back the viewport, locale and timezone Firefox had"
    );
    assert_eq!(
        firefox_eval(&mut state, permission_state).await,
        json!("prompt"),
        "close must take the geolocation grant back out of the profile"
    );
    firefox_close(&mut state).await;
}

/// Attaching adopts the tab the user has selected, not the oldest one.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_attach_adopts_the_selected_tab() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let firefox = start_running_firefox(&[&fixture.url]);
    let target = format!("http://127.0.0.1:{}", firefox.bidi_port);
    let selected = format!("{}two", fixture.url);
    let mut state = DaemonState::new();
    for step in [
        json!({ "id": "attach", "action": "launch", "cdpUrl": target }),
        json!({ "id": "tab", "action": "tab_new", "url": selected }),
    ] {
        assert_success(&firefox_command(&mut state, step).await);
    }
    firefox_close(&mut state).await;

    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach-again", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        firefox_eval(&mut state, "location.href").await,
        json!(selected),
        "attach must act on the tab that is selected in the browser"
    );
    firefox_close(&mut state).await;
}

/// Attaching to a fresh profile, whose only tab refuses scripts, opens a tab it can drive.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_attach_opens_a_tab_when_none_runs_scripts() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let firefox = start_running_firefox(&["about:home"]);
    let target = format!("http://127.0.0.1:{}", firefox.bidi_port);
    let mut state = DaemonState::new();
    let resp = firefox_command(
        &mut state,
        json!({ "id": "attach", "action": "launch", "cdpUrl": target }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(firefox_eval(&mut state, "1 + 1").await, json!(2));
    firefox_close(&mut state).await;
}
