use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::{current_url, isolated_browser_home};
use super::start_auth_login_origin_guard_server;

#[tokio::test]
#[ignore]
async fn e2e_auth_login_navigation_origin_guard() {
    let (_env, _home) = isolated_browser_home();
    let (attacker_origin, _attacker_server) = start_auth_login_origin_guard_server(None).await;
    let (login_origin, _login_server) =
        start_auth_login_origin_guard_server(Some(attacker_origin.clone())).await;
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "launch", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    let login_profile = "navigation-origin";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-login",
                "action": "auth_save",
                "name": login_profile,
                "url": format!("{login_origin}/login"),
                "username": "navigation-user@example.test",
                "password": "navigation-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let login = execute_command(
        &json!({
            "id": "login",
            "action": "auth_login",
            "name": login_profile,
            "timeout": 2000,
        }),
        &mut state,
    )
    .await;
    assert_success(&login);
    assert_eq!(get_data(&login)["loggedIn"], true);
    let verify = execute_command(
        &json!({
            "id": "verify-login",
            "action": "evaluate",
            "script": "({ user: document.querySelector('input[type=email]').value, pass: document.querySelector('input[type=password]').value, submitted: !!window.__submitted })",
        }),
        &mut state,
    )
    .await;
    assert_success(&verify);
    let result = &get_data(&verify)["result"];
    assert_eq!(result["user"], "navigation-user@example.test");
    assert_eq!(result["pass"], "navigation-password-secret");
    assert_eq!(result["submitted"], true);

    let redirect_profile = "navigation-redirect";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-redirect",
                "action": "auth_save",
                "name": redirect_profile,
                "url": format!("{login_origin}/redirect"),
                "username": "redirect-user-secret",
                "password": "redirect-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let redirect_login = execute_command(
        &json!({
            "id": "login-redirect",
            "action": "auth_login",
            "name": redirect_profile,
            "timeout": 2000,
        }),
        &mut state,
    )
    .await;
    assert_eq!(redirect_login["success"], false);
    let error = redirect_login["error"].as_str().unwrap_or_default();
    assert_eq!(
        error,
        format!(
            "Current page origin {attacker_origin} does not match credential origin {login_origin}"
        )
    );
    for sentinel in [
        "/redirect",
        "/attacker",
        "redirect-user-secret",
        "redirect-password-secret",
    ] {
        assert!(!error.contains(sentinel), "leaked {sentinel}: {error}");
    }
    let current_url = execute_command(&json!({ "id": "url", "action": "url" }), &mut state).await;
    assert_success(&current_url);
    assert!(get_data(&current_url)["url"]
        .as_str()
        .unwrap_or_default()
        .starts_with(&format!("{attacker_origin}/attacker")));
    let verify = execute_command(
        &json!({
            "id": "verify-redirect",
            "action": "evaluate",
            "script": "({ user: document.querySelector('input[type=email]').value, pass: document.querySelector('input[type=password]').value, submitted: !!window.__submitted, filled: window.__filled })",
        }),
        &mut state,
    )
    .await;
    assert_success(&verify);
    let result = &get_data(&verify)["result"];
    assert_eq!(result["user"], "");
    assert_eq!(result["pass"], "");
    assert_eq!(result["submitted"], false);
    assert_eq!(result["filled"]["user"], false);
    assert_eq!(result["filled"]["pass"], false);
    let spoof = execute_command(
        &json!({
            "id": "verify-spoof",
            "action": "evaluate",
            "script": "({ spoofed: String('ignored'), origin: location.origin, flag: !!window.__stringSpoofed })",
        }),
        &mut state,
    )
    .await;
    assert_success(&spoof);
    let result = &get_data(&spoof)["result"];
    assert_eq!(result["flag"], true);
    assert_eq!(
        result["spoofed"], login_origin,
        "attacker page should be able to spoof main-world String"
    );
    assert_eq!(result["origin"], attacker_origin);

    let replacement_profile = "navigation-replace-on-load";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-replacement",
                "action": "auth_save",
                "name": replacement_profile,
                "url": format!("{login_origin}/replace-on-load"),
                "username": "replacement-user@example.test",
                "password": "replacement-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let replacement_login = execute_command(
        &json!({
            "id": "login-replacement",
            "action": "auth_login",
            "name": replacement_profile,
            "timeout": 6000,
        }),
        &mut state,
    )
    .await;
    assert_success(&replacement_login);
    assert_eq!(get_data(&replacement_login)["loggedIn"], true);
    let current_url = execute_command(&json!({ "id": "url", "action": "url" }), &mut state).await;
    assert_success(&current_url);
    assert!(
        get_data(&current_url)["url"]
            .as_str()
            .unwrap_or_default()
            .contains("/replace-on-load?step=form"),
        "the same-origin replacement should stay on the login document"
    );
    let verify = execute_command(
        &json!({
            "id": "verify-replacement",
            "action": "evaluate",
            "script": "({ step: window.__replacementStep, user: document.querySelector('input[type=email]').value, pass: document.querySelector('input[type=password]').value, submitted: !!window.__submitted })",
        }),
        &mut state,
    )
    .await;
    assert_success(&verify);
    let result = &get_data(&verify)["result"];
    assert_eq!(result["step"], "form");
    assert_eq!(result["user"], "replacement-user@example.test");
    assert_eq!(result["pass"], "replacement-password-secret");
    assert_eq!(result["submitted"], true);

    let replace_on_fill_profile = "navigation-replace-on-fill";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-replace-on-fill",
                "action": "auth_save",
                "name": replace_on_fill_profile,
                "url": format!("{login_origin}/replace-on-fill"),
                "username": "replace-fill-user-secret",
                "password": "replace-fill-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let replace_on_fill_login = execute_command(
        &json!({
            "id": "login-replace-on-fill",
            "action": "auth_login",
            "name": replace_on_fill_profile,
            "timeout": 6000,
        }),
        &mut state,
    )
    .await;
    assert_eq!(replace_on_fill_login["success"], false);
    let error = replace_on_fill_login["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Login page changed during auth login"),
        "unexpected error: {error}"
    );
    for sentinel in ["replace-fill-user-secret", "replace-fill-password-secret"] {
        assert!(!error.contains(sentinel), "leaked {sentinel}: {error}");
    }
    let current_url = execute_command(&json!({ "id": "url", "action": "url" }), &mut state).await;
    assert_success(&current_url);
    assert!(get_data(&current_url)["url"]
        .as_str()
        .unwrap_or_default()
        .contains("/replace-on-fill?step=2"));
    let verify = execute_command(
        &json!({
            "id": "verify-replace-on-fill",
            "action": "evaluate",
            "script": "({ step: window.__replacementStep, user: document.querySelector('input[type=email]').value, pass: document.querySelector('input[type=password]').value, submitted: !!window.__submitted, filled: window.__filled })",
        }),
        &mut state,
    )
    .await;
    assert_success(&verify);
    let result = &get_data(&verify)["result"];
    assert_eq!(result["step"], "2");
    assert_eq!(result["user"], "");
    assert_eq!(result["pass"], "");
    assert_eq!(result["submitted"], false);
    assert_eq!(result["filled"]["user"], false);
    assert_eq!(result["filled"]["pass"], false);

    for (label, route, expected_error) in [
        (
            "navigation-disabled-aria",
            "/aria-disabled-submit",
            "Could not submit the login form; the submit control is disabled",
        ),
        (
            "navigation-disabled-native",
            "/disabled-submit",
            "Could not find the submit button on the login page",
        ),
    ] {
        let profile = label;
        assert_success(
            &execute_command(
                &json!({
                    "id": "save-disabled",
                    "action": "auth_save",
                    "name": profile,
                    "url": format!("{login_origin}{route}"),
                    "username": "disabled-user-secret",
                    "password": "disabled-password-secret",
                }),
                &mut state,
            )
            .await,
        );
        let login = execute_command(
            &json!({
                "id": "login-disabled",
                "action": "auth_login",
                "name": profile,
                "timeout": 1000,
            }),
            &mut state,
        )
        .await;
        assert_eq!(login["success"], false, "{label}: {login}");
        assert_ne!(login["data"]["loggedIn"], true, "{label}: {login}");
        let error = login["error"].as_str().unwrap_or_default();
        assert_eq!(error, expected_error, "{label}");
        for sentinel in ["disabled-user-secret", "disabled-password-secret"] {
            assert!(
                !error.contains(sentinel),
                "{label} leaked {sentinel}: {error}"
            );
        }
        let _ = execute_command(
            &json!({ "id": "delete-disabled", "action": "auth_delete", "name": profile }),
            &mut state,
        )
        .await;
    }

    let disable_profile = "navigation-disable-on-blur";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-disable-on-blur",
                "action": "auth_save",
                "name": disable_profile,
                "url": format!("{login_origin}/disable-on-blur"),
                "username": "disable-user@example.com",
                "password": "disable-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let disable_login = execute_command(
        &json!({
            "id": "login-disable-on-blur",
            "action": "auth_login",
            "name": disable_profile,
            "timeout": 5000,
        }),
        &mut state,
    )
    .await;
    assert_eq!(disable_login["success"], false, "{disable_login}");
    assert_ne!(disable_login["data"]["loggedIn"], true);
    let error = disable_login["error"].as_str().unwrap_or_default();
    assert_eq!(
        error,
        "Could not submit the login form; the submit control is disabled"
    );
    for sentinel in ["disable-user@example.com", "disable-password-secret"] {
        assert!(!error.contains(sentinel), "leaked {sentinel}: {error}");
    }
    let disable_verify = execute_command(
        &json!({
            "id": "verify-disable-on-blur",
            "action": "evaluate",
            "script": "({ disabledOnBlur: window.__disabledOnBlur, submitted: window.__submitted })",
        }),
        &mut state,
    )
    .await;
    assert_success(&disable_verify);
    let result = &get_data(&disable_verify)["result"];
    assert_eq!(
        result["disabledOnBlur"], true,
        "the password blur should disable the submit control"
    );
    assert_eq!(
        result["submitted"], false,
        "a disabled submit control must not submit"
    );
    let _ = execute_command(
        &json!({ "id": "delete-disable-on-blur", "action": "auth_delete", "name": disable_profile }),
        &mut state,
    )
    .await;

    let blur_profile = "navigation-blur-commit";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-blur",
                "action": "auth_save",
                "name": blur_profile,
                "url": format!("{login_origin}/blur-commit"),
                "username": "blur-user@example.com",
                "password": "blur-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let blur_login = execute_command(
        &json!({ "id": "login-blur", "action": "auth_login", "name": blur_profile }),
        &mut state,
    )
    .await;
    assert_success(&blur_login);
    let blur_verify = execute_command(
        &json!({
            "id": "verify-blur",
            "action": "evaluate",
            "script": "({ blurred: window.__passwordBlurred, submitted: window.__submitted, committedUser: window.__committedUser, submittedPass: window.__submittedPass })",
        }),
        &mut state,
    )
    .await;
    assert_success(&blur_verify);
    let blur_result = &get_data(&blur_verify)["result"];
    assert_eq!(blur_result["blurred"], true);
    assert_eq!(blur_result["submitted"], true);
    assert_eq!(blur_result["committedUser"], "blur-user@example.com");
    assert_eq!(blur_result["submittedPass"], "blur-password-secret");
    let _ = execute_command(
        &json!({ "id": "delete-blur", "action": "auth_delete", "name": blur_profile }),
        &mut state,
    )
    .await;

    let nav_profile = "navigation-error";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-nav-error",
                "action": "auth_save",
                "name": nav_profile,
                "url": "http://127.0.0.1:1/secret-path-sentinel?credential-query-sentinel=1",
                "username": "navigation-error-user-secret",
                "password": "navigation-error-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let nav_login = execute_command(
        &json!({
            "id": "login-nav-error",
            "action": "auth_login",
            "name": nav_profile,
            "timeout": 2000,
        }),
        &mut state,
    )
    .await;
    assert_eq!(nav_login["success"], false);
    let error = nav_login["error"].as_str().unwrap_or_default();
    assert_eq!(
        error,
        "Could not navigate to the login page; verify the credential URL is reachable"
    );
    for sentinel in [
        "127.0.0.1",
        "secret-path-sentinel",
        "credential-query-sentinel",
        "navigation-error-user-secret",
        "navigation-error-password-secret",
    ] {
        assert!(!error.contains(sentinel), "leaked {sentinel}: {error}");
    }

    let blank_profile = "navigation-selector";
    assert_success(
        &execute_command(
            &json!({
                "id": "save-selector",
                "action": "auth_save",
                "name": blank_profile,
                "url": format!("{login_origin}/blank"),
                "username": "selector-user-secret",
                "password": "selector-password-secret",
            }),
            &mut state,
        )
        .await,
    );
    let blank_login = execute_command(
        &json!({
            "id": "login-selector",
            "action": "auth_login",
            "name": blank_profile,
            "timeout": 300,
            "usernameSelector": "#secret-selector-sentinel",
        }),
        &mut state,
    )
    .await;
    assert_eq!(blank_login["success"], false);
    let error = blank_login["error"].as_str().unwrap_or_default();
    assert_eq!(error, "Could not find the username field on the login page");
    for sentinel in [
        "secret-selector-sentinel",
        "selector-user-secret",
        "selector-password-secret",
    ] {
        assert!(!error.contains(sentinel), "leaked {sentinel}: {error}");
    }

    for profile in [
        login_profile,
        redirect_profile,
        replacement_profile,
        replace_on_fill_profile,
        nav_profile,
        blank_profile,
    ] {
        let _ = execute_command(
            &json!({ "id": "delete", "action": "auth_delete", "name": profile }),
            &mut state,
        )
        .await;
    }
    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
}
