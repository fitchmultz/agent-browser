use super::*;

#[test]
fn save_lists_every_write_the_recording_caused() {
    let rec = recorder();
    let mut buy = entry(
        "buy",
        "https://www.example.com.ar/cart?x=1",
        "XHR",
        "text/plain",
        "ok",
    );
    buy.method = "POST".to_string();
    let mut r = rec;
    r.tag_now("buy");
    let entries = vec![
        entry(
            "api",
            "https://api.example.com.ar/movies",
            "Fetch",
            "application/json",
            r#"{"movies":[]}"#,
        ),
        buy,
    ];
    let (flow, _) = build_flow_value(SaveInput {
        name: "f",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let writes = flow["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["method"], "POST");
    assert_eq!(writes[0]["kind"], "explicit");
    assert_eq!(writes[0]["url"], "https://www.example.com.ar/cart?x=1");
    assert_eq!(writes[0]["id"], "s2w1");
    assert!(
        flow_of(flow.clone()).replay_only_writes().len() == 1
            && write_ids(&flow_of(flow.clone())).is_empty()
    );
}

#[test]
fn a_write_the_flow_does_not_keep_starts_the_output_on_the_replay_tier() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/checkout" }),
        None,
        None,
    );
    r.tag_now("form");
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "@e9" }),
        None,
        None,
    );
    r.tag_now("order");
    let form_post = |id: &str| {
        let mut e = finished(entry(
            id,
            "https://www.example.com.ar/checkout",
            "XHR",
            "text/plain",
            "accepted",
        ));
        e.method = "POST".to_string();
        e.post_data = Some("card=abc".to_string());
        e
    };
    let order = entry(
        "order",
        "https://api.example.com.ar/api/order",
        "Fetch",
        "application/json",
        r#"{"order":7}"#,
    );
    let save = |r: &FlowRecorder, entries: &[HarEntry], output: &str| {
        build_flow_value(SaveInput {
            name: "buy",
            recorder: r,
            commands: &r.commands,
            description: None,
            entries,
            params: &[],
            output: Some(output),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap()
    };
    // The checkout form post stays a write the flow cannot send over HTTP,
    // so the order starts on the replay tier and the report says why.
    let (flow, report) = save(&r, &[form_post("form"), order], "s2r1");
    assert_eq!(flow["writes"][0]["id"], "s1w1");
    assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
    let reasons: Vec<String> = report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|g| Some(format!("{}: {}", g["step"], g["reason"].as_str()?)))
        .collect();
    assert!(
        reasons
            .iter()
            .any(|r| r.starts_with("1: ") && r.contains("cannot repeat over HTTP")),
        "{reasons:?}"
    );
    // A write after the output step leaves its tier alone.
    let mut after = FlowRecorder::default();
    after.begin_capture(None);
    after.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/checkout" }),
        None,
        None,
    );
    after.tag_now("out");
    after.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "@e9" }),
        None,
        None,
    );
    after.tag_now("late");
    let output_only = entry(
        "out",
        "https://api.example.com.ar/api/order",
        "Fetch",
        "application/json",
        r#"{"order":7}"#,
    );
    let (kept, _) = save(&after, &[output_only, form_post("late")], "s1r1");
    assert_eq!(kept["steps"][0]["requests"][0]["tier"], Value::Null);
}

#[test]
fn a_third_party_write_does_not_pin_the_output_to_replay() {
    use memory::{MemorySenders, Scripted};
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.tag_now("beacon");
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "@e4" }),
        None,
        None,
    );
    r.tag_now("read");
    let mut beacon = entry(
        "beacon",
        "https://analytics.other.test/v1/t",
        "XHR",
        "text/plain",
        "ok",
    );
    beacon.method = "POST".to_string();
    let read = entry(
        "read",
        "https://api.example.com.ar/api/search?page=1",
        "Fetch",
        "application/json",
        r#"{"items":[]}"#,
    );
    let (flow, report) = build_flow_value(SaveInput {
        name: "search",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[beacon, read],
        params: &[],
        output: Some("s2r1"),
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(flow["writes"][0]["id"], "s1w1");
    assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
    assert!(
        !report["gaps"].to_string().contains("replay tier"),
        "{report}"
    );
    let flow = flow_of(flow);
    assert!(flow.run_writes().is_empty(), "no --allow-write needed");
    let requests = prepare(&flow, &[]).unwrap();
    assert_eq!(requests.len(), 1);
    let mut senders =
        MemorySenders::default().answer(Tier::Http, "s2r1", Scripted::json(200, r#"{"items":[]}"#));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(
        results.iter().all(|r| r.ok),
        "{:?}",
        results
            .iter()
            .map(|r| (r.id.as_str(), r.status))
            .collect::<Vec<_>>()
    );
    assert_eq!(senders.sent, vec![(Tier::Http, "s2r1".to_string())]);
}

#[test]
fn a_first_party_write_the_flow_cannot_send_pins_the_whole_run_to_the_replay_tier() {
    use memory::{MemorySenders, Scripted};
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/cart" }),
        None,
        None,
    );
    r.tag_now("cart");
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "#pay" }),
        None,
        None,
    );
    r.tag_now("form");
    r.begin_command(
        "click",
        &json!({ "id": "3", "action": "click", "selector": "#done" }),
        None,
        None,
    );
    r.tag_now("order");
    let mut cart = entry(
        "cart",
        "https://api.example.com.ar/api/cart",
        "Fetch",
        "application/json",
        r#"{"cart":[7]}"#,
    );
    cart.method = "POST".to_string();
    cart.post_data = Some(r#"{"id":7}"#.to_string());
    let mut form = finished(entry(
        "form",
        "https://www.example.com.ar/checkout",
        "XHR",
        "text/plain",
        "accepted",
    ));
    form.method = "POST".to_string();
    form.post_data = Some("card=abc".to_string());
    let order = entry(
        "order",
        "https://api.example.com.ar/api/order",
        "Fetch",
        "application/json",
        r#"{"order":7}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "buy",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[cart, form, order],
        params: &[],
        output: Some("s3r1"),
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(flow["writes"][0]["id"], "s1r1");
    assert_eq!(flow["writes"][1]["id"], "s2w1");
    // The kept write before the unkept one starts on replay too, or it
    // would land over HTTP first and the replay would refuse to repeat it.
    assert_eq!(flow["steps"][0]["requests"][0]["tier"], "replay");
    assert_eq!(flow["steps"][2]["requests"][0]["tier"], "replay");
    let flow = flow_of(flow);
    let requests = prepare(&flow, &[]).unwrap();
    assert_eq!(
        requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["s1r1", "s3r1"]
    );
    let mut senders = MemorySenders::default()
        .answer(Tier::Replay, "s1r1", Scripted::json(200, r#"{"cart":[7]}"#))
        .answer(Tier::Replay, "s3r1", Scripted::json(200, r#"{"order":7}"#));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(
        results.iter().all(|r| r.ok),
        "{:?}",
        results
            .iter()
            .map(|r| (r.id.as_str(), r.status))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        senders.sent,
        vec![
            (Tier::Replay, "s1r1".to_string()),
            (Tier::Replay, "s3r1".to_string()),
        ],
        "no write goes out over HTTP before the replay"
    );
    assert_eq!(senders.times("s1r1"), 1);
}

/// A page that reports on load, then reads rows: step 1 tags `event` and
/// step 2 tags `rows`, so the report's recorded entry is the only thing
/// that decides whether the read starts on the replay tier.
fn save_with_a_report(mut event: HarEntry, cookie_in_extra_info: bool) -> (Value, Value) {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/rows" }),
        None,
        None,
    );
    r.tag_now("event");
    if cookie_in_extra_info {
        r.note_set_cookie("event", 1);
    }
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "#rows" }),
        None,
        None,
    );
    r.tag_now("rows");
    event.method = "POST".to_string();
    event.post_data = Some(r#"{"app":"rows","type":"visit"}"#.to_string());
    let rows = entry(
        "rows",
        "https://www.example.com.ar/api/rows?q=Kettle",
        "Fetch",
        "application/json",
        r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
    );
    build_flow_value(SaveInput {
        name: "rows",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[event, rows],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap()
}

/// A `keepalive` fetch that never got a response cannot have set anything
/// a later response reads, so it does not pin the read to the replay.
#[test]
fn an_unfinished_keepalive_beacon_does_not_pin_a_read_flow_to_replay() {
    use memory::{MemorySenders, Scripted};
    let mut event = entry(
        "event",
        "https://www.example.com.ar/__event",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    event.status = None;
    event.response_body = None;
    let (flow, report) = save_with_a_report(event, false);
    // The report stays a listed write, so a replay would still ask for it.
    assert_eq!(flow["writes"][0]["id"], "s1w1");
    assert_eq!(
        flow["writes"][0]["url"],
        "https://www.example.com.ar/__event"
    );
    // It pins nothing: the read keeps its own tier.
    assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
    assert!(
        !report["gaps"].to_string().contains("replay tier"),
        "{report}"
    );
    let flow = flow_of(flow);
    assert!(flow.run_writes().is_empty(), "no --allow-write needed");
    let requests = prepare(&flow, &[]).unwrap();
    assert_eq!(
        requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["s2r1"]
    );
    let mut senders = MemorySenders::default().answer(
        Tier::Http,
        "s2r1",
        Scripted::json(200, r#"{"rows":[{"id":1,"name":"Kettle"}]}"#),
    );
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(
        results.iter().all(|r| r.ok),
        "{:?}",
        results
            .iter()
            .map(|r| (r.id.as_str(), r.status))
            .collect::<Vec<_>>()
    );
    assert_eq!(senders.sent, vec![(Tier::Http, "s2r1".to_string())]);
}

#[test]
fn a_report_pins_the_read_to_replay_only_if_it_can_change_the_session() {
    for (label, resource_type, status, complete, extra_info, header, pin) in [
        ("unfinished fetch", "Fetch", 200, false, false, false, false),
        ("completed ping", "Ping", 204, true, false, false, false),
        ("rejected write", "Fetch", 500, true, false, false, false),
        (
            "unfinished fetch with cookie",
            "Fetch",
            200,
            false,
            true,
            false,
            true,
        ),
        (
            "ping with cookie in extra info",
            "Ping",
            200,
            false,
            true,
            false,
            true,
        ),
        (
            "ping with cookie in headers",
            "Ping",
            200,
            false,
            false,
            true,
            true,
        ),
    ] {
        let mut event = entry(
            "event",
            "https://www.example.com.ar/__event",
            resource_type,
            "text/plain",
            "",
        );
        event.status = Some(status);
        event.loading_finished_timestamp = complete.then_some(1.0);
        if header {
            event
                .response_headers
                .push(("Set-Cookie".to_string(), "visit=1".to_string()));
        }

        let (value, report) = save_with_a_report(event, extra_info);
        assert_eq!(value["writes"][0]["id"], "s1w1", "{label}");
        let flow = flow_of(value);
        assert_eq!(starts_at_replay(&flow, "s2r1"), pin, "{label}");
        assert_eq!(
            report["gaps"].to_string().contains("replay tier"),
            pin,
            "{label}: {report}"
        );
        assert!(
            flow.run_writes().is_empty(),
            "{label}: replay-only writes are gated on replay"
        );
    }
}

/// A write the site answered is a real session change, so the flow still
/// answers its output from the replay tier and says why.
#[test]
fn a_completed_non_json_form_write_still_pins_to_replay() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/cart" }),
        None,
        None,
    );
    r.tag_now("add");
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "#order" }),
        None,
        None,
    );
    r.tag_now("order");
    let mut add = finished(entry(
        "add",
        "https://www.example.com.ar/cart/add",
        "Document",
        "text/plain",
        "accepted",
    ));
    add.method = "POST".to_string();
    add.post_data = Some("id=7".to_string());
    add.status = Some(302);
    let order = entry(
        "order",
        "https://www.example.com.ar/api/order",
        "Fetch",
        "application/json",
        r#"{"order":7}"#,
    );
    let (flow, report) = build_flow_value(SaveInput {
        name: "buy",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[add, order],
        params: &[],
        output: Some("s2r1"),
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(flow["writes"][0]["id"], "s1w1");
    assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
    let reasons: Vec<String> = report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|g| Some(format!("{}: {}", g["step"], g["reason"].as_str()?)))
        .collect();
    assert!(
        reasons
            .iter()
            .any(|r| r.starts_with("1: ") && r.contains("cannot repeat over HTTP")),
        "{reasons:?}"
    );
}

#[test]
fn the_same_write_in_two_steps_is_listed_for_each_saved_request() {
    let mut r = recorder();
    r.tag_now("add1");
    r.begin_command(
        "click",
        &json!({ "id": "3", "action": "click", "selector": "@e5" }),
        None,
        None,
    );
    r.tag_now("add2");
    let post = |id: &str| {
        let mut e = entry(
            id,
            "https://www.example.com.ar/api/cart",
            "Fetch",
            "application/json",
            r#"{"cart":[7]}"#,
        );
        e.method = "POST".to_string();
        e.post_data = Some(r#"{"id":7}"#.to_string());
        e
    };
    let entries = vec![
        entry(
            "api",
            "https://api.example.com.ar/movies",
            "Fetch",
            "application/json",
            r#"{"movies":[]}"#,
        ),
        post("add1"),
        post("add2"),
    ];
    let (value, _) = build_flow_value(SaveInput {
        name: "f",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let flow = flow_of(value.clone());
    let posts: Vec<_> = flow.requests().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 2, "{value}");
    for p in posts {
        assert!(
            flow.write(&p.id).is_some(),
            "{} is not listed: {value}",
            p.id
        );
    }
}

fn writes_after(first: &str, entries: Vec<HarEntry>, tag: &[&str]) -> Value {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.begin_command(
        "click",
        &json!({ "action": first, "selector": "#b" }),
        None,
        None,
    );
    for t in tag {
        r.tag_now(t);
    }
    build_flow_value(SaveInput {
        name: "w",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .map(|(f, _)| f["writes"].clone())
    .unwrap_or_else(|e| json!(e))
}

#[test]
fn a_get_a_click_fired_is_a_write_only_when_its_path_says_so() {
    // (path, suspected)
    for (path, suspected) in [
        ("/cart/add?id=7", false),
        ("/cart/remove?id=7", true),
        ("/account/logout", true),
        ("/address/list", false),
        ("/api/items", false),
    ] {
        let call = entry(
            "call",
            &format!("https://www.example.com.ar{}", path),
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        let writes = writes_after("click", vec![call], &["call"]);
        let writes = writes.as_array().unwrap();
        assert_eq!(writes.len(), usize::from(suspected), "{path}: {writes:?}");
        if suspected {
            assert_eq!(writes[0]["kind"], "suspected");
            assert_eq!(writes[0]["method"], "GET");
        }
    }
}

#[test]
fn a_write_no_kept_request_stands_for_is_still_a_write() {
    for (method, url, body) in [
        // A native form POST is a document navigation, in this origin or
        // another host.
        ("POST", "https://www.example.com.ar/orders", None),
        ("POST", "https://pay.example.net/charge", None),
        // Cross-domain Fetch/XHR/beacon API writes must still be
        // inventoried so replay approval and read-only mode cover them.
        (
            "POST",
            "https://api.example.net/orders",
            Some(r#"{"id":1}"#),
        ),
        (
            "PUT",
            "https://api.example.net/cart/1",
            Some(r#"{"qty":2}"#),
        ),
        ("PATCH", "https://api.example.net/profile", Some(r#"{}"#)),
        ("DELETE", "https://api.example.net/items/9", None),
        ("POST", "https://www.example.com.ar/api/orders", None),
        ("PUT", "https://api.example.com.ar/cart/1", None),
        // A GET whose path names a state change, on this origin or another.
        ("GET", "https://www.example.com.ar/account/logout", None),
        ("GET", "https://www.example.com.ar/api/cart/remove", None),
        ("GET", "https://api.example.net/account/delete", None),
    ] {
        assert!(is_unkept_write(method, url, body), "{method} {url}");
    }
    for (method, url, body) in [
        // Telemetry is not the task the session ran.
        (
            "POST",
            "https://www.example.com.ar/analytics/pageview",
            None,
        ),
        ("POST", "https://stats.example.net/collect", None),
        // GraphQL read queries over POST are not mutations.
        (
            "POST",
            "https://api.example.net/graphql",
            Some(r#"{"query":"query GetItems { items { id } }"}"#),
        ),
        // Reads, and a mutating segment that is only part of one.
        ("GET", "https://www.example.com.ar/address/list", None),
        (
            "GET",
            "https://www.example.com.ar/product/remove.html",
            None,
        ),
        ("GET", "https://api.example.net/items", None),
        ("OPTIONS", "https://www.example.com.ar/orders", None),
        ("HEAD", "https://www.example.com.ar/orders", None),
    ] {
        assert!(!is_unkept_write(method, url, body), "{method} {url}");
    }
}

#[test]
fn a_form_post_kept_as_no_request_is_listed_as_a_write() {
    let mut r = FlowRecorder::default();
    r.begin_passive(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/checkout/" }),
        None,
        None,
    );
    r.begin_command(
        "click",
        &json!({ "action": "click", "selector": "#place-order" }),
        None,
        None,
    );
    // The click submits a native form: no entry is kept for it.
    r.note_unkept_write(0.0, "POST", "https://www.example.com.ar/orders");
    let entries = vec![entry(
        "total",
        "https://www.example.com.ar/api/cart/total",
        "Fetch",
        "application/json",
        r#"{"total":42}"#,
    )];
    r.tag_now("total");
    let (value, _) = build_flow_value(SaveInput {
        name: "w",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let writes = value["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0]["id"], "s2w1");
    assert_eq!(writes[0]["method"], "POST");
    assert_eq!(writes[0]["url"], "https://www.example.com.ar/orders");
    assert_eq!(writes[0]["kind"], "explicit");
    assert_eq!(writes[0]["step"], 2);
    // The flow sends it by replaying the click, and says so: a run has to
    // be allowed to send it.
    let flow = flow_of(value);
    assert!(flow.run_writes().is_empty());
    let replay_only = flow.replay_only_writes();
    assert_eq!(replay_only.len(), 1);
    assert_eq!(replay_only[0].id, "s2w1");
    assert_eq!(replay_only[0].action(), "flow_write:s2w1");
}

#[test]
fn a_get_fired_by_navigation_is_a_read_unless_its_path_says_otherwise() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    for t in ["data", "out"] {
        r.tag_now(t);
    }
    let entries = vec![
        entry(
            "data",
            "https://api.example.com.ar/other",
            "Fetch",
            "application/json",
            r#"{"a":[1]}"#,
        ),
        entry(
            "out",
            "https://www.example.com.ar/logout",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        ),
    ];
    let (flow, _) = build_flow_value(SaveInput {
        name: "n",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: Some("s1r1"),
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let writes = flow["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 1);
    assert!(writes[0]["url"].as_str().unwrap().ends_with("/logout"));
    assert_eq!(writes[0]["kind"], "suspected");
}
