use super::super::*;
use std::ffi::OsStr;

fn command_env<'a>(cmd: &'a Command, name: &str) -> Option<Option<&'a OsStr>> {
    cmd.get_envs()
        .find_map(|(key, value)| (key == name).then_some(value))
}

#[test]
fn apply_daemon_env_makes_the_resolved_max_sessions_authoritative() {
    let key = crate::admission::MAX_SESSIONS_ENV;
    for (limit, expected) in [(Some(3), Some("3")), (None, None), (Some(0), None)] {
        let opts = DaemonOptions {
            max_sessions: limit,
            ..DaemonOptions::bare()
        };
        let mut cmd = Command::new("agent-browser");
        cmd.env(key, "9");
        apply_daemon_env(&mut cmd, "session", &opts);
        assert_eq!(command_env(&cmd, key), Some(expected.map(OsStr::new)));
    }
}

#[test]
fn apply_daemon_env_makes_resolved_booleans_authoritative() {
    type FlagSetter = fn(&mut DaemonOptions<'static>);
    let flags: &[(&str, FlagSetter)] = &[
        ("AGENT_BROWSER_HEADED", |opts| opts.headed = true),
        ("AGENT_BROWSER_DEBUG", |opts| opts.debug = true),
        ("AGENT_BROWSER_IGNORE_HTTPS_ERRORS", |opts| {
            opts.ignore_https_errors = true;
        }),
        ("AGENT_BROWSER_ALLOW_FILE_ACCESS", |opts| {
            opts.allow_file_access = true;
        }),
        ("AGENT_BROWSER_WEBGPU", |opts| opts.webgpu = true),
        ("AGENT_BROWSER_SMOOTH_SCROLLING", |opts| {
            opts.smooth_scrolling = true;
        }),
        ("AGENT_BROWSER_PIN_TAB", |opts| opts.pin_tab = true),
        ("AGENT_BROWSER_NO_AUTO_DIALOG", |opts| {
            opts.no_auto_dialog = true;
        }),
    ];

    for &(name, enable) in flags {
        let mut opts = DaemonOptions::bare();
        let mut cmd = Command::new("agent-browser");
        // False must remove an inherited setting, including flags that the
        // daemon checks for presence instead of parsing as booleans.
        cmd.env(name, "1");
        apply_daemon_env(&mut cmd, "session", &opts);
        assert_eq!(command_env(&cmd, name), Some(None), "{name}");

        enable(&mut opts);
        apply_daemon_env(&mut cmd, "session", &opts);
        assert_eq!(
            command_env(&cmd, name),
            Some(Some(OsStr::new("1"))),
            "{name}"
        );
    }
}

#[test]
fn daemon_proxy_credentials_follow_the_effective_proxy() {
    let username = "AGENT_BROWSER_PROXY_USERNAME";
    let password = "AGENT_BROWSER_PROXY_PASSWORD";
    for (url, expected_user, expected_password) in [
        ("http://proxy.example:8080", None, None),
        (
            "http://user:secret@proxy.example:8080",
            Some("user"),
            Some("secret"),
        ),
    ] {
        let proxy = crate::session_settings::parse_proxy(url);
        let opts = DaemonOptions {
            proxy: Some(&proxy.server),
            proxy_username: proxy.username.as_deref(),
            proxy_password: proxy.password.as_deref(),
            ..DaemonOptions::bare()
        };
        let mut cmd = Command::new("agent-browser");
        cmd.env(username, "old-user").env(password, "old-password");
        apply_daemon_env(&mut cmd, "session", &opts);
        for (key, expected) in [
            ("AGENT_BROWSER_PROXY", Some("http://proxy.example:8080")),
            (username, expected_user),
            (password, expected_password),
        ] {
            assert_eq!(
                command_env(&cmd, key),
                Some(expected.map(OsStr::new)),
                "{key}"
            );
        }
    }
}

socket_test! {
    fn only_the_spawn_race_winner_can_write_config() {
        let session = "race";
        let winner = DaemonOptions {
            default_timeout: Some(90_000),
            ..DaemonOptions::bare()
        };
        let loser = DaemonOptions {
            debug: true,
            ..DaemonOptions::bare()
        };
        let winner_pid = 12345;
        fs::write(get_pid_path(session), winner_pid.to_string()).unwrap();

        let result = ready_spawned_daemon_result(session, &winner, Some(winner_pid), true)
            .expect("the PID written by the daemon owns the config");
        assert!(!result.already_running);
        assert!(result.restarted);
        assert_eq!(running_daemon_default_timeout(session), Some(90_000));

        let stored = fs::read(get_config_path(session)).unwrap();
        let losing_pid = Some(67890);
        let reuse = ready_spawned_daemon_result(session, &DaemonOptions::bare(), losing_pid, false)
            .expect("a compatible daemon should be reused");
        assert!(reuse.already_running);
        assert!(!reuse.restarted);
        assert!(ready_spawned_daemon_result(session, &loser, losing_pid, false).is_none());
        assert_eq!(fs::read(get_config_path(session)).unwrap(), stored);
    }
}

socket_test! {
    fn ready_existing_daemon_waits_for_startup_config() {
        let session = "starting";
        let opts = DaemonOptions::bare();
        let path = get_config_path(session);
        let config = daemon_config_json(&opts);
        thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(50));
                fs::write(path, config).unwrap();
            });
            let result = ready_existing_daemon_result(session, &opts, Duration::from_secs(1))
                .expect("missing config should get a startup settle window");
            assert!(result.already_running);
            assert!(!result.restarted);
        });
    }
}

#[test]
fn session_settings_can_change_without_restarting_but_debug_cannot() {
    let domains = ["example.com".to_owned()];
    let base = DaemonOptions::bare();
    let changed = DaemonOptions {
        idle_timeout: Some("60000"),
        no_auto_dialog: true,
        default_timeout: Some(5_000),
        action_policy: Some("/tmp/policy.json"),
        confirm_actions: Some("click"),
        allowed_domains: Some(&domains),
        max_sessions: Some(2),
        ..DaemonOptions::bare()
    };
    assert!(daemon_config_compatible(
        &daemon_config_json(&base),
        &changed
    ));
    assert!(daemon_config_compatible(
        &daemon_config_json(&changed),
        &base
    ));

    let debug = DaemonOptions {
        debug: true,
        ..DaemonOptions::bare()
    };
    assert!(!daemon_config_compatible(
        &daemon_config_json(&base),
        &debug
    ));
}

#[test]
fn legacy_daemon_config_requires_an_exact_fingerprint_match() {
    let domains = ["example.com".to_owned()];
    let base = DaemonOptions::bare();
    let stored = daemon_config_fingerprint(&base);
    for (opts, compatible) in [
        (DaemonOptions::bare(), true),
        (
            DaemonOptions {
                max_sessions: Some(2),
                allowed_domains: Some(&domains),
                ..DaemonOptions::bare()
            },
            true,
        ),
        (
            DaemonOptions {
                idle_timeout: Some("1000"),
                ..DaemonOptions::bare()
            },
            false,
        ),
        (
            DaemonOptions {
                no_auto_dialog: true,
                ..DaemonOptions::bare()
            },
            false,
        ),
    ] {
        assert_eq!(daemon_config_compatible(&stored, &opts), compatible);
    }
}

socket_test! {
    fn recorded_default_timeout_updates_running_config_without_replacing_it() {
        let session = "timeout-live";
        let started = DaemonOptions {
            default_timeout: Some(90_000),
            action_policy: Some("/tmp/policy.json"),
            ..DaemonOptions::bare()
        };
        write_daemon_config(session, &started);

        assert_eq!(running_daemon_default_timeout(session), Some(90_000));
        record_daemon_default_timeout(session, Some(5_000));
        assert_eq!(running_daemon_default_timeout(session), Some(5_000));
        let stored: Value = serde_json::from_slice(&fs::read(get_config_path(session)).unwrap()).unwrap();
        assert_eq!(stored["action_policy"], "/tmp/policy.json");

        record_daemon_default_timeout(session, None);
        assert_eq!(running_daemon_default_timeout(session), None);
        record_daemon_default_timeout("never-started", Some(1));
        assert!(!get_config_path("never-started").exists());
    }
}
