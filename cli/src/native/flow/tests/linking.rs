use super::*;

#[test]
fn save_turns_list_values_into_params_and_single_values_into_references() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    for id in ["theaters", "token", "seats"] {
        r.tag_now(id);
    }
    let entries = vec![
        entry(
            "theaters",
            "https://api.example.com.ar/theaters",
            "Fetch",
            "application/json",
            r#"{"data":[{"theaterId":"401"},{"theaterId":"402"}]}"#,
        ),
        entry(
            "token",
            "https://api.example.com.ar/session",
            "Fetch",
            "application/json",
            r#"{"session":{"key":"k-81f2"}}"#,
        ),
        entry(
            "seats",
            "https://api.example.com.ar/seats?theater=401&key=k-81f2",
            "Fetch",
            "application/json",
            r#"{"seats":[{"row":"A"}]}"#,
        ),
    ];
    let (flow, report) = build_flow_value(SaveInput {
        name: "seats",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: Some("s1r3"),
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let seats = &flow["steps"][0]["requests"][2];
    assert_eq!(
        seats["url"],
        "https://api.example.com.ar/seats?theater={{theaterId}}&key={{@s1r2.session.key}}"
    );
    assert_eq!(
        report["detectedParams"][0]["from"]["list"],
        "data[].theaterId"
    );
    assert_eq!(report["references"][0]["path"], "session.key");
    assert_eq!(
        dependencies(&flow_of(flow.clone()), "s1r3"),
        vec!["s1r2", "s1r3"]
    );

    let reqs = prepare(
        &flow_of(flow.clone()),
        &[("theaterId".to_string(), "402".to_string())],
    )
    .unwrap();
    assert_eq!(reqs.len(), 2);
    let mut bodies = HashMap::new();
    bodies.insert("s1r2".to_string(), json!({ "session": { "key": "k 2" } }));
    let filled = reqs[1].resolve(&bodies).unwrap();
    assert_eq!(
        filled.url,
        "https://api.example.com.ar/seats?theater=402&key=k%202"
    );
    assert!(reqs[1].resolve(&HashMap::new()).is_err());
}

#[test]
fn a_response_value_equal_to_a_path_segment_other_requests_share_is_not_a_param() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/" }),
        None,
        None,
    );
    r.tag_now("projects");
    r.tag_now("env");
    let entries = vec![
        entry(
            "projects",
            "https://app.example/api/v9/projects",
            "Fetch",
            "application/json",
            r#"{"projects":[{"id":"prj_x","meta":{"gitRootDirectory":"api"}}]}"#,
        ),
        entry(
            "env",
            "https://app.example/api/v10/projects/prj_x/env",
            "Fetch",
            "application/json",
            r#"{"envs":[]}"#,
        ),
    ];
    let (flow, report) = flow_of_entries(&r, &entries, None).unwrap();
    let url = flow["steps"][0]["requests"][1]["url"].as_str().unwrap();
    assert_eq!(url, "https://app.example/api/v10/projects/{{id}}/env");
    assert_eq!(report["params"], json!(["id"]));
}

#[test]
fn output_accepts_the_capture_id_of_a_renumbered_request_and_errors_list_valid_ids() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/a" }),
        None,
        None,
    );
    r.tag_now("one");
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/b" }),
        None,
        None,
    );
    r.tag_now("two");
    let entries = vec![
        entry(
            "one",
            "https://app.example/api/one",
            "Fetch",
            "application/json",
            r#"{"a":1}"#,
        ),
        entry(
            "two",
            "https://app.example/api/two",
            "Fetch",
            "application/json",
            r#"{"b":2}"#,
        ),
    ];
    // Save only the second step: its saved id is s1r1, its capture id s2r1.
    let second = &r.commands[1..];
    let save = |output: Option<&str>| {
        build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: second,
            description: None,
            entries: &entries,
            params: &[],
            output,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
    };
    let (flow, _) = save(Some("s2r1")).unwrap();
    assert_eq!(flow["output"], "s1r1");
    assert_eq!(save(Some("s1r1")).unwrap().0["output"], "s1r1");
    let err = save(Some("s9r9")).unwrap_err();
    assert!(err.contains("s1r1") && err.contains("s2r1"), "{err}");
}

#[test]
fn a_page_query_value_only_the_referer_carries_is_not_a_param() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/env?create=true" }),
        None,
        None,
    );
    r.tag_now("api");
    // The page document is outside the saved requests.
    let doc = entry(
        "doc",
        "https://app.example/env?create=true",
        "Document",
        "text/html",
        r#"<script id="d" type="application/json">{"a":1}</script>"#,
    );
    let mut api = entry(
        "api",
        "https://app.example/api/env",
        "Fetch",
        "application/json",
        r#"{"envs":[]}"#,
    );
    api.request_headers.push((
        "Referer".to_string(),
        "https://app.example/env?create=true".to_string(),
    ));
    let (flow, report) = flow_of_entries(&r, &[doc, api], None).unwrap();
    assert_eq!(report["params"], json!([]));
    assert_eq!(
        flow["steps"][0]["requests"][0]["headers"]["Referer"],
        "https://app.example/env?create=true"
    );
}

#[test]
fn an_id_two_later_paths_share_is_still_a_param() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/" }),
        None,
        None,
    );
    for id in ["projects", "env", "domains"] {
        r.tag_now(id);
    }
    let entries = vec![
        entry(
            "projects",
            "https://app.example/api/v9/projects",
            "Fetch",
            "application/json",
            r#"{"projects":[{"id":"prj_Ab12cd"},{"id":"prj_Zz99yy"}]}"#,
        ),
        entry(
            "env",
            "https://app.example/api/v10/projects/prj_Ab12cd/env",
            "Fetch",
            "application/json",
            r#"{"envs":[1]}"#,
        ),
        entry(
            "domains",
            "https://app.example/api/v9/projects/prj_Ab12cd/domains",
            "Fetch",
            "application/json",
            r#"{"domains":[1,2]}"#,
        ),
    ];
    let (flow, _) = flow_of_entries(&r, &entries, None).unwrap();
    let reqs = &flow["steps"][0]["requests"];
    assert_eq!(
        reqs[1]["url"],
        "https://app.example/api/v10/projects/{{id}}/env"
    );
    assert_eq!(
        reqs[2]["url"],
        "https://app.example/api/v9/projects/{{id}}/domains"
    );
}

#[test]
fn a_detail_response_that_echoes_the_id_does_not_make_it_structure() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/" }),
        None,
        None,
    );
    for id in ["list", "detail", "env"] {
        r.tag_now(id);
    }
    let entries = vec![
        entry(
            "list",
            "https://app.example/api/projects",
            "Fetch",
            "application/json",
            r#"{"projects":[{"id":"prj_Ab12cd"},{"id":"prj_Zz99yy"}]}"#,
        ),
        entry(
            "detail",
            "https://app.example/api/projects/prj_Ab12cd",
            "Fetch",
            "application/json",
            r#"{"id":"prj_Ab12cd","name":"a"}"#,
        ),
        entry(
            "env",
            "https://app.example/api/projects/prj_Ab12cd/env",
            "Fetch",
            "application/json",
            r#"{"envs":[1]}"#,
        ),
    ];
    let (flow, _) = flow_of_entries(&r, &entries, None).unwrap();
    let reqs = &flow["steps"][0]["requests"];
    assert_eq!(reqs[0]["url"], "https://app.example/api/projects");
    assert_eq!(reqs[1]["url"], "https://app.example/api/projects/{{id}}");
    assert_eq!(
        reqs[2]["url"],
        "https://app.example/api/projects/{{id}}/env"
    );
    let parsed: Flow = serde_json::from_value(flow).unwrap();
    let run = prepare_all(&parsed, &[("id".to_string(), "prj_Zz99yy".to_string())]).unwrap();
    assert_eq!(run[1].url, "https://app.example/api/projects/prj_Zz99yy");
    assert_eq!(
        run[2].url,
        "https://app.example/api/projects/prj_Zz99yy/env"
    );
}

fn bootstrap_then_projects(first: &str) -> Value {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/" }),
        None,
        None,
    );
    for id in ["boot", "list", "detail", "env"] {
        r.tag_now(id);
    }
    let entries = vec![
        entry(
            "boot",
            "https://app.example/api/me",
            "Fetch",
            "application/json",
            first,
        ),
        entry(
            "list",
            "https://app.example/api/projects",
            "Fetch",
            "application/json",
            r#"{"projects":[{"id":"prj_Ab12cd"},{"id":"prj_Zz99yy"}]}"#,
        ),
        entry(
            "detail",
            "https://app.example/api/projects/prj_Ab12cd",
            "Fetch",
            "application/json",
            r#"{"id":"prj_Ab12cd","name":"a"}"#,
        ),
        entry(
            "env",
            "https://app.example/api/projects/prj_Ab12cd/env",
            "Fetch",
            "application/json",
            r#"{"envs":[1]}"#,
        ),
    ];
    flow_of_entries(&r, &entries, None).unwrap().0
}

#[test]
fn a_coincidental_bootstrap_value_does_not_replace_the_list_as_source() {
    for first in [
        r#"{"user":{"id":"usr_9xA2"},"lastProjectId":"prj_Ab12cd"}"#,
        r#"{"flags":{"exp_a":"prj_Ab12cd"}}"#,
        r#"{"recent":[{"id":"prj_Ab12cd"}]}"#,
    ] {
        let flow = bootstrap_then_projects(first);
        let reqs = &flow["steps"][0]["requests"];
        assert_eq!(
            reqs[2]["url"], "https://app.example/api/projects/{{id}}",
            "{first}"
        );
        assert_eq!(
            reqs[3]["url"], "https://app.example/api/projects/{{id}}/env",
            "{first}"
        );
        let params = flow["params"].as_array().unwrap();
        assert_eq!(params.len(), 1, "{first}: {params:?}");
        assert_eq!(params[0]["from"]["request"], "s1r2", "{first}");
        assert_eq!(params[0]["from"]["list"], "projects[].id", "{first}");
    }
}

#[test]
fn a_single_value_two_later_paths_share_is_a_reference() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/" }),
        None,
        None,
    );
    for id in ["user", "members", "billing"] {
        r.tag_now(id);
    }
    let entries = vec![
        entry(
            "user",
            "https://app.example/api/user",
            "Fetch",
            "application/json",
            r#"{"user":{"teamId":"team_Q8x7"}}"#,
        ),
        entry(
            "members",
            "https://app.example/teams/team_Q8x7/members",
            "Fetch",
            "application/json",
            r#"{"m":[1]}"#,
        ),
        entry(
            "billing",
            "https://app.example/teams/team_Q8x7/billing",
            "Fetch",
            "application/json",
            r#"{"b":[1,2]}"#,
        ),
    ];
    let (flow, _) = flow_of_entries(&r, &entries, None).unwrap();
    let reqs = &flow["steps"][0]["requests"];
    for i in [1, 2] {
        assert!(reqs[i]["url"]
            .as_str()
            .unwrap()
            .contains("{{@s1r1.user.teamId}}"));
    }
    assert_eq!(
        dependencies(&flow_of(flow.clone()), "s1r2"),
        vec!["s1r1", "s1r2"]
    );
}

#[test]
fn an_output_id_that_means_two_requests_is_refused_with_both() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    for (page, id) in [("a", "one"), ("b", "two"), ("c", "three")] {
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": format!("https://app.example/{page}") }),
            None,
            None,
        );
        r.tag_now(id);
    }
    let entries: Vec<HarEntry> = ["one", "two", "three"]
        .iter()
        .map(|n| {
            entry(
                n,
                &format!("https://app.example/api/{n}"),
                "Fetch",
                "application/json",
                r#"{"a":1}"#,
            )
        })
        .collect();
    let range = &r.commands[1..];
    let save = |output: &str| {
        build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: range,
            description: None,
            entries: &entries,
            params: &[],
            output: Some(output),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
    };
    let err = save("s2r1").unwrap_err();
    assert!(
        err.contains("s2r1 is ambiguous: saved s2r1 (https://app.example/api/three)")
            && err.contains("saved as s1r1 (https://app.example/api/two)"),
        "{err}"
    );
    assert_eq!(save("s1r1").unwrap().0["output"], "s1r1");
    assert_eq!(save("s3r1").unwrap().0["output"], "s2r1");
}

#[test]
fn a_referer_keeps_the_placeholders_of_params_that_stay() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/search?q=tea&tab=recent" }),
        None,
        None,
    );
    r.tag_now("api");
    let doc = entry(
        "doc",
        "https://app.example/search?q=tea&tab=recent",
        "Document",
        "text/html",
        r#"<script id="d" type="application/json">{"a":1}</script>"#,
    );
    let mut api = entry(
        "api",
        "https://app.example/api/search?q=tea",
        "Fetch",
        "application/json",
        r#"{"r":[]}"#,
    );
    api.request_headers.push((
        "Referer".to_string(),
        "https://app.example/search?q=tea&tab=recent".to_string(),
    ));
    let (flow, report) = flow_of_entries(&r, &[doc, api], None).unwrap();
    assert_eq!(report["params"], json!(["q"]));
    assert_eq!(
        flow["steps"][0]["requests"][0]["headers"]["Referer"],
        "https://app.example/search?q={{q}}&tab=recent"
    );
}

#[test]
fn a_start_url_query_value_the_api_sent_becomes_a_param() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command("navigate", &json!({ "action": "navigate", "url": "https://www.shop.example/l/?keyword=kettle&page=1" }), None, None);
    r.tag_now("api");
    let mut api = entry(
        "api",
        "https://www.shop.example/api/v2",
        "Fetch",
        "application/json",
        r#"{"items":[]}"#,
    );
    api.method = "POST".to_string();
    api.post_data =
        Some(r#"{"query":"query s { x }","variables":{"keyword":"kettle"}}"#.to_string());
    let (flow, report) = build_flow_value(SaveInput {
        name: "search",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[api],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(report["params"], json!(["keyword"]));
    assert!(flow["steps"][0]["requests"][0]["body"]
        .as_str()
        .unwrap()
        .contains("{{keyword}}"));
}

/// A step that carries the params the agent passed is what the run was
/// asked for, even when an earlier step answers with more bytes.
#[test]
fn default_output_prefers_explicit_params_over_auto_detected_response_params() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/buy" }),
        None,
        None,
    );
    r.tag_now("items");
    r.begin_command(
        "click",
        &json!({ "id": "2", "action": "click", "selector": "@e2" }),
        None,
        None,
    );
    r.begin_command(
        "click",
        &json!({ "id": "3", "action": "click", "selector": "#add" }),
        None,
        None,
    );
    r.tag_now("cart");
    for n in 4..15 {
        r.begin_command(
            "click",
            &json!({ "id": n.to_string(), "action": "click", "selector": format!("@e{n}") }),
            None,
            None,
        );
    }
    r.begin_command(
        "click",
        &json!({ "id": "15", "action": "click", "selector": "#order" }),
        None,
        None,
    );
    r.tag_now("order");
    let items = entry(
        "items",
        "https://www.example.com.ar/api/items",
        "Fetch",
        "application/json",
        r#"{"items":[{"sku":"kettle-7","name":"Kettle","price":3949}]}"#,
    );
    let mut cart = entry(
        "cart",
        "https://www.example.com.ar/api/cart/add",
        "Fetch",
        "application/json",
        r#"{"cart":[{"sku":"kettle-7","name":"Kettle","qty":1,"price":3949}],"total":3949,"currency":"USD","freeShipping":false}"#,
    );
    cart.method = "POST".to_string();
    cart.post_data = Some(r#"{"sku":"kettle-7"}"#.to_string());
    let mut order = entry(
        "order",
        "https://www.example.com.ar/api/order",
        "Fetch",
        "application/json",
        r#"{"orderId":1001,"total":3949}"#,
    );
    order.method = "POST".to_string();
    order.post_data = Some(r#"{"name":"Ana","email":"ana@example.com"}"#.to_string());
    let params = vec![
        ("name".to_string(), "Ana".to_string()),
        ("email".to_string(), "ana@example.com".to_string()),
    ];
    let saved = build_flow_value(SaveInput {
        name: "buy",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[items, cart, order],
        params: &params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    });
    assert!(saved.is_ok(), "save failed: {:?}", saved.err());
    let (flow, report) = saved.unwrap();
    // The cart step answers with more bytes and only repeats a value read
    // from the items response; the order step carries the agent's params.
    assert!(
        report["detectedParams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "sku" && p["from"]["request"] == "s1r1"),
        "the cart step repeats a value read from the items response: {report}"
    );
    assert_eq!(
        flow["steps"][2]["requests"][0]["body"], r#"{"sku":"{{sku}}"}"#,
        "{flow}"
    );
    assert!(
        report["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "s3r1" && r["bytes"].as_u64().is_some_and(|b| b > 28)),
        "the cart step answers with the most bytes: {report}"
    );
    assert!(
        report["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "s15r1"),
        "{report}"
    );
    assert_eq!(flow["output"], "s15r1");
}

#[test]
fn a_write_takes_a_value_from_an_earlier_response_and_depends_on_it() {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.tag_now("session");
    r.begin_command(
        "click",
        &json!({ "action": "click", "selector": "#add" }),
        None,
        None,
    );
    r.tag_now("cart");
    let session = entry(
        "session",
        "https://api.example.com.ar/api/session",
        "Fetch",
        "application/json",
        r#"{"csrf":"a8f3c9d2e1b04f7a"}"#,
    );
    let mut cart = entry(
        "cart",
        "https://api.example.com.ar/api/cart",
        "Fetch",
        "application/json",
        r#"{"cart":[7]}"#,
    );
    cart.method = "POST".to_string();
    cart.post_data = Some(r#"{"id":7,"csrf":"a8f3c9d2e1b04f7a"}"#.to_string());
    let (flow, report) = build_flow_value(SaveInput {
        name: "c",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[session, cart],
        params: &[],
        output: Some("s2r1"),
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let body = flow["steps"][1]["requests"][0]["body"].as_str().unwrap();
    assert!(
        !body.contains("a8f3c9d2e1b04f7a"),
        "token saved literally: {body}"
    );
    assert!(body.contains("{{@s1r1.csrf}}"), "{body}");
    assert_eq!(
        dependencies(&flow_of(flow.clone()), "s2r1"),
        vec!["s1r1", "s2r1"]
    );
    assert!(report["references"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["request"] == "s2r1"));
}
