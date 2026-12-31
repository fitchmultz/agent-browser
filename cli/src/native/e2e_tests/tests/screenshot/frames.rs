use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data};
use super::super::red_fraction;

#[tokio::test]
#[ignore]
async fn e2e_screenshot_annotate_iframe_coordinates() {
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();

    let server_a = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener_a.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/same.html" => {
                        "<!doctype html><body style='margin:0'>\
                        <button style='display:block;width:100px;height:30px;margin:10px 0 0 40px;border:0'>SameBtn</button>\
                        </body>"
                            .to_string()
                    }
                    "/scaled.html" => {
                        "<!doctype html><body style='margin:0'>\
                        <button style='display:block;width:50px;height:20px;margin:10px 0 0 15px;border:0'>ScaledBtn</button>\
                        </body>"
                            .to_string()
                    }
                    "/outer.html" => {
                        "<!doctype html><body style='margin:0'>\
                        <iframe id='inner' style='display:block;margin:20px 0 0 30px;width:250px;height:80px;border:2px solid black' src='/inner.html'></iframe>\
                        </body>"
                            .to_string()
                    }
                    "/inner.html" => {
                        "<!doctype html><body style='margin:0'>\
                        <button style='display:block;width:90px;height:24px;margin:8px 0 0 12px;border:0'>NestedBtn</button>\
                        </body>"
                            .to_string()
                    }
                    _ => format!(
                        "<!doctype html><body style='margin:0;height:2400px'>\
                        <button style='position:absolute;left:30px;top:20px;width:80px;height:30px;border:0'>MainBtn</button>\
                        <iframe id='same' style='position:absolute;left:100px;top:250px;width:300px;height:100px;border:3px solid black' src='/same.html'></iframe>\
                        <iframe id='cross' style='position:absolute;left:450px;top:250px;width:300px;height:100px;border:4px solid black' src='http://127.0.0.1:{port_b}/cross.html'></iframe>\
                        <iframe id='scaled' style='position:absolute;left:100px;top:400px;width:200px;height:80px;border:0;transform:translate(50px,30px) scale(2);transform-origin:0 0' src='/scaled.html'></iframe>\
                        <iframe id='oopif_scaled' style='position:absolute;left:500px;top:400px;width:200px;height:80px;border:0;transform:translate(20px,10px) scale(2);transform-origin:0 0' src='http://localhost:{port_b}/oopif.html'></iframe>\
                        <iframe id='outer' style='position:absolute;left:100px;top:650px;width:320px;height:140px;border:5px solid black' src='/outer.html'></iframe>\
                        </body>"
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let server_b = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener_b.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = if path == "/oopif.html" {
                    "<!doctype html><body style='margin:0'>\
                    <button style='display:block;width:50px;height:20px;margin:10px 0 0 15px;border:0'>OopifScaledBtn</button>\
                    </body>"
                } else {
                    "<!doctype html><body style='margin:0'>\
                    <button style='display:block;width:110px;height:28px;margin:15px 0 0 25px;border:0'>CrossBtn</button>\
                    </body>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "viewport", "width": 1280, "height": 900 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "navigate", "url": format!("http://127.0.0.1:{port_a}/") }),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "wait",
        "new Promise(resolve => { const ready = () => { const same = document.getElementById('same')?.contentDocument?.querySelector('button'); const scaled = document.getElementById('scaled')?.contentDocument?.querySelector('button'); const nested = document.getElementById('outer')?.contentDocument?.getElementById('inner')?.contentDocument?.querySelector('button'); if (same && scaled && nested) resolve(true); else requestAnimationFrame(ready); }; ready(); })",
        json!(true),
    )
    .await;

    // Observe every node added to the parent document during screenshot --annotate.
    assert_evaluate(
        &mut state,
        "observer",
        "(() => { window.__observed = []; new MutationObserver((records) => { for (const r of records) { for (const n of r.addedNodes) { if (n.nodeType === 1) window.__observed.push(n.outerHTML); } } }).observe(document.documentElement, { childList: true, subtree: true }); return true; })()",
        json!(true),
    )
    .await;

    let shot_file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temp png path");
    let shot_path = shot_file.path().to_string_lossy().to_string();
    let shot = execute_command(
        &json!({ "id": "4", "action": "screenshot", "annotate": true, "path": shot_path }),
        &mut state,
    )
    .await;
    assert_success(&shot);
    let annotations = get_data(&shot)["annotations"].as_array().unwrap().clone();
    let box_of = |items: &[Value], name: &str| {
        items
            .iter()
            .find(|a| a["name"] == name)
            .map(|a| {
                (
                    a["box"]["x"].as_i64().unwrap(),
                    a["box"]["y"].as_i64().unwrap(),
                    a["box"]["width"].as_i64().unwrap(),
                    a["box"]["height"].as_i64().unwrap(),
                )
            })
            .unwrap_or_else(|| panic!("missing annotation for {name}: {items:?}"))
    };
    let num_of = |items: &[Value], name: &str| {
        items
            .iter()
            .find(|a| a["name"] == name)
            .and_then(|a| a["number"].as_u64())
            .unwrap_or_else(|| panic!("missing number for {name}: {items:?}"))
    };

    assert_eq!(box_of(&annotations, "MainBtn"), (30, 20, 80, 30));
    // same-origin iframe at (100, 250) + border 3 + child (40, 10)
    assert_eq!(box_of(&annotations, "SameBtn"), (143, 263, 100, 30));
    // cross-origin (different port) iframe at (450, 250) + border 4 + child (25, 15)
    assert_eq!(box_of(&annotations, "CrossBtn"), (479, 269, 110, 28));
    // transformed iframe: origin (100, 400) + translate(50, 30) = (150, 430),
    // child (15, 10) * scale(2) = (30, 20), size (50, 20) * scale(2) = (100, 40)
    assert_eq!(box_of(&annotations, "ScaledBtn"), (180, 450, 100, 40));
    // cross-site OOPIF (127.0.0.1 -> localhost) with translate(20, 10) scale(2):
    // origin (500, 400) + translate(20, 10) = (520, 410),
    // child (15, 10) * scale(2) = (30, 20), size (50, 20) * scale(2) = (100, 40)
    assert_eq!(box_of(&annotations, "OopifScaledBtn"), (550, 430, 100, 40));

    // Parent DOM must never observe any iframe child boxes or coordinates during or after capture.
    let observed_resp = execute_command(
        &json!({
            "id": "4b",
            "action": "evaluate",
            "script": "({ observed: window.__observed.join('\\n'), leftover: document.getElementById('__agent_browser_annotations__') !== null })"
        }),
        &mut state,
    )
    .await;
    assert_success(&observed_resp);
    let observed_data = &get_data(&observed_resp)["result"];
    assert_eq!(observed_data["leftover"], false);
    let observed_html = observed_data["observed"].as_str().unwrap_or("");
    for (label, x, y) in [
        ("SameBtn", 143, 263),
        ("CrossBtn", 479, 269),
        ("ScaledBtn", 180, 450),
        ("OopifScaledBtn", 550, 430),
    ] {
        let num = num_of(&annotations, label);
        assert!(
            !observed_html.contains(&format!("left:{x}px;top:{y}px")),
            "parent DOM observed iframe box for {label} ({x},{y}): {observed_html}"
        );
        assert!(
            !observed_html.contains(&format!(">{num}<")),
            "parent DOM observed iframe label number {num} for {label}: {observed_html}"
        );
    }

    // Verify the composed annotation box for the scaled OOPIF button is drawn on the PNG.
    let shot_img = image::open(shot_file.path())
        .expect("decode annotated screenshot")
        .to_rgba8();
    for (px, py) in [(550, 430), (649, 469)] {
        let p = shot_img.get_pixel(px, py);
        assert!(
            p[0] > 180 && p[1] < 100 && p[2] < 100,
            "expected red annotation border at ({px},{py}) for OopifScaledBtn, got {p:?}"
        );
    }

    // Parent scroll: viewport-relative annotations shift by -120, fullPage stays in document coords.
    assert_evaluate(
        &mut state,
        "scroll",
        "window.scrollTo(0, 120); window.scrollY",
        json!(120),
    )
    .await;
    let scrolled_shot = execute_command(
        &json!({ "id": "5", "action": "screenshot", "annotate": true }),
        &mut state,
    )
    .await;
    assert_success(&scrolled_shot);
    let scrolled_ann = get_data(&scrolled_shot)["annotations"].as_array().unwrap();
    assert_eq!(box_of(scrolled_ann, "MainBtn"), (30, 20 - 120, 80, 30));
    assert_eq!(box_of(scrolled_ann, "SameBtn"), (143, 263 - 120, 100, 30));
    assert_eq!(box_of(scrolled_ann, "CrossBtn"), (479, 269 - 120, 110, 28));
    assert_eq!(box_of(scrolled_ann, "ScaledBtn"), (180, 450 - 120, 100, 40));
    assert_eq!(
        box_of(scrolled_ann, "OopifScaledBtn"),
        (550, 430 - 120, 100, 40)
    );

    let full_shot = execute_command(
        &json!({ "id": "6", "action": "screenshot", "annotate": true, "fullPage": true }),
        &mut state,
    )
    .await;
    assert_success(&full_shot);
    let full_ann = get_data(&full_shot)["annotations"].as_array().unwrap();
    assert_eq!(box_of(full_ann, "SameBtn"), (143, 263, 100, 30));
    assert_eq!(box_of(full_ann, "CrossBtn"), (479, 269, 110, 28));
    assert_eq!(box_of(full_ann, "OopifScaledBtn"), (550, 430, 100, 40));

    // Reset scroll and verify nested iframe (outer -> inner -> NestedBtn).
    assert_evaluate(
        &mut state,
        "scroll0",
        "window.scrollTo(0, 0); window.scrollY",
        json!(0),
    )
    .await;
    let snap = execute_command(&json!({ "id": "7", "action": "snapshot" }), &mut state).await;
    assert_success(&snap);
    // The inner iframe is a child of outer (inlined into main snapshot); its ref has frame_id = outer.
    let inner_ref = get_data(&snap)["refs"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, node)| node["role"] == "Iframe")
        .and_then(|_| {
            // Find the nested iframe ref (the last Iframe in the snapshot, inside outer).
            get_data(&snap)["refs"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, node)| node["role"] == "Iframe")
                .max_by_key(|(ref_id, _)| {
                    ref_id
                        .strip_prefix('e')
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(0)
                })
                .map(|(ref_id, _)| format!("@{ref_id}"))
        })
        .expect("nested iframe ref");
    assert_success(
        &execute_command(
            &json!({ "id": "8", "action": "frame", "selector": inner_ref }),
            &mut state,
        )
        .await,
    );
    let nested_shot = execute_command(
        &json!({ "id": "9", "action": "screenshot", "annotate": true }),
        &mut state,
    )
    .await;
    assert_success(&nested_shot);
    let nested_ann = get_data(&nested_shot)["annotations"].as_array().unwrap();
    // outer (100, 650) + border 5 + inner (30, 20) + border 2 + button (12, 8) = (149, 685)
    assert_eq!(box_of(nested_ann, "NestedBtn"), (149, 685, 90, 24));

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
    server_a.abort();
    server_b.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_screenshot_annotate_oopif_with_visible_scrollbars_and_scale() {
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();

    let server_a = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener_a.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = format!(
                    "<!doctype html><body style='margin:0;background:#fff'>\
                    <iframe id='oopif' style='position:absolute;left:100px;top:80px;width:200px;height:100px;border:0;transform:scale(2);transform-origin:0 0' src='http://localhost:{port_b}/'></iframe>\
                    </body>"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let server_b = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener_b.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = "<!doctype html>\
                    <style>\
                    html{overflow:scroll}\
                    ::-webkit-scrollbar{width:16px;height:16px;background:#ccc}\
                    body{margin:0;width:400px;height:300px;background:#fff}\
                    </style>\
                    <body>\
                    <button style='display:block;margin:10px 0 0 20px;width:60px;height:25px;border:0;background:#c00;color:#c00'>ScrollBtn</button>\
                    </body>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true, "hideScrollbars": false }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "viewport", "width": 1000, "height": 700 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "navigate", "url": format!("http://127.0.0.1:{port_a}/") }),
            &mut state,
        )
        .await,
    );

    let shot = execute_command(
        &json!({ "id": "4", "action": "screenshot", "annotate": true }),
        &mut state,
    )
    .await;
    assert_success(&shot);
    let annotations = get_data(&shot)["annotations"].as_array().unwrap().clone();
    let btn = annotations
        .iter()
        .find(|a| a["name"] == "ScrollBtn")
        .unwrap_or_else(|| panic!("missing ScrollBtn annotation: {annotations:?}"));
    // OOPIF at (100, 80) scaled by 2 -> child (20, 10) of 60x25 maps to (140, 100, 120, 50)
    // without stretching from the 16px visible scrollbars.
    assert_eq!(
        (
            btn["box"]["x"].as_i64().unwrap(),
            btn["box"]["y"].as_i64().unwrap(),
            btn["box"]["width"].as_i64().unwrap(),
            btn["box"]["height"].as_i64().unwrap(),
        ),
        (140, 100, 120, 50)
    );

    let btn_ref = format!("@{}", btn["ref"].as_str().unwrap());
    let clip_file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temp clip png");
    let clip_path = clip_file.path().to_string_lossy().to_string();
    let clip_resp = execute_command(
        &json!({ "id": "5", "action": "screenshot", "selector": btn_ref, "path": clip_path }),
        &mut state,
    )
    .await;
    assert_success(&clip_resp);
    let (w, h, red) = red_fraction(&clip_path);
    assert_eq!((w, h), (120, 50));
    assert!(
        red > 0.95,
        "expected selector clip to match scaled OOPIF button, got {:.0}% red",
        red * 100.0
    );

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
    server_a.abort();
    server_b.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_screenshot_annotate_mobile_scaled_viewport_iframe() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = if path == "/frame.html" {
                    "<!doctype html><body style='margin:0;background:#fff'>\
                    <button style='display:block;margin:20px 0 0 40px;width:160px;height:60px;border:0;background:#eee'>MobileFrameBtn</button>\
                    </body>"
                } else {
                    // Wide page without meta viewport: iPhone 14 (390px) scales visualViewport to fit.
                    "<!doctype html><body style='margin:0;width:980px;background:#fff'>\
                    <div style='width:980px;height:40px'></div>\
                    <button style='position:absolute;left:40px;top:40px;width:120px;height:40px;border:0;background:#eee'>MobileMainBtn</button>\
                    <iframe style='position:absolute;left:200px;top:200px;width:400px;height:200px;border:0' src='/frame.html'></iframe>\
                    </body>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "device", "name": "iPhone 14" }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "navigate", "url": format!("http://127.0.0.1:{port}/") }),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "wait",
        "new Promise(resolve => { const ready = () => { const b = document.querySelector('iframe')?.contentDocument?.querySelector('button'); if (b) resolve(true); else requestAnimationFrame(ready); }; ready(); })",
        json!(true),
    )
    .await;

    let metrics_resp = execute_command(
        &json!({
            "id": "3b",
            "action": "evaluate",
            "script": "({ scale: window.visualViewport.scale, offsetLeft: window.visualViewport.offsetLeft, offsetTop: window.visualViewport.offsetTop, dpr: window.devicePixelRatio })"
        }),
        &mut state,
    )
    .await;
    assert_success(&metrics_resp);
    let m = &get_data(&metrics_resp)["result"];
    let vv_scale = m["scale"].as_f64().unwrap();
    let dpr = m["dpr"].as_f64().unwrap();
    let offset_left = m["offsetLeft"].as_f64().unwrap();
    let offset_top = m["offsetTop"].as_f64().unwrap();
    assert!(
        (vv_scale - 1.0).abs() > 0.1,
        "expected mobile scale-to-fit (visualViewport.scale != 1), got {vv_scale}"
    );

    let shot_file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temp mobile png");
    let shot_path = shot_file.path().to_string_lossy().to_string();
    let shot = execute_command(
        &json!({ "id": "4", "action": "screenshot", "annotate": true, "path": shot_path }),
        &mut state,
    )
    .await;
    assert_success(&shot);

    let annotations = get_data(&shot)["annotations"].as_array().unwrap();
    let frame_btn = annotations
        .iter()
        .find(|a| a["name"] == "MobileFrameBtn")
        .unwrap_or_else(|| panic!("missing MobileFrameBtn: {annotations:?}"));
    let bx = frame_btn["box"]["x"].as_f64().unwrap();
    let by = frame_btn["box"]["y"].as_f64().unwrap();
    let bw = frame_btn["box"]["width"].as_f64().unwrap();
    let bh = frame_btn["box"]["height"].as_f64().unwrap();
    assert_eq!(
        (bx as i64, by as i64, bw as i64, bh as i64),
        (240, 220, 160, 60)
    );

    let img = image::open(shot_file.path())
        .expect("decode mobile screenshot")
        .to_rgba8();
    let eff = dpr * vv_scale;
    let exp_x = ((bx - offset_left) * eff).round() as u32;
    let exp_y = ((by - offset_top) * eff).round() as u32;
    let exp_x2 = ((bx + bw - offset_left) * eff).round() as u32 - 1;
    let exp_y2 = ((by + bh - offset_top) * eff).round() as u32 - 1;
    for (px, py) in [(exp_x, exp_y), (exp_x2, exp_y2)] {
        let p = img.get_pixel(px, py);
        assert!(
            p[0] > 180 && p[1] < 100 && p[2] < 100,
            "expected red border at scaled pixel ({px},{py}) (scale={vv_scale}, dpr={dpr}), got {p:?}"
        );
    }

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_screenshot_annotate_desktop_visible_scrollbars_iframe() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = if path == "/frame.html" {
                    "<!doctype html><body style='margin:0;background:#fff'>\
                    <button style='display:block;margin:50px 0 0 100px;width:100px;height:30px;border:0;background:#eee'>ScrollTopBtn</button>\
                    </body>"
                } else {
                    "<!doctype html>\
                    <style>\
                    html{overflow:scroll}\
                    ::-webkit-scrollbar{width:20px;height:20px;background:#ccc}\
                    body{margin:0;width:1200px;height:900px;background:#fff}\
                    </style>\
                    <body>\
                    <iframe style='position:absolute;left:300px;top:150px;width:240px;height:120px;border:0' src='/frame.html'></iframe>\
                    </body>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true, "hideScrollbars": false }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "2", "action": "viewport", "width": 600, "height": 400 }),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({ "id": "3", "action": "navigate", "url": format!("http://127.0.0.1:{port}/") }),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "wait",
        "new Promise(resolve => { const ready = () => { const b = document.querySelector('iframe')?.contentDocument?.querySelector('button'); if (b) resolve(true); else requestAnimationFrame(ready); }; ready(); })",
        json!(true),
    )
    .await;

    let shot_file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temp png");
    let shot_path = shot_file.path().to_string_lossy().to_string();
    let shot = execute_command(
        &json!({ "id": "4", "action": "screenshot", "annotate": true, "path": shot_path }),
        &mut state,
    )
    .await;
    assert_success(&shot);

    let img = image::open(shot_file.path())
        .expect("decode screenshot")
        .to_rgba8();
    // Button sits at (300 + 100, 150 + 50) = (400, 200), size 100x30.
    // Top-level visible scrollbars must not stretch or shift the composed border.
    for (px, py) in [(400, 200), (499, 229)] {
        let p = img.get_pixel(px, py);
        assert!(
            p[0] > 180 && p[1] < 100 && p[2] < 100,
            "expected red border at ({px},{py}), got {p:?}"
        );
    }

    assert_success(&execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await);
    server.abort();
}
