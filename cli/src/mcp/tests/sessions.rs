use super::*;

#[test]
fn call_cli_tool_rejects_invalid_extra_session_before_child_spawn() {
    let err = call_cli_tool(
        &json!({"extraArgs": ["--session", "has space"]}),
        Vec::new(),
        None,
    )
    .unwrap_err();

    assert_eq!(err.code, -32602);
    assert_eq!(
        err.message,
        crate::validation::session_name_error("has space")
    );
}

#[test]
fn call_cli_tool_rejects_invalid_inherited_session_with_equals_extra_arg() {
    let env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_SESSION"]);
    env.set("AGENT_BROWSER_SESSION", "has space");

    let err =
        call_cli_tool(&json!({"extraArgs": ["--session=valid"]}), Vec::new(), None).unwrap_err();

    assert_eq!(err.code, -32602);
    assert_eq!(
        err.message,
        crate::validation::session_name_error("has space")
    );
}

#[test]
fn tool_session_is_scoped_under_the_server_session() {
    assert_eq!(
        scoped_session(Some("a"), Some("shop")).as_deref(),
        Some("s1_a_shop")
    );
    assert_eq!(scoped_session(Some("a"), Some("a")).as_deref(), Some("a"));
    assert_eq!(scoped_session(None, Some("shop")).as_deref(), Some("shop"));
    assert_eq!(scoped_session(None, None), None);
}

/// `--` is legal in both a server and a tool session name, so a plain
/// concatenation collides; the length prefix has to keep pairs apart while
/// every generated name stays valid and differs from a bare pin.
#[test]
fn scoped_session_names_are_injective_and_disjoint_from_base_names() {
    let pairs = [
        ("a", "b--c"),
        ("a--b", "c"),
        ("a", "b"),
        ("a--b", "a"),
        ("café", "東京_7"),
        ("caf", "é東京_7"),
    ];
    let scoped: Vec<String> = pairs
        .iter()
        .map(|(server, session)| scoped_session(Some(server), Some(session)).unwrap())
        .collect();
    for (index, name) in scoped.iter().enumerate() {
        assert!(crate::validation::is_valid_session_name(name), "{name}");
        assert!(
            scoped.iter().skip(index + 1).all(|other| other != name),
            "{name} is reused: {scoped:?}"
        );
    }

    // A tool that omits `session` keeps the bare pin, which no scoped name
    // may equal.
    for (server, _) in pairs {
        let bare = scoped_session(Some(server), None).unwrap();
        assert_eq!(bare, server);
        assert!(
            scoped.iter().all(|name| name != &bare),
            "{server} collides with a scoped name: {scoped:?}"
        );
    }
}

/// `session_info` reports the scoped name, so a tool that sends that name
/// back must reach the same browser instead of scoping it again.
#[test]
fn scoped_session_is_idempotent_for_its_own_scoped_names() {
    let scoped = scoped_session(Some("server"), Some("shop")).unwrap();
    assert_eq!(scoped, "s6_server_shop");
    assert_eq!(
        scoped_session(Some("server"), Some(&scoped)).as_deref(),
        Some("s6_server_shop")
    );
    assert_eq!(
        scoped_session(Some("server"), Some("s6_server_s6_server_shop")).as_deref(),
        Some("s6_server_s6_server_shop")
    );

    // A name this server scoped under another pin keeps its own prefix.
    let nested = scoped_session(Some("server"), Some("s5_other_shop")).unwrap();
    assert_eq!(nested, "s6_server_s5_other_shop");
    assert_eq!(
        scoped_session(Some("server"), Some(&nested)).as_deref(),
        Some("s6_server_s5_other_shop")
    );
}

/// Only the pinned server's own prefix passes through: a scoped name another
/// server reported still lands under this pin, so no server reaches a
/// sibling's browser through a name it read elsewhere.
#[test]
fn another_servers_scoped_name_is_still_scoped_under_the_pin() {
    assert_eq!(
        scoped_session(Some("other"), Some("s6_server_shop")).as_deref(),
        Some("s5_other_s6_server_shop")
    );
    assert_eq!(
        scoped_session(Some("serv"), Some("s6_server_shop")).as_deref(),
        Some("s4_serv_s6_server_shop")
    );
    assert_eq!(
        scoped_session(Some("server"), Some("s6_other_shop")).as_deref(),
        Some("s6_server_s6_other_shop")
    );

    let other = scoped_session(Some("b"), Some("shop")).unwrap();
    assert_eq!(other, "s1_b_shop");
    let pinned_view = scoped_session(Some("a"), Some(&other)).unwrap();
    assert_eq!(pinned_view, "s1_a_s1_b_shop");
    assert_ne!(pinned_view, other);
}

/// `--max-sessions 0` is the explicit unlimited override and stays in the
/// settings, so tool subprocesses get it too; an omitted flag stays `None`,
/// which leaves the subprocess to its own environment and config.
#[test]
fn server_settings_keep_an_explicit_unlimited_max_sessions() {
    let guard = crate::test_utils::EnvGuard::new(&[
        crate::admission::MAX_SESSIONS_ENV,
        "AGENT_BROWSER_CONFIG",
    ]);
    guard.remove(crate::admission::MAX_SESSIONS_ENV);
    guard.remove("AGENT_BROWSER_CONFIG");
    let settings = |extra: &[&str]| {
        let args: Vec<String> = extra
            .iter()
            .chain(["mcp", "--tools", "state"].iter())
            .map(|arg| arg.to_string())
            .collect();
        ServerSettings::from_flags(&crate::flags::parse_flags(&args)).max_sessions
    };

    assert_eq!(settings(&[]), None);
    assert_eq!(settings(&["--max-sessions", "0"]), Some(0));
    assert_eq!(settings(&["--max-sessions", "3"]), Some(3));
}

/// A capped server refuses a caller-supplied namespace: its sessions live
/// in another socket directory, so the cap would not cover them.
#[test]
fn capped_server_refuses_a_caller_namespace() {
    let command = || vec!["open".to_string(), "https://example.com".to_string()];
    let (typed, via_extra) = with_server_settings(test_settings(Some("server"), Some(1)), || {
        (
            cli_tool_args(
                &json!({ "url": "https://example.com", "namespace": "elsewhere" }),
                command(),
                None,
            ),
            cli_tool_args(
                &json!({
                    "url": "https://example.com",
                    "extraArgs": ["--namespace", "elsewhere"],
                }),
                command(),
                None,
            ),
        )
    });

    for error in [typed.unwrap_err(), via_extra.unwrap_err()] {
        assert_eq!(error.code, -32602);
        assert!(
            error.message.contains("--max-sessions"),
            "{}",
            error.message
        );
        assert!(error.message.contains("namespace"), "{}", error.message);
    }
}

/// Without a cap the namespace argument still isolates a tool's session.
#[test]
fn uncapped_server_passes_a_caller_namespace_through() {
    let (result, runs) = record_call(
        TOOL_OPEN,
        json!({ "url": "https://example.com", "namespace": "elsewhere" }),
    );
    result.unwrap();
    assert_eq!(
        crate::flags::parse_flags(&runs[0]).namespace.as_deref(),
        Some("elsewhere")
    );
}

#[test]
fn tool_session_argument_never_replaces_the_server_session() {
    let (result, runs) = with_server_settings(test_settings(Some("server"), None), || {
        record_call(
            TOOL_OPEN,
            json!({ "url": "about:blank", "session": "shop" }),
        )
    });
    result.unwrap();
    assert_eq!(
        crate::flags::parse_flags(&runs[0]).session,
        "s6_server_shop",
        "{:?}",
        runs[0]
    );

    let (result, runs) = with_server_settings(test_settings(Some("server"), None), || {
        record_call(
            TOOL_CLICK,
            json!({ "selector": "#a", "extraArgs": ["--session", "shop"] }),
        )
    });
    let err = result.unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("--session"), "{}", err.message);
    assert!(runs.is_empty(), "{runs:?}");
}

/// A pinned server still allows literal `--session` text: `fill` and `type`
/// put the text after `--`, so only flags before the marker can override.
#[test]
fn pinned_session_allows_literal_session_text_after_the_operand_marker() {
    for (tool, field, literal) in [
        (TOOL_FILL, "value", "--session"),
        (TOOL_TYPE, "text", "--session=work"),
    ] {
        let (result, runs) = with_server_settings(test_settings(Some("server"), None), || {
            record_call(tool, json!({ "selector": "#a", "text": literal }))
        });
        result.unwrap_or_else(|error| panic!("{tool} {literal}: {}", error.message));
        let argv = &runs[0];
        assert_eq!(parse_cli(argv)[field], literal, "{argv:?}");
        assert_eq!(
            crate::flags::parse_flags(argv).session,
            "server",
            "{tool} {literal}: {argv:?}"
        );
    }
}

/// A tool that omits `session` still names the server's startup pin on the
/// child, so nothing after startup can drift to the CLI default session.
#[test]
fn tool_calls_without_a_session_still_forward_the_server_pin() {
    let (result, runs) = with_server_settings(test_settings(Some("server"), None), || {
        record_call(TOOL_OPEN, json!({ "url": "about:blank" }))
    });
    result.unwrap();
    let flags = crate::flags::parse_flags(&runs[0]);
    assert_eq!(flags.session, "server");
    assert_eq!(flags.session_source, "--session");
}

#[test]
fn unpinned_server_keeps_the_tool_session_argument() {
    let (result, runs) = record_call(
        TOOL_CLICK,
        json!({ "selector": "#a", "extraArgs": ["--session", "work"] }),
    );
    result.unwrap();
    assert_eq!(crate::flags::parse_flags(&runs[0]).session, "work");
}

#[test]
fn restore_keys_round_trip_as_themselves() {
    for key in ["open", "-work", "--restore=evil"] {
        let (result, runs) = record_call(TOOL_OPEN, json!({"restore": key}));
        assert!(result.is_ok(), "{key}");
        let flags = crate::flags::parse_flags(&runs[0]);
        assert_eq!(flags.restore.as_deref(), Some(key), "{key}");
    }
}
