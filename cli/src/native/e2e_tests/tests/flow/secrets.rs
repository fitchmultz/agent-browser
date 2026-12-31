use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, exec};
use super::super::isolated_browser_home;
use super::{flow_fixture, settle_responses};

#[tokio::test]
#[ignore]
async fn e2e_flow_keeps_vault_and_key_by_key_passwords_out_of_flows() {
    let fx = flow_fixture().await;
    let (guard, dir) = isolated_browser_home();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("v{}", n));
        cmd
    }
    let profile = "flow-capture";
    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "auth_save", "name": profile, "url": format!("{}/", fx.site),
            "username": "vault@example.test", "password": "v4ult-pw" }),
    ] {
        assert_success(&exec(&run(&mut n, cmd), &mut state).await);
    }
    // The vault login fills the password and submits; its requests are not steps.
    let before = fx.hits("POST /login");
    let login = exec(
        &run(
            &mut n,
            json!({ "action": "auth_login", "name": profile, "noNavigate": true }),
        ),
        &mut state,
    )
    .await;
    assert_success(&login);
    fx.wait_until(|| fx.hits("POST /login") > before).await;
    settle_responses(&mut state).await;
    // The field still holds the vault password, so this recorded click sends it.
    for cmd in [
        json!({ "action": "click", "selector": "#login" }),
        json!({ "action": "click", "selector": "#items" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    // A password typed key by key into a password field.
    for cmd in [
        json!({ "action": "evaluate", "script": "document.getElementById('pw').value = ''" }),
        json!({ "action": "click", "selector": "#pw" }),
        json!({ "action": "press", "key": "k" }),
        json!({ "action": "press", "key": "e" }),
        json!({ "action": "press", "key": "y" }),
        json!({ "action": "press", "key": "9" }),
        json!({ "action": "click", "selector": "#login" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    assert!(fx.hits("key9") >= 1, "the page did send the typed password");
    let saved = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "vault" })),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let text = std::fs::read_to_string(dir.path().join("127.0.0.1").join("vault.json")).unwrap();
    assert!(
        !text.contains("v4ult-pw"),
        "vault password reached the flow file"
    );
    assert!(
        !text.contains("key9"),
        "typed password reached the flow file"
    );
    assert!(text.contains("<redacted>"));
    let _ = exec(
        &run(&mut n, json!({ "action": "auth_delete", "name": profile })),
        &mut state,
    )
    .await;
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}

#[tokio::test]
#[ignore]
async fn e2e_flow_redacts_key_code_alias_passwords() {
    let fx = flow_fixture().await;
    let (guard, dir) = isolated_browser_home();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let mut state = DaemonState::new();
    let mut n = 0;
    fn run(n: &mut u32, mut cmd: Value) -> Value {
        *n += 1;
        cmd["id"] = json!(format!("ka{}", n));
        cmd
    }
    for cmd in [
        json!({ "action": "launch", "headless": true, "capture": ["flow"] }),
        json!({ "action": "navigate", "url": format!("{}/", fx.site) }),
        json!({ "action": "evaluate", "script": "document.getElementById('pw').value = ''" }),
        json!({ "action": "click", "selector": "#pw" }),
        json!({ "action": "press", "key": "KeyH" }),
        json!({ "action": "keydown", "key": "Digit2" }),
        json!({ "action": "keyup", "key": "Digit2" }),
        json!({ "action": "keydown", "key": "Shift" }),
        json!({ "action": "press", "key": "KeyA" }),
        json!({ "action": "keyup", "key": "Shift" }),
        json!({ "action": "click", "selector": "#login" }),
        json!({ "action": "click", "selector": "#items" }),
    ] {
        assert_success(&fx.run_settled(&mut state, &run(&mut n, cmd)).await);
    }
    assert!(fx.hits("h2A") >= 1, "the page did send the typed password");
    let saved = exec(
        &run(&mut n, json!({ "action": "flow_save", "name": "aliases" })),
        &mut state,
    )
    .await;
    assert_success(&saved);
    let text = std::fs::read_to_string(dir.path().join("127.0.0.1").join("aliases.json")).unwrap();
    for forbidden in ["h2A", "KeyH", "Digit2", "KeyA"] {
        assert!(
            !text.contains(forbidden),
            "saved flow should not contain {forbidden}: {text}"
        );
    }
    assert!(text.contains("<redacted>"));
    let _ = exec(&run(&mut n, json!({ "action": "close" })), &mut state).await;
}
