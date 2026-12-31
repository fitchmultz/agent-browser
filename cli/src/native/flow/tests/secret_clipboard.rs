use super::*;

#[test]
fn an_unreadable_paste_names_only_the_host_of_the_dropped_request() {
    let mut r = recorded(&[]);
    let secret = traits("password", "", "");
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Control+v" }),
        None,
        Some(&secret),
    );
    r.tag_now("save");
    let mut save = entry(
        "save",
        "https://api.example.com.ar/api/vault/pasted-9z/items?v=2",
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
    assert!(err.contains("POST api.example.com.ar may carry"), "{err}");
    assert!(!err.contains("pasted-9z"), "{err}");
}

#[test]
fn a_paste_into_a_secret_field_redacts_the_step_and_drops_what_it_tagged() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        None,
        None,
    );
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Control+v" }),
        None,
        Some(&secret),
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
    login.post_data = Some(r#"{"password":"pasted-value"}"#.to_string());
    let me = entry(
        "me",
        "https://api.example.com.ar/me",
        "Fetch",
        "application/json",
        r#"{"name":"a"}"#,
    );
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
    let (flow, report) = build_flow_value(SaveInput {
        name: "p",
        recorder: &r,
        commands: &r.commands,
        description: None,
        entries: &[login, me, home],
        params: &[],
        output: None,
        created_at: String::new(),
        login_wall: false,
        local_names: &[],
    })
    .unwrap();
    let text = serde_json::to_string(&flow).unwrap();
    assert!(!text.contains("pasted-value"));
    assert_eq!(flow["steps"][1]["command"]["key"], REDACTED);
    assert_eq!(flow["steps"][1]["requests"], json!([]));
    assert!(
        report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["step"] == 2),
        "{report}"
    );
    assert_eq!(flow["steps"][2]["requests"].as_array().unwrap().len(), 1);
}

#[test]
fn clipboard_write_text_is_a_secret() {
    let mut r = recorded(&[]);
    r.begin_command(
        "clipboard",
        &json!({ "action": "clipboard", "operation": "write", "text": "s3cret-token" }),
        None,
        None,
    );
    assert_eq!(r.commands[0].1["text"], REDACTED);
    assert_eq!(r.commands[0].1["redacted"], true);
    assert_withheld(&mut r, "s3cret-token");
    r.begin_command(
        "clipboard",
        &json!({ "action": "clipboard", "operation": "read" }),
        None,
        None,
    );
    assert!(r.commands[1].1.get("redacted").is_none());
}

#[test]
fn a_pasted_password_is_registered_so_a_later_submit_does_not_save_it() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        None,
        None,
    );
    let paste = r
        .begin_command(
            "press",
            &json!({ "action": "press", "key": "Control+v" }),
            None,
            Some(&secret),
        )
        .unwrap();
    assert_eq!(r.paste_pending, Some(paste));
    r.resolve_paste(paste, Some("pasted-value".to_string()));
    assert_withheld(&mut r, "pasted-value");
    assert!(
        r.unknown_secret_seqs.is_empty(),
        "the value was read, so no fallback"
    );
    r.begin_command(
        "click",
        &json!({ "action": "click", "selector": "#submit" }),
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
    login.post_data = Some(r#"{"password":"pasted-value"}"#.to_string());
    let me = entry(
        "me",
        "https://api.example.com.ar/me",
        "Fetch",
        "application/json",
        r#"{"name":"a"}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "p",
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
    assert!(!text.contains("pasted-value"), "{text}");
    assert!(!text.contains("api.example.com.ar/login"), "{text}");
}

#[test]
fn a_paste_with_a_prefix_registers_the_full_value_and_keeps_extending() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "a" }),
        None,
        Some(&secret),
    );
    let paste = r
        .begin_command(
            "press",
            &json!({ "action": "press", "key": "Meta+v" }),
            None,
            Some(&secret),
        )
        .unwrap();
    r.resolve_paste(paste, Some("apasted".to_string()));
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "!" }),
        None,
        Some(&secret),
    );
    assert_withheld(&mut r, "apasted!");
}

#[test]
fn an_unreadable_paste_keeps_the_fallback() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    let paste = r
        .begin_command(
            "press",
            &json!({ "action": "press", "key": "Control+v" }),
            None,
            Some(&secret),
        )
        .unwrap();
    r.resolve_paste(paste, None);
    assert_eq!(r.unknown_secret_seqs, vec![paste]);
    assert_eq!(r.paste_pending, None);
}
