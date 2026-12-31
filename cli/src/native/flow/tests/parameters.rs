use super::*;

#[test]
fn prepare_fills_params_and_rejects_unknown_ones() {
    let flow = flow_of(json!({
        "name": "showtimes",
        "params": [{ "name": "film", "example": "Film One" }],
        "output": "s1r1",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://site.example/m?film={{film}}", "headers": {}, "body": null, "expect": {} }] }],
    }));
    let reqs = prepare(&flow, &[("film".to_string(), "Film Two".to_string())]).unwrap();
    assert_eq!(reqs[0].url, "https://site.example/m?film=Film%20Two");
    let reqs = prepare(&flow, &[]).unwrap();
    assert_eq!(reqs[0].url, "https://site.example/m?film=Film%20One");
    assert!(prepare(&flow, &[("city".to_string(), "x".to_string())]).is_err());
}

#[test]
fn replay_swaps_params_into_commands_and_refuses_missing_ones() {
    let flow = flow_of(json!({
        "params": [{ "name": "q", "example": "film one" }],
        "steps": [
            { "command": { "action": "navigate", "url": "https://site.example/search?q=film%20one" } },
            { "command": { "action": "fill", "selector": "#q", "value": "film one" } },
        ],
    }));
    let cmds = replay_commands(&flow, &[("q".to_string(), "other".to_string())]).unwrap();
    assert_eq!(cmds[0]["url"], "https://site.example/search?q=other");
    assert_eq!(cmds[1]["value"], "other");
    let hidden = flow_of(json!({
        "params": [{ "name": "theater", "example": "401" }],
        "steps": [{ "command": { "action": "navigate", "url": "https://site.example/downtown" } }],
    }));
    assert!(
        replay_commands(&hidden, &[("theater".to_string(), "402".to_string())])
            .unwrap_err()
            .contains("theater")
    );
    assert!(replay_commands(&hidden, &[]).is_ok());
}

#[test]
fn replace_token_leaves_longer_words_alone() {
    assert_eq!(
        replace_token("theater=401&t=14011", "401", "{{t}}"),
        "theater={{t}}&t=14011"
    );
    assert_eq!(
        replace_token("publicSettingsForApp&p=public", "public", "{{p}}"),
        "publicSettingsForApp&p={{p}}"
    );
    assert!(looks_generated("R_kgDOUQ"));
    assert!(!looks_generated("es-AR"));
    assert!(!looks_generated("public"));
}

fn navigating_flow(start: &str, steps: Value, params: Value) -> Flow {
    flow_of(json!({ "startUrl": start, "params": params, "steps": steps }))
}

#[test]
fn a_replayed_url_gets_the_value_encoded_for_its_query() {
    let flow = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "navigate", "url": "https://a.test/?q=kettle&x=1" } }]),
        json!([{ "name": "q", "example": "kettle" }]),
    );
    let cmds = replay_commands(&flow, &[("q".to_string(), "a&b#c d".to_string())]).unwrap();
    assert_eq!(cmds[0]["url"], "https://a.test/?q=a%26b%23c%20d&x=1");
}

#[test]
fn each_swap_reads_the_recorded_text_and_never_an_earlier_result() {
    let flow = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "navigate", "url": "https://a.test/?from=Paris&to=London" } }]),
        json!([{ "name": "from", "example": "Paris" }, { "name": "to", "example": "London" }]),
    );
    let given = [
        ("from".to_string(), "London".to_string()),
        ("to".to_string(), "Rome".to_string()),
    ];
    let cmds = replay_commands(&flow, &given).unwrap();
    assert_eq!(cmds[0]["url"], "https://a.test/?from=London&to=Rome");
}

#[test]
fn a_param_only_in_the_start_url_of_a_flow_on_an_open_page_is_replayed() {
    let flow = navigating_flow(
        "https://a.test/search?q=kettle",
        json!([{ "command": { "action": "click", "selector": "#go" } }]),
        json!([{ "name": "q", "example": "kettle" }]),
    );
    let cmds = replay_commands(&flow, &[("q".to_string(), "toaster".to_string())]).unwrap();
    assert_eq!(cmds[0]["action"], "navigate");
    assert_eq!(cmds[0]["url"], "https://a.test/search?q=toaster");
    assert_eq!(cmds[1]["action"], "click");
}

#[test]
fn a_typed_email_becomes_a_param_and_no_value_stays_literal() {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e2", "value": "ana@example.com" }),
        None,
        Some(&traits("email", "username", "email Email address")),
    );
    r.tag_now("lookup");
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e3", "value": "482913" }),
        None,
        Some(&traits("text", "one-time-code", "")),
    );
    assert_eq!(r.commands[1].1["value"], "{{email}}");
    let mut lookup = entry(
        "lookup",
        "https://api.example.com.ar/lookup",
        "Fetch",
        "application/json",
        r#"{"found":true}"#,
    );
    lookup.method = "POST".to_string();
    lookup.post_data = Some(r#"{"email":"ana@example.com"}"#.to_string());
    let (flow, _) = build_flow_value(SaveInput {
        name: "t",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[lookup],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let param = flow["params"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "email")
        .unwrap();
    assert_eq!(param["source"], "typed");
    assert!(param.get("example").is_none(), "{param}");
    assert_eq!(flow["steps"][1]["command"]["value"], "{{email}}");
    assert_eq!(
        flow["steps"][1]["requests"][0]["body"],
        r#"{"email":"{{email}}"}"#
    );
    assert_eq!(flow["steps"][2]["command"]["value"], REDACTED);
    assert_eq!(flow["redactedSteps"], json!([3]));
    let text = serde_json::to_string(&flow).unwrap();
    assert!(!text.contains("482913"));
    // The step holds no literal; only the param keeps the recorded example.
    assert_eq!(text.matches("ana@example.com").count(), 0);
}

#[test]
fn a_param_flag_names_the_typed_value() {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#q", "value": "kettle" }),
        None,
        Some(&traits("text", "", "q")),
    );
    r.tag_now("search");
    let entries = vec![entry(
        "search",
        "https://api.example.com.ar/s?q=kettle",
        "Fetch",
        "application/json",
        r#"{"items":[{"id":1}]}"#,
    )];
    let params = vec![("product".to_string(), "kettle".to_string())];
    let (flow, _) = build_flow_value(SaveInput {
        name: "t",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(flow["steps"][1]["command"]["value"], "{{product}}");
    let names: Vec<&str> = flow["params"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, vec!["product"]);
    assert_eq!(
        flow["steps"][1]["requests"][0]["url"],
        "https://api.example.com.ar/s?q={{product}}"
    );
}

#[test]
fn replay_fills_typed_placeholders_with_the_run_value_or_the_example() {
    let flow = flow_of(json!({
        "startUrl": "https://a.test/",
        "params": [{ "name": "email", "example": "ana@example.com", "source": "typed" }],
        "steps": [
            { "ok": true, "command": { "action": "navigate", "url": "https://a.test/" } },
            { "ok": true, "command": { "action": "fill", "selector": "#e", "value": "{{email}}" } }
        ]
    }));
    let given = replay_commands(
        &flow,
        &[("email".to_string(), "bo@example.com".to_string())],
    )
    .unwrap();
    assert_eq!(given[1]["value"], "bo@example.com");
    let recorded_value = replay_commands(&flow, &[]).unwrap();
    assert_eq!(recorded_value[1]["value"], "ana@example.com");
}

#[test]
fn typed_param_names_follow_the_field_and_stay_unique() {
    let t = traits("text", "", "Search query");
    assert_eq!(typed_param_name(Some(&t), &[]), "search");
    assert_eq!(
        typed_param_name(Some(&t), &["search".to_string()]),
        "search2"
    );
    assert_eq!(typed_param_name(None, &[]), "typed");
    assert_eq!(
        typed_param_name(Some(&traits("text", "", "123")), &[]),
        "typed"
    );
}

#[test]
fn typed_params_are_required_at_run_time_and_listed_without_a_value() {
    let flow = flow_of(json!({
        "startUrl": "https://a.test/",
        "params": [{ "name": "email", "source": "typed" }],
        "steps": [{ "ok": true, "command": { "action": "fill", "selector": "#e", "value": "{{email}}" }, "requests": [] }]
    }));
    assert!(replay_commands(&flow, &[])
        .unwrap_err()
        .contains("missing --param email"));
    let cmds = replay_commands(&flow, &[("email".to_string(), "x@y.z".to_string())]).unwrap();
    assert_eq!(cmds[1]["value"], "x@y.z");
    assert!(input_schema(&flow)["properties"]["email"]["description"]
        .as_str()
        .unwrap()
        .contains("pass a value"));
}

#[test]
fn a_param_with_quotes_keeps_commands_bodies_urls_and_headers_valid() {
    let value = r#"a "quoted" item\"#.to_string();
    let flow = flow_of(json!({
        "startUrl": "https://a.test/",
        "params": [{ "name": "q", "source": "typed" }],
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "ok": true, "command": { "action": "fill", "selector": "#q", "value": "{{q}}" },
            "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/s?q={{q}}",
                "headers": { "x-q": "{{q}}" }, "body": "{\"q\":\"{{q}}\"}",
                "expect": { "signature": signature(&json!({})) } }] }]
    }));
    let cmds = replay_commands(&flow, &[("q".to_string(), value.clone())]).unwrap();
    assert_eq!(cmds[1]["value"], value.as_str());
    assert!(serde_json::from_str::<Value>(&serde_json::to_string(&cmds[1]).unwrap()).is_ok());
    let prepared = prepare_all(&flow, &[("q".to_string(), value.clone())]).unwrap();
    let body: Value = serde_json::from_str(prepared[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["q"], value.as_str());
    assert!(prepared[0].url.contains("%22quoted%22"));
    assert_eq!(prepared[0].headers[0].1, value);
}

fn with_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("did not finish: the expansion loops")
}

#[test]
fn a_response_value_with_its_own_reference_expands_once_and_ends() {
    let out = with_timeout(|| {
        let bodies = HashMap::from([("a".to_string(), json!({ "v": "{{@a.v}}", "w": "ok" }))]);
        let req = PreparedRequest {
            method: "PUT".to_string(),
            write: true,
            body: Some("x={{@a.v}}&y={{@a.w}}".to_string()),
            ..prepared("s2r1")
        };
        let one = req.resolve(&bodies).unwrap().body.unwrap();
        let req = PreparedRequest {
            body: Some("{{@a.w}}{{@a.v}}".to_string()),
            ..req
        };
        (one, req.resolve(&bodies).unwrap().body.unwrap())
    });
    assert_eq!(out.0, "x=%7B%7B%40a.v%7D%7D&y=ok");
    assert_eq!(out.1, "ok{{@a.v}}");
}

#[test]
fn a_param_value_with_placeholder_text_is_inserted_literally() {
    let flow = flow_of(json!({
        "params": [
            { "name": "a", "example": "{{b}}" },
            { "name": "b", "example": "X" },
            { "name": "c", "example": "{{@s1r1.id}}" }
        ],
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "PUT", "kind": "explicit" }],
        "steps": [{ "requests": [{ "id": "s1r1", "method": "PUT", "url": "https://a.test/x",
            "body": "{{a}}-{{b}}-{{c}}" }] }]
    }));
    let sent = prepare_all(&flow, &[]).unwrap();
    assert_eq!(sent[0].body.as_deref(), Some("{{b}}-X-{{@s1r1.id}}"));
    // A value that looks like a reference is data, not a reference.
    let bodies = HashMap::from([("s1r1".to_string(), json!({ "id": "7" }))]);
    let resolved = sent[0].resolve(&bodies).unwrap();
    assert_eq!(resolved.body.as_deref(), Some("{{b}}-X-{{@s1r1.id}}"));
    let missing = flow_of(json!({
        "output": "s1r1",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/{{nope}}" }] }]
    }));
    assert!(prepare_all(&missing, &[])
        .err()
        .unwrap()
        .contains("missing --param nope"));
}

#[test]
fn a_form_param_is_encoded_into_its_field() {
    let flow = flow_of(json!({
        "params": [{ "name": "q", "example": "a" }],
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/s",
            "headers": { "content-type": "application/x-www-form-urlencoded" },
            "body": "a={{q}}&b=1" }] }]
    }));
    let sent = prepare_all(&flow, &[("q".to_string(), "x&b=2+3 4".to_string())]).unwrap();
    assert_eq!(sent[0].body.as_deref(), Some("a=x%26b%3D2%2B3%204&b=1"));
}

fn save_one_post(body: String, form: bool, params: &[(String, String)]) -> Value {
    let mut r = recorder();
    r.tag_now("p");
    let mut e = entry(
        "p",
        "https://api.example.com.ar/s",
        "Fetch",
        "application/json",
        r#"{"items":[{"id":1}]}"#,
    );
    e.method = "POST".to_string();
    if form {
        e.request_headers.push((
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ));
    }
    e.post_data = Some(body);
    let (flow, _) = build_flow_value(SaveInput {
        name: "p",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[e],
        params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    flow["steps"][1]["requests"][0].clone()
}

#[test]
fn a_typed_value_with_quotes_backslashes_and_newlines_is_found_in_a_json_body() {
    let value = "a \"b\" \\ c\nd".to_string();
    let body = serde_json::to_string(&json!({ "q": value, "n": 1 })).unwrap();
    let saved = save_one_post(body, false, &[("q".to_string(), value.clone())]);
    let text = saved["body"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["q"], "{{q}}", "{text}");
    assert!(!text.contains("c\\nd"), "{text}");
}

#[test]
fn a_typed_value_is_found_in_its_encoded_form_in_a_form_body() {
    let params = [("q".to_string(), "x&y+1 z".to_string())];
    for body in ["a=x%26y%2B1%20z&b=2", "a=x%26y%2B1+z&b=2"] {
        let saved = save_one_post(body.to_string(), true, &params);
        assert_eq!(saved["body"], "a={{q}}&b=2", "{body}");
    }
}

#[test]
fn save_swaps_a_param_into_a_whole_query_value_and_leaves_the_origin() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "http://127.0.0.1:43613/api/v1/items?qty=1" }),
        None,
        None,
    );
    r.tag_now("items");
    let entries = vec![entry(
        "items",
        "http://127.0.0.1:43613/api/v1/items?qty=1",
        "Fetch",
        "application/json",
        r#"{"items":[{"id":"kettle-1"}]}"#,
    )];
    let params = vec![("qty".to_string(), "1".to_string())];
    let (flow, report) = build_flow_value(SaveInput {
        name: "items",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &entries,
        params: &params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(
        flow["steps"][0]["requests"][0]["url"],
        "http://127.0.0.1:43613/api/v1/items?qty={{qty}}"
    );
    assert_eq!(report["params"], json!(["qty"]));
}

#[test]
fn a_replay_swaps_a_param_only_where_its_value_stands_whole() {
    let flow = navigating_flow(
        "http://127.0.0.1:43613/",
        json!([{ "command": { "action": "navigate", "url": "http://127.0.0.1:43613/api/v1/items?qty=1" } }]),
        json!([{ "name": "qty", "example": "1" }]),
    );
    let cmds = replay_commands(&flow, &[("qty".to_string(), "2".to_string())]).unwrap();
    assert_eq!(cmds[0]["url"], "http://127.0.0.1:43613/api/v1/items?qty=2");
    // A value that only stands inside a longer one cannot be swapped, so
    // the replay refuses instead of sending the recorded value.
    let inside = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "fill", "selector": "#t", "value": "14011" } }]),
        json!([{ "name": "theater", "example": "401" }]),
    );
    let err = replay_commands(&inside, &[("theater".to_string(), "402".to_string())]).unwrap_err();
    assert!(err.contains("is not in the recorded commands"), "{err}");
    let exact = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "fill", "selector": "#t", "value": "401" } }]),
        json!([{ "name": "theater", "example": "401" }]),
    );
    let cmds = replay_commands(&exact, &[("theater".to_string(), "402".to_string())]).unwrap();
    assert_eq!(cmds[1]["value"], "402");
}

#[test]
fn a_replay_probes_and_renders_the_same_swaps() {
    // Two params share a value that stands twice in the path: the probe
    // reads the whole swap list, so it sees the placeholders a replay fills.
    let flow = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "navigate", "url": "https://a.test/route/NYC/NYC" } }]),
        json!([
            { "name": "from", "example": "NYC" },
            { "name": "to", "example": "NYC" }
        ]),
    );
    let cmds = replay_commands(
        &flow,
        &[
            ("from".to_string(), "Boston".to_string()),
            ("to".to_string(), "Denver".to_string()),
        ],
    )
    .unwrap();
    assert_eq!(cmds[0]["url"], "https://a.test/route/Boston/Denver");
}

#[test]
fn a_param_never_rewrites_the_verb_of_a_command() {
    let flow = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "fill", "selector": "#q", "value": "fill" } }]),
        json!([{ "name": "kind", "example": "fill" }]),
    );
    let cmds = replay_commands(&flow, &[("kind".to_string(), "click".to_string())]).unwrap();
    assert_eq!(cmds[1]["action"], "fill");
    assert_eq!(cmds[1]["value"], "click");
}

#[test]
fn a_referer_is_templatized_and_bound_as_a_url() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.test/" }),
        None,
        None,
    );
    r.tag_now("api");
    let mut api = entry(
        "api",
        "https://app.test/api/search?q=hello%20world",
        "Fetch",
        "application/json",
        r#"{"r":[]}"#,
    );
    api.request_headers.push((
        "Referer".to_string(),
        "https://app.test/search?q=hello%20world".to_string(),
    ));
    let params = vec![("q".to_string(), "hello world".to_string())];
    let (flow, _) = build_flow_value(SaveInput {
        name: "t",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[api],
        params: &params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    assert_eq!(
        flow["steps"][0]["requests"][0]["headers"]["Referer"],
        "https://app.test/search?q={{q}}"
    );
    let sent = prepare_all(
        &flow_of(flow),
        &[("q".to_string(), "hello world".to_string())],
    )
    .unwrap();
    let referer = sent[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
        .unwrap();
    assert_eq!(referer.1, "https://app.test/search?q=hello%20world");
    assert!(!referer.1.contains(' '));
}

#[test]
fn a_save_refuses_a_param_that_fills_no_field() {
    let save = |params: &[(String, String)]| {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://api.example.com.ar/items" }),
            None,
            None,
        );
        r.tag_now("items");
        let entries = vec![entry(
            "items",
            "https://api.example.com.ar/items/kettle?q=kettle",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        )];
        build_flow_value(SaveInput {
            name: "items",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
    };
    let inside = save(&[("term".to_string(), "kett".to_string())]).unwrap_err();
    assert!(
        inside.contains("only recorded inside a longer value"),
        "{inside}"
    );
    let missing = save(&[("term".to_string(), "zzz".to_string())]).unwrap_err();
    assert!(
        missing.contains("was not recorded as a whole path segment"),
        "{missing}"
    );
    assert!(save(&[("q".to_string(), "kettle".to_string())]).is_ok());
}

#[test]
fn a_param_only_in_a_referer_or_a_command_fills_nothing() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.test/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#q", "value": "tea" }),
        None,
        Some(&traits("text", "", "q")),
    );
    r.tag_now("search");
    let mut search = entry(
        "search",
        "https://app.test/api/search",
        "Fetch",
        "application/json",
        r#"{"hits":[]}"#,
    );
    search.method = "POST".to_string();
    search.post_data = Some(r#"{"params":"query=tea&hitsPerPage=20"}"#.to_string());
    search
        .request_headers
        .push(("Referer".to_string(), "https://app.test/?q=tea".to_string()));
    let params = vec![("q".to_string(), "tea".to_string())];
    let err = build_flow_value(SaveInput {
        name: "search",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[search],
        params: &params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(err.contains("only recorded inside a longer value"), "{err}");
}

#[test]
fn a_typed_value_embedded_inside_a_longer_request_value_refuses_to_save() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.test/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#email", "value": "alice@example.com" }),
        None,
        Some(&traits("email", "", "email")),
    );
    r.tag_now("lookup");
    let mut lookup = entry(
        "lookup",
        "https://app.test/api/lookup",
        "Fetch",
        "application/json",
        r#"{"hits":[]}"#,
    );
    lookup.method = "POST".to_string();
    lookup.post_data = Some(r#"{"filter":"user:alice@example.com"}"#.to_string());
    let err = build_flow_value(SaveInput {
        name: "lookup",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[lookup],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(err.contains("typed param email"), "{err}");
    assert!(err.contains("only recorded inside a longer value"), "{err}");
    assert!(
        !err.contains("alice@example.com"),
        "value must not leak: {err}"
    );
}

#[test]
fn a_typed_pii_value_surviving_in_a_second_request_refuses_to_save() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.test/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#email", "value": "alice@example.com" }),
        None,
        Some(&traits("email", "", "email")),
    );
    r.tag_now("check");
    let check = entry(
        "check",
        "https://app.test/api/check?email=alice%40example.com",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    r.tag_now("audit");
    let mut audit = entry(
        "audit",
        "https://app.test/api/audit",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    audit.method = "POST".to_string();
    audit.post_data = Some(r#"{"note":"user:alice@example.com"}"#.to_string());
    let err = build_flow_value(SaveInput {
        name: "audit",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[check, audit],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(err.contains("typed param email"), "{err}");
    assert!(!err.contains("alice@example.com"), "{err}");

    // Even when an explicit `--param` also names the typed email and one
    // request parameterizes it, a composite query/form occurrence still
    // refuses to save (including lowercase percent-encoding).
    let mut r2 = FlowRecorder::default();
    r2.begin_capture(None);
    r2.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.test/" }),
        None,
        None,
    );
    r2.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#email", "value": "alice@example.com" }),
        None,
        Some(&traits("email", "", "email")),
    );
    r2.tag_now("q1");
    let q1 = entry(
        "q1",
        "https://app.test/api/check?contact=alice%40example.com",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    r2.tag_now("q2");
    let mut q2 = entry(
        "q2",
        "https://app.test/api/search?filter=email%3aalice%40example.com",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    q2.method = "POST".to_string();
    q2.post_data = Some("filter=user%3aalice%40example.com".to_string());
    let explicit = vec![("contact".to_string(), "alice@example.com".to_string())];
    let err2 = build_flow_value(SaveInput {
        name: "audit",
        recorder: &r2,
        commands: &r2.commands,
        description: None,
        entries: &[q1, q2],
        params: &explicit,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(err2.contains("typed param contact"), "{err2}");
    assert!(!err2.contains("alice@example.com"), "{err2}");
}

#[test]
fn a_benign_typed_word_inside_an_unrelated_path_word_still_saves() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.test/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#q", "value": "tea" }),
        None,
        Some(&traits("text", "", "q")),
    );
    r.tag_now("search");
    let search = entry(
        "search",
        "https://app.test/api/search?q=tea",
        "Fetch",
        "application/json",
        r#"{"items":[{"id":1}]}"#,
    );
    r.tag_now("team");
    let team = entry(
        "team",
        "https://app.test/api/team/members",
        "Fetch",
        "application/json",
        r#"{"members":[]}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "search",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[search, team],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .expect("benign substring in /api/team must not block save");
    assert!(flow.to_string().contains("?q={{q}}"), "{flow}");
}

#[test]
fn a_replay_keeps_a_recorded_value_where_the_run_leaves_it() {
    let flow = navigating_flow(
        "https://a.test/",
        json!([{ "command": { "action": "navigate", "url": "https://a.test/route/NYC/NYC" } }]),
        json!([
            { "name": "from", "example": "NYC" },
            { "name": "to", "example": "NYC" }
        ]),
    );
    // Only `to` changes: `from` keeps the recorded value in its own segment.
    let cmds = replay_commands(&flow, &[("to".to_string(), "Denver".to_string())]).unwrap();
    assert_eq!(cmds[0]["url"], "https://a.test/route/NYC/Denver");
}

fn post_flow(headers: Value, body: &str) -> Flow {
    flow_of(json!({
        "params": [{ "name": "q", "example": "x" }],
        "output": "s1r1",
        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
        "steps": [{ "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/s",
            "headers": headers, "body": body }] }]
    }))
}

#[test]
fn a_form_shaped_body_without_a_form_content_type_keeps_one_field_per_param() {
    for headers in [
        json!({ "content-type": "text/plain;charset=UTF-8" }),
        json!({}),
    ] {
        let flow = post_flow(headers, "a={{q}}&b=1");
        let sent = prepare_all(&flow, &[("q".to_string(), "a&b=c".to_string())]).unwrap();
        assert_eq!(sent[0].body.as_deref(), Some("a=a%26b%3Dc&b=1"));
    }
}

#[test]
fn a_value_that_could_break_a_multipart_or_raw_body_is_refused() {
    let multipart =
        "--XyZ\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\n{{q}}\r\n--XyZ--\r\n";
    let flow = post_flow(
        json!({ "content-type": "multipart/form-data; boundary=XyZ" }),
        multipart,
    );
    let refused = |flow: &Flow, value: &str| {
        prepare_all(flow, &[("q".to_string(), value.to_string())])
            .err()
            .unwrap_or_default()
    };
    assert!(refused(&flow, "v\r\n--XyZ\r\nContent-Disposition: x").contains("line break"));
    assert!(refused(&flow, "has XyZ inside").contains("boundary"));
    assert!(prepare_all(&flow, &[("q".to_string(), "plain".to_string())]).is_ok());
    // Without the header the shape still says multipart.
    let bare = post_flow(json!({}), multipart);
    assert!(refused(&bare, "a\nb").contains("line break"));
    // Plain text and header values take no line break either.
    let text = post_flow(json!({ "content-type": "text/plain" }), "hello {{q}}");
    assert!(refused(&text, "a\nb").contains("line break"));
    assert!(prepare_all(&text, &[("q".to_string(), "a b".to_string())]).is_ok());
    let header = flow_of(json!({
        "params": [{ "name": "q", "example": "x" }], "output": "s1r1",
        "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/s",
            "headers": { "x-q": "{{q}}" } }] }]
    }));
    // A header with a refused value is dropped, never sent with a line break.
    let sent = prepare_all(&header, &[("q".to_string(), "a\r\nX: 1".to_string())]).unwrap();
    assert!(sent[0].headers.is_empty());
}

#[test]
fn save_keeps_a_graphql_operation_literal_and_templatizes_variables() {
    let mut r = recorder();
    r.tag_now("gql");
    let mut e = entry(
        "gql",
        "https://api.example.com.ar/graphql",
        "Fetch",
        "application/json",
        r#"{"data":{"search":[{"id":1}]}}"#,
    );
    e.method = "POST".to_string();
    e.post_data = Some(
            r#"{"query":"query S($t:String){ search(term:\"kettle\", t:$t){ id } }","variables":{"t":"kettle"}}"#
                .to_string(),
        );
    let params = vec![("product".to_string(), "kettle".to_string())];
    let (flow, _) = build_flow_value(SaveInput {
        name: "g",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[e],
        params: &params,
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let body: Value =
        serde_json::from_str(flow["steps"][1]["requests"][0]["body"].as_str().unwrap()).unwrap();
    assert!(body["query"].as_str().unwrap().contains("kettle"));
    assert!(!body["query"].as_str().unwrap().contains("{{"));
    assert_eq!(body["variables"]["t"], "{{product}}");
    assert_eq!(flow["writes"], json!([]));
}
