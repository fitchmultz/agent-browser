use super::*;

fn saved_flow(name: &str, body: &str) -> Value {
    let rec = recorder();
    let entries = [entry(
        "api",
        "https://api.example.com.ar/movies",
        "XHR",
        "application/json",
        body,
    )];
    let (flow, _) = build_flow_value(SaveInput {
        name,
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
    .unwrap();
    flow
}

#[test]
fn a_saved_body_that_reports_ok_records_the_flag_and_bumps_the_version() {
    let flow = saved_flow("flagged", r#"{"ok":true,"movies":[{"id":1}],"total":1}"#);
    let req = &flow["steps"][0]["requests"][0];
    assert_eq!(req["expect"]["okFlags"], json!([["ok", true]]));
    assert_eq!(flow["version"], FLOW_VERSION_OK_FLAGS);
    // A body with no flag keeps the first format, and no `okFlags` at all.
    let plain = saved_flow("plain", r#"{"movies":[{"id":1}],"total":1}"#);
    assert!(plain["steps"][0]["requests"][0]["expect"]
        .get("okFlags")
        .is_none());
    assert_eq!(plain["version"], FLOW_VERSION);
    // A recorded `ok: false` says the call failed: never an expected value.
    let failed = saved_flow("failed", r#"{"ok":false,"id":1}"#);
    assert!(failed["steps"][0]["requests"][0]["expect"]
        .get("okFlags")
        .is_none());
    assert_eq!(failed["version"], FLOW_VERSION);
}

#[test]
fn a_flow_file_cannot_carry_flags_its_version_does_not_allow() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let base = json!({
        "name": "flags", "origin": "a.test", "startUrl": "https://a.test/",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x",
            "expect": { "okFlags": [["ok", true]] } }] }]
    });
    let with = |version: u32, flags: Value| {
        let mut v = base.clone();
        v["version"] = json!(version);
        v["steps"][0]["requests"][0]["expect"]["okFlags"] = flags;
        flow_of(v)
    };
    // The first format has no flags.
    write_flow(&with(FLOW_VERSION, json!([["ok", true]]))).unwrap();
    let err = load_flow("flags", None).unwrap_err();
    assert!(
        err.contains("version 1") && err.contains("okFlags"),
        "{err}"
    );
    // A flag a run cannot check is refused, and so is keeping one twice.
    for flags in [
        json!([["foo", true]]),
        json!([["ok", false]]),
        json!([["ok", true], ["ok", true]]),
    ] {
        write_flow(&with(FLOW_VERSION_OK_FLAGS, flags.clone())).unwrap();
        let err = load_flow("flags", None).unwrap_err();
        assert!(err.contains("re-save it"), "{flags}: {err}");
    }
    write_flow(&with(
        FLOW_VERSION_OK_FLAGS,
        json!([["ok", true], ["success", true]]),
    ))
    .unwrap();
    assert_eq!(
        load_flow("flags", None).unwrap().version,
        FLOW_VERSION_OK_FLAGS
    );
}

#[test]
fn a_newer_file_is_never_skipped_for_another_origins_flow() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    for host in ["a.example", "b.example"] {
        std::fs::create_dir_all(dir.path().join(host)).unwrap();
    }
    let future = serde_json::to_string(&json!({
        "version": 3, "name": "search", "origin": "a.example", "startUrl": "https://a.example/",
        "futureField": 1, "steps": []
    }))
    .unwrap();
    std::fs::write(dir.path().join("a.example").join("search.json"), future).unwrap();
    let older = flow_of(json!({
        "name": "search", "origin": "b.example", "startUrl": "https://b.example/"
    }));
    std::fs::write(
        dir.path().join("b.example").join("search.json"),
        serde_json::to_string(&older).unwrap(),
    )
    .unwrap();
    // Asking for the newer origin, or for no origin at all, names its version
    // instead of quietly running the other origin's flow.
    for origin in [Some("a.example"), None] {
        let err = load_flow("search", origin).unwrap_err();
        assert!(err.contains("version 3"), "{origin:?}: {err}");
        assert!(err.contains("newer agent-browser"), "{origin:?}: {err}");
    }
    // An origin that names the readable flow still loads it.
    assert_eq!(
        load_flow("search", Some("b.example")).unwrap().origin,
        "b.example"
    );
    // A version larger than u32::MAX (which would wrap to 1 if narrowed) or
    // an undecodable version fails closed rather than loading another origin.
    for bad_version in [json!(4_294_967_297_u64), json!("future")] {
        let bad = serde_json::to_string(&json!({
            "version": bad_version, "name": "search", "origin": "a.example",
            "startUrl": "https://a.example/", "steps": []
        }))
        .unwrap();
        std::fs::write(dir.path().join("a.example").join("search.json"), bad).unwrap();
        for origin in [Some("a.example"), None] {
            let err = load_flow("search", origin).unwrap_err();
            assert!(
                err.contains("unsupported version"),
                "{bad_version} {origin:?}: {err}"
            );
        }
    }
    let missing = serde_json::to_string(&json!({
        "name": "search", "origin": "a.example", "startUrl": "https://a.example/", "steps": []
    }))
    .unwrap();
    std::fs::write(dir.path().join("a.example").join("search.json"), missing).unwrap();
    for origin in [Some("a.example"), None] {
        let err = load_flow("search", origin).unwrap_err();
        assert!(
            err.contains("missing a version"),
            "missing {origin:?}: {err}"
        );
    }
}

#[test]
fn a_v1_file_cannot_list_an_empty_ok_flags() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    std::fs::create_dir_all(dir.path().join("a.test")).unwrap();
    let path = dir.path().join("a.test").join("empty.json");
    let saved = |version: u32| {
        serde_json::to_string(&json!({
            "version": version, "name": "empty", "origin": "a.test",
            "startUrl": "https://a.test/",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET",
                "url": "https://a.test/x", "expect": { "okFlags": [] } }] }]
        }))
        .unwrap()
    };
    std::fs::write(&path, saved(FLOW_VERSION)).unwrap();
    let err = load_flow("empty", None).unwrap_err();
    assert!(
        err.contains("version 1") && err.contains("okFlags"),
        "{err}"
    );
    // At the flag version an empty list is simply no flag.
    std::fs::write(&path, saved(FLOW_VERSION_OK_FLAGS)).unwrap();
    assert_eq!(
        load_flow("empty", None).unwrap().version,
        FLOW_VERSION_OK_FLAGS
    );
}

#[cfg(unix)]
#[test]
fn flow_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.example").join("f.json");
    create_private_dirs(path.parent().unwrap()).unwrap();
    write_private(&path, "{}").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = std::fs::metadata(path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
}

#[cfg(unix)]
#[test]
fn flow_files_are_replaced_atomically_and_leave_no_temp_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let site = dir.path();
    let path = site.join("f.json");
    let names = |dir: &std::path::Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };

    write_private(&path, "{\"old\":true}").unwrap();
    write_private(&path, "{\"new\":true}").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"new\":true}");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(
        names(site),
        vec!["f.json".to_string()],
        "a temp file leaked"
    );

    // A write that cannot replace its target fails without touching it.
    let blocked = site.join("blocked.json");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("keep"), "keep").unwrap();
    assert!(write_private(&blocked, "nope").is_err());
    assert_eq!(
        std::fs::read_to_string(blocked.join("keep")).unwrap(),
        "keep"
    );
    assert_eq!(
        names(site),
        vec!["blocked.json".to_string(), "f.json".to_string()],
        "a temp file leaked"
    );
}

#[test]
fn temp_files_beside_a_flow_are_not_flows() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let site = dir.path().join("site.test");
    std::fs::create_dir_all(&site).unwrap();
    let flow = flow_of(json!({
        "name": "f",
        "origin": "site.test",
        "startUrl": "https://site.test/",
    }));
    let text = serde_json::to_string_pretty(&flow).unwrap();
    std::fs::write(site.join("f.json"), &text).unwrap();
    // A save in flight, or a crash before its rename, leaves a temp file.
    std::fs::write(site.join(".flow-x.tmp"), &text).unwrap();
    std::fs::write(site.join("f.json.tmp"), &text).unwrap();

    let flows = list_flows(None);
    assert_eq!(flows.len(), 1, "{flows:?}");
    assert_eq!(flows[0]["name"], "f");
    assert_eq!(load_flow("f", None).unwrap().name, "f");
}

#[test]
fn a_flow_file_with_an_unknown_field_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let flow = flow_of(json!({ "name": "f", "origin": "a.test", "startUrl": "https://a.test/" }));
    let path = write_flow(&flow).unwrap();
    let mut text: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    text["surprise"] = json!(true);
    std::fs::write(&path, serde_json::to_string(&text).unwrap()).unwrap();
    let err = load_flow("f", None).unwrap_err();
    assert!(err.contains("surprise"), "{err}");
}

#[test]
fn origins_must_be_plain_hostnames() {
    for ok in ["example.com", "127.0.0.1", "my-site.co.uk", "localhost"] {
        assert!(validate_origin(ok).is_ok(), "{ok}");
    }
    for bad in [
        "", "..", "a/b", "../x", "a..b", ".hidden", "a\\b", "a b", "x.com/",
    ] {
        assert!(validate_origin(bad).is_err(), "{bad}");
    }
    let flow = flow_of(json!({ "version": 1, "name": "x", "origin": "../escape" }));
    assert!(write_flow(&flow)
        .unwrap_err()
        .contains("invalid flow origin"));
    assert!(flow_path("a/b", "x").is_err());
}

#[test]
fn a_flow_whose_origin_does_not_match_its_directory_or_start_url_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let good = flow_of(
        json!({ "version": 1, "name": "f", "origin": "a.test", "startUrl": "https://a.test/", "steps": [] }),
    );
    let path = write_flow(&good).unwrap();
    // Moved under another origin's directory, or start URL edited.
    let moved = dir.path().join("b.test");
    std::fs::create_dir_all(&moved).unwrap();
    let moved_path = moved.join("f.json");
    std::fs::rename(&path, &moved_path).unwrap();
    let err = load_flow("f", Some("b.test")).unwrap_err();
    assert!(
        err.contains("does not match its origin directory b.test"),
        "{err}"
    );
    std::fs::remove_file(moved_path).unwrap();
    let mut edited = good;
    edited.start_url = "https://evil.test/".to_string();
    write_flow(&edited).unwrap();
    let err = load_flow("f", None).unwrap_err();
    assert!(
        err.contains("does not match its origin directory a.test"),
        "{err}"
    );
}

#[test]
fn a_saved_flow_reads_and_rewrites_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let rec = recorder();
    let entries = vec![entry(
        "api",
        "https://api.example.com.ar/movies?film=Film+One",
        "Fetch",
        "application/json",
        r#"{"movies":[{"id":1}]}"#,
    )];
    let (flow, _) = build_flow(SaveInput {
        name: "rt",
        recorder: &rec,
        commands: &rec.commands,
        description: Some("Movies"),
        entries: &entries,
        params: &[("film".to_string(), "Film One".to_string())],
        output: None,
        created_at: "2026-11-03T00:00:00Z".to_string(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let path = write_flow(&flow).unwrap();
    let first = std::fs::read_to_string(&path).unwrap();
    assert!(!first.contains("okFlags"), "{first}");
    let loaded = load_flow("rt", None).unwrap();
    assert_eq!(loaded.version, FLOW_VERSION);
    write_flow(&loaded).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
}
