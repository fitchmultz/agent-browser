use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};
use crate::test_utils::EnvGuard;

use super::super::{assert_success, get_data};

mod chrome;
mod deferred;
mod settle;

fn scroll_page_url(html: &str) -> String {
    format!("data:text/html;base64,{}", STANDARD.encode(html))
}

/// The process environment a scroll test needs: an isolated socket dir and no
/// ambient smooth scrolling, CDP target, engine choice, or tab pin from the shell.
fn scroll_test_environment() -> (EnvGuard<'static>, tempfile::TempDir) {
    let guard = EnvGuard::new(&[
        "AGENT_BROWSER_SESSION",
        "AGENT_BROWSER_SOCKET_DIR",
        "AGENT_BROWSER_SMOOTH_SCROLLING",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_PIN_TAB",
        "AGENT_BROWSER_TEST_CDP_TIMEOUT_MS",
    ]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
    for key in [
        "AGENT_BROWSER_SMOOTH_SCROLLING",
        "AGENT_BROWSER_CDP",
        "AGENT_BROWSER_AUTO_CONNECT",
        "AGENT_BROWSER_PROVIDER",
        "AGENT_BROWSER_ENGINE",
        "AGENT_BROWSER_PIN_TAB",
    ] {
        guard.remove(key);
    }
    (guard, dir)
}

/// The active document's vertical scroll offset, in whole pixels.
async fn scroll_offset(state: &mut DaemonState, id: &str) -> i64 {
    let resp = execute_command(
        &json!({ "id": id, "action": "evaluate", "script": "Math.round(window.scrollY)" }),
        state,
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["result"]
        .as_i64()
        .unwrap_or_else(|| panic!("scrollY must be a number: {resp}"))
}
