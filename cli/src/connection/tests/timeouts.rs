use super::super::*;
use crate::native::cdp::chrome::CHROME_STARTUP_BUDGET;
use crate::native::observe::{NETWORK_SETTLE_CAP, OBSERVE_TIMEOUT};
use crate::session_settings::DEFAULT_TIMEOUT_MS;

socket_test! {
    fn cold_start_budget_includes_the_longer_operation_when_requested() {
        let expected = CHROME_STARTUP_BUDGET + Duration::from_millis(70_000) + COLD_START_MARGIN;
        for command in [
            json!({"action": "mousemove", "duration": 70_000}),
            json!({"action": "wait", "selector": "#ready", "timeout": 70_000}),
        ] {
            assert_eq!(read_timeout_for(&command, "timeout"), expected, "{command}");
        }
    }
}

socket_test! {
    fn observation_budget_is_added_after_the_action_budget() {
        let observation = OBSERVE_TIMEOUT + NETWORK_SETTLE_CAP + Duration::from_secs(1);
        let cold_start = CHROME_STARTUP_BUDGET + COLD_START_MARGIN;
        for (command, without_observation) in [
            (
                json!({"action": "click", "selector": "#go", "observe": true}),
                cold_start + Duration::from_millis(DEFAULT_TIMEOUT_MS),
            ),
            (
                json!({"action": "click", "selector": "#go", "timeout": 70_000, "observe": true}),
                cold_start + Duration::from_millis(70_000),
            ),
            (
                json!({"action": "auth_list", "observe": true}),
                Duration::from_secs(30),
            ),
        ] {
            assert_eq!(
                read_timeout_for(&command, "timeout"),
                without_observation + observation,
                "{command}"
            );
        }
    }
}

socket_test! {
    fn cold_start_budget_uses_the_session_load_wait_until_the_command_overrides_it() {
        let session = "configured";
        write_daemon_config(
            session,
            &DaemonOptions {
                default_timeout: Some(90_000),
                ..DaemonOptions::bare()
            },
        );
        for (command, load_wait_ms) in [
            (json!({"action": "navigate", "url": "https://example.com"}), 90_000),
            (
                json!({
                    "action": "navigate",
                    "url": "https://example.com",
                    "settings": {"default-timeout": 60_000}
                }),
                60_000,
            ),
        ] {
            assert_eq!(
                read_timeout_for(&command, session),
                CHROME_STARTUP_BUDGET + Duration::from_millis(load_wait_ms) + COLD_START_MARGIN,
                "{command}"
            );
        }
    }
}

socket_test! {
    fn only_browser_starting_actions_get_the_cold_start_budget() {
        let ordinary = Duration::from_secs(30);
        let cold = CHROME_STARTUP_BUDGET + Duration::from_millis(DEFAULT_TIMEOUT_MS) + COLD_START_MARGIN;
        for (action, expected) in [
            ("launch", cold),
            ("navigate", cold),
            ("snapshot", cold),
            ("back", cold),
            ("auth_login", cold),
            ("confirm", cold),
            ("close", ordinary),
            ("deny", ordinary),
            ("auth_list", ordinary),
            ("unknown_future_action", ordinary),
        ] {
            assert_eq!(read_timeout_for(&json!({"action": action}), "timeout"), expected, "{action}");
        }
    }
}

#[test]
fn startup_backoff_does_not_exceed_the_remaining_deadline() {
    for remaining in [Duration::ZERO, Duration::from_millis(1)] {
        assert_eq!(startup_backoff_delay(4, remaining), remaining);
    }
}
