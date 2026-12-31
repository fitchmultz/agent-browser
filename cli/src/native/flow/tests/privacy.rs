use super::*;

#[test]
fn identifying_and_tracing_headers_are_not_saved_in_any_case() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://app.example/" }),
        None,
        None,
    );
    r.tag_now("api");
    let mut api = entry(
        "api",
        "https://app.example/api/x",
        "Fetch",
        "application/json",
        r#"{"a":1}"#,
    );
    let dropped = [
        "X-Client-IP",
        "x-forwarded-for",
        "X-Real-IP",
        "Forwarded",
        "traceparent",
        "TraceState",
        "X-Request-Id",
        "Request-Id",
        "X-Amzn-Trace-Id",
        "Sentry-Trace",
        "Baggage",
        "CF-Connecting-IP",
        "True-Client-IP",
    ];
    for name in dropped {
        api.request_headers
            .push((name.to_string(), "2001:db8::1".to_string()));
    }
    api.request_headers
        .push(("X-App-Version".to_string(), "7".to_string()));
    let (flow, report) = flow_of_entries(&r, &[api], None).unwrap();
    let headers = flow["steps"][0]["requests"][0]["headers"]
        .as_object()
        .unwrap();
    let kept: Vec<&String> = headers.keys().collect();
    assert_eq!(kept, ["Accept", "X-App-Version"]);
    for name in dropped {
        assert!(report["droppedHeaders"]
            .as_array()
            .unwrap()
            .contains(&json!(name.to_ascii_lowercase())));
    }
}

#[test]
fn a_login_wall_names_the_last_gap() {
    let rec = recorder();
    let entries = vec![entry(
        "api",
        "https://api.example.com.ar/movies",
        "Fetch",
        "application/json",
        r#"{"movies":[]}"#,
    )];
    let (_, report) = build_flow_value(SaveInput {
        name: "showtimes",
        recorder: &rec,
        commands: &rec.commands,
        description: None,
        entries: &entries,
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: true,
        local_names: &[],
    })
    .unwrap();
    assert!(report["gaps"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("login"));
}

#[test]
fn input_schema_describes_params_like_a_webmcp_tool() {
    let flow = flow_of(json!({
        "params": [
            { "name": "q", "example": "kettle" },
            { "name": "storeId", "example": "401", "from": { "request": "s1r1", "list": "stores[].storeId" } },
        ],
    }));
    let schema = input_schema(&flow);
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["q"]["type"], "string");
    assert!(schema["properties"]["storeId"]["description"]
        .as_str()
        .unwrap()
        .contains("stores[].storeId"));
    assert!(schema.get("required").is_none());
}

#[test]
fn pii_param_names_match_words_and_concatenations_not_substrings() {
    for name in [
        "email",
        "e_mail",
        "E-Mail",
        "phone",
        "phoneNumber",
        "tel",
        "mobile",
        "name",
        "firstName",
        "last_name",
        "full-name",
        "address",
        "street",
        "postcode",
        "postalCode",
        "zip",
        "ssn",
        "dob",
        "date_of_birth",
        "passport",
        "license",
        "firstname",
        "lastname",
        "fullname",
        "surname",
        "username",
        "telephone",
        "emailaddress",
        "emailAddress",
        "zipcode",
        "birthday",
        "mail",
        "correo",
        "telefono",
        "nombre",
        "direccion",
    ] {
        assert!(is_pii_param_name(name), "{name}");
    }
    for name in [
        "q", "query", "product", "category", "city", "sort", "page", "film", "item", "theater",
        "storeId", "op", "id",
    ] {
        assert!(!is_pii_param_name(name), "{name}");
    }
}

#[test]
fn pii_param_examples_are_hidden_from_hints_and_schemas() {
    let flow = flow_of(json!({
        "params": [
            { "name": "email", "example": "alice@example.com" },
            { "name": "phone", "example": "555-0100" },
            { "name": "q", "example": "kettle" },
            { "name": "city", "example": "Lima" },
            // A benign name with an email-shaped value is still personal.
            { "name": "ref", "example": "alice@example.com" },
        ],
    }));
    let examples: Vec<_> = flow
        .params
        .iter()
        .map(|p| hint_example(&p.name, p.example.as_deref()))
        .collect();
    assert_eq!(
        examples,
        vec![
            Some("<value>".to_string()),
            Some("<value>".to_string()),
            Some("kettle".to_string()),
            Some("Lima".to_string()),
            Some("<value>".to_string()),
        ],
        "{examples:?}"
    );
    assert_eq!(
        input_schema(&flow)["properties"]["email"]["description"],
        "Recorded value hidden; omit to reuse it or pass your own"
    );
    assert_eq!(
        input_schema(&flow)["properties"]["q"]["description"],
        "Recorded value: kettle"
    );
}

#[test]
fn a_start_url_masks_personal_query_values_in_hints() {
    let flow = flow_of(json!({
        "name": "search",
        "origin": "site.test",
        "startUrl": "https://site.test/search?email=alice@example.com&q=tea#results",
    }));
    let stored = StoredFlow {
        dir_origin: "site.test".to_string(),
        flow: flow.clone(),
    };
    let summary = flow_summary(&stored);
    assert_eq!(
        summary["recordedOn"],
        "https://site.test/search?email=<value>&q=tea#results"
    );
    let description = summary["description"].as_str().unwrap();
    assert!(description.contains("email=<value>"), "{description}");
    assert!(!description.contains("alice@example.com"), "{description}");
    assert!(description.contains("q=tea"), "{description}");
    let hint = crate::output::format_flow_hint(&json!({ "flows": [summary] })).unwrap();
    assert!(!hint.contains("alice@example.com"), "{hint}");
    assert!(
        hint.contains("recorded on https://site.test/search?email=<value>&q=tea#results"),
        "{hint}"
    );
    // The flow keeps the recorded URL, since the run sends it.
    assert!(flow.start_url.contains("alice@example.com"));
}

#[test]
fn a_failed_run_and_a_refused_replay_hide_pii_examples() {
    let flow = flow_of(json!({
        "params": [
            { "name": "email", "example": "alice@example.com" },
            { "name": "q", "example": "tea" },
        ],
        "steps": [{
            "command": { "action": "navigate", "url": "https://site.test/search?q=tea" },
            "requests": [],
        }],
    }));
    let outcome = RunOutcome::failed(
        &[attempt_result(
            Tier::Http,
            Some(400),
            "HTTP 400",
            false,
            None,
            None,
        )],
        &flow,
    );
    let message = outcome.message("f");
    assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
    assert!(!message.contains("alice@example.com"), "{message}");
    assert!(message.contains("email=<value>"), "{message}");
    assert!(message.contains("q=tea"), "{message}");

    let refused = replay_commands(
        &flow,
        &[("email".to_string(), "bo@example.com".to_string())],
    )
    .unwrap_err();
    assert!(!refused.contains("alice@example.com"), "{refused}");
    assert!(!refused.contains("bo@example.com"), "{refused}");
    assert!(refused.contains("param 'email'"), "{refused}");
    assert!(refused.contains("recorded value <value>"), "{refused}");
}

#[test]
fn secrets_are_not_recorded_and_block_the_replay() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#password", "value": "hunter2" }),
        None,
        None,
    );
    r.begin_command(
        "auth_login",
        &json!({ "action": "auth_login", "name": "x" }),
        None,
        None,
    );
    assert_eq!(r.commands.len(), 1);
    assert_eq!(r.commands[0].1["value"], REDACTED);
    let flow = flow_of(json!({
        "params": [],
        "startUrl": "https://site.example/",
        "steps": [{ "command": r.commands[0].1.clone() }],
    }));
    assert!(replay_commands(&flow, &[]).unwrap_err().contains("secret"));
}

#[test]
fn credential_headers_on_a_recorded_navigation_are_redacted_and_marked() {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://a.test/", "headers": {
                "Authorization": "Bearer abc123", "Cookie": "sid=s3cret", "X-CSRF-Token": "tok9",
                "Accept-Language": "es" } }),
        None,
        None,
    );
    let cmd = &r.commands[0].1;
    let text = cmd.to_string();
    for secret in ["abc123", "s3cret", "tok9"] {
        assert!(!text.contains(secret), "{text}");
    }
    assert_eq!(cmd["headers"]["Authorization"], REDACTED);
    assert_eq!(cmd["headers"]["Accept-Language"], "es");
    assert_eq!(cmd["redacted"], true);
    // The values count as secrets, so a request that sends one is not saved.
    assert!(r.secrets.contains(&"Bearer abc123".to_string()));
    let flow =
        flow_of(json!({ "startUrl": "https://a.test/", "steps": [{ "command": cmd.clone() }] }));
    assert!(replay_commands(&flow, &[]).unwrap_err().contains("secret"));
}

#[test]
fn a_token_in_a_navigation_url_never_reaches_the_file() {
    let mut flow = flow_of(json!({
        "startUrl": "https://a.test/welcome?magic_token=abc123&lang=es",
        "steps": [
            { "command": { "action": "navigate", "url": "https://a.test/welcome?magic_token=abc123&lang=es" } },
            { "command": { "action": "select", "selector": "#plan", "values": ["hunter two"] }, "requests": [{
                "id": "s2r1", "method": "GET",
                "url": "https://a.test/api/items?session_token={{@s1r1.token}}&page=1",
                "headers": { "Referer": "https://a.test/welcome?magic_token=abc123&lang=es" }
            }] }
        ]
    }));
    scrub(&mut flow, &["hunter two".to_string()]);
    // A reference is filled at run time, so it stays byte for byte.
    assert_eq!(
        flow.steps[1].requests[0].url,
        "https://a.test/api/items?session_token={{@s1r1.token}}&page=1"
    );
    assert_eq!(
        scrub_url("https://a.test/x?token=abc&id={{@s1r1.id}}#top").as_deref(),
        Some("https://a.test/x?token=%3Credacted%3E&id={{@s1r1.id}}#top")
    );
    assert_eq!(scrub_url("https://a.test/x?q=a+b&lang=es"), None);
    let text = serde_json::to_string(&flow).unwrap();
    for leaked in ["abc123", "hunter two", "hunter%20two", "hunter+two"] {
        assert!(!text.contains(leaked), "{leaked}: {text}");
    }
    assert!(flow.start_url.contains("lang=es"), "{}", flow.start_url);
    assert_eq!(flow.redacted_steps, vec![1, 2]);
    assert_eq!(flow.steps[0].command["redacted"], true);
    // The replay never sends a redacted step.
    assert!(replay_commands(&flow, &[]).unwrap_err().contains("secret"));
    // A file written by any path is scrubbed too.
    let mut raw = flow_of(json!({
        "name": "scrub-on-write",
        "origin": "a.test",
        "startUrl": "https://a.test/?access_token=zzz",
        "steps": [{ "command": { "action": "navigate", "url": "https://a.test/?access_token=zzz" } }]
    }));
    raw.version = FLOW_VERSION;
    let dir = tempfile::tempdir().unwrap();
    let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
    guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
    let path = write_flow(&raw).unwrap();
    let written = std::fs::read_to_string(path).unwrap();
    assert!(!written.contains("zzz"), "{written}");
}

#[test]
fn the_scrub_hides_where_the_browser_went_and_keeps_what_the_run_sends() {
    // A recording that began on an open page has no navigate step: the
    // replay opens the start URL, so it refuses one without its token.
    let mut flow = flow_of(json!({
        "startUrl": "https://a.test/inbox?access_token=zzz",
        "params": [{ "name": "access_token", "example": "zzz", "source": "query" }],
        "writes": [{ "id": "s1w1", "method": "POST", "url": "https://a.test/api/send?signature=abc", "kind": "explicit", "step": 1 }],
        "steps": [{ "command": { "action": "click", "selector": "#a" }, "requests": [{
            "id": "s1r1", "method": "GET",
            "url": "https://a.test/1/indexes/q?x-algolia-api-key=pub123&x-algolia-application-id=APP",
            "headers": { "Referer": "https://a.test/inbox?access_token=zzz" }
        }] }]
    }));
    scrub(&mut flow, &[]);
    let text = serde_json::to_string(&flow).unwrap();
    assert!(!text.contains("zzz") && !text.contains("abc"), "{text}");
    // A saved request is sent as recorded: its publishable key stays,
    // and a header the browser set does not mark the step redacted.
    assert!(flow.steps[0].requests[0].url.contains("pub123"));
    assert!(!flow.steps[0].requests[0].expect.stripped_auth);
    assert!(flow.redacted_steps.is_empty(), "{:?}", flow.redacted_steps);
    assert!(
        is_redacted_url(&flow.writes[0].url),
        "{}",
        flow.writes[0].url
    );
    // A credential-named param keeps no recorded value.
    assert_eq!(flow.params[0].example, None);
    let err = replay_commands(&flow, &[]).unwrap_err();
    assert!(
        err.contains("start URL") || err.contains("access_token"),
        "{err}"
    );
    let mut only_start = flow_of(json!({
        "startUrl": "https://a.test/inbox?access_token=zzz",
        "steps": [{ "command": { "action": "click", "selector": "#a" } }]
    }));
    scrub(&mut only_start, &[]);
    let err = replay_commands(&only_start, &[]).unwrap_err();
    assert!(err.contains("start URL"), "{err}");
    // A token in an implicit-grant fragment, and a name with no value.
    assert_eq!(
        scrub_url("https://a.test/cb#access_token=t0k&token_type=bearer").as_deref(),
        Some("https://a.test/cb#access_token=%3Credacted%3E&token_type=%3Credacted%3E")
    );
    assert_eq!(scrub_url("https://a.test/x?auth&x=1"), None);
    assert_eq!(scrub_url("https://a.test/#/login"), None);
    // A value with `/`, and a hash-router callback.
    assert_eq!(
        scrub_url("https://a.test/cb#access_token=abc/def").as_deref(),
        Some("https://a.test/cb#access_token=%3Credacted%3E")
    );
    assert_eq!(
        scrub_url("https://a.test/#/callback?access_token=abc/def&state=x").as_deref(),
        Some("https://a.test/#/callback?access_token=%3Credacted%3E&state=x")
    );
    assert_eq!(scrub_url("https://a.test/#/items?page=2"), None);
}

#[test]
fn the_save_report_never_prints_a_credential_from_the_recording() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/welcome?magic_token=abc123" }),
            None,
            None,
        );
    r.tag_now("doc");
    r.begin_command(
        "click",
        &json!({ "action": "click", "selector": "@e1" }),
        None,
        None,
    );
    r.tag_now("api");
    let entries = vec![
        entry(
            "doc",
            "https://www.example.com.ar/welcome?magic_token=abc123",
            "Document",
            "text/html",
            "<html>",
        ),
        entry(
            "api",
            "https://api.example.com.ar/movies",
            "Fetch",
            "application/json",
            r#"{"movies":[]}"#,
        ),
    ];
    let (flow, report) = build_flow_value(SaveInput {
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
    // The navigation loaded only a page, so the report names it in a gap.
    assert!(
        report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["command"].as_str().unwrap_or("").starts_with("navigate")),
        "{report}"
    );
    assert!(!report.to_string().contains("abc123"), "{report}");
    assert!(!flow.to_string().contains("abc123"), "{flow}");
}

#[test]
fn credential_params_are_named_like_credentials() {
    for name in ["auth", "apikey", "signature", "jwt"] {
        assert!(is_credential_param(name), "{name}");
    }
    // Publishable keys ride in the query and are sent as recorded.
    for name in ["key", "sig", "sid", "x-algolia-api-key", "sort_key"] {
        assert!(!is_credential_param(name), "{name}");
    }
    for name in [
        "token",
        "access_token",
        "csrf",
        "X-CSRF",
        "authorization",
        "password",
        "user[password]",
        "client_secret",
        "otp",
        "pin",
        "cvv",
        "card",
        "pass",
    ] {
        assert!(is_credential_param(name), "{name}");
    }
    for name in [
        "q",
        "passengers",
        "shipping",
        "cards",
        "page",
        "lang",
        "spinner",
        "pageToken",
        "nextPageToken",
        "continuation_token",
        "cursor",
        "keyword",
        "monkey",
    ] {
        assert!(!is_credential_param(name), "{name}");
    }
}

/// A write a passive recording keeps no request for. The entry list holds
/// only the JSON calls a flow replays, so a native form POST, a beacon, or a
/// write to another origin is in none of them, and replaying the recorded
/// step sends it again.
/// A first-party call that carries an API key keeps it out of the file,
/// the same as an authorization or token header: passive recording is on by
/// default, so the flow would otherwise hold the credential in plain text.
#[test]
fn an_api_key_header_is_never_saved_in_a_flow() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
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
        None,
    );
    let mut call = entry(
        "call",
        "https://www.example.com.ar/api/rows?q=kettle",
        "Fetch",
        "application/json",
        r#"{"rows":[]}"#,
    );
    call.request_headers = vec![
        ("X-Api-Key".to_string(), "k-123".to_string()),
        ("apikey".to_string(), "k-456".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    r.tag_now("call");
    let entries = vec![call];
    let (flow, _) = build_flow_value(SaveInput {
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
    let text = flow.to_string();
    assert!(!text.contains("k-123"), "{text}");
    assert!(!text.contains("k-456"), "{text}");
    let saved = &flow["steps"][1]["requests"][0]["headers"];
    assert!(saved["X-Api-Key"].is_null(), "{saved}");
    assert!(saved["apikey"].is_null(), "{saved}");
    assert_eq!(saved["Accept"], "application/json");
}

/// The one API-key header a site ships to every visitor still rides along,
/// so a flow for a page that searches with a public key keeps working.
#[test]
fn a_publishable_api_key_header_is_sent_as_recorded() {
    assert_eq!(classify_header("x-algolia-api-key"), HeaderClass::Kept);
    for secret in ["X-Api-Key", "x-apikey", "X-Goog-Api-Key"] {
        assert_eq!(classify_header(secret), HeaderClass::Credential, "{secret}");
    }
}

#[test]
fn save_records_whether_credential_headers_were_stripped() {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.tag_now("api");
    let mut api = entry(
        "api",
        "https://api.example.com.ar/items",
        "Fetch",
        "application/json",
        r#"{"items":[{"id":1}]}"#,
    );
    api.request_headers = vec![
        ("Authorization".into(), "Bearer abc".into()),
        ("Accept".into(), "*/*".into()),
    ];
    let (flow, _) = build_flow_value(SaveInput {
        name: "t",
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
    assert_eq!(
        flow["steps"][0]["requests"][0]["expect"]["strippedAuth"],
        true
    );
    assert!(!serde_json::to_string(&flow).unwrap().contains("Bearer"));
}
