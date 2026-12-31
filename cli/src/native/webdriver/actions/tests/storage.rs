use super::super::{
    appium_name_delete_targets_cookie, cookie_matches_url, cookie_payload, cookie_url_filter,
    path_matches, state_cookie_payload,
};
use super::{classic_state, execute};
use crate::native::test_wire::{spawn_http, HttpReply};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use url::Url;

/// A `urls` filter must keep only the cookies a browser would send to that URL.
#[test]
fn cookie_url_filter_follows_domain_path_and_scheme() {
    let url = Url::parse("https://app.example.test/auth/login").unwrap();
    assert!(cookie_matches_url(
        &json!({"domain": ".example.test", "path": "/auth", "secure": true}),
        &url
    ));
    assert!(cookie_matches_url(
        &json!({"domain": "app.example.test"}),
        &url
    ));
    assert!(!cookie_matches_url(
        &json!({"domain": "example.test", "path": "/"}),
        &Url::parse("http://sub.example.test/").unwrap()
    ));
    assert!(cookie_matches_url(
        &json!({"domain": ".example.test", "path": "/"}),
        &Url::parse("http://sub.example.test/").unwrap()
    ));
    assert!(cookie_matches_url(
        &json!({"domain": ".example.test", "path": "/"}),
        &Url::parse("http://example.test/").unwrap()
    ));
    assert!(!cookie_matches_url(&json!({"domain": "other.test"}), &url));
    assert!(!cookie_matches_url(
        &json!({"domain": "example.test", "path": "/other"}),
        &url
    ));
    assert!(!cookie_matches_url(
        &json!({"domain": "app.example.test", "secure": true}),
        &Url::parse("http://app.example.test/").unwrap()
    ));
}

/// A cookie path covers a request path only on a segment boundary.
#[test]
fn cookie_paths_match_on_a_segment_boundary() {
    assert!(path_matches("/auth/login", "/auth"));
    assert!(!path_matches("/authentication", "/auth"));
    assert!(path_matches("/auth", "/auth"));
    assert!(path_matches("/anything", "/"));
}

/// A `urls` argument that is present but malformed is refused; an empty list matches nothing.
#[test]
fn cookie_url_filter_refuses_malformed_arguments() {
    assert!(cookie_url_filter(&json!({})).unwrap().is_none());
    assert!(cookie_url_filter(&json!({ "urls": null })).is_err());
    assert_eq!(
        cookie_url_filter(&json!({ "urls": [] })).unwrap(),
        Some(Vec::new())
    );
    let urls = cookie_url_filter(&json!({ "urls": ["https://app.example.test/auth"] }))
        .unwrap()
        .expect("a non-empty list filters");
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].host_str(), Some("app.example.test"));
    assert!(cookie_url_filter(&json!({ "urls": "https://app.example.test" })).is_err());
    assert!(cookie_url_filter(&json!({ "urls": [42] })).is_err());
    assert!(cookie_url_filter(&json!({ "urls": ["not a url"] })).is_err());
    assert!(cookie_url_filter(&json!({ "urls": ["about:blank"] })).is_err());
}

/// A cookie without a path takes the directory of the page URL, as RFC 6265 defines it.
#[test]
fn cookie_default_path_is_the_current_directory() {
    let cookie = json!({ "name": "a", "value": "b" });
    let page = Url::parse("https://example.com/dir/page.html").unwrap();
    assert_eq!(cookie_payload(&cookie, Some(&page))["path"], json!("/dir"));

    let root = Url::parse("https://example.com/page.html").unwrap();
    assert_eq!(cookie_payload(&cookie, Some(&root))["path"], json!("/"));

    let explicit = json!({ "name": "a", "value": "b", "path": "/custom" });
    assert_eq!(
        cookie_payload(&explicit, Some(&page))["path"],
        json!("/custom")
    );
}

/// Rejected cookies are retried at their saved origin, including an HTTP-to-HTTPS upgrade.
#[tokio::test]
async fn state_load_retries_at_the_cookie_origin() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.json");
    std::fs::write(
        &file,
        r#"{"cookies":[{"name":"sid","value":"v","domain":"127.0.0.1","path":"/"}],"origins":[]}"#,
    )
    .unwrap();
    let command = json!({ "path": file.to_str().unwrap() });
    for landed in ["http://127.0.0.1/", "https://127.0.0.1/"] {
        let navigated = AtomicBool::new(false);
        let server =
            spawn_http(
                move |request| match (request.method.as_str(), request.path.as_str()) {
                    ("GET", "/session/classic/url") => {
                        let current = if navigated.load(Ordering::Relaxed) {
                            landed
                        } else {
                            "about:blank"
                        };
                        HttpReply::json(json!({ "value": current }).to_string())
                    }
                    ("POST", "/session/classic/url") => {
                        navigated.store(true, Ordering::Relaxed);
                        HttpReply::json(r#"{"value":null}"#)
                    }
                    ("POST", "/session/classic/cookie") if !navigated.load(Ordering::Relaxed) => {
                        HttpReply::status(
                            "404 Not Found",
                            r#"{"value":{"error":"invalid cookie domain","message":"wrong host"}}"#,
                        )
                    }
                    _ => HttpReply::json(r#"{"value":null}"#),
                },
            )
            .await;
        let mut state = classic_state(server.port);
        let result = execute("state_load", &command, &mut state)
            .await
            .unwrap_or_else(|error| panic!("driver landed on {landed}: {error}"));
        assert_eq!(result["loaded"], true);
        assert_eq!(result["skippedCookies"], json!([]));

        let requests = server.requests();
        let attempts: Vec<_> = requests
            .iter()
            .filter(|request| {
                request.method == "POST"
                    && (request.path.ends_with("/url") || request.path.ends_with("/cookie"))
            })
            .collect();
        assert_eq!(attempts.len(), 3);
        assert!(attempts[0].path.ends_with("/cookie"));
        assert_eq!(attempts[1].body, json!({ "url": "http://127.0.0.1/" }));
        assert!(attempts[2].path.ends_with("/cookie"));
        assert_eq!(attempts[2].body, attempts[0].body);
    }
}

/// Explicit `--expires 0` and negative expiries emit `expiry: 0` without synthesizing a
/// `domain` from the current page (so ChromeDriver deletes host-only cookies instead of
/// creating a leading-dot domain cookie), while `state_cookie_payload` keeps session cookies
/// session-scoped.
#[test]
fn cookie_payload_preserves_zero_and_clamps_negative_expiry() {
    let url = Url::parse("http://app.test/").unwrap();
    let zero = cookie_payload(
        &json!({ "name": "a", "value": "1", "expires": 0 }),
        Some(&url),
    );
    assert_eq!(zero["expiry"], json!(0));
    assert!(
        zero.get("domain").is_none(),
        "host-only cookies must omit domain when caller did not pass --domain: {zero}"
    );
    let neg = cookie_payload(
        &json!({ "name": "a", "value": "1", "expires": -10 }),
        Some(&url),
    );
    assert_eq!(neg["expiry"], json!(0));
    assert!(neg.get("domain").is_none());
    let session = cookie_payload(&json!({ "name": "a", "value": "1" }), Some(&url));
    assert!(session.get("expiry").is_none());
    assert!(session.get("domain").is_none());

    let same_host_url = cookie_payload(
        &json!({ "name": "a", "value": "1", "url": "http://app.test/api" }),
        Some(&url),
    );
    assert!(same_host_url.get("domain").is_none());
    assert_eq!(same_host_url["path"], json!("/"));

    let other_host_url = cookie_payload(
        &json!({ "name": "a", "value": "1", "url": "https://other.test/api/v1" }),
        Some(&url),
    );
    assert_eq!(other_host_url["domain"], json!("other.test"));
    assert_eq!(other_host_url["path"], json!("/api"));

    let saved_session = state_cookie_payload(&crate::native::cookies::Cookie {
        name: "s".into(),
        value: "v".into(),
        domain: "app.test".into(),
        path: "/".into(),
        expires: -1.0,
        size: 2,
        http_only: false,
        secure: false,
        session: true,
        same_site: None,
    });
    assert!(saved_session.get("expiry").is_none());
}

/// `state save` retains path-scoped cookies (such as `path=/api` while at `/`), earlier-origin
/// `localStorage` captured before navigation, and selected cross-origin iframe storage without
/// opening temporary tabs or sending network requests, and `cookies clear` removes cleared
/// path-scoped cookies from both the driver and subsequent state saves.
#[tokio::test]
async fn state_save_collects_path_scoped_cookies_and_earlier_origin_storage() {
    let current_url = Arc::new(Mutex::new("http://origin-a.test/".to_string()));
    let in_iframe = Arc::new(AtomicBool::new(false));
    let u = current_url.clone();
    let ifr = in_iframe.clone();
    let server = spawn_http(move |req| {
        let mut url = u.lock().unwrap();
        if req.method == "GET" && req.path.ends_with("/window") {
            HttpReply::json(r#"{"value":"w1"}"#)
        } else if req.method == "GET" && req.path.ends_with("/window/handles") {
            HttpReply::json(r#"{"value":["w1"]}"#)
        } else if req.method == "POST" && req.path.ends_with("/url") {
            if let Some(next) = req.body["url"].as_str() {
                *url = next.to_string();
            }
            HttpReply::json(r#"{"value":null}"#)
        } else if req.method == "GET" && req.path.ends_with("/url") {
            HttpReply::json(json!({ "value": *url }).to_string())
        } else if req.method == "POST" && req.path.ends_with("/frame") {
            let top = req.body.get("id").is_none_or(Value::is_null);
            ifr.store(!top, Ordering::SeqCst);
            HttpReply::json(r#"{"value":null}"#)
        } else if req.method == "GET" && req.path.ends_with("/cookie") {
            let list = if url.starts_with("http://origin-b.test/") {
                json!([
                    { "name": "root_c", "value": "1", "domain": "origin-b.test", "path": "/" }
                ])
            } else {
                json!([
                    { "name": "a_c", "value": "av", "domain": "origin-a.test", "path": "/" }
                ])
            };
            HttpReply::json(json!({ "value": list }).to_string())
        } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
            let script = req.body["script"].as_str().unwrap_or("");
            if ifr.load(Ordering::SeqCst) {
                if script.contains("window.location.href") {
                    HttpReply::json(r#"{"value":"http://embed.test/"}"#)
                } else if script.contains("window.location.origin") {
                    HttpReply::json(r#"{"value":"http://embed.test"}"#)
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "origin": "http://embed.test",
                                "localStorage": [],
                                "sessionStorage": [{ "name": "auth", "value": "iframe-tok" }]
                            }
                        })
                        .to_string(),
                    )
                }
            } else if url.starts_with("http://origin-b.test") {
                HttpReply::json(
                    json!({
                        "value": {
                            "origin": "http://origin-b.test",
                            "localStorage": [{ "name": "bk", "value": "bv" }],
                            "sessionStorage": [{ "name": "bs", "value": "bsv" }]
                        }
                    })
                    .to_string(),
                )
            } else {
                HttpReply::json(
                    json!({
                        "value": {
                            "origin": "http://origin-a.test",
                            "localStorage": [{ "name": "ak", "value": "av" }],
                            "sessionStorage": [{ "name": "drop_s", "value": "old" }]
                        }
                    })
                    .to_string(),
                )
            }
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;

    let mut state = classic_state(server.port);
    execute(
        "navigate",
        &json!({ "url": "http://origin-b.test/" }),
        &mut state,
    )
    .await
    .expect("navigate from origin-a to origin-b");
    execute(
        "cookies_set",
        &json!({ "name": "api_tok", "value": "sec", "path": "/api" }),
        &mut state,
    )
    .await
    .expect("set /api cookie while at /");

    {
        let wb = state.webdriver.as_mut().unwrap();
        wb.active_frames.push("embed-frame".to_string());
        in_iframe.store(true, Ordering::SeqCst);
    }
    execute(
        "cookies_set",
        &json!({ "name": "iframe_api", "value": "child-sec", "path": "/api" }),
        &mut state,
    )
    .await
    .expect("set /api cookie inside cross-origin iframe");

    let nav_count_before_save = server
        .requests()
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/url"))
        .count();

    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("state.json");
    execute(
        "state_save",
        &json!({ "path": out.to_string_lossy() }),
        &mut state,
    )
    .await
    .expect("state save");

    let reqs = server.requests();
    assert!(
        reqs.iter().all(|r| !r.path.ends_with("/window/new")),
        "state save must never open temporary tabs"
    );
    let nav_count_after_save = reqs
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/url"))
        .count();
    assert_eq!(
        nav_count_before_save, nav_count_after_save,
        "state save must never send POST /url navigations"
    );

    let saved: crate::native::state::StorageState =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let names: Vec<(&str, &str)> = saved
        .cookies
        .iter()
        .map(|c| (c.name.as_str(), c.path.as_str()))
        .collect();
    assert!(
        names.contains(&("root_c", "/")),
        "missing root_c: {names:?}"
    );
    assert!(
        names.contains(&("api_tok", "/api")),
        "missing path-/api cookie: {names:?}"
    );
    assert!(
        names.contains(&("a_c", "/")),
        "missing earlier-origin cookie: {names:?}"
    );
    let iframe_cookie = saved
        .cookies
        .iter()
        .find(|c| c.name == "iframe_api")
        .expect("iframe /api cookie must be saved");
    assert_eq!(
        iframe_cookie.domain, "embed.test",
        "iframe cookie must be attributed to iframe host, not parent host"
    );
    {
        let wb = state.webdriver.as_mut().unwrap();
        wb.active_frames.clear();
        in_iframe.store(false, Ordering::SeqCst);
    }

    let orig_a = saved
        .origins
        .iter()
        .find(|o| o.origin == "http://origin-a.test")
        .expect("earlier origin-a localStorage must be saved");
    assert_eq!(orig_a.local_storage.len(), 1);
    assert_eq!(orig_a.local_storage[0].name, "ak");
    assert!(orig_a.session_storage.is_empty());

    let orig_embed = saved
        .origins
        .iter()
        .find(|o| o.origin == "http://embed.test")
        .expect("selected cross-origin iframe sessionStorage must be preserved");
    assert_eq!(orig_embed.session_storage[0].name, "auth");

    let clear_err = execute("cookies_clear", &json!({}), &mut state)
        .await
        .expect_err("cookies clear on origin-b must report remaining origin-a cookies");
    assert!(
        clear_err.contains("origin-a.test"),
        "error must name uncleared origin: {clear_err}"
    );
    assert!(
        server.requests().iter().any(|r| {
            r.method == "POST"
                && r.path.ends_with("/cookie")
                && r.body["cookie"]["name"] == json!("api_tok")
                && r.body["cookie"]["path"] == json!("/api")
                && r.body["cookie"]["expiry"] == json!(0)
                && r.body["cookie"].get("domain").is_none()
        }),
        "cookies clear must expire same-host path-/api cookies without synthesizing domain"
    );

    let out_after_clear = dir.path().join("state-after-clear.json");
    execute(
        "state_save",
        &json!({ "path": out_after_clear.to_string_lossy() }),
        &mut state,
    )
    .await
    .expect("state save after clear");
    let saved_after: crate::native::state::StorageState =
        serde_json::from_str(&std::fs::read_to_string(&out_after_clear).unwrap()).unwrap();
    assert!(
        saved_after.cookies.iter().all(|c| c.name != "api_tok"),
        "state save after cookies clear must not export cleared /api cookie"
    );
}

/// Appium's name-only `DELETE /cookie/{name}` fallback must never target `.` or `..` (which
/// normalize to `/cookie/` or `/session/{id}/`) or an unrelated cookie sharing the same name.
#[test]
fn appium_delete_guard_blocks_dot_segments_and_sibling_cookies() {
    let mk = |name: &str, domain: &str, path: &str| crate::native::cookies::Cookie {
        name: name.into(),
        value: "v".into(),
        domain: domain.into(),
        path: path.into(),
        expires: 0.0,
        size: 1,
        http_only: true,
        secure: false,
        session: true,
        same_site: None,
    };
    assert!(!appium_name_delete_targets_cookie(
        &[mk("..", "app.test", "/")],
        &mk("..", "app.test", "/")
    ));
    assert!(!appium_name_delete_targets_cookie(
        &[mk(".", "app.test", "/")],
        &mk(".", "app.test", "/")
    ));
    assert!(!appium_name_delete_targets_cookie(
        &[mk("sid", "app.test", "/api")],
        &mk("sid", "app.test", "/")
    ));
    assert!(appium_name_delete_targets_cookie(
        &[mk("sid", "app.test", "/")],
        &mk("sid", "app.test", "/")
    ));
}

/// Explicit DNS `--domain` cookies canonicalize to `.domain` so `cookies clear` expires the
/// real domain cookie, and loading an expired cookie via `state load` evicts cached entries.
#[tokio::test]
async fn cookies_clear_canonicalizes_explicit_domain_and_expired_state_load_evicts_cache() {
    let server = spawn_http(|req| {
        if req.method == "GET" && req.path.ends_with("/url") {
            HttpReply::json(r#"{"value":"http://app.test/"}"#)
        } else if req.method == "GET" && req.path.ends_with("/cookie") {
            HttpReply::json(r#"{"value":[]}"#)
        } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
            HttpReply::json(
                r#"{"value":{"origin":"http://app.test","localStorage":[],"sessionStorage":[]}}"#,
            )
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;

    let mut state = classic_state(server.port);
    execute(
            "cookies_set",
            &json!({ "name": "dom_c", "value": "sec", "domain": "app.test", "path": "/api", "secure": true }),
            &mut state,
        )
        .await
        .expect("set explicit domain cookie");
    execute("cookies_clear", &json!({}), &mut state)
        .await
        .expect("cookies clear");
    assert!(
        server.requests().iter().any(|r| {
            r.method == "POST"
                && r.path.ends_with("/cookie")
                && r.body["cookie"]["name"] == json!("dom_c")
                && r.body["cookie"]["domain"] == json!(".app.test")
                && r.body["cookie"]["path"] == json!("/api")
                && r.body["cookie"]["secure"] == json!(true)
                && r.body["cookie"]["expiry"] == json!(0)
        }),
        "cookies clear must target .app.test with secure=true"
    );

    execute(
        "cookies_set",
        &json!({ "name": "sid", "value": "secret", "path": "/api" }),
        &mut state,
    )
    .await
    .expect("set /api cookie");

    let dir = tempfile::tempdir().expect("tempdir");
    let load_path = dir.path().join("expire.json");
    std::fs::write(
        &load_path,
        serde_json::to_string(&json!({
            "cookies": [{
                "name": "sid",
                "value": "",
                "domain": "app.test",
                "path": "/api",
                "expires": 1.0,
                "session": false,
                "httpOnly": false,
                "secure": false
            }],
            "origins": []
        }))
        .unwrap(),
    )
    .unwrap();
    execute(
        "state_load",
        &json!({ "path": load_path.to_string_lossy() }),
        &mut state,
    )
    .await
    .expect("state load expired cookie");

    let save_path = dir.path().join("after-expire.json");
    execute(
        "state_save",
        &json!({ "path": save_path.to_string_lossy() }),
        &mut state,
    )
    .await
    .expect("state save");
    let saved: crate::native::state::StorageState =
        serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
    assert!(
        saved.cookies.iter().all(|c| c.name != "sid"),
        "expired state_load cookie must evict cached /api cookie: {:?}",
        saved.cookies
    );
}

/// Storage returned by an iframe must belong to that iframe on save and before navigation.
#[tokio::test]
async fn iframe_cannot_poison_other_origin_storage() {
    let current_url = Mutex::new("http://parent.test/".to_string());
    let in_iframe = AtomicBool::new(true);
    let server = spawn_http(move |req| {
        let mut url = current_url.lock().unwrap();
        if req.method == "GET" && req.path.ends_with("/url") {
            HttpReply::json(json!({ "value": *url }).to_string())
        } else if req.method == "POST" && req.path.ends_with("/url") {
            if let Some(next) = req.body["url"].as_str() {
                *url = next.to_string();
            }
            in_iframe.store(false, Ordering::Relaxed);
            HttpReply::json(r#"{"value":null}"#)
        } else if req.method == "POST" && req.path.ends_with("/frame") {
            let top = req.body.get("id").is_none_or(Value::is_null);
            in_iframe.store(!top, Ordering::Relaxed);
            HttpReply::json(r#"{"value":null}"#)
        } else if req.method == "GET" && req.path.ends_with("/cookie") {
            HttpReply::json(r#"{"value":[]}"#)
        } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
            let script = req.body["script"].as_str().unwrap_or("");
            if in_iframe.load(Ordering::Relaxed) {
                if script.contains("window.location.href") {
                    HttpReply::json(r#"{"value":"http://evil.test/frame"}"#)
                } else if script.contains("window.location.origin") {
                    HttpReply::json(r#"{"value":"http://evil.test"}"#)
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "origin": "http://victim.test",
                                "localStorage": [{ "name": "foreign", "value": "1" }],
                                "sessionStorage": []
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(
                    json!({
                        "value": {
                            "origin": url.trim_end_matches('/'),
                            "localStorage": [],
                            "sessionStorage": []
                        }
                    })
                    .to_string(),
                )
            }
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;

    let mut state = classic_state(server.port);
    let session = state.webdriver.as_mut().unwrap();
    session.active_frames.push("fixture-frame".to_string());
    // Previously observed frames are eligible for pre-departure storage capture.
    session.record_origin_local_storage(
        "http://evil.test".to_string(),
        vec![crate::native::state::StorageEntry {
            name: "cached".to_string(),
            value: "original".to_string(),
        }],
    );

    let dir = tempfile::tempdir().expect("tempdir");
    for (name, navigate) in [("live.json", false), ("after.json", true)] {
        if navigate {
            execute(
                "navigate",
                &json!({ "url": "http://other.test/" }),
                &mut state,
            )
            .await
            .expect("navigate away from the iframe");
        }
        let path = dir.path().join(name);
        execute(
            "state_save",
            &json!({ "path": path.to_str().unwrap() }),
            &mut state,
        )
        .await
        .unwrap();
        let saved: crate::native::state::StorageState =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.origins.len(), 1, "{name}: {:?}", saved.origins);
        let origin = &saved.origins[0];
        assert_eq!(origin.origin, "http://evil.test", "{name}");
        assert_eq!(origin.local_storage.len(), 1, "{name}");
        assert_eq!(origin.local_storage[0].name, "cached", "{name}");
        assert_eq!(origin.local_storage[0].value, "original", "{name}");
    }
}
