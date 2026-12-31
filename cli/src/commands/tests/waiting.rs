use super::{args, argv, cwd_path, default_flags, flags_with_default_timeout};
use crate::commands::{dry_parse, parse_command, ParseError};
use serde_json::{json, Value};

#[test]
fn wait_modes_keep_their_protocol_fields_and_inherit_a_default_timeout() {
    for (command, action, field, value) in [
        ("wait #element", "wait", "selector", Some("#element")),
        (
            "wait --url **/dashboard",
            "waitforurl",
            "url",
            Some("**/dashboard"),
        ),
        (
            "wait --load networkidle",
            "waitforloadstate",
            "state",
            Some("networkidle"),
        ),
        (
            "wait --fn window.ready",
            "waitforfunction",
            "expression",
            Some("window.ready"),
        ),
        ("wait --text Welcome", "wait", "text", Some("Welcome")),
        ("wait --download", "waitfordownload", "path", None),
    ] {
        let words = args(command);
        let defaulted = parse_command(&words, &flags_with_default_timeout(4000)).unwrap();
        assert_eq!(defaulted["action"], action, "{command}");
        assert_eq!(
            defaulted.get(field),
            value.map(Value::from).as_ref(),
            "{command}"
        );
        assert_eq!(defaulted["timeout"], 4000, "{command}");
        let unset = parse_command(&words, &default_flags()).unwrap();
        assert!(unset.get("timeout").is_none(), "{command}");
    }
}

#[test]
fn test_wait_selector_state_in_either_order() {
    for (command, state) in [
        ("wait #spinner --state visible", "visible"),
        ("wait --state hidden #spinner", "hidden"),
        ("wait #spinner --state attached", "attached"),
        ("wait --state detached #spinner", "detached"),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "#spinner");
        assert_eq!(cmd["state"], state);
    }
}

#[test]
fn test_wait_selector_state_with_timeout() {
    let cmd = parse_command(
        &args("wait --state hidden #spinner --timeout 9000"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["state"], "hidden");
    assert_eq!(cmd["timeout"], 9000);
}

#[test]
fn test_wait_selector_state_rejects_unknown_value() {
    for state in ["gone", "/tmp/auth.json"] {
        let error = parse_command(
            &args(&format!("wait #spinner --state {state}")),
            &default_flags(),
        )
        .unwrap_err();
        assert!(matches!(error, ParseError::InvalidValue { .. }));
        assert!(error.format().contains("put --state <path> before wait"));
    }
}

#[test]
fn test_wait_selector_state_rejects_non_selector_waits() {
    for command in [
        "wait --url **/dashboard --state hidden",
        "wait --load networkidle --state hidden",
        "wait --fn true --state hidden",
        "wait --text Ready --state hidden",
        "wait --download --state hidden",
        "wait 1000 --state hidden",
    ] {
        assert!(matches!(
            parse_command(&args(command), &default_flags()),
            Err(ParseError::InvalidValue { .. })
        ));
    }
}

#[test]
fn test_wait_timeout() {
    let cmd = parse_command(&args("wait 5000"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "wait");
    assert_eq!(cmd["timeout"], 5000);
}

#[test]
fn test_wait_load_missing_state() {
    let result = parse_command(&args("wait --load"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::MissingArguments { .. }
    ));
}

#[test]
fn download_keeps_the_target_and_destination() {
    for selector in ["#btn", "@e5"] {
        let cmd = parse_command(
            &argv(&["download", selector, "./file.pdf"]),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], "download");
        assert_eq!(cmd["selector"], selector);
        assert_eq!(cmd["path"], "./file.pdf");
    }
}

#[test]
fn download_requires_both_operands() {
    for command in ["download", "download #btn"] {
        let err = parse_command(&args(command), &default_flags()).unwrap_err();
        assert!(
            matches!(err, ParseError::MissingArguments { ref context, .. } if context == "download"),
            "{command}: {err:?}"
        );
    }
}

#[test]
fn wait_download_keeps_an_optional_path_separate_from_timeout() {
    for (command, path) in [
        ("wait --download --timeout 30000", None),
        (
            "wait --download ./file.pdf --timeout 30000",
            Some("./file.pdf"),
        ),
        ("wait -d ./file.pdf --timeout 30000", Some("./file.pdf")),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "waitfordownload");
        assert_eq!(cmd.get("path"), path.map(Value::from).as_ref(), "{command}");
        assert_eq!(cmd["timeout"], 30000);
    }
}

#[test]
fn wait_explicit_timeout_overrides_default() {
    let cmd = parse_command(
        &args("wait --text Welcome --timeout 1000"),
        &flags_with_default_timeout(5000),
    )
    .unwrap();
    assert_eq!(cmd["action"], "wait");
    assert_eq!(cmd["text"], "Welcome");
    assert_eq!(cmd["timeout"], 1000);
}

#[test]
fn test_upload_resolves_relative_paths_in_the_cli() {
    let abs = std::env::temp_dir().join("abs.txt");
    let abs_arg = abs.to_string_lossy().into_owned();
    let argv = vec![
        "upload".to_string(),
        "#f".to_string(),
        "./rel.txt".to_string(),
        "sub/rel2.txt".to_string(),
        abs_arg.clone(),
    ];
    let cmd = parse_command(&argv, &default_flags()).unwrap();
    let cwd = std::env::current_dir().unwrap();
    let files: Vec<&str> = cmd["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(files[0], cwd.join("rel.txt").to_string_lossy());
    assert_eq!(files[1], cwd.join("sub").join("rel2.txt").to_string_lossy());
    assert_eq!(files[2], abs_arg);
}

#[test]
fn dry_parse_leaves_a_path_argument_unresolved() {
    let words = argv(&["upload", "#file", "~/example.txt", "rel/example.txt"]);
    let flags = default_flags();
    let planned = dry_parse(|| parse_command(&words, &flags)).unwrap();
    assert_eq!(
        planned["files"],
        json!(["~/example.txt", "rel/example.txt"])
    );

    let live = parse_command(&words, &flags).unwrap();
    let home = std::env::home_dir().unwrap().join("example.txt");
    assert_eq!(
        live["files"],
        json!([home.to_string_lossy(), cwd_path("rel/example.txt")])
    );
}
