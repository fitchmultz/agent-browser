use super::*;

#[test]
fn typed_secrets_are_redacted_and_their_requests_dropped() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        None,
        None,
    );
    r.begin_command(
        "type",
        &json!({ "action": "type", "selector": "#password", "text": "hunter2" }),
        None,
        None,
    );
    assert_eq!(r.commands[1].1["text"], REDACTED);
    r.tag_now("login");
    r.tag_now("me");
    let mut login = entry(
        "login",
        "https://api.example.com.ar/login",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    login.method = "POST".to_string();
    login.post_data = Some(r#"{"user":"a","password":"hunter2"}"#.to_string());
    let me = entry(
        "me",
        "https://api.example.com.ar/me",
        "Fetch",
        "application/json",
        r#"{"name":"a"}"#,
    );
    let (flow, report) = build_flow_value(SaveInput {
        name: "login",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[login, me],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let text = serde_json::to_string(&flow).unwrap();
    assert!(!text.contains("hunter2"));
    assert!(report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["reason"].as_str().unwrap().contains("secret")));
}

#[test]
fn ref_fill_secret_locator_name_redacts_numeric_json_pin() {
    let mut refs = crate::native::element::RefMap::new();
    refs.add("e1".to_string(), Some(7), "textbox", "PIN", None);
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    r.begin(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/verify" }),
        &refs,
        None,
        None,
        0,
    );
    r.begin(
        "fill",
        &json!({ "action": "fill", "selector": "@e1", "value": "123456" }),
        &refs,
        None,
        None,
        0,
    );
    assert_eq!(r.commands[1].1["locator"]["name"], "PIN");
    assert_eq!(describe_command(&r.commands[1].1), "fill PIN");
    assert_eq!(r.commands[1].1["value"], REDACTED);
    assert_eq!(r.commands[1].1["redacted"], true);
    assert!(r.secrets.contains(&"123456".to_string()));
    r.tag_now("verify");
    r.tag_now("status");
    let mut verify = entry(
        "verify",
        "https://api.example.com.ar/verify",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    verify.method = "POST".to_string();
    verify.post_data = Some(r#"{"pin":123456}"#.to_string());
    let status = entry(
        "status",
        "https://api.example.com.ar/status",
        "Fetch",
        "application/json",
        r#"{"verified":true}"#,
    );
    let (flow, report) = build_flow_value(SaveInput {
        name: "verify",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[verify, status],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let text = serde_json::to_string(&flow).unwrap();
    assert!(!text.contains("123456"), "{text}");
    assert!(report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["reason"].as_str().unwrap().contains("secret")));
}

fn secret_fill_recording() -> (FlowRecorder, HarEntry) {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/vault" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e1", "value": "tk-91ab-77" }),
        None,
        Some(&traits("text", "", "secret value")),
    );
    r.tag_now("save");
    let mut save = entry(
        "save",
        "https://api.example.com.ar/api/vault/items?v=2",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    save.method = "POST".to_string();
    save.post_data = Some(r#"{"label":"a","value":"tk-91ab-77"}"#.to_string());
    (r, save)
}

#[test]
fn a_save_that_drops_the_only_request_for_a_secret_names_it() {
    let (r, save) = secret_fill_recording();
    let err = build_flow_value(SaveInput {
        name: "vault",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[save],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(err.contains("POST /api/vault/items"), "{err}");
    assert!(err.contains("typed into a secret field"), "{err}");
    assert!(err.contains("non-secret field"), "{err}");
    assert!(!err.contains("tk-91ab-77") && !err.contains("v=2"), "{err}");
}

#[test]
fn a_dropped_secret_request_is_named_in_the_not_captured_line() {
    let (r, save) = secret_fill_recording();
    let mut r = r;
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.tag_now("home");
    let home = entry(
        "home",
        "https://api.example.com.ar/home",
        "Fetch",
        "application/json",
        r#"{"items":[1]}"#,
    );
    let (_, report) = build_flow_value(SaveInput {
        name: "vault",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[save, home],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let reasons: Vec<String> = report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|g| g["reason"].as_str().map(String::from))
        .collect();
    assert!(
        reasons
            .iter()
            .any(|m| m.contains("POST /api/vault/items") && m.contains("secret field")),
        "{reasons:?}"
    );
}

#[test]
fn a_secret_in_the_path_of_a_dropped_request_is_not_printed() {
    for url in [
        "https://api.example.com.ar/api/vault/tk-91ab-77?v=2",
        "https://api.example.com.ar/api/vault/tk%2D91ab%2D77/items",
    ] {
        let (r, mut save) = secret_fill_recording();
        save.url = url.to_string();
        save.post_data = Some(r#"{"label":"a"}"#.to_string());
        let err = build_flow_value(SaveInput {
            name: "vault",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save.clone()],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(!err.contains("91ab"), "{err}");
        assert!(err.contains("POST /api/vault/<redacted>"), "{err}");
        let mut r = r;
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("home");
        let home = entry(
            "home",
            "https://api.example.com.ar/home",
            "Fetch",
            "application/json",
            r#"{"items":[1]}"#,
        );
        let (_, mut report) = build_flow_value(SaveInput {
            name: "vault",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save, home],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert!(!report["gaps"].to_string().contains("91ab"), "{report}");
        report["path"] = json!("/tmp/x.json");
        let text = crate::output::format_flow_text(Some("flow_save"), &report).unwrap_or_default();
        assert!(!text.contains("91ab"), "{text}");
    }
}

#[test]
fn a_secret_in_a_url_that_does_not_decode_as_utf8_is_still_found() {
    let secret = "x y%91qq\u{e9}";
    let mut r = recorded(&[]);
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e1", "value": secret }),
        None,
        Some(&traits("text", "", "secret value")),
    );
    r.tag_now("save");
    let mut save = entry(
        "save",
        "https://api.example.com.ar/api/echo/x%20y%91qq%C3%A9",
        "Fetch",
        "application/json",
        "{}",
    );
    save.method = "GET".to_string();
    assert!(carries_secret(&save, &r.secrets));
    let err = build_flow_value(SaveInput {
        name: "echo",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[save],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(!err.contains("91qq") && !err.contains("%C3%A9"), "{err}");
}

#[test]
fn a_secret_in_a_url_that_does_not_decode_as_utf8_is_not_in_the_flow_file() {
    let secret = "x y%91qq\u{e9}";
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e1", "value": secret }),
        None,
        Some(&traits("text", "", "secret value")),
    );
    r.tag_now("echo");
    r.tag_now("home");
    let echo = entry(
        "echo",
        "https://api.example.com.ar/api/echo/x%20y%91qq%C3%A9",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    let home = entry(
        "home",
        "https://api.example.com.ar/home",
        "Fetch",
        "application/json",
        r#"{"items":[1]}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "echo",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[echo, home],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let text = flow.to_string();
    assert!(
        !text.contains("91qq") && !text.contains("api/echo"),
        "{text}"
    );
}

fn echo_flow_text(secret: &str, url: &str) -> (String, String) {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e1", "value": secret }),
        None,
        Some(&traits("text", "", "secret value")),
    );
    r.tag_now("echo");
    r.tag_now("home");
    let echo = entry("echo", url, "Fetch", "application/json", r#"{"ok":true}"#);
    let home = entry(
        "home",
        "https://api.example.com.ar/home",
        "Fetch",
        "application/json",
        r#"{"items":[1]}"#,
    );
    let (flow, report) = build_flow_value(SaveInput {
        name: "echo",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[echo.clone(), home],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let name = dropped_name(&echo, &r.secrets, carries_secret(&echo, &r.secrets));
    (format!("{flow}{report}"), name)
}

#[test]
fn a_secret_next_to_an_undecodable_escape_is_found_in_a_form_value() {
    let (text, _) = echo_flow_text("a b", "https://api.example.com.ar/api/echo?q=caf%E9&pw=a+b");
    assert!(
        !text.contains("pw=a+b") && !text.contains("caf%E9"),
        "{text}"
    );
}

#[test]
fn a_secret_with_a_lowercase_undecodable_escape_is_found() {
    let (text, name) = echo_flow_text("zz w%e9", "https://api.example.com.ar/api/hangs/zz%20w%e9");
    assert!(!text.contains("%e9") && !text.contains("zz%20w"), "{text}");
    assert_eq!(name, "GET /api/hangs/<redacted>");
}

#[test]
fn a_secret_that_spans_path_segments_is_not_printed() {
    let mut r = recorded(&[]);
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "@e1", "value": "ab12/cd34" }),
        None,
        Some(&traits("text", "", "secret value")),
    );
    r.tag_now("save");
    let mut save = entry(
        "save",
        "https://api.example.com.ar/api/vault/ab12/cd34/items",
        "Fetch",
        "application/json",
        "{}",
    );
    save.method = "POST".to_string();
    let err = build_flow_value(SaveInput {
        name: "vault",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[save],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap_err();
    assert!(!err.contains("ab12") && !err.contains("cd34"), "{err}");
    assert!(err.contains("POST api.example.com.ar carried"), "{err}");
}

#[test]
fn a_json_login_carrying_a_filled_password_is_not_saved() {
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#password", "value": "hunter2" }),
        None,
        None,
    );
    r.begin_command(
        "click",
        &json!({ "action": "click", "selector": "#go" }),
        None,
        None,
    );
    r.tag_now("login");
    r.tag_now("me");
    let mut login = entry(
        "login",
        "https://api.example.com.ar/login",
        "Fetch",
        "application/json",
        r#"{"ok":true}"#,
    );
    login.method = "POST".to_string();
    login.post_data = Some(r#"{"user":"a","password":"hunter2"}"#.to_string());
    let me = entry(
        "me",
        "https://api.example.com.ar/me",
        "Fetch",
        "application/json",
        r#"{"name":"a"}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "l",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[login, me],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let text = serde_json::to_string(&flow).unwrap();
    assert!(
        !text.contains("hunter2") && !text.contains("api.example.com.ar/login"),
        "{text}"
    );
}

#[test]
fn a_secret_is_recognized_in_form_percent_and_json_encodings() {
    let secret = vec!["hunter two".to_string(), "p&ss/w=rd+1".to_string()];
    let mut form = entry(
        "a",
        "https://api.example.com.ar/login",
        "Fetch",
        "application/json",
        "{}",
    );
    form.post_data = Some("user=a&password=hunter+two".to_string());
    assert!(carries_secret(&form, &secret), "plus-encoded form body");
    form.post_data = Some("user=a&password=hunter%20two".to_string());
    assert!(carries_secret(&form, &secret), "percent-encoded form body");
    let query = entry(
        "b",
        "https://api.example.com.ar/login?password=hunter+two",
        "Fetch",
        "application/json",
        "{}",
    );
    assert!(carries_secret(&query, &secret), "plus-encoded query");
    let mut mixed = entry(
        "c",
        "https://api.example.com.ar/login",
        "Fetch",
        "application/json",
        "{}",
    );
    mixed.post_data = Some("password=p%26ss%2Fw%3Drd%2B1".to_string());
    assert!(carries_secret(&mixed, &secret), "reserved characters");
    let mut json_escaped = entry(
        "d",
        "https://api.example.com.ar/login",
        "Fetch",
        "application/json",
        "{}",
    );
    json_escaped.post_data = Some(r#"{"password":"hunter\u0020two"}"#.to_string());
    assert!(
        carries_secret(&json_escaped, &secret),
        "json unicode escape"
    );
    let mut clean = entry(
        "e",
        "https://api.example.com.ar/login",
        "Fetch",
        "application/json",
        "{}",
    );
    clean.post_data = Some("user=a&note=hunter+three".to_string());
    assert!(!carries_secret(&clean, &secret));
}
