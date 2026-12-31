use super::*;
use crate::native::test_wire::spawn_ws;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::future::Future;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Barrier;

async fn spawn_async_cdp<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Value> + Send + 'static,
{
    let handler = Arc::new(handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (ws_tx, mut ws_rx) = ws.split();
        let ws_tx = Arc::new(tokio::sync::Mutex::new(ws_tx));
        while let Some(Ok(message)) = ws_rx.next().await {
            let Ok(text) = message.to_text() else {
                continue;
            };
            let req: Value = serde_json::from_str(text).unwrap();
            let handler = handler.clone();
            let ws_tx = ws_tx.clone();
            tokio::spawn(async move {
                let reply = handler(req).await;
                let _ = ws_tx
                    .lock()
                    .await
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        reply.to_string(),
                    ))
                    .await;
            });
        }
    });
    (url, server)
}

#[test]
fn execution_context_from_object_id_parses_v8_handles_and_rejects_opaque_ids() {
    let cases = [
        ("-7463682952408123456.3.17", Some("3")),
        ("1.42.9", Some("42")),
        ("obj-1", None),
        ("1.2", None),
        ("1.2.3.4", None),
        ("{\"id\":1}", None),
    ];
    for (object_id, expected) in cases {
        assert_eq!(
            execution_context_from_object_id(object_id),
            expected,
            "object_id: {object_id}"
        );
    }
}

#[tokio::test]
async fn call_on_nodes_batches_by_context_releases_group_and_falls_back_per_node() {
    let server = spawn_ws(|req| {
        let method = req["method"].as_str().unwrap();
        let params = &req["params"];
        let result = match method {
            "DOM.resolveNode" => {
                let bid = params["backendNodeId"].as_i64().unwrap();
                let oid = match bid {
                    1..=3 => format!("99.1.{bid}"),
                    4..=5 => format!("99.2.{bid}"),
                    _ => format!("opaque-{bid}"),
                };
                json!({ "object": { "objectId": oid } })
            }
            "Runtime.callFunctionOn" => {
                let oid = params["objectId"].as_str().unwrap();
                if params.get("arguments").is_some() {
                    if oid.starts_with("99.1.") {
                        // Context 1 succeeds in a single batch.
                        json!({
                            "result": {
                                "value": [
                                    { "ok": true, "value": "v1" },
                                    { "ok": true, "value": "" },
                                    { "ok": true, "value": "v3" }
                                ]
                            }
                        })
                    } else {
                        // Context 2 fails the batch to exercise per-node fallback.
                        json!({ "exceptionDetails": { "text": "batch rejected" } })
                    }
                } else {
                    let label = oid.rsplit(['.', '-']).next().unwrap();
                    json!({ "result": { "value": format!("v{label}") } })
                }
            }
            _ => json!({}),
        };
        Some(json!({ "id": req["id"], "result": result }))
    })
    .await;

    let url = format!("ws://127.0.0.1:{}", server.port);
    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let nodes = vec![(10, 1), (11, 2), (12, 3), (13, 4), (14, 5), (15, 6)];
    let out = call_on_nodes(&client, "s1", &nodes, "function() { return this.id; }").await;
    assert_eq!(
        out,
        vec![
            (10, json!("v1")),
            (12, json!("v3")),
            (13, json!("v4")),
            (14, json!("v5")),
            (15, json!("v6")),
        ]
    );

    let reqs = server.messages();
    let groups: HashSet<String> = reqs
        .iter()
        .filter(|r| r["method"] == "DOM.resolveNode")
        .filter_map(|r| r["params"]["objectGroup"].as_str().map(str::to_string))
        .collect();
    assert_eq!(groups.len(), 1, "all resolved nodes share one group");
    let group = groups.into_iter().next().unwrap();
    assert!(
        reqs.iter().any(|r| {
            r["method"] == "Runtime.releaseObjectGroup"
                && r["params"]["objectGroup"].as_str() == Some(group.as_str())
        }),
        "resolved object group must be released"
    );
    let batch_calls = reqs
        .iter()
        .filter(|r| {
            r["method"] == "Runtime.callFunctionOn" && r["params"].get("arguments").is_some()
        })
        .count();
    assert_eq!(
        batch_calls, 2,
        "one batch call per parsed execution context"
    );

    client.close().await;
}

#[tokio::test]
async fn sibling_iframes_fetch_concurrently_with_deterministic_refs_and_cached_domains() {
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let logged = requests.clone();
    let barrier = Arc::new(Barrier::new(2));
    let (url, server) = spawn_async_cdp(move |req| {
        let logged = logged.clone();
        let barrier = barrier.clone();
        async move {
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap().to_string();
            let params = req["params"].clone();
            logged.lock().unwrap().push(method.clone());

            if method == "Accessibility.getFullAXTree"
                && matches!(params["frameId"].as_str(), Some("f1" | "f2"))
            {
                let fid = params["frameId"].as_str().unwrap();
                let reply_value = if fid == "f1" {
                    json!({"nodes": [{
                        "nodeId": "1", "role": {"type": "role", "value": "button"},
                        "name": {"type": "string", "value": "First"}, "backendDOMNodeId": 101
                    }]})
                } else {
                    json!({"nodes": [{
                        "nodeId": "1", "role": {"type": "role", "value": "button"},
                        "name": {"type": "string", "value": "Second"}, "backendDOMNodeId": 102
                    }]})
                };
                return if tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                    .await
                    .is_err()
                {
                    json!({ "id": id, "error": { "message": "siblings did not overlap" } })
                } else {
                    // Delay f1 slightly so f2 finishes first over the wire.
                    if fid == "f1" {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    json!({ "id": id, "result": reply_value })
                };
            }

            let result = match method.as_str() {
                "Page.getFrameTree" => json!({"frameTree": {
                    "frame": {"id": "main", "loaderId": "L0"},
                    "childFrames": [
                        {"frame": {"id": "f1", "loaderId": "L1"}},
                        {"frame": {"id": "f2", "loaderId": "L2"}}
                    ]
                }}),
                "Accessibility.getFullAXTree" => json!({"nodes": [
                    {"nodeId": "1", "role": {"type": "role", "value": "RootWebArea"}, "childIds": ["2", "3"]},
                    {"nodeId": "2", "role": {"type": "role", "value": "Iframe"}, "name": {"type": "string", "value": "One"}, "backendDOMNodeId": 10},
                    {"nodeId": "3", "role": {"type": "role", "value": "Iframe"}, "name": {"type": "string", "value": "Two"}, "backendDOMNodeId": 20}
                ]}),
                "DOM.describeNode" => {
                    let fid = if params["backendNodeId"] == json!(10) {
                        "f1"
                    } else {
                        "f2"
                    };
                    json!({"node": {"backendNodeId": params["backendNodeId"], "contentDocument": {"frameId": fid}}})
                }
                _ => json!({}),
            };
            json!({ "id": id, "result": result })
        }
    })
    .await;

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let mut refs = RefMap::new();
    let first = take_snapshot(
        &client,
        "s1",
        &SnapshotOptions::default(),
        &mut refs,
        None,
        &HashMap::new(),
    )
    .await
    .unwrap();
    let first_pos = first.tree.find("First").unwrap();
    let second_pos = first.tree.find("Second").unwrap();
    assert!(first_pos < second_pos, "{}", first.tree);
    let first_ref = refs
        .entries_sorted()
        .into_iter()
        .find(|(_, e)| e.name == "First")
        .unwrap()
        .0;
    let second_ref = refs
        .entries_sorted()
        .into_iter()
        .find(|(_, e)| e.name == "Second")
        .unwrap()
        .0;
    assert_eq!(first_ref, "e3");
    assert_eq!(second_ref, "e4");

    // Second snapshot on the same session skips DOM.enable and Accessibility.enable.
    refs.begin_snapshot();
    take_snapshot(
        &client,
        "s1",
        &SnapshotOptions::default(),
        &mut refs,
        None,
        &HashMap::new(),
    )
    .await
    .unwrap();
    let enables = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.as_str() == "DOM.enable" || m.as_str() == "Accessibility.enable")
        .count();
    assert_eq!(enables, 2, "repeat snapshot must not re-enable domains");

    client.close().await;
    server.abort();
}

#[tokio::test]
async fn cursor_only_controls_receive_disambiguation_hints() {
    let server = spawn_ws(|req| {
        let method = req["method"].as_str().unwrap();
        let params = &req["params"];
        let result = match method {
            "Page.getFrameTree" => json!({"frameTree": {
                "frame": {"id": "main", "loaderId": "L0"}
            }}),
            "Accessibility.getFullAXTree" => json!({"nodes": [
                {"nodeId": "1", "role": {"type": "role", "value": "RootWebArea"}, "childIds": ["2", "3"]},
                {"nodeId": "2", "role": {"type": "role", "value": "generic"}, "name": {"type": "string", "value": ""}, "backendDOMNodeId": 201},
                {"nodeId": "3", "role": {"type": "role", "value": "generic"}, "name": {"type": "string", "value": ""}, "backendDOMNodeId": 202}
            ]}),
            "Runtime.evaluate" => json!({"result": {"objectId": "99.1.1"}}),
            "Runtime.getProperties" => json!({"result": [
                {"name": "0", "value": {"objectId": "99.1.2"}},
                {"name": "1", "value": {"objectId": "99.1.3"}}
            ]}),
            "DOM.describeNode" => {
                let bid = if params["objectId"] == json!("99.1.2") {
                    201
                } else {
                    202
                };
                json!({"node": {"backendNodeId": bid}})
            }
            "DOM.resolveNode" => {
                let bid = params["backendNodeId"].as_i64().unwrap();
                json!({"object": {"objectId": format!("99.1.{bid}")}})
            }
            "Runtime.callFunctionOn" => {
                let decl = params["functionDeclaration"].as_str().unwrap_or_default();
                if decl.contains("this.infos") {
                    json!({"result": {"value": [
                        {"text": "Edit", "tagName": "div", "isNative": false, "hasOnClick": false, "hasCursorPointer": true, "hasTabIndex": false, "isEditable": false},
                        {"text": "Edit", "tagName": "div", "isNative": false, "hasOnClick": false, "hasCursorPointer": true, "hasTabIndex": false, "isEditable": false}
                    ]}})
                } else if decl.contains("this.els") {
                    json!({"result": {"objectId": "99.1.10"}})
                } else {
                    json!({"result": {"value": [
                        {"ok": true, "value": {"icon": "", "img": "", "key": "data-testid:edit-first", "row": ""}},
                        {"ok": true, "value": {"icon": "", "img": "", "key": "data-testid:edit-second", "row": ""}}
                    ]}})
                }
            }
            _ => json!({}),
        };
        Some(json!({ "id": req["id"], "result": result }))
    })
    .await;

    let url = format!("ws://127.0.0.1:{}", server.port);
    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let mut refs = RefMap::new();
    let output = take_snapshot(
        &client,
        "s1",
        &SnapshotOptions::default(),
        &mut refs,
        None,
        &HashMap::new(),
    )
    .await
    .unwrap();
    assert!(
        output.tree.contains("data-testid:edit-first"),
        "missing first cursor hint in:\n{}",
        output.tree
    );
    assert!(
        output.tree.contains("data-testid:edit-second"),
        "missing second cursor hint in:\n{}",
        output.tree
    );

    client.close().await;
}

#[tokio::test]
async fn call_on_nodes_releases_object_group_when_all_resolves_fail() {
    let server = spawn_ws(|req| {
        let id = req["id"].clone();
        Some(if req["method"] == "DOM.resolveNode" {
            json!({ "id": id, "error": { "message": "resolve timed out" } })
        } else {
            json!({ "id": id, "result": {} })
        })
    })
    .await;

    let url = format!("ws://127.0.0.1:{}", server.port);
    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let out = call_on_nodes(
        &client,
        "s1",
        &[(0, 10), (1, 11)],
        "function() { return this.id; }",
    )
    .await;
    assert!(out.is_empty());

    let reqs = server.messages();
    let resolve_group = reqs
        .iter()
        .find(|r| r["method"] == "DOM.resolveNode")
        .and_then(|r| r["params"]["objectGroup"].as_str())
        .expect("expected DOM.resolveNode with objectGroup");
    assert!(
        reqs.iter().any(|r| {
            r["method"] == "Runtime.releaseObjectGroup"
                && r["params"]["objectGroup"].as_str() == Some(resolve_group)
        }),
        "objectGroup must be released even when every resolve fails"
    );

    client.close().await;
}

#[tokio::test]
async fn call_on_nodes_releases_object_group_on_cancellation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (started, resolving) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let request = ws.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
        assert_eq!(
            request.get("method").and_then(Value::as_str),
            Some("DOM.resolveNode")
        );
        let group = request
            .pointer("/params/objectGroup")
            .and_then(Value::as_str)
            .expect("resolve request identifies its object group");
        started.send(()).unwrap();

        let release = ws.next().await.unwrap().unwrap();
        let release: Value = serde_json::from_str(release.to_text().unwrap()).unwrap();
        assert_eq!(
            release.get("method").and_then(Value::as_str),
            Some("Runtime.releaseObjectGroup")
        );
        assert_eq!(release.get("sessionId").and_then(Value::as_str), Some("s1"));
        assert_eq!(
            release
                .pointer("/params/objectGroup")
                .and_then(Value::as_str),
            Some(group)
        );
        let id = release.get("id").expect("release request has an id");
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            json!({ "id": id, "result": {} }).to_string(),
        ))
        .await
        .unwrap();
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let capture = tokio::spawn(async move {
        call_on_nodes(&client, "s1", &[(0, 10)], "function() { return this.id; }").await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        resolving.await.unwrap();
        capture.abort();
        assert!(capture.await.unwrap_err().is_cancelled());
        server.await.unwrap();
    })
    .await
    .expect("cancelled capture releases its object group");
}

#[tokio::test]
async fn sibling_iframe_fetches_are_bounded_to_four_and_preserve_ref_order() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let max_observed = max_in_flight.clone();
    let (url, server) = spawn_async_cdp(move |req| {
        let in_flight = in_flight.clone();
        let max_in_flight = max_in_flight.clone();
        async move {
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap();
            let params = &req["params"];
            if let ("Accessibility.getFullAXTree", Some(fid)) = (method, params["frameId"].as_str())
            {
                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                let idx = fid.strip_prefix('f').unwrap();
                return json!({
                    "id": id,
                    "result": {"nodes": [{
                        "nodeId": "1",
                        "role": {"type": "role", "value": "button"},
                        "name": {"type": "string", "value": format!("Btn {idx}")},
                        "backendDOMNodeId": 100 + idx.parse::<i64>().unwrap()
                    }]}
                });
            }
            let result = match method {
                "Page.getFrameTree" => json!({"frameTree": {
                    "frame": {"id": "main", "loaderId": "L0"},
                    "childFrames": (1..=6).map(|i| json!({
                        "frame": {"id": format!("f{i}"), "loaderId": format!("L{i}")}
                    })).collect::<Vec<_>>()
                }}),
                "Accessibility.getFullAXTree" => {
                    let mut nodes = vec![json!({
                        "nodeId": "1",
                        "role": {"type": "role", "value": "RootWebArea"},
                        "childIds": (2..=7).map(|i| i.to_string()).collect::<Vec<_>>()
                    })];
                    for i in 1..=6 {
                        nodes.push(json!({
                            "nodeId": (i + 1).to_string(),
                            "role": {"type": "role", "value": "Iframe"},
                            "name": {"type": "string", "value": format!("Frame {i}")},
                            "backendDOMNodeId": i * 10
                        }));
                    }
                    json!({"nodes": nodes})
                }
                "DOM.describeNode" => {
                    let idx = params["backendNodeId"].as_i64().unwrap() / 10;
                    json!({"node": {
                        "backendNodeId": params["backendNodeId"],
                        "contentDocument": {"frameId": format!("f{idx}")}
                    }})
                }
                _ => json!({}),
            };
            json!({ "id": id, "result": result })
        }
    })
    .await;

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let mut refs = RefMap::new();
    take_snapshot(
        &client,
        "s1",
        &SnapshotOptions::default(),
        &mut refs,
        None,
        &HashMap::new(),
    )
    .await
    .unwrap();

    let peak = max_observed.load(Ordering::SeqCst);
    assert!(
        (2..=MAX_CONCURRENT_IFRAME_FETCHES).contains(&peak),
        "expected bounded concurrency in 2..={MAX_CONCURRENT_IFRAME_FETCHES}, got {peak}"
    );
    for i in 1..=6 {
        let expected_name = format!("Btn {i}");
        let expected_ref = format!("e{}", 6 + i);
        let actual_ref = refs
            .entries_sorted()
            .into_iter()
            .find(|(_, e)| e.name == expected_name)
            .unwrap()
            .0;
        assert_eq!(actual_ref, expected_ref);
    }

    client.close().await;
    server.abort();
}
