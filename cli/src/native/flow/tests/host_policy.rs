use super::*;

#[test]
fn the_start_host_addresses_come_from_the_saved_range_only() {
    let mut r = FlowRecorder::default();
    r.begin_capture(None);
    let nav = |id: &str, url: &str| json!({ "id": id, "action": "navigate", "url": url });
    r.begin_command("navigate", &nav("1", "http://lvh.me:3000/"), None, None);
    r.tag_now("before");
    r.begin_command("navigate", &nav("2", "http://LVH.me:3000/app"), None, None);
    r.tag_now("start");
    r.tag_now("other");
    let at = |id: &str, url: &str, addr: &str| HarEntry {
        remote_addr: Some(addr.parse().unwrap()),
        ..entry(id, url, "Fetch", "application/json", "{}")
    };
    let entries = vec![
        at("before", "http://lvh.me:3000/", "93.184.216.34:3000"),
        at("start", "http://lvh.me:3000/api", "127.0.0.1:3000"),
        at("other", "https://cdn.example.com/x", "10.0.0.1:443"),
        at("other", "http://lvh.me:4000/", "127.0.0.1:4000"),
        at("untagged", "http://lvh.me:3000/late", "8.8.8.8:3000"),
    ];
    // By default the save starts at the last navigation.
    assert_eq!(
        r.start_host_addresses(None, None, &entries),
        Some((
            "lvh.me".to_string(),
            3000,
            vec!["127.0.0.1:3000".parse().unwrap()]
        ))
    );
    let (_, _, all) = r.start_host_addresses(Some(1), None, &entries).unwrap();
    let want: Vec<std::net::SocketAddr> = vec![
        "93.184.216.34:3000".parse().unwrap(),
        "127.0.0.1:3000".parse().unwrap(),
    ];
    assert_eq!(all, want);
    // An IP-literal start host needs no recorded reach.
    let mut lit = FlowRecorder::default();
    lit.begin_capture(None);
    lit.begin_command("navigate", &nav("1", "http://10.0.0.5/"), None, None);
    assert!(lit.start_host_addresses(None, None, &entries).is_none());
}

#[test]
fn a_start_host_reached_only_locally_records_a_local_reach() {
    let names = vec![("lvh.me".to_string(), net::Reach::Loopback)];
    assert_eq!(
        recorded_reach("http://lvh.me:3000/x", &names),
        Some(net::Reach::Loopback)
    );
    assert_eq!(
        recorded_reach("http://LVH.me.:3000/x", &names),
        Some(net::Reach::Loopback)
    );
    // A public start host, or one the URL already marks local, records none.
    assert_eq!(recorded_reach("https://app.example.com/", &names), None);
    assert_eq!(
        recorded_reach(
            "http://localhost:3000/",
            &[("localhost".to_string(), net::Reach::Loopback)]
        ),
        None
    );
}

#[test]
fn base_domain_handles_second_level_country_domains() {
    assert_eq!(base_domain("api.example.com.ar"), "example.com.ar");
    assert_eq!(base_domain("www.example.org"), "example.org");
    assert_eq!(base_domain("example.org"), "example.org");
    assert_eq!(base_domain("app.example.io"), "example.io");
}

#[test]
fn urls_hidden_by_whatwg_stripping_are_still_host_checked() {
    let flow =
        flow_of(json!({ "startUrl": "https://example.com/", "allowedHosts": ["example.com"] }));
    for bad in [
        "ht\ttps://evil.com/x",
        "\u{1}https://evil.com/x",
        " https://evil.com/x",
        "https://evil.com\n/x",
        "java\tscript:alert(1)",
    ] {
        let cmd = json!({ "action": "tab_new", "url": bad });
        assert!(
            check_replay_commands(&flow, &[cmd], None).is_err(),
            "{bad:?}"
        );
        let nested = json!({ "action": "click", "selector": "x", "arg": bad });
        assert!(
            check_replay_commands(&flow, &[nested], None).is_err(),
            "{bad:?}"
        );
    }
    // A URL key is checked even when the value is not an http URL.
    let odd = json!({ "action": "tab_new", "url": "chrome://settings" });
    assert!(check_replay_commands(&flow, &[odd], None).is_err());
    let fine = json!({ "action": "tab_new", "url": "/relative/path" });
    assert!(check_replay_commands(&flow, &[fine], None).is_ok());
    let blank = json!({ "action": "navigate", "url": "about:blank" });
    assert!(check_replay_commands(&flow, &[blank], None).is_ok());
}

#[test]
fn host_policy_allows_the_start_domain_and_nothing_else() {
    // (start URL, allowedHosts in the file, URL, allowed)
    let cases: &[(&str, &[&str], &str, bool)] = &[
        (
            "https://www.example.com/shop",
            &["example.com"],
            "https://api.example.com/x",
            true,
        ),
        (
            "https://www.example.com/shop",
            &["example.com"],
            "https://example.com/x",
            true,
        ),
        (
            "https://www.example.com/",
            &["example.com"],
            "https://evil.com/x",
            false,
        ),
        (
            "https://www.example.com/",
            &["example.com"],
            "https://example.com.evil.com/x",
            false,
        ),
        (
            "https://www.example.com/",
            &["example.com"],
            "https://notexample.com/x",
            false,
        ),
        (
            "https://www.example.com/",
            &["example.com"],
            "ftp://example.com/x",
            false,
        ),
        (
            "https://www.example.com/",
            &["example.com"],
            "not a url",
            false,
        ),
        // The file's list can narrow the start domain but never widen it.
        (
            "https://example.com/",
            &["example.com", "evil.com"],
            "https://evil.com/x",
            false,
        ),
        (
            "https://example.com/",
            &["api.example.com"],
            "https://www.example.com/x",
            false,
        ),
        (
            "https://example.com/",
            &["api.example.com"],
            "https://api.example.com/x",
            true,
        ),
        // IP hosts match exactly.
        (
            "http://127.0.0.1:3000/",
            &["127.0.0.1"],
            "http://127.0.0.1:3000/api",
            true,
        ),
        (
            "http://127.0.0.1:3000/",
            &["127.0.0.1"],
            "http://10.0.0.1/api",
            false,
        ),
        // The public suffix list keeps sibling sites apart.
        (
            "https://a.vercel.app/",
            &["a.vercel.app"],
            "https://api.a.vercel.app/x",
            true,
        ),
        (
            "https://a.vercel.app/",
            &["a.vercel.app"],
            "https://b.vercel.app/x",
            false,
        ),
        (
            "https://shop.example.com.ar/",
            &[],
            "https://api.example.com.ar/x",
            true,
        ),
    ];
    for (start, listed, url, allowed) in cases {
        let flow = flow_of(json!({ "startUrl": start, "allowedHosts": listed }));
        assert_eq!(
            HostPolicy::of(&flow).check(url).is_ok(),
            *allowed,
            "{start} -> {url}"
        );
    }
    assert_eq!(base_domain("127.0.0.1"), "127.0.0.1");
    assert_ne!(base_domain("a.vercel.app"), base_domain("b.vercel.app"));
    assert_eq!(base_domain("localhost"), "localhost");
    assert_eq!(base_domain("api.example.com.ar"), "example.com.ar");
}

#[test]
fn scheme_relative_urls_are_host_checked_like_a_browser() {
    let flow =
        flow_of(json!({ "startUrl": "https://example.com/app", "allowedHosts": ["example.com"] }));
    for bad in [
        "//evil.test/x",
        "///evil.test/x",
        "\\\\evil.test/x",
        "/\\evil.test/x",
        "\t//evil.test/x",
        " //evil.test/x",
        "//example.com.evil.test/x",
    ] {
        for cmd in [
            json!({ "action": "navigate", "url": bad }),
            json!({ "action": "tab_new", "url": bad }),
            json!({ "action": "wait", "extra": { "url": bad } }),
        ] {
            assert!(
                check_replay_commands(&flow, std::slice::from_ref(&cmd), None).is_err(),
                "{cmd}"
            );
        }
    }
    for ok in [
        "//example.com/x",
        "//www.example.com/x",
        "/cart",
        "cart?q=1",
        "?q=1",
        "#top",
        "",
    ] {
        let cmd = json!({ "action": "navigate", "url": ok });
        assert!(
            check_replay_commands(&flow, &[cmd], None).is_ok(),
            "{ok:?} is on the site"
        );
    }
    // A value that is not a URL at all fails closed.
    let broken = json!({ "action": "navigate", "url": "http://[::1" });
    assert!(check_replay_commands(&flow, &[broken], None).is_err());
}

#[test]
fn wait_globs_on_the_site_pass_the_replay_host_check() {
    let flow =
        flow_of(json!({ "startUrl": "https://example.com/app", "allowedHosts": ["example.com"] }));
    let check =
        |url: &str| check_replay_commands(&flow, &[json!({ "action": "wait", "url": url })], None);
    for ok in [
        "https://example.com:*/x",
        "**/dashboard",
        "*/cart",
        "https://*.example.com/x",
        "//www.example.com:*/",
        "https://example.com/**",
    ] {
        assert!(check(ok).is_ok(), "{ok}: {:?}", check(ok));
    }
    for bad in [
        "https://evil.test:*/x",
        "https://*/x",
        "//*.evil.test/x",
        "https://example.com@evil.test:*/",
        "https://*evil.test/",
        "https://example.com.*/x",
        "ftp://example.com:*/x",
    ] {
        assert!(check(bad).is_err(), "{bad}");
    }
}
