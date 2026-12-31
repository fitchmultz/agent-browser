use super::{args, default_flags};
use crate::commands::{parse_command, ParseError};

#[test]
fn react_tree_keeps_both_cli_and_mcp_json_switches() {
    for (command, json_output) in [
        ("react tree", false),
        ("react tree --json", true),
        ("react tree --raw-json", true),
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "react_tree");
        assert_eq!(
            cmd["json"].as_bool().unwrap_or(false),
            json_output,
            "{command}"
        );
    }
}

#[test]
fn test_react_inspect_command() {
    let cmd = parse_command(&args("react inspect 12345"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "react_inspect");
    assert_eq!(cmd["fiberId"], 12345);
}

#[test]
fn test_react_inspect_requires_numeric_id() {
    let err = parse_command(&args("react inspect not-a-number"), &default_flags());
    assert!(err.is_err());
}

#[test]
fn test_react_renders_start_stop() {
    let start = parse_command(&args("react renders start"), &default_flags()).unwrap();
    assert_eq!(start["action"], "react_renders_start");
    let stop = parse_command(&args("react renders stop"), &default_flags()).unwrap();
    assert_eq!(stop["action"], "react_renders_stop");
    let stop_json = parse_command(&args("react renders stop --json"), &default_flags()).unwrap();
    assert_eq!(stop_json["json"], true);
}

#[test]
fn react_suspense_only_dynamic_is_opt_in_and_can_use_json() {
    let flags = default_flags();
    let full = parse_command(&args("react suspense"), &flags).unwrap();
    assert_eq!(full["action"], "react_suspense");
    assert!(full.get("onlyDynamic").is_none());

    let json = parse_command(&args("react suspense --only-dynamic --json"), &flags).unwrap();
    assert_eq!(json["action"], "react_suspense");
    assert_eq!(json["onlyDynamic"], true);
    assert_eq!(json["json"], true);
}

#[test]
fn test_vitals_command() {
    let cmd = parse_command(&args("vitals"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "vitals");
    let cmd = parse_command(
        &args("vitals http://localhost:3000/dashboard"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["url"], "http://localhost:3000/dashboard");
}

#[test]
fn test_a11y_command() {
    let cmd = parse_command(&args("a11y"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "a11y");
    assert!(cmd.get("url").is_none());

    let cmd = parse_command(
        &args("a11y http://localhost:3000 --tags wcag2a,wcag2aa --selector #main --json"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "a11y");
    assert_eq!(cmd["url"], "http://localhost:3000");
    assert_eq!(cmd["tags"], "wcag2a,wcag2aa");
    assert_eq!(cmd["selector"], "#main");
    assert_eq!(cmd["json"], true);

    let cmd = parse_command(&args("a11y example.com"), &default_flags()).unwrap();
    assert_eq!(cmd["url"], "https://example.com");

    let cmd = parse_command(&args("a11y about:blank"), &default_flags()).unwrap();
    assert_eq!(cmd["url"], "about:blank");

    assert!(parse_command(&args("a11y --tags"), &default_flags()).is_err());
    assert!(matches!(
        parse_command(
            &args("a11y --tags --selector #main"),
            &default_flags()
        ),
        Err(ParseError::MissingArguments { context, .. }) if context == "a11y --tags"
    ));
    assert!(matches!(
        parse_command(
            &args("a11y --selector --tags wcag2a"),
            &default_flags()
        ),
        Err(ParseError::MissingArguments { context, .. }) if context == "a11y --selector"
    ));
    assert!(parse_command(&args("a11y --bogus"), &default_flags()).is_err());
    assert!(parse_command(
        &args("a11y https://first.example https://second.example"),
        &default_flags()
    )
    .is_err());
}

#[test]
fn snapshot_accepts_long_and_short_options_together() {
    for command in [
        "snapshot -i -c -C -u -d 3 -s #main --delta --full",
        "snapshot -i --compact -C --urls -d 3 -s #main --delta --full",
    ] {
        let cmd = parse_command(&args(command), &default_flags()).unwrap();
        assert_eq!(cmd["action"], "snapshot");
        assert_eq!(cmd["interactive"], true);
        assert_eq!(cmd["compact"], true);
        assert_eq!(cmd["cursor"], true);
        assert_eq!(cmd["urls"], true);
        assert_eq!(cmd["maxDepth"], 3);
        assert_eq!(cmd["selector"], "#main");
        assert_eq!(cmd["delta"], true);
        assert_eq!(cmd["full"], true);
    }
}

#[test]
fn test_profiler_start() {
    let cmd = parse_command(&args("profiler start"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "profiler_start");
    assert!(cmd.get("categories").is_none());
}

#[test]
fn test_profiler_start_with_categories() {
    let cmd = parse_command(
        &args("profiler start --categories devtools.timeline,v8.execute"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "profiler_start");
    let categories = cmd["categories"].as_array().unwrap();
    assert_eq!(categories.len(), 2);
    assert_eq!(categories[0], "devtools.timeline");
    assert_eq!(categories[1], "v8.execute");
}

#[test]
fn test_profiler_start_categories_missing_value() {
    let result = parse_command(&args("profiler start --categories"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::MissingArguments { .. }
    ));
}

#[test]
fn test_profiler_stop_with_path() {
    let cmd = parse_command(&args("profiler stop trace.json"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "profiler_stop");
    assert_eq!(cmd["path"], "trace.json");
}

#[test]
fn test_profiler_stop_no_path() {
    let cmd = parse_command(&args("profiler stop"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "profiler_stop");
    assert!(cmd.get("path").is_none());
}

#[test]
fn test_profiler_invalid_subcommand() {
    let result = parse_command(&args("profiler foo"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::UnknownSubcommand { .. }
    ));
}

#[test]
fn test_profiler_missing_subcommand() {
    let result = parse_command(&args("profiler"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::MissingArguments { .. }
    ));
}

#[test]
fn test_trace_start() {
    let cmd = parse_command(&args("trace start"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "trace_start");
}

#[test]
fn test_trace_stop_with_path() {
    let cmd = parse_command(&args("trace stop ./trace.zip"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "trace_stop");
    assert_eq!(cmd["path"], "./trace.zip");
}

#[test]
fn test_trace_stop_without_path() {
    let cmd = parse_command(&args("trace stop"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "trace_stop");
    assert!(cmd.get("path").is_none() || cmd["path"].is_null());
}

#[test]
fn test_inspect() {
    let cmd = parse_command(&args("inspect"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "inspect");
}

#[test]
fn test_get_cdp_url() {
    let cmd = parse_command(&args("get cdp-url"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "cdp_url");
}

#[test]
fn test_snapshot_depth_rejects_invalid_operands() {
    let err = parse_command(&args("snapshot --depth --full"), &default_flags()).unwrap_err();
    assert!(
        matches!(
            &err,
            ParseError::MissingArguments { context, .. }
                if context.as_str() == "snapshot --depth"
        ),
        "{err:?}"
    );

    let err = parse_command(&args("snapshot --depth abc"), &default_flags())
        .unwrap_err()
        .format();
    assert!(err.contains("--depth expects an integer"), "{err}");

    let cmd = parse_command(&args("snapshot --depth -1"), &default_flags()).unwrap();
    assert_eq!(cmd["maxDepth"], -1);

    let cmd = parse_command(&args("snapshot --depth 3 --full"), &default_flags()).unwrap();
    assert_eq!(cmd["maxDepth"], 3);
    assert_eq!(cmd["full"], true);
}
