use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data};

#[tokio::test]
#[ignore]
async fn e2e_stale_presentational_iframe_ref_recovers_for_read_and_hover() {
    let mut state = DaemonState::new();
    for command in [
        json!({"action": "launch", "headless": true}),
        json!({"action": "navigate", "url": "about:blank"}),
        json!({"action": "setcontent", "html": "<iframe role='none' data-version='original'></iframe>"}),
    ] {
        assert_success(&execute_command(&command, &mut state).await);
    }
    let snapshot = execute_command(&json!({"action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"].as_object().unwrap();
    let reference = refs
        .iter()
        .find(|(_, node)| node["role"] == "Iframe")
        .unwrap()
        .0
        .clone();
    let selector = format!("@{reference}");
    for role in ["presentation", "none"] {
        assert_success(
            &execute_command(
                &json!({"action": "evaluate", "script": format!("document.querySelector('iframe').outerHTML = \"<iframe role='{role}' data-version='{role}'></iframe>\"; true")}),
                &mut state,
            )
            .await,
        );
        let attribute = execute_command(
            &json!({"action": "getattribute", "selector": selector, "attribute": "data-version"}),
            &mut state,
        )
        .await;
        assert_success(&attribute);
        assert_eq!(get_data(&attribute)["value"], role);
        assert_success(
            &execute_command(
                &json!({"action": "hover", "selector": selector}),
                &mut state,
            )
            .await,
        );
    }
    assert_success(&execute_command(&json!({"action": "close"}), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_snapshot_labels_iframes_by_name_and_title() {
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
                let body = if path == "/outer.html" {
                    "<iframe name='content-frame' srcdoc='<button>Nested result</button>'></iframe>"
                        .to_string()
                } else {
                    format!(
                        "<!doctype html><body>\
                        <iframe id='outer' name='outer-frame' src='/outer.html'></iframe>\
                        <iframe id='titled' name='ignored-name' title='Accessible frame' srcdoc='<button>Title result</button>'></iframe>\
                        <iframe id='cross' name='cross-port-frame' src='http://127.0.0.1:{port_b}/cross.html'></iframe>\
                        <iframe id='anon' src='about:blank?token=secret-frame-token'></iframe>\
                        </body>"
                    )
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
                let _ = stream.read(&mut buf).await;
                let body = "<!doctype html><body><button>Cross button</button></body>";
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
        &execute_command(&json!({ "action": "launch", "headless": true }), &mut state).await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "navigate", "url": format!("http://127.0.0.1:{port_a}/") }),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "wait",
        "new Promise(resolve => { const ready = () => { const outer = document.getElementById('outer'); const titled = document.getElementById('titled'); const nested = outer?.contentDocument?.querySelector('iframe'); if (nested?.contentDocument?.readyState === 'complete' && titled?.contentDocument?.readyState === 'complete') resolve(true); else requestAnimationFrame(ready); }; ready(); })",
        json!(true),
    )
    .await;

    let snapshot_response = execute_command(&json!({ "action": "snapshot" }), &mut state).await;
    assert_success(&snapshot_response);
    let data = get_data(&snapshot_response);
    let snapshot = data["snapshot"].as_str().unwrap();

    assert!(snapshot.contains("Iframe \"outer-frame\""), "{snapshot}");
    assert!(snapshot.contains("Iframe \"content-frame\""), "{snapshot}");
    assert!(
        snapshot.contains("Iframe \"Accessible frame\""),
        "{snapshot}"
    );
    assert!(
        snapshot.contains("Iframe \"cross-port-frame\""),
        "{snapshot}"
    );
    assert!(!snapshot.contains("ignored-name"), "{snapshot}");
    assert_eq!(snapshot.matches("Iframe [ref=").count(), 1, "{snapshot}");
    assert!(!snapshot.contains("secret-frame-token"), "{snapshot}");

    let refs = data["refs"].as_object().unwrap();
    let title_ref = refs
        .iter()
        .find(|(_, node)| node["role"] == "Iframe" && node["name"] == "Accessible frame")
        .map(|(ref_id, _)| ref_id.clone())
        .expect("title should remain the iframe's accessible ref name");
    assert!(refs
        .values()
        .any(|node| node["role"] == "Iframe" && node["name"] == ""));
    assert!(!refs.values().any(|node| {
        node["role"] == "Iframe"
            && matches!(
                node["name"].as_str(),
                Some("outer-frame" | "content-frame" | "cross-port-frame")
            )
    }));

    assert_success(
        &execute_command(
            &json!({ "action": "frame", "selector": format!("@{title_ref}") }),
            &mut state,
        )
        .await,
    );
    let selected = execute_command(&json!({ "action": "snapshot" }), &mut state).await;
    assert_success(&selected);
    assert!(get_data(&selected)["snapshot"]
        .as_str()
        .unwrap()
        .contains("Title result"));

    assert_success(&execute_command(&json!({ "action": "close" }), &mut state).await);
    server_a.abort();
    server_b.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_presentational_cross_origin_iframe_refs_support_fill_and_inputvalue() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.starts_with("GET /child ") {
                    "<!doctype html><input aria-label='Child field'>".to_string()
                } else {
                    format!(
                        "<!doctype html><iframe role='none' src='http://localhost:{port}/child'></iframe><iframe role='presentation' src='http://localhost:{port}/child'></iframe>"
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    let mut state = DaemonState::new();
    for (id, command) in [
        ("1", json!({"action": "launch", "headless": true})),
        ("2", json!({"action": "navigate", "url": url})),
    ] {
        let mut command = command;
        command["id"] = json!(id);
        assert_success(&execute_command(&command, &mut state).await);
    }
    let snapshot = execute_command(&json!({"id": "3", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"].as_object().unwrap();
    assert_eq!(
        refs.values()
            .filter(|node| node["role"] == "Iframe")
            .count(),
        2
    );
    let child_refs = refs
        .iter()
        .filter(|(_, node)| node["role"] == "textbox" && node["name"] == "Child field")
        .map(|(reference, _)| reference.clone())
        .collect::<Vec<_>>();
    assert_eq!(child_refs.len(), 2);
    for (index, reference) in child_refs.iter().enumerate() {
        let selector = format!("@{reference}");
        let fill = execute_command(
            &json!({"id": format!("fill-{index}"), "action": "fill", "selector": selector, "value": format!("filled-{index}")}),
            &mut state,
        )
        .await;
        assert_success(&fill);
        let value = execute_command(
            &json!({"id": format!("value-{index}"), "action": "inputvalue", "selector": selector}),
            &mut state,
        )
        .await;
        assert_success(&value);
        assert_eq!(get_data(&value)["value"], format!("filled-{index}"));
    }
    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_frame_css_selector_and_nested_cross_origin_iframes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/outer");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.starts_with("GET /middle ") {
                    format!(
                        "<!doctype html><iframe name='inner' src='http://127.0.0.1:{port}/inner' width='300' height='150'></iframe>"
                    )
                } else if request.starts_with("GET /inner ") {
                    "<!doctype html><button id='next' onclick=\"this.textContent='Clicked'\">Next</button>".to_string()
                } else if request.starts_with("GET /child ") {
                    "<!doctype html><button>Child button</button>".to_string()
                } else {
                    format!(
                        "<!doctype html><div id='not-a-frame'></div>\
                        <iframe name='middle' src='http://localhost:{port}/middle' width='400' height='250'></iframe>\
                        <iframe id='static-cross' src='http://localhost:{port}/child' width='300' height='120'></iframe>"
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": url}),
            &mut state,
        )
        .await,
    );

    let snap = execute_command(&json!({"id": "3", "action": "snapshot"}), &mut state).await;
    assert_success(&snap);
    let refs = get_data(&snap)["refs"].as_object().unwrap();
    assert!(
        refs.values()
            .any(|n| n["role"] == "button" && n["name"] == "Next"),
        "nested cross-origin inner button should appear in snapshot: {snap}"
    );

    // Find refs for middle and inner iframes (first two iframes in order).
    let iframe_refs: Vec<String> = refs
        .iter()
        .filter(|(_, n)| n["role"] == "Iframe")
        .map(|(k, _)| format!("@{k}"))
        .collect();
    assert!(
        iframe_refs.len() >= 2,
        "expected nested iframe refs: {refs:?}"
    );

    // Cross-origin frame by CSS selector without `name` attribute.
    let resp = execute_command(
        &json!({"id": "4", "action": "frame", "selector": "#static-cross"}),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["frame"], "static-cross");
    assert_success(&execute_command(&json!({"id": "4b", "action": "mainframe"}), &mut state).await);

    // Select middle by CSS selector, then inner by CSS selector from inside middle.
    let resp = execute_command(
        &json!({"id": "5", "action": "frame", "selector": "iframe[name=middle]"}),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({"id": "6", "action": "frame", "selector": "iframe[name=inner]"}),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let text = execute_command(
        &json!({"id": "7", "action": "gettext", "selector": "#next"}),
        &mut state,
    )
    .await;
    assert_success(&text);
    assert_eq!(get_data(&text)["text"], "Next");

    // Return to main and select nested inner directly by its @ref.
    assert_success(&execute_command(&json!({"id": "8", "action": "mainframe"}), &mut state).await);
    let snap2 = execute_command(&json!({"id": "9", "action": "snapshot"}), &mut state).await;
    assert_success(&snap2);
    let tree = get_data(&snap2)["snapshot"].as_str().unwrap();
    // Line immediately preceding `button "Next"` is the inner iframe ref.
    let inner_ref = tree
        .lines()
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|w| {
            if w[1].contains("button \"Next\"") {
                w[0].split("[ref=")
                    .nth(1)
                    .and_then(|s| s.split(']').next())
                    .map(|r| format!("@{r}"))
            } else {
                None
            }
        })
        .expect("inner iframe ref before button Next");
    let resp = execute_command(
        &json!({"id": "10", "action": "frame", "selector": inner_ref}),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_success(
        &execute_command(
            &json!({"id": "11", "action": "click", "selector": "#next"}),
            &mut state,
        )
        .await,
    );
    let text2 = execute_command(
        &json!({"id": "12", "action": "gettext", "selector": "#next"}),
        &mut state,
    )
    .await;
    assert_success(&text2);
    assert_eq!(get_data(&text2)["text"], "Clicked");

    // Invalid selectors return "Could not find frame for selector".
    assert_success(&execute_command(&json!({"id": "13", "action": "mainframe"}), &mut state).await);
    for sel in ["#not-a-frame", "#missing"] {
        let resp = execute_command(
            &json!({"id": "14", "action": "frame", "selector": sel}),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], false);
        assert!(resp["error"]
            .as_str()
            .unwrap_or("")
            .contains("Could not find frame for selector"));
    }

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_same_site_cross_origin_iframe_selectors_overlay_and_scale() {
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let s1 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l1.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buffer[..read]);
                let body = if req.starts_with("GET /scaled ") {
                    format!(
                        "<!doctype html><body style='margin:0'>\
                        <iframe id='scaled' src='http://localhost:{p2}/scaled-child' \
                        style='position:absolute;left:40px;top:40px;width:400px;height:300px;border:0;transform:scale(0.5);transform-origin:top left'></iframe>\
                        </body>"
                    )
                } else {
                    format!(
                        "<!doctype html><body style='margin:0'>\
                        <h1>Page A</h1><div style='height:400px'></div>\
                        <div style='position:relative;width:400px;height:200px'>\
                        <iframe id='frame' src='http://localhost:{p2}/child' width='400' height='200' style='border:0'></iframe>\
                        <div id='cover' style='display:none;position:absolute;inset:0;background:rgba(0,0,0,0.5);z-index:10'></div>\
                        </div></body>"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let s2 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l2.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buffer[..read]);
                let body = if req.starts_with("GET /scaled-child ") {
                    "<!doctype html><body style='margin:0'>\
                    <button id='wrong' style='position:absolute;left:20px;top:20px;width:120px;height:60px' onclick=\"out.textContent='wrong'\">Wrong</button>\
                    <button id='target' style='position:absolute;left:200px;top:160px;width:120px;height:60px' onclick=\"out.textContent='target'\">Target</button>\
                    <p id='out'>none</p></body>"
                } else {
                    "<!doctype html><body><p id='state'>frame idle</p>\
                    <button id='inner' onclick=\"document.getElementById('state').textContent='frame clicked'\">Inner button</button></body>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://localhost:{p1}/")}),
            &mut state,
        )
        .await,
    );

    // Frame selector + get text + click in same-site cross-origin iframe.
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "frame", "selector": "#frame"}),
            &mut state,
        )
        .await,
    );
    let initial = execute_command(
        &json!({"id": "4", "action": "gettext", "selector": "#state"}),
        &mut state,
    )
    .await;
    assert_success(&initial);
    assert_eq!(get_data(&initial)["text"], "frame idle");
    assert!(
        state.iframe_sessions.is_empty(),
        "same-site cross-origin fixture should stay in-process: {:?}",
        state.iframe_sessions
    );

    // Invalid selector in a same-process frame must report an evaluation error
    // instead of returning the thrown DOMException as a matched node.
    let invalid = execute_command(
        &json!({"id": "4b", "action": "gettext", "selector": "[[["}),
        &mut state,
    )
    .await;
    assert_eq!(
        invalid["success"], false,
        "invalid selector should fail in same-process frame: {invalid}"
    );

    // Parent overlay must block selector click inside the same-site cross-origin frame.
    assert_success(&execute_command(&json!({"id": "5a", "action": "mainframe"}), &mut state).await);
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "evaluate", "script": "document.getElementById('cover').style.display='block'"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "5b", "action": "frame", "selector": "#frame"}),
            &mut state,
        )
        .await,
    );
    let covered = execute_command(
        &json!({"id": "6", "action": "click", "selector": "#inner"}),
        &mut state,
    )
    .await;
    assert_eq!(
        covered["success"], false,
        "parent overlay should block click inside same-site cross-origin iframe: {covered}"
    );

    // Remove overlay and click succeeds.
    assert_success(&execute_command(&json!({"id": "7a", "action": "mainframe"}), &mut state).await);
    assert_success(
        &execute_command(
            &json!({"id": "7", "action": "evaluate", "script": "document.getElementById('cover').style.display='none'"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "7b", "action": "frame", "selector": "#frame"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "8", "action": "click", "selector": "#inner"}),
            &mut state,
        )
        .await,
    );
    let after = execute_command(
        &json!({"id": "9", "action": "gettext", "selector": "#state"}),
        &mut state,
    )
    .await;
    assert_success(&after);
    assert_eq!(get_data(&after)["text"], "frame clicked");

    // CSS transform: scale(0.5) on a same-site cross-origin iframe must click #target, not #wrong.
    assert_success(&execute_command(&json!({"id": "10", "action": "mainframe"}), &mut state).await);
    assert_success(
        &execute_command(
            &json!({"id": "11", "action": "navigate", "url": format!("http://localhost:{p1}/scaled")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "12", "action": "frame", "selector": "#scaled"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "13", "action": "click", "selector": "#target"}),
            &mut state,
        )
        .await,
    );
    let out = execute_command(
        &json!({"id": "14", "action": "gettext", "selector": "#out"}),
        &mut state,
    )
    .await;
    assert_success(&out);
    assert_eq!(get_data(&out)["text"], "target");

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    s1.abort();
    s2.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_same_site_cross_origin_iframe_check_uncheck_and_select() {
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let s1 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l1.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let body = format!(
                    "<!doctype html><body style='margin:0'>\
                    <button id='parent-trap' style='position:absolute;left:0;top:0;width:120px;height:120px' \
                    onclick='window.__trapClicks=(window.__trapClicks||0)+1'>Trap</button>\
                    <iframe id='frame' src='http://localhost:{p2}/controls' \
                    style='position:absolute;left:200px;top:360px;width:300px;height:200px;border:2px solid #000'></iframe>\
                    </body>"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    let s2 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l2.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let body = "<!doctype html><body style='margin:0'>\
                    <input type='checkbox' id='cb' style='position:absolute;left:16px;top:16px;width:24px;height:24px'>\
                    <input type='radio' name='g' id='rd' style='position:absolute;left:16px;top:56px;width:24px;height:24px'>\
                    <select id='sel' style='position:absolute;left:16px;top:96px'>\
                      <option value='a'>Alpha</option><option value='b'>Beta</option>\
                    </select></body>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://localhost:{p1}/")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "frame", "selector": "#frame"}),
            &mut state,
        )
        .await,
    );
    assert!(
        state.iframe_sessions.is_empty(),
        "same-site cross-origin controls fixture must stay in-process: {:?}",
        state.iframe_sessions
    );

    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "check", "selector": "#cb"}),
            &mut state,
        )
        .await,
    );
    let checked = execute_command(
        &json!({"id": "5", "action": "ischecked", "selector": "#cb"}),
        &mut state,
    )
    .await;
    assert_success(&checked);
    assert_eq!(get_data(&checked)["checked"], true);

    assert_success(
        &execute_command(
            &json!({"id": "6", "action": "uncheck", "selector": "#cb"}),
            &mut state,
        )
        .await,
    );
    let unchecked = execute_command(
        &json!({"id": "7", "action": "ischecked", "selector": "#cb"}),
        &mut state,
    )
    .await;
    assert_success(&unchecked);
    assert_eq!(get_data(&unchecked)["checked"], false);

    assert_success(
        &execute_command(
            &json!({"id": "8", "action": "check", "selector": "#rd"}),
            &mut state,
        )
        .await,
    );
    let radio = execute_command(
        &json!({"id": "9", "action": "ischecked", "selector": "#rd"}),
        &mut state,
    )
    .await;
    assert_success(&radio);
    assert_eq!(get_data(&radio)["checked"], true);

    assert_success(
        &execute_command(
            &json!({"id": "10", "action": "select", "selector": "#sel", "values": ["b"]}),
            &mut state,
        )
        .await,
    );
    let sel_val = execute_command(
        &json!({"id": "11", "action": "inputvalue", "selector": "#sel"}),
        &mut state,
    )
    .await;
    assert_success(&sel_val);
    assert_eq!(get_data(&sel_val)["value"], "b");

    // The trap button at the iframe's frame-local coordinates in the parent must never be clicked.
    assert_success(&execute_command(&json!({"id": "12", "action": "mainframe"}), &mut state).await);
    assert_evaluate(&mut state, "13", "window.__trapClicks || 0", json!(0)).await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    s1.abort();
    s2.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_check_refuses_interactive_cover_and_allows_plain_label() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let n = stream.read(&mut buffer).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buffer[..n]);
                let body = if req.starts_with("GET /nav ") {
                    "<!doctype html><p>navigated</p>"
                } else {
                    "<!doctype html><body style='margin:0'>\
                    <label style='position:relative;display:inline-block;width:40px;height:40px'>\
                      <input type='checkbox' id='cb-link' style='position:absolute;left:0;top:0;width:40px;height:40px;margin:0'>\
                      <a id='nav-cover' href='/nav' style='position:absolute;left:0;top:0;width:40px;height:40px;display:block'>Go</a>\
                    </label>\
                    <form onsubmit='window.__submitted=(window.__submitted||0)+1; return false;'>\
                      <label style='position:relative;display:inline-block;width:40px;height:40px'>\
                        <input type='checkbox' id='cb-submit' style='position:absolute;left:0;top:0;width:40px;height:40px;margin:0'>\
                        <button id='sub-cover' type='submit' style='position:absolute;left:0;top:0;width:40px;height:40px'>Send</button>\
                      </label>\
                    </form>\
                    <div style='position:relative;width:40px;height:40px'>\
                      <input type='checkbox' id='cb-plain' style='position:absolute;left:0;top:0;width:40px;height:40px;margin:0'>\
                      <label id='plain-lbl' for='cb-plain' style='position:absolute;left:0;top:0;width:40px;height:40px;display:block'><span>Accept</span></label>\
                    </div>\
                    <div id='cb-custom' role='checkbox' aria-checked='false' tabindex='0' \
                         style='position:relative;width:40px;height:40px' \
                         onclick=\"this.setAttribute('aria-checked', this.getAttribute('aria-checked')==='true'?'false':'true')\">\
                      <a id='nested-link' href='/nav' style='position:absolute;left:0;top:0;width:40px;height:40px;display:block'>Terms</a>\
                    </div>\
                    </body>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{port}/")}),
            &mut state,
        )
        .await,
    );

    // (a) Checkbox covered by <a href> inside its label must be refused and must not navigate.
    let link_res = execute_command(
        &json!({"id": "3", "action": "check", "selector": "#cb-link"}),
        &mut state,
    )
    .await;
    assert_eq!(
        link_res["success"], false,
        "expected check over <a href> to fail: {link_res}"
    );
    let link_err = link_res["error"].as_str().unwrap_or("");
    assert!(
        link_err.contains("is covered by <a#nav-cover>"),
        "expected intercepted error, got: {link_err}"
    );
    assert_evaluate(&mut state, "4", "location.pathname", json!("/")).await;

    // (b) Checkbox covered by <button type=submit> inside its label must be refused and must not submit.
    let submit_res = execute_command(
        &json!({"id": "5", "action": "check", "selector": "#cb-submit"}),
        &mut state,
    )
    .await;
    assert_eq!(
        submit_res["success"], false,
        "expected check over submit button to fail: {submit_res}"
    );
    let submit_err = submit_res["error"].as_str().unwrap_or("");
    assert!(
        submit_err.contains("is covered by <button#sub-cover>"),
        "expected intercepted error, got: {submit_err}"
    );
    assert_evaluate(&mut state, "6", "window.__submitted || 0", json!(0)).await;

    // (c) Plain associated <label> covering the checkbox still activates check/uncheck.
    assert_success(
        &execute_command(
            &json!({"id": "7", "action": "check", "selector": "#cb-plain"}),
            &mut state,
        )
        .await,
    );
    let checked = execute_command(
        &json!({"id": "8", "action": "ischecked", "selector": "#cb-plain"}),
        &mut state,
    )
    .await;
    assert_success(&checked);
    assert_eq!(get_data(&checked)["checked"], true);

    assert_success(
        &execute_command(
            &json!({"id": "9", "action": "uncheck", "selector": "#cb-plain"}),
            &mut state,
        )
        .await,
    );
    let unchecked = execute_command(
        &json!({"id": "10", "action": "ischecked", "selector": "#cb-plain"}),
        &mut state,
    )
    .await;
    assert_success(&unchecked);
    assert_eq!(get_data(&unchecked)["checked"], false);

    // (d) Custom role="checkbox" with an interactive <a href> descendant at its center
    // must be refused and must not navigate.
    let custom_res = execute_command(
        &json!({"id": "11", "action": "check", "selector": "#cb-custom"}),
        &mut state,
    )
    .await;
    assert_eq!(
        custom_res["success"], false,
        "expected check on custom checkbox with nested link to fail: {custom_res}"
    );
    let custom_err = custom_res["error"].as_str().unwrap_or("");
    assert!(
        custom_err.contains("is covered by <a#nested-link>"),
        "expected intercepted error for nested link, got: {custom_err}"
    );
    assert_evaluate(&mut state, "12", "location.pathname", json!("/")).await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_semantic_find_honors_selected_frame() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    let html = concat!(
        "data:text/html,<iframe id='f' srcdoc=\"",
        "<button id='stale' data-agent-browser-located='true'>Stale</button>",
        "<button id='next' onclick=&quot;this.textContent='Done'&quot;>Next Page</button>",
        "<label for='u'>Username</label><input id='u' placeholder=&quot;User's name&quot;>",
        "<span alt='Logo'>Alt text</span>",
        "<span title='Brand'>Brand title</span>",
        "<span data-testid='badge'>Badge text</span>",
        "\"></iframe>"
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": html}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "frame", "selector": "#f"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "getbytext", "text": "Next Page", "exact": true, "subaction": "click"}),
            &mut state,
        )
        .await,
    );
    let btn = execute_command(
        &json!({"id": "5", "action": "gettext", "selector": "#next"}),
        &mut state,
    )
    .await;
    assert_success(&btn);
    assert_eq!(get_data(&btn)["text"], "Done");

    assert_success(
        &execute_command(
            &json!({"id": "6", "action": "getbylabel", "label": "Username", "subaction": "fill", "value": "alice"}),
            &mut state,
        )
        .await,
    );
    let after_label = execute_command(
        &json!({"id": "6b", "action": "inputvalue", "selector": "#u"}),
        &mut state,
    )
    .await;
    assert_success(&after_label);
    assert_eq!(get_data(&after_label)["value"], "alice");

    // Apostrophe in placeholder value must match without syntax error.
    assert_success(
        &execute_command(
            &json!({"id": "7", "action": "getbyplaceholder", "placeholder": "User's name", "subaction": "fill", "value": "bob"}),
            &mut state,
        )
        .await,
    );
    let val = execute_command(
        &json!({"id": "7b", "action": "inputvalue", "selector": "#u"}),
        &mut state,
    )
    .await;
    assert_success(&val);
    assert_eq!(get_data(&val)["value"], "bob");

    // Single quotes in semantic locator values must stay literal and never execute JS.
    let crafted = "'); globalThis.__ab_injected = 1; //";
    let resp = execute_command(
        &json!({"id": "7c", "action": "getbyplaceholder", "placeholder": crafted, "subaction": "text"}),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false);
    assert_evaluate(
        &mut state,
        "7d",
        "globalThis.__ab_injected === undefined",
        json!(true),
    )
    .await;

    for (id, cmd, expected) in [
        (
            "8",
            json!({"action": "getbyalttext", "text": "Logo", "subaction": "text"}),
            "Alt text",
        ),
        (
            "9",
            json!({"action": "getbytitle", "text": "Brand", "subaction": "text"}),
            "Brand title",
        ),
        (
            "10",
            json!({"action": "getbytestid", "testId": "badge", "subaction": "text"}),
            "Badge text",
        ),
    ] {
        let mut cmd = cmd;
        cmd["id"] = json!(id);
        let resp = execute_command(&cmd, &mut state).await;
        assert_success(&resp);
        assert_eq!(get_data(&resp)["text"], expected);
    }

    // Semantic locators resolve through temporary backend-node refs without
    // mutating the DOM, so the fixture's pre-existing attribute on `#stale`
    // stays untouched and no new `data-agent-browser-located` markers are added.
    assert_evaluate(
        &mut state,
        "11",
        "Array.from(document.querySelectorAll('[data-agent-browser-located]'), el => el.id)",
        json!(["stale"]),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
}

#[tokio::test]
#[ignore]
async fn e2e_wait_selector_in_same_site_and_oopif_frames() {
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p2 = l2.local_addr().unwrap().port();

    let s1 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l1.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let body = format!(
                    "<!doctype html><iframe id='frame' src='http://localhost:{p2}/late' width='400' height='200'></iframe>"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let s2 = tokio::spawn(async move {
        while let Ok((mut stream, _)) = l2.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let body = "<!doctype html><body><script>\
                    setTimeout(() => { const d = document.createElement('div'); d.id = 'late'; d.textContent = 'ready'; document.body.appendChild(d); }, 300);\
                    </script></body>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );

    // Same-site cross-origin (localhost:p1 -> localhost:p2) and OOPIF (127.0.0.1:p1 -> localhost:p2).
    for (idx, host) in ["localhost", "127.0.0.1"].into_iter().enumerate() {
        assert_success(
            &execute_command(
                &json!({"id": format!("nav-{idx}"), "action": "navigate", "url": format!("http://{host}:{p1}/")}),
                &mut state,
            )
            .await,
        );
        assert_success(
            &execute_command(
                &json!({"id": format!("frame-{idx}"), "action": "frame", "selector": "#frame"}),
                &mut state,
            )
            .await,
        );
        let active_fid = state.active_frame_id.as_deref().unwrap();
        if host == "localhost" {
            assert!(
                !state.iframe_sessions.contains_key(active_fid),
                "same-site localhost fixture must exercise in-process path: {:?}",
                state.iframe_sessions
            );
        } else {
            assert!(
                state.iframe_sessions.contains_key(active_fid),
                "cross-site 127.0.0.1 fixture must exercise OOPIF path: {:?}",
                state.iframe_sessions
            );
        }
        assert_success(
            &execute_command(
                &json!({"id": format!("wait-{idx}"), "action": "wait", "selector": "#late", "timeout": 5000}),
                &mut state,
            )
            .await,
        );
        let text = execute_command(
            &json!({"id": format!("text-{idx}"), "action": "gettext", "selector": "#late"}),
            &mut state,
        )
        .await;
        assert_success(&text);
        assert_eq!(get_data(&text)["text"], "ready", "host={host}");
        assert_success(
            &execute_command(
                &json!({"id": format!("main-{idx}"), "action": "mainframe"}),
                &mut state,
            )
            .await,
        );
    }

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    s1.abort();
    s2.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_frame_lookup_ignores_background_tab_iframes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buffer[..read]);
                let body = if req.starts_with("GET /bg-only ") {
                    "<!doctype html><p id='val'>bg-secret</p>".to_string()
                } else if req.starts_with("GET /fg-shared ") {
                    "<!doctype html><p id='val'>fg-visible</p>".to_string()
                } else if req.starts_with("GET /fg ") {
                    format!(
                        "<!doctype html><iframe name='shared_frame' src='http://localhost:{port}/fg-shared' width='300' height='100'></iframe>"
                    )
                } else {
                    format!(
                        "<!doctype html><iframe name='bg_only_frame' src='http://localhost:{port}/bg-only' width='300' height='100'></iframe>\
                        <iframe name='shared_frame' src='http://localhost:{port}/bg-only' width='300' height='100'></iframe>"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    // Tab 0 (will become background tab): has OOPIFs bg_only_frame and shared_frame.
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{port}/bg")}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "3", "action": "frame", "selector": "iframe[name=bg_only_frame]"}),
            &mut state,
        )
        .await,
    );
    let bg_frame_id = state.active_frame_id.clone().expect("bg frame selected");

    // Tab 1 (active tab): has only shared_frame with fg-visible, no bg_only_frame.
    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "tab_new", "url": format!("http://127.0.0.1:{port}/fg")}),
            &mut state,
        )
        .await,
    );
    assert_success(&execute_command(&json!({"id": "5", "action": "snapshot"}), &mut state).await);

    // Lookup by name or URL must not resolve the background tab's OOPIF.
    let by_name = execute_command(
        &json!({"id": "6", "action": "frame", "name": "bg_only_frame"}),
        &mut state,
    )
    .await;
    assert_eq!(
        by_name["success"], false,
        "background frame by name: {by_name}"
    );

    let by_url = execute_command(
        &json!({"id": "7", "action": "frame", "url": "/bg-only"}),
        &mut state,
    )
    .await;
    assert_eq!(
        by_url["success"], false,
        "background frame by url: {by_url}"
    );

    // Same frame name in both tabs resolves only in the active tab.
    assert_success(
        &execute_command(
            &json!({"id": "8", "action": "frame", "name": "shared_frame"}),
            &mut state,
        )
        .await,
    );
    let text = execute_command(
        &json!({"id": "9", "action": "gettext", "selector": "#val"}),
        &mut state,
    )
    .await;
    assert_success(&text);
    assert_eq!(get_data(&text)["text"], "fg-visible");

    // Even if active_frame_id still holds a background tab's frame ID, wait and
    // gettext must reject it rather than reading from the background tab.
    state.active_frame_id = Some(bg_frame_id);
    let stale_get = execute_command(
        &json!({"id": "10", "action": "gettext", "selector": "#val"}),
        &mut state,
    )
    .await;
    assert_eq!(
        stale_get["success"], false,
        "background frame gettext: {stale_get}"
    );
    let stale_wait = execute_command(
        &json!({"id": "11", "action": "wait", "selector": "#val", "timeout": 500}),
        &mut state,
    )
    .await;
    assert_eq!(
        stale_wait["success"], false,
        "background frame wait: {stale_wait}"
    );

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_snapshot_expands_in_process_child_inside_oopif() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buffer[..read]);
                let body = if req.starts_with("GET /oopif ") {
                    format!(
                        "<!doctype html><iframe id='inner-local' src='http://localhost:{port}/in-process-child' width='300' height='120'></iframe>"
                    )
                } else if req.starts_with("GET /in-process-child ") {
                    "<!doctype html><button id='deep-btn' onclick=\"this.textContent='Deep clicked'\">Deep action</button>".to_string()
                } else {
                    format!(
                        "<!doctype html><div id='scope'><iframe id='middle' src='http://localhost:{port}/oopif' width='400' height='220'></iframe></div>"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            &json!({"id": "1", "action": "launch", "headless": true}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "2", "action": "navigate", "url": format!("http://127.0.0.1:{port}/top")}),
            &mut state,
        )
        .await,
    );

    let snap = execute_command(
        &json!({"id": "3", "action": "snapshot", "selector": "#scope"}),
        &mut state,
    )
    .await;
    assert_success(&snap);
    let refs = get_data(&snap)["refs"].as_object().unwrap();
    let btn_ref = refs
        .iter()
        .find_map(|(k, v)| {
            (v["role"] == "button" && v["name"] == "Deep action").then(|| format!("@{k}"))
        })
        .unwrap_or_else(|| panic!("expected Deep action button in snapshot: {snap}"));

    assert_success(
        &execute_command(
            &json!({"id": "4", "action": "click", "selector": btn_ref}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "5", "action": "frame", "selector": "#middle"}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "6", "action": "frame", "selector": "#inner-local"}),
            &mut state,
        )
        .await,
    );
    let text = execute_command(
        &json!({"id": "7", "action": "gettext", "selector": "#deep-btn"}),
        &mut state,
    )
    .await;
    assert_success(&text);
    assert_eq!(get_data(&text)["text"], "Deep clicked");

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}
