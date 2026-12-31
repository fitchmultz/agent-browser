use super::*;

fn assert_kept(r: &mut FlowRecorder, body: &str) {
    assert!(
        survives_save(r, &format!(r#"{{"v":"{}"}}"#, body)),
        "a request carrying {body:?} was dropped"
    );
}

#[test]
fn a_secret_typed_with_shift_is_gathered_as_the_shifted_characters() {
    let mut r = recorded(&[]);
    let refs = crate::native::element::RefMap::new();
    let secret = traits("password", "", "pw");
    let step = |r: &mut FlowRecorder, action: &str, key: &str, held: i32| {
        r.begin(
            action,
            &json!({ "action": action, "key": key }),
            &refs,
            None,
            Some(&secret),
            held,
        );
    };
    step(&mut r, "press", "Shift+h", 0);
    step(&mut r, "press", "Shift+1", 0);
    step(&mut r, "keydown", "Shift", 0);
    step(&mut r, "press", "a", 8);
    step(&mut r, "keyup", "Shift", 8);
    step(&mut r, "press", "b", 0);
    assert_eq!(r.key_buffer(), "H!Ab");
    assert_withheld(&mut r, "H!Ab");
    step(&mut r, "press", "Alt+x", 0);
    assert_eq!(r.key_buffer(), "");
}

#[test]
fn short_secrets_are_redacted_and_short_plain_values_are_not_templated() {
    for kind in ["fill", "inserttext"] {
        let mut r = recorded(&[]);
        let cmd = if kind == "fill" {
            json!({ "action": "fill", "selector": "@e1", "value": "42" })
        } else {
            json!({ "action": "inserttext", "text": "42" })
        };
        r.begin_command(kind, &cmd, None, Some(&traits("text", "one-time-code", "")));
        let c = &r.commands[0].1;
        assert!(c["value"] == REDACTED || c["text"] == REDACTED, "{c}");
        assert_withheld(&mut r, "42");
    }
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
        None,
        None,
    );
    r.begin_command(
        "fill",
        &json!({ "action": "fill", "selector": "#q", "value": "ab" }),
        None,
        Some(&traits("text", "", "q")),
    );
    r.tag_now("s");
    let entries = vec![entry(
        "s",
        "https://api.example.com.ar/s?q=ab",
        "Fetch",
        "application/json",
        r#"{"items":[{"id":1}]}"#,
    )];
    let (flow, _) = build_flow_value(SaveInput {
        name: "t",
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
    assert_eq!(flow["steps"][1]["command"]["value"], "ab");
    assert_eq!(
        flow["params"].as_array().map(Vec::len),
        Some(0),
        "a short value is not a param: {}",
        flow["params"]
    );
    assert_eq!(
        flow["steps"][1]["requests"][0]["url"],
        "https://api.example.com.ar/s?q=ab"
    );
}

#[test]
fn keyboard_and_inserttext_are_typed_fields_and_late_traits_redact() {
    let mut r = recorded(&[]);
    let seq = r
        .begin_command(
            "keyboard",
            &json!({ "action": "keyboard", "subaction": "type", "text": "s3cret!" }),
            None,
            None,
        )
        .unwrap();
    assert_eq!(r.commands[0].1["text"], "{{typed}}");
    assert_eq!(r.needs_traits, Some(seq));
    r.redact_if_secret(seq, &traits("password", "", ""));
    assert_eq!(r.commands[0].1["text"], REDACTED);
    assert_withheld(&mut r, "s3cret!");
    let mut r = recorded(&[]);
    r.begin_command(
        "inserttext",
        &json!({ "action": "inserttext", "text": "plain" }),
        None,
        Some(&traits("text", "", "note")),
    );
    assert_eq!(r.commands[0].1["text"], "{{note}}");
}

#[test]
fn keys_pressed_in_a_secret_field_are_gathered_as_one_secret() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    for key in ["p", "a", "x", "Backspace", "s", "s"] {
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": key }),
            None,
            Some(&secret),
        );
    }
    for (i, key) in ["p", "a", "x", "s", "s"].iter().enumerate() {
        let idx = [0, 1, 2, 4, 5][i];
        assert_eq!(r.commands[idx].1["key"], REDACTED, "{key}");
        assert_eq!(r.commands[idx].1["redacted"], true);
    }
    assert_eq!(r.commands[3].1["key"], "Backspace");
    // Enter ends the password and is kept as a step.
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Enter" }),
        None,
        Some(&secret),
    );
    assert_eq!(r.commands[6].1["key"], "Enter");
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "z" }),
        None,
        Some(&secret),
    );
    assert_withheld(&mut r, "pass");
    assert_withheld(&mut r, "z");
    assert_kept(&mut r, "pax");
    // Keys in an ordinary field stay as they are.
    let mut plain = recorded(&[]);
    plain.begin_command(
        "press",
        &json!({ "action": "press", "key": "q" }),
        None,
        Some(&traits("text", "", "search")),
    );
    assert_eq!(plain.commands[0].1["key"], "q");
    assert_kept(&mut plain, "q");
    // Shift combos and keydown count as characters.
    let mut r = recorded(&[]);
    r.begin_command(
        "keydown",
        &json!({ "action": "keydown", "key": "Shift+A" }),
        None,
        Some(&secret),
    );
    r.begin_command(
        "keyup",
        &json!({ "action": "keyup", "key": "Shift+A" }),
        None,
        Some(&secret),
    );
    assert_withheld(&mut r, "A");
    assert_eq!(r.commands[1].1["key"], REDACTED);
}

#[test]
fn a_request_carrying_a_key_by_key_password_is_not_saved() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    r.begin_command(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        None,
        None,
    );
    for key in "hunter2!".chars() {
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": key.to_string() }),
            None,
            Some(&secret),
        );
    }
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Enter" }),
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
    login.post_data = Some(r#"{"password":"hunter2!"}"#.to_string());
    let me = entry(
        "me",
        "https://api.example.com.ar/me",
        "Fetch",
        "application/json",
        r#"{"name":"a"}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "k",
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
    assert!(!text.contains("hunter2"), "{text}");
    assert!(
        !text.contains("api.example.com.ar/login"),
        "the login request is dropped"
    );
    assert_eq!(flow["steps"][1]["command"]["key"], REDACTED);
}

#[test]
fn a_secret_typed_with_key_code_aliases_is_redacted_and_withheld() {
    let secret = traits("password", "", "");
    let refs = crate::native::element::RefMap::new();
    let mut r = recorded(&[]);
    r.begin(
        "navigate",
        &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
        &refs,
        None,
        None,
        0,
    );
    let step = |r: &mut FlowRecorder, action: &str, key: &str, held: i32| {
        r.begin(
            action,
            &json!({ "action": action, "key": key }),
            &refs,
            None,
            Some(&secret),
            held,
        );
    };
    step(&mut r, "press", "KeyH", 0);
    step(&mut r, "keydown", "Digit2", 0);
    step(&mut r, "keyup", "Digit2", 0);
    step(&mut r, "keydown", "ShiftRight", 0);
    step(&mut r, "press", "KeyA", 8);
    step(&mut r, "keyup", "ShiftRight", 8);
    step(&mut r, "press", "ShiftLeft+Digit1", 0);
    step(&mut r, "press", "Enter", 0);
    step(&mut r, "press", "UnknownKey", 0);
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
    login.post_data = Some(r#"{"password":"h2A!"}"#.to_string());
    let me = entry(
        "me",
        "https://api.example.com.ar/me",
        "Fetch",
        "application/json",
        r#"{"name":"a"}"#,
    );
    let (flow, _) = build_flow_value(SaveInput {
        name: "aliases",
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
    for forbidden in ["h2A!", "KeyH", "Digit2", "KeyA", "Digit1", "UnknownKey"] {
        assert!(!text.contains(forbidden), "leaked {forbidden} in {text}");
    }
    assert!(
        !text.contains("api.example.com.ar/login"),
        "login request should be dropped: {text}"
    );
    assert_eq!(flow["steps"][1]["command"]["key"], REDACTED);
    assert_eq!(flow["steps"][2]["command"]["key"], REDACTED);
    assert_eq!(flow["steps"][3]["command"]["key"], REDACTED);
    assert_eq!(flow["steps"][5]["command"]["key"], REDACTED);
    assert_eq!(flow["steps"][7]["command"]["key"], REDACTED);
    assert_eq!(flow["steps"][8]["command"]["key"], "Enter");
    assert_eq!(flow["steps"][9]["command"]["key"], REDACTED);
}

#[test]
fn modifier_chords_do_not_join_the_secret_buffer() {
    let secret = traits("password", "", "");
    let mut r = recorded(&[]);
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Control+a" }),
        None,
        Some(&secret),
    );
    for ch in "hunter2".chars() {
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": ch.to_string() }),
            None,
            Some(&secret),
        );
    }
    assert_withheld(&mut r, "hunter2");
    let mut r = recorded(&[]);
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Meta+v" }),
        None,
        Some(&secret),
    );
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "x" }),
        None,
        Some(&secret),
    );
    assert_withheld(&mut r, "x");
    // Shift is a plain character modifier.
    let mut r = recorded(&[]);
    r.begin_command(
        "press",
        &json!({ "action": "press", "key": "Shift+H" }),
        None,
        Some(&secret),
    );
    assert_withheld(&mut r, "H");
}

#[test]
fn type_into_a_password_selector_is_redacted() {
    let mut r = recorded(&[]);
    r.begin_command(
        "type",
        &json!({ "action": "type", "selector": "#password", "text": "secret" }),
        None,
        None,
    );
    assert_eq!(r.commands[0].1["text"], REDACTED);
    assert_withheld(&mut r, "secret");
}

#[test]
fn a_field_is_secret_by_type_autocomplete_or_name() {
    // (type, autocomplete, hint, secret)
    let cases: &[(&str, &str, &str, bool)] = &[
        ("password", "", "", true),
        ("text", "one-time-code", "", true),
        ("text", "current-password", "", true),
        ("text", "new-password", "", true),
        ("text", "cc-number", "", true),
        ("tel", "section-pay cc-csc", "", true),
        ("text", "", "Your PIN", true),
        ("text", "", "otp", true),
        ("text", "email", "email", false),
        ("text", "", "search", false),
    ];
    for (kind, autocomplete, hint, secret) in cases {
        let t = traits(kind, autocomplete, hint);
        assert_eq!(t.looks_secret(), *secret, "{t:?}");
        let mut r = recorded(&[]);
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e5", "value": "482913" }),
            None,
            Some(&t),
        );
        assert_eq!(r.commands[0].1["value"] == REDACTED, *secret, "{t:?}");
        if *secret {
            assert_eq!(r.commands[0].1["redacted"], true);
            assert_withheld(&mut r, "482913");
        }
    }
}
