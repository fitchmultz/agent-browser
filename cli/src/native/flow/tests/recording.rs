use super::*;

#[test]
fn recorded_cookie_receipts_are_bounded() {
    let mut recorder = FlowRecorder::default();
    recorder.begin_capture(None);
    for id in ["r1", "r2", "r3"] {
        recorder.note_set_cookie(id, 2);
    }
    assert!(recorder.set_cookie_requests.contains("r1"));
    assert!(recorder.set_cookie_requests.contains("r2"));
    assert!(!recorder.set_cookie_requests.contains("r3"));
}

#[test]
fn save_keeps_first_party_json_and_drops_credentials() {
    let rec = recorder();
    let entries = vec![
        entry(
            "doc",
            "https://www.example.com.ar/",
            "Document",
            "text/html",
            "<html>",
        ),
        entry(
            "api",
            "https://api.example.com.ar/movies?film=Film%20One",
            "Fetch",
            "application/json",
            r#"{"movies":[{"id":1}],"total":1}"#,
        ),
        entry(
            "ga",
            "https://www.google-analytics.com/collect",
            "XHR",
            "application/json",
            "{}",
        ),
    ];
    let params = vec![("film".to_string(), "Film One".to_string())];
    let (flow, report) = build_flow_value(SaveInput {
        name: "showtimes",
        recorder: &rec,
        commands: &rec.commands,
        description: None,
        entries: &entries,
        params: &params,
        output: None,
        created_at: "2026-10-26T00:00:00Z".to_string(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let req = &flow["steps"][0]["requests"][0];
    assert_eq!(
        req["url"],
        "https://api.example.com.ar/movies?film={{film}}"
    );
    assert!(req["headers"].get("Cookie").is_none());
    assert!(req["headers"].get("X-CSRF-Token").is_none());
    assert_eq!(req["expect"]["strippedAuth"], true);
    assert_eq!(req["expect"]["list"], "movies");
    assert_eq!(flow["steps"][0]["requests"].as_array().unwrap().len(), 1);
    assert_eq!(flow["output"], "s1r1");
    assert_eq!(flow["verifiedAt"], Value::Null);
    assert_eq!(flow["allowedHosts"], json!(["example.com.ar"]));
    assert_eq!(flow["version"], FLOW_VERSION);
    assert!(!serde_json::to_string(&flow).unwrap().contains("secret"));
    assert_eq!(report["gaps"][0]["step"], 2);
    assert_eq!(
        report["gaps"][0]["reason"],
        "no network traffic while this command ran"
    );
}

#[test]
fn save_fails_without_api_traffic() {
    let rec = recorder();
    let entries = vec![entry(
        "doc",
        "https://www.example.com.ar/",
        "Document",
        "text/html",
        "<html>",
    )];
    let err = build_flow_value(SaveInput {
        name: "showtimes",
        recorder: &rec,
        commands: &rec.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(err.contains("no first-party JSON requests"));
}

#[test]
fn recorder_ignores_flow_and_har_commands() {
    let mut r = FlowRecorder::default();
    r.begin_command("click", &json!({}), None, None);
    assert!(r.commands.is_empty());
    r.begin_capture(None);
    r.begin_command("flow_save", &json!({}), None, None);
    r.begin_command("har_start", &json!({}), None, None);
    r.begin_command(
        "click",
        &json!({ "id": "9", "action": "click" }),
        None,
        None,
    );
    assert_eq!(r.commands.len(), 1);
    assert!(r.commands[0].1.get("id").is_none());
}

#[test]
fn capture_accepts_only_flow() {
    assert!(parse_capture(&["flow".to_string()]).is_ok());
    let err = parse_capture(&["har".to_string()]).unwrap_err();
    assert!(
        err.contains("'har'") && err.contains("Supported: flow"),
        "{err}"
    );
}

#[test]
fn a_save_starts_at_the_last_navigation_after_the_previous_save() {
    let mut r = recorded(&[
        ("navigate", true),
        ("click", true),
        ("navigate", true),
        ("click", true),
    ]);
    assert_eq!(r.resolve_range(None, None).unwrap(), (3, 4));
    assert_eq!(r.resolve_range(Some(2), Some(3)).unwrap(), (2, 3));
    r.last_save_seq = 4;
    assert_eq!(r.unsaved_steps(), 0);
    assert!(r.resolve_range(None, None).is_err());
    let seq = r
        .begin_command("click", &json!({ "action": "click" }), None, None)
        .unwrap();
    r.finish_command(seq, true, None);
    assert_eq!(r.resolve_range(None, None).unwrap(), (5, 5));
    assert_eq!(r.resolve_range(Some(5), None).unwrap(), (5, 5));
    assert_eq!(r.unsaved_steps(), 1);
    assert!(r.resolve_range(Some(9), None).is_err());
    assert!(r.resolve_range(None, Some(9)).is_err());
}

#[test]
fn end_capture_reports_unsaved_steps_and_stops_recording() {
    let mut r = recorded(&[("navigate", true), ("click", true)]);
    r.last_save_seq = 1;
    assert_eq!(r.end_capture(), 1);
    assert!(!r.active());
    assert!(r.begin_command("click", &json!({}), None, None).is_none());
}

#[test]
fn launch_commands_are_not_steps() {
    let mut r = recorded(&[]);
    assert!(r
        .begin_command("launch", &json!({ "capture": ["flow"] }), None, None)
        .is_none());
}

#[test]
fn failed_steps_are_kept_and_flagged() {
    let r = recorded(&[("navigate", true), ("click", false)]);
    assert!(r.is_ok(1));
    assert!(!r.is_ok(2));
    assert_eq!(r.commands.len(), 2);
}

#[test]
fn a_suspended_recorder_records_nothing() {
    let mut r = recorded(&[("navigate", true)]);
    r.set_suspended(true);
    assert!(r.begin_command("click", &json!({}), None, None).is_none());
    r.tag_now("late");
    assert!(r.request_tags.is_empty());
}

#[test]
fn a_marker_never_moves_back_when_an_earlier_range_is_saved() {
    let mut r = recorded(&[("navigate", true), ("click", true), ("click", true)]);
    r.mark_saved(3);
    r.mark_saved(1);
    assert_eq!(r.last_save_seq, 3);
    assert_eq!(r.unsaved_steps(), 0);
}

#[test]
fn a_command_that_is_not_recorded_stops_tagging_requests_to_the_last_step() {
    let mut r = recorded(&[("navigate", true)]);
    r.tag_now("belongs-to-step-1");
    r.untag_current();
    r.tag_now("from-an-unrecorded-command");
    assert_eq!(r.request_tags.len(), 1);
    assert!(r.request_tags.contains_key("belongs-to-step-1"));
}

#[test]
fn a_request_belongs_to_the_command_running_when_it_started() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    let click = json!({ "action": "click", "selector": "#a" });
    r.begin_command_at(100.0, "click", &click, None, None);
    r.begin_command_at(101.0, "click", &click, None, None);
    // Read after the second command began, but started during the first.
    r.tag("late", 100.5);
    r.tag("second", 101.5);
    r.tag("before", 99.0);
    assert_eq!(r.request_tags.get("late"), Some(&1));
    assert_eq!(r.request_tags.get("second"), Some(&2));
    assert_eq!(r.request_tags.get("before"), None);
    // A command that is not recorded owns the requests that start in it.
    r.untag_current();
    r.tag("unrecorded", f64::MAX);
    assert_eq!(r.request_tags.get("unrecorded"), None);
}
