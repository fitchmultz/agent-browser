use std::time::Duration;

use super::*;
use crate::native::flow::{FieldTraits, FlowRecorder};

fn entry(id: &str, url: &str, rtype: &str, mime: &str, body: &str) -> HarEntry {
    HarEntry {
        request_id: id.to_string(),
        method: "GET".to_string(),
        url: url.to_string(),
        resource_type: rtype.to_string(),
        status: Some(200),
        mime_type: mime.to_string(),
        response_body_size: body.len() as i64,
        response_body: Some(body.to_string()),
        http_version: "HTTP/2.0".to_string(),
        ..HarEntry::default()
    }
}

fn post(id: &str, url: &str, body: &str, response: &str) -> HarEntry {
    HarEntry {
        method: "POST".to_string(),
        post_data: Some(body.to_string()),
        request_body_size: body.len() as i64,
        ..entry(id, url, "Fetch", "application/json", response)
    }
}

struct Session {
    recorder: FlowRecorder,
    entries: Vec<HarEntry>,
}

impl Session {
    fn new() -> Session {
        let mut recorder = FlowRecorder::default();
        recorder.begin_passive(None);
        Session {
            recorder,
            entries: Vec::new(),
        }
    }

    fn step(&mut self, action: &str, cmd: Value) -> &mut Session {
        self.recorder
            .begin_command(action, &cmd, None, None)
            .expect("a passive step");
        self
    }

    fn fill(&mut self, selector: &str, value: &str, hint: &str) -> &mut Session {
        let traits = FieldTraits {
            input_type: "text".to_string(),
            autocomplete: String::new(),
            hint: hint.to_string(),
        };
        self.recorder
            .begin_command(
                "fill",
                &json!({ "action": "fill", "selector": selector, "value": value }),
                None,
                Some(&traits),
            )
            .expect("a passive fill");
        self
    }

    fn made(&mut self, entry: HarEntry) -> &mut Session {
        self.recorder.tag_now(&entry.request_id);
        self.entries.push(entry);
        self
    }

    fn save_with(&self, read_only: bool) -> Option<(String, PathBuf)> {
        let empty = std::collections::HashMap::new();
        auto_save(AutoInput {
            recorder: &self.recorder,
            entries: &self.entries,
            created_at: "2026-12-12T00:00:00Z".to_string(),
            login_wall: false,
            read_only,
            candidate_local_names: &empty,
        })
    }

    fn save(&self) -> Option<(String, PathBuf)> {
        self.save_with(false)
    }
}

fn watch_flows() -> (crate::test_utils::EnvGuard<'static>, tempfile::TempDir) {
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    let dir = tempfile::tempdir().unwrap();
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    (guard, dir)
}

fn table_session() -> Session {
    table_session_answering(r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1}"#)
}

fn table_session_answering(body: &str) -> Session {
    let mut s = Session::new();
    s.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/table/" }),
    )
    .made(entry(
        "doc",
        "https://shop.test/table/",
        "Document",
        "text/html",
        "<html></html>",
    ));
    s.fill("#search", "Kettle", "search items").made(entry(
        "rows",
        "https://shop.test/table/api/rows?q=Kettle",
        "Fetch",
        "application/json",
        body,
    ));
    s.step("wait", json!({ "action": "wait", "ms": 300 }));
    s
}

fn written(dir: &Path, name: &str) -> Value {
    let path = dir.join("shop.test").join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn stamp_verified(path: &Path) -> String {
    let mut flow: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    flow["verifiedAt"] = json!("2026-12-12T01:00:00Z");
    let text = flow.to_string();
    std::fs::write(path, &text).unwrap();
    text
}

fn set_mtime(path: &Path, at: SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir.join("shop.test"))
        .unwrap()
        .flatten()
        .map(|e| {
            e.file_name()
                .to_string_lossy()
                .trim_end_matches(".json")
                .to_string()
        })
        .collect();
    out.sort();
    out
}

#[test]
fn search_and_debounced_fetch_become_named_flow() {
    let (_guard, dir) = watch_flows();
    let (name, path) = table_session().save().expect("a flow");
    assert_eq!(name, "table-rows");
    assert_eq!(path.file_name().unwrap(), "table-rows.json");
    let flow = written(dir.path(), "table-rows");
    assert_eq!(flow["provenance"], "auto");
    assert_eq!(flow["startUrl"], "https://shop.test/table/");
    assert_eq!(flow["params"][0]["name"], "search");
    assert_eq!(
        flow["steps"][1]["requests"][0]["url"],
        "https://shop.test/table/api/rows?q={{search}}"
    );
    assert!(flow["writes"].as_array().unwrap().is_empty());
    // Nothing was recorded before the user acted.
    assert_eq!(flow["steps"][0]["requests"].as_array().unwrap().len(), 0);
}

#[test]
fn unsavable_sessions_write_nothing() {
    let (_guard, dir) = watch_flows();

    // Opening and snapshotting without interactive steps.
    let mut non_interactive = Session::new();
    non_interactive
        .step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        )
        .made(entry(
            "doc",
            "https://shop.test/table/",
            "Document",
            "text/html",
            "<html></html>",
        ));
    non_interactive.step("snapshot", json!({ "action": "snapshot" }));

    // Interactive click with no parameters.
    let mut no_param = Session::new();
    no_param.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/table/" }),
    );
    no_param
        .step(
            "click",
            json!({ "action": "click", "selector": "#refresh" }),
        )
        .made(entry(
            "rows",
            "https://shop.test/table/api/rows",
            "Fetch",
            "application/json",
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        ));

    // Typed value that stays literal inside a longer request value.
    let mut literal_body = Session::new();
    literal_body.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/table/" }),
    );
    literal_body
        .fill("#search", "Kettle", "search items")
        .made(post(
            "rows",
            "https://shop.test/table/api/search",
            r#"{"q":"Kettle and more"}"#,
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        ));

    // Typed value that never reaches any recorded request.
    let mut unreached_fill = Session::new();
    unreached_fill.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/table/" }),
    );
    unreached_fill
        .fill("#search", "Kettle", "search items")
        .made(entry(
            "tips",
            "https://shop.test/api/recommendations",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1,"name":"Kettle"}]}"#,
        ));

    // A short typed value alone leaves no retargetable parameter.
    let mut short_only = Session::new();
    short_only.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/checkout/" }),
    );
    short_only.fill("#qty", "2", "quantity").made(post(
        "order",
        "https://shop.test/api/order?qty=2",
        r#"{"qty":2}"#,
        r#"{"orderId":"ord-1"}"#,
    ));

    for (label, session) in [
        ("non-interactive", non_interactive),
        ("no-param", no_param),
        ("literal-body", literal_body),
        ("unreached-fill", unreached_fill),
        ("short-only", short_only),
    ] {
        assert!(session.save().is_none(), "{label}");
        assert!(!dir.path().join("shop.test").exists(), "{label}");
    }
}

#[test]
fn read_only_session_saves_no_flow_that_writes() {
    let (_guard, dir) = watch_flows();
    let mut s = Session::new();
    s.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/table/" }),
    );
    s.fill("#search", "Kettle", "search items").made(post(
        "rows",
        "https://shop.test/table/api/search",
        r#"{"q":"Kettle"}"#,
        r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
    ));
    assert!(s.save_with(true).is_none());
    assert!(!dir.path().join("shop.test").exists());
    assert!(s.save().is_some());
}

#[test]
fn checkout_keeps_cart_write_from_before_last_page() {
    let (_guard, dir) = watch_flows();
    let mut s = Session::new();
    s.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/checkout/" }),
    );
    s.step("click", json!({ "action": "click", "selector": "#add" }))
        .made(post(
            "cart",
            "https://shop.test/api/cart/add",
            r#"{"item":"kettle"}"#,
            r#"{"cart":["kettle"]}"#,
        ));
    s.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/checkout/checkout.html" }),
    );
    for (selector, value) in [
        ("#name", "Ana"),
        ("#email", "ana@example.test"),
        ("#street", "Main 1"),
        ("#city", "Lima"),
        ("#postcode", "15001"),
    ] {
        s.fill(selector, value, selector);
    }
    s.made(post(
        "order",
        "https://shop.test/api/order",
        r#"{"name":"Ana","email":"ana@example.test","street":"Main 1","city":"Lima","postcode":"15001"}"#,
        r#"{"orderId":"ord-1","total":42}"#,
    ));
    let (name, _path) = s.save().expect("a flow");
    assert_eq!(name, "checkout-order");
    let flow = written(dir.path(), "checkout-order");
    let urls: Vec<&str> = flow["writes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["url"].as_str().unwrap())
        .collect();
    assert!(
        urls.iter().any(|u| u.ends_with("/api/cart/add")),
        "{urls:?}"
    );
    assert_eq!(flow["output"], "s8r1");
    assert_eq!(flow["params"].as_array().unwrap().len(), 5);
}

#[test]
fn short_typed_value_stays_literal_alongside_regular_param() {
    let (_guard, dir) = watch_flows();
    let mut s = Session::new();
    s.step(
        "navigate",
        json!({ "action": "navigate", "url": "https://shop.test/checkout/" }),
    );
    s.fill("#name", "Ana", "name");
    s.fill("#qty", "2", "quantity").made(post(
        "order",
        "https://shop.test/api/order",
        r#"{"name":"Ana","qty":2}"#,
        r#"{"orderId":"ord-1"}"#,
    ));
    let (name, _path) = s.save().expect("a flow that types a short value");
    assert_eq!(name, "checkout-order");
    let flow = written(dir.path(), "checkout-order");
    let params: Vec<&str> = flow["params"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(params, vec!["name"], "{}", flow["params"]);
    assert_eq!(flow["steps"][2]["command"]["value"], "2");
    let body = flow["steps"][2]["requests"][0]["body"].as_str().unwrap();
    assert!(body.contains("\"qty\":2"), "{body}");
    assert!(body.contains("\"name\":\"{{name}}\""), "{body}");
    assert_eq!(flow["writes"][0]["method"], "POST");
    assert_eq!(flow["writes"][0]["url"], "https://shop.test/api/order");
}

#[test]
fn manual_and_unreadable_flows_are_never_overwritten() {
    let (_guard, dir) = watch_flows();
    let origin = dir.path().join("shop.test");
    for (primary, fallback) in [
        (
            r#"{"version":1,"name":"table-rows","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"observed","steps":[]}"#,
            r#"{"version":1,"name":"table-rows-auto","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"observed","steps":[]}"#,
        ),
        (r#"{"version":99,"future":true}"#, r#"{"version":99}"#),
    ] {
        let _ = std::fs::remove_dir_all(&origin);
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::write(origin.join("table-rows.json"), primary).unwrap();

        let (name, path) = table_session().save().expect("fallback auto name");
        assert_eq!(name, "table-rows-auto");
        assert_eq!(path.file_name().unwrap(), "table-rows-auto.json");
        assert_eq!(
            std::fs::read_to_string(origin.join("table-rows.json")).unwrap(),
            primary
        );

        std::fs::write(origin.join("table-rows-auto.json"), fallback).unwrap();
        assert!(table_session().save().is_none());
    }
}

#[test]
fn same_shape_keeps_verified_flow_and_touches_mtime() {
    let (_guard, dir) = watch_flows();
    table_session().save().expect("a flow");
    let path = dir.path().join("shop.test").join("table-rows.json");
    stamp_verified(&path);
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    set_mtime(&path, past);

    let (name, saved) = table_session().save().expect("the same flow");
    assert_eq!(name, "table-rows");
    assert_eq!(saved, path);
    assert_eq!(
        written(dir.path(), "table-rows")["verifiedAt"],
        "2026-12-12T01:00:00Z"
    );
    assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > past);

    // An extra read-only step renumbers steps without changing the flow shape.
    let mut with_snapshot = Session::new();
    with_snapshot
        .step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        )
        .made(entry(
            "doc",
            "https://shop.test/table/",
            "Document",
            "text/html",
            "<html></html>",
        ));
    with_snapshot.step("snapshot", json!({ "action": "snapshot" }));
    with_snapshot
        .fill("#search", "Kettle", "search items")
        .made(entry(
            "rows",
            "https://shop.test/table/api/rows?q=Kettle",
            "Fetch",
            "application/json",
            r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1}"#,
        ));
    with_snapshot.step("wait", json!({ "action": "wait", "ms": 300 }));
    let (name, saved) = with_snapshot.save().expect("same shape with snapshot");
    assert_eq!(name, "table-rows");
    assert_eq!(saved, path);
    assert_eq!(
        written(dir.path(), "table-rows")["verifiedAt"],
        "2026-12-12T01:00:00Z"
    );
}

#[test]
fn same_shape_refreshes_a_new_replay_requirement() {
    use crate::native::flow::{write_flow, Tier};

    let (_guard, _dir) = watch_flows();
    let record = |sets_cookie, snapshot| {
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/gallery/" }),
        );
        if snapshot {
            // An extra step changes the request IDs without changing what they send.
            s.step("snapshot", json!({ "action": "snapshot" }));
        }
        s.step("click", json!({ "action": "click", "selector": "#violet" }))
            .made(HarEntry {
                request_id: "preference".to_string(),
                method: "POST".to_string(),
                url: "https://shop.test/gallery/api/preference".to_string(),
                post_data: Some("color=Violet".to_string()),
                resource_type: "Fetch".to_string(),
                status: Some(200),
                mime_type: "text/plain".to_string(),
                ..HarEntry::default()
            });
        if sets_cookie {
            s.recorder.note_set_cookie("preference", 1);
        }
        s.fill("#search", "Tulip", "search flowers").made(entry(
            "flowers",
            "https://shop.test/gallery/api/flowers?q=Tulip",
            "Fetch",
            "application/json",
            r#"{"flowers":[{"color":"Violet"}]}"#,
        ));
        for seq in 1..=s.recorder.begun().unwrap() {
            s.recorder.finish_command(seq, true, None);
        }
        s
    };

    let (name, path) = record(false, false).save().unwrap();
    let mut saved = read_flow(&path).unwrap();
    assert_eq!(saved.request(&saved.output).unwrap().tier, None);

    // A successful run can learn the page tier and verify the flow.
    saved.steps[2].requests[0].tier = Some(Tier::Page);
    write_flow(&saved).unwrap();
    let learned = stamp_verified(&path);
    let without_marker = record(false, true);
    assert_eq!(without_marker.save().unwrap(), (name.clone(), path.clone()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), learned);

    let with_marker = record(true, true);
    assert_eq!(with_marker.save().unwrap(), (name.clone(), path.clone()));
    let saved = read_flow(&path).unwrap();
    assert_eq!(
        saved.request(&saved.output).unwrap().tier,
        Some(Tier::Replay)
    );
    assert_eq!(saved.verified_at, None);

    let verified = stamp_verified(&path);
    assert_eq!(with_marker.save().unwrap(), (name.clone(), path.clone()));
    assert_eq!(without_marker.save().unwrap(), (name, path.clone()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), verified);
}

#[test]
fn drifted_headers_or_response_shape_replace_stale_flow() {
    let (_guard, dir) = watch_flows();
    table_session().save().expect("a flow");
    let path = dir.path().join("shop.test").join("table-rows.json");
    stamp_verified(&path);

    // Request header drift replaces the file and drops the verified stamp.
    let mut s = table_session();
    s.entries[1]
        .request_headers
        .push(("X-Api-Version".to_string(), "2026-02-01".to_string()));
    let (name, saved) = s.save().expect("header drift save");
    assert_eq!(name, "table-rows");
    assert_eq!(saved, path);
    let flow = written(dir.path(), "table-rows");
    assert_eq!(
        flow["steps"][1]["requests"][0]["headers"]["X-Api-Version"],
        "2026-02-01"
    );
    assert_eq!(flow["verifiedAt"], Value::Null);

    // Response shape drift also replaces the file and drops the verified stamp.
    stamp_verified(&path);
    let (name, saved) = table_session_answering(r#"{"items":[{"id":1,"name":"Kettle"}]}"#)
        .save()
        .expect("shape drift save");
    assert_eq!(name, "table-rows");
    assert_eq!(saved, path);
    let flow = written(dir.path(), "table-rows");
    assert_eq!(flow["verifiedAt"], Value::Null);
    assert_eq!(
        flow["steps"][1]["requests"][0]["expect"]["signature"]["object"]["items"]["array"]
            ["object"]["id"]["scalar"],
        "number"
    );
}

#[test]
fn oldest_auto_flows_evict_first_and_manual_ones_stay() {
    let (_guard, dir) = watch_flows();
    let origin = dir.path().join("shop.test");
    std::fs::create_dir_all(&origin).unwrap();
    for i in 0..AUTO_FLOW_KEEP {
        let path = origin.join(format!("old{i}.json"));
        std::fs::write(
            &path,
            format!(
                r#"{{"version":1,"name":"old{i}","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"auto","steps":[]}}"#
            ),
        )
        .unwrap();
        set_mtime(
            &path,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + i as u64),
        );
    }
    std::fs::write(
        origin.join("mine.json"),
        r#"{"version":1,"name":"mine","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"observed","steps":[]}"#,
    )
    .unwrap();
    table_session().save().expect("a flow");
    let names = names(dir.path());
    assert_eq!(
        names.iter().filter(|n| n.starts_with("old")).count(),
        AUTO_FLOW_KEEP - 1,
        "{names:?}"
    );
    assert!(!names.contains(&"old0".to_string()), "{names:?}");
    assert!(names.contains(&"mine".to_string()), "{names:?}");
    assert!(names.contains(&"table-rows".to_string()), "{names:?}");
}

#[test]
fn soft_failure_never_replaces_healthy_flow() {
    let (_guard, dir) = watch_flows();
    table_session().save().expect("a flow");
    let path = dir.path().join("shop.test").join("table-rows.json");
    let healthy = stamp_verified(&path);

    for body in [
        r#"{"ok":false,"error":"maintenance","data":null}"#,
        r#"{"success":false,"errors":["bad search"],"rows":[]}"#,
        r#"{"rows":[{"id":1,"name":"Kettle"}],"error":{"code":500}}"#,
    ] {
        assert!(table_session_answering(body).save().is_none(), "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), healthy, "{body}");
    }

    let (_name, saved) = table_session_answering(
        r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1,"ok":true,"error":null}"#,
    )
    .save()
    .expect("a flow");
    assert_eq!(saved, path);
}

#[test]
fn page_path_label_and_slug_normalize_names() {
    assert_eq!(
        path_label("https://shop.test/checkout/checkout.html"),
        Some("checkout".to_string())
    );
    assert_eq!(
        path_label("https://shop.test/table/index.html"),
        Some("table".to_string())
    );
    assert_eq!(path_label("https://shop.test/"), None);
    assert_eq!(slug("Merry-Go Round"), "merry-go-round");
}
