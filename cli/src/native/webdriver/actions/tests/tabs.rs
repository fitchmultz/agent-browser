use super::super::{resolve_tab_index, ELEMENT_KEY};
use super::{classic_state, execute};
use crate::native::test_wire::{spawn_http, HttpReply};
use base64::Engine;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Stable IDs and raw handles resolve against the current tab list, never by position.
#[test]
fn tab_ids_and_handles_follow_the_driver_order() {
    let mut tabs = [
        ("t2".to_string(), "2A3B-uuid".to_string()),
        ("t1".to_string(), "1F0E-uuid".to_string()),
    ];
    assert_eq!(resolve_tab_index(&tabs, "t1").unwrap(), 1);
    assert_eq!(resolve_tab_index(&tabs, "1F0E-uuid").unwrap(), 1);
    assert_eq!(resolve_tab_index(&tabs, "T01").unwrap(), 1);
    assert!(resolve_tab_index(&tabs, "0").is_err());
    assert!(resolve_tab_index(&tabs, "missing").is_err());
    tabs.reverse();
    assert_eq!(resolve_tab_index(&tabs, "t1").unwrap(), 0);
    assert!(resolve_tab_index(&tabs[1..], "t1").is_err());
}

/// Closing the active Classic tab while `--pin-tab` is enabled leaves the session in
/// `tab_gone` instead of switching to a remaining neighbor until an explicit `tab_switch`.
#[tokio::test]
async fn closing_pinned_active_tab_enters_tab_gone_instead_of_switching() {
    let removed = AtomicBool::new(false);
    let server = spawn_http(move |request| {
        if request.path.ends_with("/window/handles") {
            if removed.load(Ordering::Relaxed) {
                HttpReply::json(r#"{"value":["w2"]}"#)
            } else {
                HttpReply::json(r#"{"value":["w1","w2"]}"#)
            }
        } else if request.method == "GET" && request.path.ends_with("/window") {
            HttpReply::json(r#"{"value":"w1"}"#)
        } else if request.method == "DELETE" && request.path.ends_with("/window") {
            removed.store(true, Ordering::Relaxed);
            HttpReply::json(r#"{"value":["w2"]}"#)
        } else if request.path.ends_with("/url") {
            HttpReply::json(r#"{"value":"https://neighbor.test"}"#)
        } else if request.path.ends_with("/title") {
            HttpReply::json(r#"{"value":"Neighbor"}"#)
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    state.pin_tab = true;

    let closed = execute("tab_close", &json!({}), &mut state)
        .await
        .expect("closing the active pinned tab succeeds");
    assert_eq!(closed["tabGone"], json!(true));
    assert_eq!(closed["targetId"], "w1");
    assert!(
        !server
            .requests()
            .iter()
            .any(|r| r.method == "POST" && r.path.ends_with("/window")),
        "pinned tab_close must not switch to a neighbor window"
    );

    let requests_before_fill = server.requests().len();
    let blocked = execute(
        "fill",
        &json!({ "selector": "#secret", "value": "tok" }),
        &mut state,
    )
    .await
    .expect_err("subsequent page commands must fail with tab_gone");
    assert!(blocked.contains("tab_gone"), "unexpected error: {blocked}");
    assert_eq!(server.requests().len(), requests_before_fill);

    let switched = execute("tab_switch", &json!({ "tabId": "t2" }), &mut state)
        .await
        .expect("explicit tab_switch rebinds the session");
    assert_eq!(switched["targetId"], json!("w2"));
    assert!(!state.webdriver.as_ref().unwrap().is_pinned_tab_gone());
}

/// After closing an active pinned tab, `tab_new` transiently selects a live handle before
/// `POST /window/new` and clears `tab_gone` as soon as the new handle is selected even if
/// optional navigation fails.
#[tokio::test]
async fn tab_new_recovers_from_pinned_tab_gone_and_clears_before_navigation() {
    let flag = AtomicBool::new(false);
    let server = spawn_http(move |request| {
        if request.path.ends_with("/window/handles") {
            HttpReply::json(r#"{"value":["w2","w3"]}"#)
        } else if request.method == "POST" && request.path.ends_with("/window") {
            flag.store(true, Ordering::SeqCst);
            HttpReply::json(r#"{"value":null}"#)
        } else if request.path.ends_with("/window/new") {
            if !flag.load(Ordering::SeqCst) {
                HttpReply::status(
                    "404 Not Found",
                    r#"{"value":{"error":"no such window","message":"closed"}}"#,
                )
            } else {
                HttpReply::json(r#"{"value":{"handle":"w3"}}"#)
            }
        } else if request.method == "POST" && request.path.ends_with("/url") {
            HttpReply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"unknown error","message":"nav failed"}}"#,
            )
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    state.pin_tab = true;
    state.webdriver.as_mut().unwrap().mark_pinned_tab_gone();

    let err = execute(
        "tab_new",
        &json!({ "url": "https://unreachable.invalid" }),
        &mut state,
    )
    .await
    .expect_err("mock navigation fails");
    assert!(err.contains("nav failed"), "unexpected error: {err}");
    assert!(
        !state.webdriver.as_ref().unwrap().is_pinned_tab_gone(),
        "tab_gone must clear as soon as the new handle is selected"
    );
}

/// A page command returns the driver to the bound window, and fails with `tab_gone` once that
/// window is closed.
#[tokio::test]
async fn pinned_command_reselects_drifted_window_or_fails_tab_gone() {
    let handles = Arc::new(Mutex::new(vec!["w1".to_string(), "w2".to_string()]));
    let active = Arc::new(Mutex::new("w2".to_string()));
    let server = {
        let handles = Arc::clone(&handles);
        let active = Arc::clone(&active);
        spawn_http(move |request| {
            if request.path.ends_with("/window/handles") {
                let open = handles.lock().unwrap().clone();
                HttpReply::json(json!({ "value": open }).to_string())
            } else if request.method == "GET" && request.path.ends_with("/window") {
                HttpReply::json(json!({ "value": active.lock().unwrap().clone() }).to_string())
            } else if request.method == "POST" && request.path.ends_with("/window") {
                *active.lock().unwrap() = request.body["handle"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                HttpReply::json(r#"{"value":null}"#)
            } else if request.path.ends_with("/url") {
                HttpReply::json(r#"{"value":"https://a.test/"}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await
    };
    let mut state = classic_state(server.port);
    state.pin_tab = true;
    state.webdriver.as_mut().unwrap().bind_pin("w1".to_string());

    execute("evaluate", &json!({ "script": "1" }), &mut state)
        .await
        .expect("the pinned command reselects the bound window");
    assert_eq!(active.lock().unwrap().as_str(), "w1");
    let requests = server.requests();
    let selected = requests
        .iter()
        .position(|request| {
            request.method == "POST"
                && request.path.ends_with("/window")
                && request.body == json!({ "handle": "w1" })
        })
        .expect("the pin switches back to the bound window");
    assert!(requests[selected + 1..]
        .iter()
        .any(|request| request.path.ends_with("/execute/sync")));

    handles.lock().unwrap().retain(|handle| handle != "w1");
    *active.lock().unwrap() = "w2".to_string();
    let error = execute("evaluate", &json!({ "script": "1" }), &mut state)
        .await
        .expect_err("a closed pinned window fails the command");
    assert!(error.contains("tab_gone"), "unexpected error: {error}");
    assert!(state.webdriver.as_ref().unwrap().is_pinned_tab_gone());
}

/// A blocked URL is refused before `tab_new` creates a window or touches the driver.
#[tokio::test]
async fn tab_new_refuses_a_blocked_url_before_creating_a_window() {
    let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
    let mut state = classic_state(server.port);
    *state.domain_filter.write().await =
        Some(crate::native::network::DomainFilter::new("example.com"));

    let error = execute(
        "tab_new",
        &json!({ "url": "https://blocked.test/" }),
        &mut state,
    )
    .await
    .expect_err("the domain filter rejects the new tab URL");
    assert!(error.contains("blocked.test"), "{error}");
    assert!(server.requests().is_empty());
}

/// Snapshot baselines are scoped per window handle, so opening or switching
/// to another tab does not diff against the previous tab's snapshot.
#[tokio::test]
async fn diff_snapshot_requires_baseline_for_each_tab() {
    let active = Mutex::new("w1".to_string());
    let server = spawn_http(move |req| {
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(json!({ "value": active.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/window") {
                if let Some(h) = req.body.get("handle").and_then(Value::as_str) {
                    *active.lock().unwrap() = h.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                HttpReply::json(json!({ "value": ["w1", "w2"] }).to_string())
            } else if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(json!({ "value": "https://example.test/" }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": "https://example.test/" } })
                            .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": "https://example.test/",
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", "Save"]]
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

    let err = execute("diff_snapshot", &json!({}), &mut state)
        .await
        .unwrap_err();
    assert!(err.starts_with("no_baseline:"), "fresh tab: {err}");
    execute("snapshot", &json!({}), &mut state)
        .await
        .expect("tab 1 snapshot");
    execute("tab_switch", &json!({ "tabId": "w2" }), &mut state)
        .await
        .expect("switch to tab 2");

    let err = execute("diff_snapshot", &json!({}), &mut state)
        .await
        .unwrap_err();
    assert!(
        err.starts_with("no_baseline:"),
        "tab 2 should not inherit tab 1 baseline: {err}"
    );
}

/// `diff url` reads both URLs without overwriting the tab's implicit `diff snapshot` baseline.
#[tokio::test]
async fn diff_url_preserves_the_tabs_diff_snapshot_baseline() {
    let url_now = Arc::new(Mutex::new("https://orig.test/".to_string()));
    let u = url_now.clone();
    let shot = green_png_base64();
    let server = spawn_http(move |req| {
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(r#"{"value":"w1"}"#)
            } else if req.method == "GET" && req.path.ends_with("/screenshot") {
                HttpReply::json(json!({ "value": shot }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/url") {
                if let Some(next) = req.body.get("url").and_then(Value::as_str) {
                    *u.lock().unwrap() = next.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(json!({ "value": u.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.contains("readyState") {
                    HttpReply::json(r#"{"value":{"matched":true,"value":true}}"#)
                } else if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": u.lock().unwrap().clone() } })
                            .to_string(),
                    )
                } else {
                    let cur = u.lock().unwrap().clone();
                    let label = if cur.contains("orig") {
                        "Original"
                    } else if cur.contains("first") {
                        "First"
                    } else {
                        "Second"
                    };
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": cur,
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", label]]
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

    execute("snapshot", &json!({}), &mut state)
        .await
        .expect("initial baseline snapshot");
    let res = execute(
        "diff_url",
        &json!({
            "url1": "https://first.test/",
            "url2": "https://second.test/",
            "screenshot": true,
        }),
        &mut state,
    )
    .await
    .expect("diff_url");
    assert_eq!(res["screenshot"]["match"], true, "{res}");
    let s1 = res["snapshot1"].as_str().unwrap_or("");
    let s2 = res["snapshot2"].as_str().unwrap_or("");
    assert!(s1.contains("ref=e2"), "snapshot1 should advance refs: {s1}");
    assert!(s2.contains("ref=e3"), "snapshot2 should advance refs: {s2}");
    assert!(
        state.ref_map.get("e3").is_some(),
        "snapshot2 ref e3 must remain live"
    );
    assert!(
        state.ref_map.get("e2").is_none(),
        "snapshot1 ref e2 must be invalidated after navigating to url2"
    );

    let diff = execute("diff_snapshot", &json!({}), &mut state)
        .await
        .expect("diff_snapshot should compare against Original, not Second");
    assert!(
        diff["changed"].as_bool() == Some(true)
            && diff["diff"].as_str().unwrap_or("").contains("Original"),
        "diff_url overwrote the baseline: {diff}"
    );
}

/// `tab_close` skips restoring a gone frame chain and forgets the closed tab's
/// `{session}:{handle}` baseline from `last_snapshots`.
#[tokio::test]
async fn tab_close_skips_gone_frame_restore_and_forgets_its_snapshot_baseline() {
    let closed = Arc::new(AtomicBool::new(false));
    let closed_flag = closed.clone();
    let server = spawn_http(move |req| {
            if req.method == "POST"
                && req.path.ends_with("/frame")
                && req.body.get("id").is_some_and(|v| !v.is_null())
            {
                HttpReply::status(
                    "404 Not Found",
                    r#"{"value":{"error":"no such frame","message":"frame gone"}}"#,
                )
            } else if req.method == "GET" && req.path.ends_with("/window") {
                let h = if closed_flag.load(Ordering::SeqCst) {
                    "w2"
                } else {
                    "w1"
                };
                HttpReply::json(json!({ "value": h }).to_string())
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                let handles = if closed_flag.load(Ordering::SeqCst) {
                    json!(["w2"])
                } else {
                    json!(["w1", "w2"])
                };
                HttpReply::json(json!({ "value": handles }).to_string())
            } else if req.method == "DELETE" && req.path.ends_with("/window") {
                closed_flag.store(true, Ordering::SeqCst);
                HttpReply::json(r#"{"value":["w2"]}"#)
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": "https://example.test/" } })
                            .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": "https://example.test/",
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", "Save"]]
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

    execute("snapshot", &json!({}), &mut state)
        .await
        .expect("tab 1 snapshot");
    assert_eq!(state.tracked_snapshot_tabs(), 1);

    {
        let wb = state.webdriver.as_mut().unwrap();
        wb.active_frames.push("gone-frame".to_string());
        wb.client().set_frames_dirty(true);
    }

    let res = execute("tab_close", &json!({}), &mut state)
        .await
        .expect("tab_close must succeed even when the frame chain is gone");
    assert_eq!(res["closed"], json!(true));
    assert!(closed.load(Ordering::SeqCst));
    assert_eq!(
        state.tracked_snapshot_tabs(),
        0,
        "closing w1 must remove classic:w1 from last_snapshots"
    );
}

/// Closing a background tab restores the active tab's frame chain and preserves its refs,
/// while still dropping the closed background tab's snapshot baseline.
#[tokio::test]
async fn closing_background_tab_preserves_active_tab_refs_and_frames() {
    let current = Arc::new(Mutex::new("w1".to_string()));
    let active = current.clone();
    let hlist = Mutex::new(vec!["w1".to_string(), "w2".to_string()]);
    let server = spawn_http(move |req| {
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(json!({ "value": active.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/window") {
                if let Some(h) = req.body.get("handle").and_then(Value::as_str) {
                    *active.lock().unwrap() = h.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                HttpReply::json(json!({ "value": hlist.lock().unwrap().clone() }).to_string())
            } else if req.method == "DELETE" && req.path.ends_with("/window") {
                let target = active.lock().unwrap().clone();
                let mut handles = hlist.lock().unwrap();
                handles.retain(|h| h != &target);
                HttpReply::json(json!({ "value": *handles }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": "https://example.test/" } })
                            .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": "https://example.test/",
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", "Keep"]]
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
    execute("tab_switch", &json!({ "tabId": "w2" }), &mut state)
        .await
        .expect("switch to the tab that will be closed");
    execute("snapshot", &json!({}), &mut state)
        .await
        .expect("background tab snapshot");
    execute("tab_switch", &json!({ "tabId": "w1" }), &mut state)
        .await
        .expect("return to the original tab");
    execute("snapshot", &json!({}), &mut state)
        .await
        .expect("tab 1 snapshot");
    assert_eq!(state.tracked_snapshot_tabs(), 2);
    let refs = state.ref_map.ref_ids();
    assert!(!refs.is_empty());
    state.active_frame_id = Some("frame-1".to_string());
    state
        .webdriver
        .as_mut()
        .unwrap()
        .active_frames
        .push("frame-1".to_string());

    let before_close = server.requests().len();
    let res = execute("tab_close", &json!({ "tabId": "w2" }), &mut state)
        .await
        .expect("closing background tab w2");
    assert_eq!(res["closed"], json!(true));
    assert_eq!(
        state.ref_map.ref_ids(),
        refs,
        "closing background tab must keep active tab refs"
    );
    assert_eq!(
        state.active_frame_id.as_deref(),
        Some("frame-1"),
        "closing background tab must keep active frame selection"
    );
    assert_eq!(*current.lock().unwrap(), "w1");
    assert!(
        server.requests()[before_close..].iter().any(|request| {
            request.path.ends_with("/frame")
                && request.body["id"] == json!({ ELEMENT_KEY: "frame-1" })
        }),
        "closing background tab must restore the active tab's iframe context"
    );
    assert_eq!(state.tracked_snapshot_tabs(), 1);
}

fn green_png_base64() -> String {
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        2,
        image::Rgba([0, 255, 0, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("the fixture encodes as PNG");
    base64::engine::general_purpose::STANDARD.encode(&png)
}

/// A capture with no `path` writes into the configured screenshot directory instead of a
/// hardcoded POSIX temp file.
#[tokio::test]
async fn classic_screenshot_without_a_path_uses_the_screenshot_dir() {
    let png = green_png_base64();
    let server = spawn_http(move |request| {
        if request.path.ends_with("/screenshot") {
            HttpReply::json(format!(r#"{{"value":"{png}"}}"#))
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    let dir = tempfile::tempdir().expect("a temp directory");

    let response = execute(
        "screenshot",
        &json!({ "screenshotDir": dir.path().to_string_lossy() }),
        &mut state,
    )
    .await
    .expect("the mock driver answers");

    let path = std::path::PathBuf::from(response["path"].as_str().expect("a saved path"));
    assert_eq!(path.parent(), Some(dir.path()), "{}", response);
    assert!(
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("screenshot-")),
        "{}",
        response
    );
    assert!(path.is_file(), "{}", response);
}

/// `--if-changed` keeps one baseline per tab, so identical pixels in another tab still count
/// as a change and the first tab keeps its own baseline.
#[tokio::test]
async fn classic_if_changed_keys_each_tab_separately() {
    let png = green_png_base64();
    let second_tab = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&second_tab);
    let server = spawn_http(move |request| {
        if request.path.ends_with("/window") {
            let handle = if switch.load(Ordering::SeqCst) {
                "w2"
            } else {
                "w1"
            };
            HttpReply::json(format!(r#"{{"value":"{handle}"}}"#))
        } else if request.path.ends_with("/screenshot") {
            HttpReply::json(format!(r#"{{"value":"{png}"}}"#))
        } else {
            HttpReply::json(r#"{"value":null}"#)
        }
    })
    .await;
    let mut state = classic_state(server.port);
    let dir = tempfile::tempdir().expect("a temp directory");
    let cmd = json!({
        "ifChanged": true,
        "screenshotDir": dir.path().to_string_lossy()
    });

    let first = execute("screenshot", &cmd, &mut state)
        .await
        .expect("the first capture");
    assert_eq!(first["changed"], json!(true), "{first}");
    let first_path = std::path::PathBuf::from(first["path"].as_str().expect("a saved path"));
    assert_eq!(first_path.parent(), Some(dir.path()), "{first}");

    let repeat = execute("screenshot", &cmd, &mut state)
        .await
        .expect("an unchanged recapture");
    assert_eq!(repeat["changed"], json!(false), "{repeat}");
    assert!(repeat["path"].is_null(), "{repeat}");

    second_tab.store(true, Ordering::SeqCst);
    let other = execute("screenshot", &cmd, &mut state)
        .await
        .expect("a capture on the other tab");
    assert_eq!(other["changed"], json!(true), "{other}");
    let other_path = std::path::PathBuf::from(other["path"].as_str().expect("a saved path"));
    assert_eq!(other_path.parent(), Some(dir.path()), "{other}");

    second_tab.store(false, Ordering::SeqCst);
    let back = execute("screenshot", &cmd, &mut state)
        .await
        .expect("a capture back on the first tab");
    assert_eq!(back["changed"], json!(false), "{back}");
}
