use super::*;

#[test]
fn signature_detects_removed_and_retyped_keys() {
    let rec = signature(&json!({ "movies": [], "total": 1 }));
    assert!(signature_matches(
        &rec,
        &signature(&json!({ "movies": [], "total": 2, "extra": true }))
    )
    .is_ok());
    assert!(signature_matches(&rec, &signature(&json!({ "total": 2 })))
        .unwrap_err()
        .contains("movies"));
    assert!(signature_matches(&rec, &signature(&json!({ "movies": {}, "total": 2 }))).is_err());
    assert!(signature_matches(&rec, &signature(&json!([1]))).is_err());
}

#[test]
fn shape_filters_by_substring_and_picks_fields() {
    let body = json!({ "data": [
            { "movieName": "FILM ALPHA", "room": "5", "occupation": { "free": 10 } },
            { "movieName": "FILM BETA", "room": "2", "occupation": { "free": 3 } },
        ] });
    let shape = Shape {
        filters: vec![("movieName".to_string(), "alpha".to_string())],
        fields: vec!["room".to_string(), "occupation.free".to_string()],
        limit: None,
    };
    let out = apply_shape(body, &shape);
    assert_eq!(out["total"], 2);
    assert_eq!(out["matched"], 1);
    assert_eq!(
        out["items"][0],
        json!({ "room": "5", "occupation.free": 10 })
    );
}

#[test]
fn signature_catches_nested_changes() {
    let rec = signature(&json!({ "data": [{ "movieName": "x", "occupation": { "seats": 1 } }] }));
    let moved = signature(&json!({ "data": [{ "title": "x", "occupation": { "seats": 1 } }] }));
    assert!(signature_matches(&rec, &moved)
        .unwrap_err()
        .contains("data[].movieName"));
}

fn catalog_request() -> PreparedRequest {
    let mut req = prepared("s1r1");
    req.expect = expect_of(json!({
        "signature": signature(&json!({ "items": [{ "name": "x", "price": 1 }], "total": 1 })),
    }));
    req
}

#[test]
fn a_list_that_moved_is_drift_not_an_empty_result() {
    let moved = r#"{"data":{"products":[{"title":"x","amount":{"value":1,"currency":"USD"}}]}}"#;
    let result = tier_result(
        &catalog_request(),
        Tier::Http,
        Instant::now(),
        Ok((200, moved.to_string())),
    );
    assert!(!result.ok, "{:?}", result.reason);
    assert!(result.shape_changed);
    let reason = result.reason.clone().unwrap();
    assert!(
        reason.contains("'items'") && reason.contains("data.products"),
        "{reason}"
    );
    let outcome = RunOutcome::failed(&[result], &flow_of(json!({})));
    let message = outcome.message("catalog");
    assert!(message.starts_with("drifted: "), "{message}");
    assert!(message.contains("save the flow again"), "{message}");
    assert_eq!(outcome.data("catalog").unwrap()["status"], "drifted");
}

fn drift_of(rec: Value, body: &str) -> TierResult {
    let mut req = prepared("s1r1");
    req.expect = expect_of(json!({ "signature": signature(&rec) }));
    tier_result(
        &req,
        Tier::Http,
        Instant::now(),
        Ok((200, body.to_string())),
    )
}

#[test]
fn a_missing_recorded_list_is_drift_and_an_empty_one_is_not() {
    let flat = json!({ "items": [{ "name": "x", "price": 1 }], "total": 1 });
    let nested =
        json!({ "data": { "search": { "items": [{ "id": 1, "name": "a" }], "total": 1 } } });
    let moved = r#"{"data":{"search":{"products":[{"id":1,"name":"a"}]}}}"#;
    let cases = [
        (
            &nested,
            moved,
            &[
                "data.search.items",
                "a list now appears at 'data.search.products'",
            ][..],
        ),
        (
            &flat,
            r#"{"data":{"products":[{"title":"x"}]}}"#,
            &["a list now appears at 'data.products'"],
        ),
        (
            &flat,
            r#"{"facets":{"brand":[]}}"#,
            &["key 'items' is missing"],
        ),
        (
            &flat,
            r#"{"meta":{"links":[{"href":"/p2"}]}}"#,
            &["key 'items' is missing"],
        ),
        (&flat, "{}", &["key 'items' is missing"]),
        (
            &flat,
            r#"{"items":[],"meta":{"links":[{"href":"/p2"}]}}"#,
            &[],
        ),
        (&flat, r#"{"items":[]}"#, &[]),
        (&flat, r#"{"items":[],"total":0}"#, &[]),
        (
            &nested,
            r#"{"data":{"search":{"items":[]}},"extensions":{"warnings":[]}}"#,
            &[],
        ),
    ];
    for (rec, body, names) in cases {
        let r = drift_of(rec.clone(), body);
        assert_eq!(r.shape_changed, !names.is_empty(), "{body}: {:?}", r.reason);
        assert_eq!(r.ok, names.is_empty(), "{body}");
        for named in names {
            assert!(
                r.reason.as_deref().unwrap().contains(*named),
                "{body}: {:?}",
                r.reason
            );
        }
    }
}

#[test]
fn a_main_list_deeper_than_the_signature_is_still_checked() {
    let rec = json!({ "data": { "search": { "page": { "items": [{ "id": 1, "name": "a" }], "n": 1 } } } });
    let mut req = prepared("s1r1");
    req.expect = expect_of(json!({
        "signature": signature(&rec),
        "list": "data.search.page.items",
    }));
    let judge = |body: &str| check_response(&req, 200, body);
    // Dropped, retyped and renamed.
    for body in [
        r#"{"data":{"search":{"page":{"n":0}}}}"#,
        r#"{"data":{"search":{"page":{"items":{"a":1},"n":1}}}}"#,
        r#"{"data":{"search":{"page":{"items":"none"}}}}"#,
        r#"{"data":{"search":{"page":{"products":[{"id":1,"name":"a"}],"n":1}}}}"#,
        r#"{"data":{"search":{"page":null}}}"#,
    ] {
        let f = judge(body).unwrap_err();
        assert!(f.shape_changed, "{body}");
        assert!(f.reason.contains("data.search.page.items"), "{}", f.reason);
    }
    // Present, empty or not, is fine.
    for body in [
        r#"{"data":{"search":{"page":{"items":[],"n":0}}}}"#,
        r#"{"data":{"search":{"page":{"items":[{"id":2,"name":"b"}],"n":1}}}}"#,
    ] {
        assert!(judge(body).is_ok(), "{body}");
    }
    let f = judge(r#"{"data":{"search":{"page":{"products":[{"id":1}]}}}}"#).unwrap_err();
    assert!(f.reason.contains("a list now appears at"), "{}", f.reason);
}

#[test]
fn a_main_list_under_a_dotted_key_is_not_saved_as_a_path() {
    let rec = recorder();
    let body = r#"{"results.v2":[{"id":1}],"total":1}"#;
    let entries = vec![entry(
        "api",
        "https://api.example.com.ar/movies",
        "Fetch",
        "application/json",
        body,
    )];
    let (flow, _) = build_flow_value(SaveInput {
        name: "dotted",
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
    let saved: Request = serde_json::from_value(flow["steps"][0]["requests"][0].clone()).unwrap();
    let mut req = prepared("s1r1");
    req.expect = saved.expect;
    assert!(check_response(&req, 200, body).is_ok());
}

#[test]
fn an_empty_list_with_the_same_shape_is_not_drift() {
    for body in [r#"{"items":[],"total":0}"#, r#"{"items":[],"page":1}"#] {
        let result = tier_result(
            &catalog_request(),
            Tier::Http,
            Instant::now(),
            Ok((200, body.to_string())),
        );
        assert!(
            result.ok && !result.shape_changed,
            "{body}: {:?}",
            result.reason
        );
    }
}

#[test]
fn unknown_fields_accepts_empty_results() {
    let shape = Shape {
        filters: vec![("name".to_string(), "query".to_string())],
        fields: vec!["id".to_string(), "owner.name".to_string()],
        limit: Some(10),
    };
    assert!(unknown_fields(&json!([]), &shape).is_empty());
    assert_eq!(
        apply_shape(json!([]), &shape),
        json!({ "list": null, "total": 0, "matched": 0, "items": [] })
    );
    assert_eq!(
        unknown_fields(&json!([{ "name": "query", "id": 1 }]), &shape),
        vec!["owner.name".to_string()]
    );
}

#[test]
fn apply_shape_keeps_match_count_with_limit_and_projection() {
    let body = json!([
        { "id": 1, "owner": { "name": "first" }, "state": "ready" },
        { "id": 2, "owner": { "name": "skip" }, "state": "pending" },
        { "id": 3, "owner": { "name": "last" }, "state": "ready" }
    ]);
    for fields in [vec![], vec!["owner.name".to_string()]] {
        for limit in [Some(0), Some(1), Some(10), None] {
            let shape = Shape {
                filters: vec![("state".to_string(), "ready".to_string())],
                fields: fields.clone(),
                limit,
            };
            let result = apply_shape(body.clone(), &shape);
            assert_eq!(result["total"], 3);
            assert_eq!(result["matched"], 2);
            let count = limit.unwrap_or(2).min(2);
            assert_eq!(result["items"].as_array().unwrap().len(), count);
            if count > 0 {
                assert_eq!(
                    result["items"][0],
                    if fields.is_empty() {
                        body[0].clone()
                    } else {
                        json!({ "owner.name": "first" })
                    }
                );
            }
        }
    }
}

#[test]
fn shape_finds_a_list_nested_under_graphql_data() {
    let body = json!({ "data": { "items": { "results": [
            { "item": { "title": "A" }, "price": 1 },
            { "item": { "title": "B" }, "price": 2 },
        ] } }, "extensions": { "hints": [{ "a": 1 }, { "a": 2 }, { "a": 3 }] } });
    let shape = Shape {
        filters: vec![],
        fields: vec!["item.title".to_string()],
        limit: Some(1),
    };
    assert!(unknown_fields(&body, &shape).is_empty());
    let out = apply_shape(body, &shape);
    assert_eq!(out["list"], "data.items.results");
    assert_eq!(out["items"], json!([{ "item.title": "A" }]));
}

#[test]
fn embedded_json_finds_script_blocks_and_assignments() {
    let html = r#"<html><script>console.log(1)</script>
<script id="__NEXT_DATA__" type="application/json">{"props":{"items":[{"id":1}]}}</script>
<script type="application/ld+json">[{"@type":"Product"}]</script>
<script>window.__context__ = {"packages":[{"name":"a"}]};</script></html>"#;
    let blocks = embedded_json(html);
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0].0, json!({ "scriptId": "__NEXT_DATA__" }));
    assert_eq!(blocks[2].1["packages"][0]["name"], "a");
    let back = extract_embedded(html, &json!({ "scriptIndex": 2 })).unwrap();
    assert!(back.contains("packages"));
    assert!(extract_embedded("<html></html>", &json!({ "scriptId": "__NEXT_DATA__" })).is_none());
}

#[test]
fn missing_counts_with_a_populated_list_are_not_empty() {
    let req = PreparedRequest {
        expect: expect_of(json!({
            "list": "items",
            "signature": signature(&json!({ "items": [{ "id": 1 }], "total": 1 })),
        })),
        ..prepared("s1r1")
    };
    let (body, empty) = check_response(&req, 200, r#"{"items":[{"id":1},{"id":2}]}"#).unwrap();
    assert!(!empty);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    let (_, empty) = check_response(&req, 200, r#"{"items":[]}"#).unwrap();
    assert!(empty);
    let gone = check_response(&req, 200, r#"{"other":[{"id":1}]}"#).unwrap_err();
    assert!(gone.shape_changed);
}

#[test]
fn a_response_without_its_list_is_drift_and_without_its_counts_is_empty() {
    let req = PreparedRequest {
        expect: expect_of(
            json!({ "signature": signature(&json!({ "payload": { "results": [{ "id": 1 }], "total": 1 } })) }),
        ),
        ..prepared("s1r1")
    };
    let missing = check_response(&req, 200, r#"{"payload":{}}"#).unwrap_err();
    assert!(missing.shape_changed);
    let (_, empty) = check_response(&req, 200, r#"{"payload":{"results":[]}}"#).unwrap();
    assert!(empty);
    let moved = check_response(&req, 200, r#"{"payload":{"items":[]}}"#).unwrap_err();
    assert!(moved.shape_changed);

    let mut flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": "before",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
    }));
    let attempts = vec![tier_result(
        &req,
        Tier::Http,
        Instant::now(),
        Ok((200, r#"{"payload":{"results":[]}}"#.to_string())),
    )];
    let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
    assert_eq!(out["ok"], true);
    assert_eq!(out["empty"], true);
    assert_eq!(out["verified"], false);
    assert_eq!(flow.verified_at.as_deref(), Some("before"));
}

#[test]
fn retry_after_is_kept_only_for_rate_limits() {
    let req = prepared("s1r1");
    let limited = tier_result(
        &req,
        Tier::Http,
        Instant::now(),
        Err(Failure::stop(Stop::RateLimited, 429, "x".into())),
    );
    assert_eq!(
        with_retry_after(limited, Some("30".into()))
            .retry_after
            .as_deref(),
        Some("30")
    );
    let auth = tier_result(
        &req,
        Tier::Http,
        Instant::now(),
        Err(Failure::stop(Stop::AuthExpired, 401, "x".into())),
    );
    assert_eq!(with_retry_after(auth, Some("30".into())).retry_after, None);
}

#[test]
fn check_response_judges_status_body_and_shape() {
    // (status, body, expected: None = data, Some((kind, drift, shape_changed)))
    type Case = (u16, &'static str, Option<(Option<Stop>, bool, bool)>);
    let cases: Vec<Case> = vec![
        (200, r#"{"data":[{"id":2}]}"#, None),
        (200, r#"{"data":[{"id":1,"note":"captcha solved"}]}"#, None),
        (200, r#"{"items":[]}"#, Some((None, true, true))),
        (200, "<html>sign in</html>", Some((None, true, false))),
        (
            200,
            "<html><body>captcha</body></html>",
            Some((Some(Stop::Blocked), false, false)),
        ),
        (
            403,
            "<div id=cf-chl>",
            Some((Some(Stop::Blocked), false, false)),
        ),
        (401, "{}", Some((Some(Stop::AuthExpired), false, false))),
        (403, "", Some((Some(Stop::AuthExpired), false, false))),
        (429, "{}", Some((Some(Stop::RateLimited), false, false))),
        (400, "{}", Some((None, false, false))),
        (500, "{}", Some((None, false, false))),
        // The proxy refused it: transport, not a change on the site.
        (407, "{}", Some((None, false, false))),
    ];
    let req = prepared("s1r1");
    for (status, body, want) in cases {
        match (check_response(&req, status, body), want) {
            (Ok(_), None) => {}
            (Err(f), Some((kind, drift, shape))) => {
                assert_eq!(
                    (f.stop, f.drift, f.shape_changed),
                    (kind, drift, shape),
                    "{status} {body}"
                );
            }
            (got, want) => panic!("{status} {body}: got ok={} want {want:?}", got.is_ok()),
        }
    }
}

#[test]
fn an_empty_dependency_does_not_empty_a_nonempty_output() {
    let mut flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s2r1",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
    }));
    let dependency = TierResult {
        id: "s1r1".to_string(),
        empty: true,
        body: Some(json!({ "payload": {} })),
        ..result(Tier::Http, true, Some(200), false, None)
    };
    let output = TierResult {
        id: "s2r1".to_string(),
        step: 2,
        body: Some(json!({ "items": [{ "id": 7 }] })),
        ..result(Tier::Http, true, Some(200), false, None)
    };
    let out = finish_run(
        &mut flow,
        &[dependency, output],
        "now",
        1,
        &Shape::default(),
    );
    assert_eq!(out["data"]["items"][0]["id"], 7, "{out}");
    assert!(out.get("empty").is_none(), "{out}");
}
