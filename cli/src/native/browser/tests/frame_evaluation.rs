use super::*;

#[tokio::test]
async fn test_evaluate_in_same_process_frame_retry_filtering_and_errors() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let methods_srv = Arc::clone(&methods);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("").to_string();
            let sid = req["sessionId"].as_str().unwrap_or("").to_string();
            methods_srv.lock().unwrap().push(method.clone());

            match method.as_str() {
                "Runtime.disable" => {
                    ws.send(Message::Text(json!({ "id": id, "result": {} }).to_string()))
                        .await
                        .unwrap();
                }
                "Runtime.enable" if sid == "err-session" => {
                    ws.send(Message::Text(
                        json!({
                            "id": id,
                            "error": { "code": -32001, "message": "Session with given id not found." }
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                }
                "Runtime.enable" => {
                    // Emit isolated world (isDefault: false) first, then real default context.
                    for ev in [
                        json!({
                            "sessionId": sid,
                            "method": "Runtime.executionContextCreated",
                            "params": { "context": { "id": 99, "auxData": { "frameId": "f1", "isDefault": false } } }
                        }),
                        json!({
                            "sessionId": sid,
                            "method": "Runtime.executionContextCreated",
                            "params": { "context": { "id": 7, "auxData": { "frameId": "f1", "isDefault": true } } }
                        }),
                    ] {
                        ws.send(Message::Text(ev.to_string())).await.unwrap();
                    }
                    ws.send(Message::Text(json!({ "id": id, "result": {} }).to_string()))
                        .await
                        .unwrap();
                }
                "Runtime.evaluate" => {
                    let ctx = req["params"]["contextId"].as_i64().unwrap_or(0);
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let reply = if ctx == 1 {
                        json!({
                            "id": id,
                            "error": { "code": -32000, "message": "Cannot find context with specified id" }
                        })
                    } else if expr == "throw_js" {
                        json!({
                            "id": id,
                            "result": {
                                "result": { "type": "object" },
                                "exceptionDetails": {
                                    "text": "Uncaught",
                                    "exception": { "type": "object", "description": "ReferenceError: boom" }
                                }
                            }
                        })
                    } else if expr == "transport_err" {
                        json!({
                            "id": id,
                            "error": { "code": -32000, "message": "Target closed" }
                        })
                    } else {
                        json!({
                            "id": id,
                            "result": { "result": { "type": "string", "value": format!("ok-ctx-{ctx}") } }
                        })
                    };
                    ws.send(Message::Text(reply.to_string())).await.unwrap();
                }
                _ => {
                    ws.send(Message::Text(json!({ "id": id, "result": {} }).to_string()))
                        .await
                        .unwrap();
                }
            }
        }
    });

    let ws_url = format!("ws://{addr}/devtools/browser/test");
    let client = CdpClient::connect(&ws_url).await.unwrap();
    let mgr = BrowserManager::for_test(client, ws_url);

    // Stale context id=1 triggers Runtime.disable/enable, skips isDefault=false (99), uses id=7.
    let (obj, fresh) = mgr
        .evaluate_in_same_process_frame("read", "s1", "f1", Some(1))
        .await
        .unwrap();
    assert_eq!(obj.value, Some(json!("ok-ctx-7")));
    assert_eq!(fresh, Some(7));

    // JS exception returns "Evaluation error: ...".
    let js_err = mgr
        .evaluate_in_same_process_frame("throw_js", "s1", "f1", Some(7))
        .await
        .unwrap_err();
    assert!(js_err.starts_with("Evaluation error: "), "{js_err}");
    assert!(js_err.contains("ReferenceError: boom"), "{js_err}");

    // Transport error after stale-context retry is NOT wrapped in "Evaluation error: ".
    let cdp_err = mgr
        .evaluate_in_same_process_frame("transport_err", "s1", "f1", Some(1))
        .await
        .unwrap_err();
    assert!(!cdp_err.starts_with("Evaluation error: "), "{cdp_err}");
    assert!(cdp_err.contains("Target closed"), "{cdp_err}");

    // Permanent Runtime.enable error (-32001) is not blindly retried.
    methods.lock().unwrap().clear();
    let enable_err = mgr
        .frame_execution_context("err-session", "f1")
        .await
        .unwrap_err();
    assert!(
        enable_err.contains("Session with given id not found"),
        "{enable_err}"
    );
    assert_eq!(
        *methods.lock().unwrap(),
        vec!["Runtime.disable", "Runtime.enable"]
    );

    server.abort();
}
