use super::*;

#[test]
fn non_post_graphql_query_requests_remain_writes() {
    for body in [
        r#"{"query":"query Items { items { id } }"}"#,
        r#"[{"query":"{ items { id } }"}]"#,
    ] {
        assert!(!is_write("POST", Some(body)));
        for method in ["PUT", "PATCH", "DELETE", "CONNECT", "TRACE"] {
            assert!(is_write(method, Some(body)), "{method} must remain a write");
        }
    }
}

#[test]
fn non_post_graphql_query_cannot_bypass_write_declaration() {
    for method in ["PUT", "PATCH", "DELETE"] {
        let mut flow = flow_of(json!({
            "output": "s1r1",
            "steps": [{ "requests": [{
                "id": "s1r1", "method": method,
                "url": "https://a.test/items",
                "body": "{\"query\":\"query Items { items { id } }\"}"
            }] }]
        }));
        assert!(
            prepare(&flow, &[]).is_err(),
            "{method} needs a write declaration"
        );
        flow.writes.push(Write {
            id: "s1r1".to_string(),
            method: method.to_string(),
            url: "https://a.test/items".to_string(),
            kind: WriteKind::Explicit,
            step: 1,
        });
        let requests = prepare(&flow, &[]).unwrap();
        assert!(requests[0].write);
        assert!(!AllowWrite::parse(None).unwrap().covers("s1r1"));
    }
}

#[test]
fn mutating_segments_match_whole_segments_only() {
    for yes in [
        "https://a.test/logout",
        "https://a.test/account/signout?x=1",
        "https://a.test/api/items/delete",
        "https://a.test/Unsubscribe/abc",
        "https://a.test/cart/remove",
    ] {
        assert!(has_mutating_segment(yes), "{yes}");
    }
    for no in [
        "https://a.test/address",
        "https://a.test/deleted",
        "https://a.test/api/removed-items",
        "https://a.test/logout-help.html",
        "https://a.test/search?q=logout",
    ] {
        assert!(!has_mutating_segment(no), "{no}");
    }
}

#[test]
fn allow_write_takes_all_or_ids() {
    assert_eq!(AllowWrite::parse(None).unwrap(), AllowWrite::default());
    assert!(AllowWrite::parse(Some(&json!("all")))
        .unwrap()
        .covers("anything"));
    let some = AllowWrite::parse(Some(&json!("s1r2, s3w1"))).unwrap();
    assert!(some.covers("s1r2") && some.covers("s3w1") && !some.covers("s1r1"));
    assert!(AllowWrite::parse(Some(&json!(""))).is_err());
    assert!(AllowWrite::parse(Some(&json!(true))).is_err());
    let flow =
        flow_of(json!({ "writes": [{ "id": "s1r2", "method": "POST", "kind": "explicit" }] }));
    assert!(some.check(&flow).unwrap_err().contains("s3w1"));
}

#[test]
fn a_run_gates_every_kept_write_before_its_output() {
    let request = |id: &str, url: &str, body: &str| json!({ "id": id, "method": "POST", "url": url, "body": body });
    let writes = json!([
        { "id": "s1r1", "method": "POST", "url": "https://a.test/session", "kind": "explicit" },
        { "id": "s2r1", "method": "POST", "url": "https://a.test/cart", "kind": "explicit" },
        { "id": "s3w1", "method": "GET", "url": "https://a.test/x", "kind": "suspected" }
    ]);
    let flow = flow_of(json!({
        "output": "s2r1", "writes": writes,
        "steps": [
            { "command": {}, "requests": [request("s1r1", "https://a.test/session", "{}")] },
            { "command": {}, "requests": [request("s2r1", "https://a.test/cart", "{\"csrf\":\"{{@s1r1.csrf}}\"}")] }
        ]
    }));
    assert_eq!(write_ids(&flow), vec!["s1r1", "s2r1"]);
    // The session write is a prerequisite even when nothing reads it back.
    let only_output = flow_of(json!({
        "output": "s2r1", "writes": writes,
        "steps": [
            { "command": {}, "requests": [request("s1r1", "https://a.test/session", "{}")] },
            { "command": {}, "requests": [request("s2r1", "https://a.test/cart", "{}")] }
        ]
    }));
    assert_eq!(write_ids(&only_output), vec!["s1r1", "s2r1"]);
    let replay: Vec<&str> = only_output
        .replay_only_writes()
        .iter()
        .map(|w| w.id.as_str())
        .collect();
    assert_eq!(replay, vec!["s3w1"]);
    // A write after the output step is not a prerequisite.
    let after = flow_of(json!({
        "output": "s1r1", "writes": writes,
        "steps": [
            { "command": {}, "requests": [request("s1r1", "https://a.test/cart", "{}")] },
            { "command": {}, "requests": [request("s2r1", "https://a.test/session", "{}")] }
        ]
    }));
    assert_eq!(write_ids(&after), vec!["s1r1"]);
}

#[test]
fn a_write_after_the_output_step_is_not_a_dependency() {
    let flow = flow_of(json!({
        "output": "s2r1",
        "writes": [{ "id": "s3r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/one" }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/two" }] },
            { "command": {}, "requests": [{ "id": "s3r1", "method": "POST", "url": "https://a.test/three" }] }
        ]
    }));
    assert_eq!(dependencies(&flow, "s2r1"), vec!["s2r1"]);
    assert!(write_ids(&flow).is_empty());
    // A write on the output's own step before it still counts.
    let same_step = flow_of(json!({
        "output": "s2r2",
        "writes": [{ "id": "s2r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [
            { "id": "s2r1", "method": "POST", "url": "https://a.test/cart" },
            { "id": "s2r2", "method": "GET", "url": "https://a.test/order" }
        ] }]
    }));
    assert_eq!(dependencies(&same_step, "s2r2"), vec!["s2r1", "s2r2"]);
}

/// A write the run sends over HTTP before a replay would make that replay
/// refuse to repeat it, so a dependency that already starts at replay
/// keeps the unreferenced earlier writes out of the run.
#[test]
fn an_earlier_write_is_not_sent_before_a_dependency_that_starts_at_replay() {
    let flow = flow_of(json!({
        "output": "s4r1",
        "writes": [
            { "id": "s2r1", "method": "POST", "kind": "explicit" },
            { "id": "s4r1", "method": "POST", "kind": "explicit" }
        ],
        "steps": [
            { "command": {}, "requests": [
                { "id": "s1r1", "method": "GET", "url": "https://a.test/api/page" }
            ] },
            { "command": {}, "requests": [
                { "id": "s2r1", "method": "POST", "url": "https://a.test/api/cart" }
            ] },
            { "command": {}, "requests": [
                { "id": "s3r1", "method": "GET", "url": "https://a.test/api/session",
                  "tier": "replay" }
            ] },
            { "command": {}, "requests": [
                { "id": "s4r1", "method": "POST", "url": "https://a.test/api/order",
                  "body": "{\"token\":\"{{@s3r1.token}}\"}" }
            ] }
        ]
    }));
    assert_eq!(dependencies(&flow, "s4r1"), vec!["s3r1", "s4r1"]);
    // The same flow keeps the earlier write when nothing starts at replay.
    let mut http = flow.clone();
    for req in http.steps.iter_mut().flat_map(|s| s.requests.iter_mut()) {
        if req.id == "s3r1" {
            req.tier = None;
        }
    }
    assert_eq!(dependencies(&http, "s4r1"), vec!["s2r1", "s3r1", "s4r1"]);
}

#[test]
fn a_prerequisite_write_brings_the_reads_it_references() {
    let (flow, requests) = run_flow(json!({
        "output": "s3r1",
        "writes": [
            { "id": "s2r1", "method": "POST", "kind": "explicit" },
            { "id": "s3r1", "method": "POST", "kind": "explicit" }
        ],
        "steps": [
            { "command": {}, "requests": [
                { "id": "s1r1", "method": "GET", "url": "https://a.test/api/ads" },
                { "id": "s1r2", "method": "GET", "url": "https://a.test/api/session" }
            ] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "POST",
                "url": "https://a.test/api/cart", "body": "{\"token\":\"{{@s1r2.token}}\"}" }] },
            { "command": {}, "requests": [{ "id": "s3r1", "method": "POST", "url": "https://a.test/api/order" }] }
        ]
    }));
    let prepared: Vec<String> = requests.into_iter().map(|r| r.id).collect();
    assert_eq!(prepared, vec!["s1r2", "s2r1", "s3r1"]);
    assert_eq!(dependencies(&flow, "s3r1"), vec!["s1r2", "s2r1", "s3r1"]);
}

#[test]
fn an_earlier_kept_write_is_sent_before_the_output_without_a_reference() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s2r1",
        "writes": [
            { "id": "s1r1", "method": "POST", "kind": "explicit" },
            { "id": "s2r1", "method": "POST", "kind": "explicit" }
        ],
        "steps": [
            { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "POST", "url": "https://a.test/api/order", "expect": ok_expect() }] }
        ]
    }));
    assert_eq!(
        requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["s1r1", "s2r1"]
    );
    assert_eq!(write_ids(&flow), vec!["s1r1", "s2r1"]);
    // The gate refuses the order alone, naming the cart it depends on.
    let order_only = AllowWrite::parse(Some(&json!("s2r1"))).unwrap();
    let uncovered: Vec<&str> = flow
        .run_writes()
        .iter()
        .map(|w| w.id.as_str())
        .filter(|id| !order_only.covers(id))
        .collect();
    assert_eq!(uncovered, vec!["s1r1"]);
    let allow_all = AllowWrite::parse(Some(&json!("all"))).unwrap();
    assert!(flow.run_writes().iter().all(|w| allow_all.covers(&w.id)));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::json(200, OK_JSON))
        .answer(Tier::Http, "s2r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(
        senders.sent,
        vec![
            (Tier::Http, "s1r1".to_string()),
            (Tier::Http, "s2r1".to_string()),
        ]
    );
}

#[test]
fn an_unpinned_earlier_write_is_not_sent_over_http_before_a_replay_pinned_output() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s2r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/api/order", "tier": "replay", "expect": ok_expect() }] }
        ]
    }));
    assert_eq!(
        requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["s2r1"],
        "replay already repeats step 1, so unpinned s1r1 must not be queued for HTTP first"
    );
    let mut senders =
        MemorySenders::default().answer(Tier::Replay, "s2r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(senders.sent, vec![(Tier::Replay, "s2r1".to_string())]);
    assert_eq!(senders.times("s1r1"), 0);
}

#[test]
fn a_pruned_write_keeps_the_replay_that_carries_its_mutation() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s2r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": {}, "requests": [{ "id": "s0r1", "method": "GET", "url": "https://a.test/api/session", "tier": "replay", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart?token={{@s0r1.token}}", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/api/order", "expect": ok_expect() }] }
        ]
    }));
    assert_eq!(
            requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s0r1", "s2r1"],
            "the replay-pinned read stays as the trigger; the unpinned write it feeds is not sent over HTTP"
        );
    let mut senders = MemorySenders::default()
        .answer(Tier::Replay, "s0r1", Scripted::json(200, OK_JSON))
        .answer(Tier::Http, "s2r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(senders.times("s1r1"), 0);
}

#[test]
fn an_http_write_before_a_failing_output_is_never_sent_twice() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s2r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [
            { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart", "expect": ok_expect() }] },
            { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/api/order", "expect": ok_expect() }] }
        ]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::json(200, OK_JSON))
        .answer(Tier::Http, "s2r1", Scripted::json(400, "{}"));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert_eq!(senders.times("s1r1"), 1);
    assert_eq!(senders.times("s2r1"), 1);
    assert!(senders.sent.iter().all(|(tier, _)| *tier == Tier::Http));
    assert_eq!(results.last().unwrap().status, Some(400));
    // A replay would refuse the write that already landed, not send it again.
    let mut ledger = WriteLedger::default();
    let accepted = tier_result(
        &requests[0],
        Tier::Http,
        Instant::now(),
        Ok((200, OK_JSON.to_string())),
    );
    ledger.record(&requests[0], &accepted);
    assert_eq!(
        ledger.first_repeated_by_replay(&flow).as_deref(),
        Some("s1r1")
    );
}

#[test]
fn graphql_queries_are_reads_and_mutations_are_writes() {
    // (method, body, write)
    let cases: &[(&str, Option<&str>, bool)] = &[
        ("GET", None, false),
        ("POST", Some(r#"{"a":1}"#), true),
        ("POST", Some(r#"{"query":"query appConfig { x }"}"#), false),
        ("POST", Some(r#"[{"query":"{ me { id } }"}]"#), false),
        ("POST", Some(r#"{"query":"mutation buy { order }"}"#), true),
        ("DELETE", None, true),
    ];
    for (method, body, write) in cases {
        assert_eq!(is_write(method, *body), *write, "{method} {body:?}");
    }
}

#[test]
fn a_graphql_operation_with_a_placeholder_is_a_write() {
    for body in [
        r#"{"query":"{{op}} X { a }"}"#,
        r#"[{"query":"query A { a }"},{"query":"query B { {{@s1r1.f}} }"}]"#,
    ] {
        assert!(is_write("POST", Some(body)), "{body}");
    }
    assert!(!is_write(
        "POST",
        Some(r#"{"query":"query X { a }","variables":{"q":"{{q}}"}}"#)
    ));
}

#[test]
fn a_param_cannot_turn_a_saved_query_into_a_mutation() {
    let flow = flow_of(json!({
        "params": [{ "name": "op", "example": "query" }],
        "output": "s1r1", "writes": [],
        "steps": [{ "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/graphql",
            "body": "{\"query\":\"{{op}} X { a }\"}" }] }]
    }));
    let err = prepare_all(
        &flow,
        &[("op".to_string(), "mutation Y { buy }".to_string())],
    )
    .err()
    .unwrap();
    assert!(err.contains("s1r1") && err.contains("write"), "{err}");
}

#[test]
fn a_param_cannot_put_a_mutating_segment_in_a_read_url() {
    let flow = flow_of(json!({
        "params": [{ "name": "id", "example": "42" }],
        "output": "s1r1", "writes": [],
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/items/{{id}}" }] }]
    }));
    assert!(prepare_all(&flow, &[]).is_ok());
    let err = prepare_all(&flow, &[("id".to_string(), "delete".to_string())])
        .err()
        .unwrap();
    assert!(err.contains("s1r1") && err.contains("write"), "{err}");
    let req = PreparedRequest {
        url: "https://a.test/items/{{@a.id}}".to_string(),
        write: false,
        ..prepared("s2r1")
    };
    let bodies = HashMap::from([("a".to_string(), json!({ "id": "remove" }))]);
    assert!(req.resolve(&bodies).err().unwrap().contains("write"));
}

#[test]
fn a_flow_without_an_output_gates_every_write_it_sends() {
    for output in [json!(null), json!("")] {
        let mut v = json!({
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "requests": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/cart" },
                { "id": "s1r2", "method": "GET", "url": "https://a.test/items" }
            ] }]
        });
        if !output.is_null() {
            v["output"] = output;
        }
        let flow = flow_of(v);
        let sent: Vec<String> = prepare(&flow, &[])
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(sent, vec!["s1r1", "s1r2"]);
        assert_eq!(write_ids(&flow), vec!["s1r1"]);
    }
}

#[test]
fn a_reference_cannot_turn_a_read_into_a_write() {
    let req = PreparedRequest {
        body: Some(r#"{"query":"{{@a.op}} X { a }"}"#.to_string()),
        method: "POST".to_string(),
        write: false,
        ..prepared("s2r1")
    };
    let bodies = HashMap::from([("a".to_string(), json!({ "op": "mutation Y { buy }" }))]);
    assert!(req.resolve(&bodies).err().unwrap().contains("write"));
    let ok = HashMap::from([("a".to_string(), json!({ "op": "query" }))]);
    assert!(req.resolve(&ok).is_ok());
}

#[test]
fn a_request_is_a_write_exactly_when_the_writes_list_says_so() {
    let flow = flow_of(json!({
        "output": "s1r2",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "command": {}, "requests": [
            { "id": "s1r1", "method": "POST", "url": "https://a.test/cart" },
            { "id": "s1r2", "method": "GET", "url": "https://a.test/items" }
        ] }]
    }));
    let prepared = prepare_all(&flow, &[]).unwrap();
    assert_eq!(
        prepared.iter().map(|r| r.write).collect::<Vec<_>>(),
        vec![true, false]
    );
    // The file has no second flag to disagree with the list.
    let mut with_flag = serde_json::to_value(&flow).unwrap();
    with_flag["steps"][0]["requests"][0]["write"] = json!(false);
    assert!(serde_json::from_value::<Flow>(with_flag).is_err());
}
