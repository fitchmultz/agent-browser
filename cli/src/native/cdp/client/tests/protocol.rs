use super::*;
use serde_json::json;

#[test]
fn repairs_only_unpaired_surrogate_escapes() {
    let msg = r#"{"id":1,"result":{"high":"\ud800","low":"\udfff","pair":"\ud83d\ude00","escaped":"\\ud800","text":"café 中文"}}"#;
    let repaired = sanitize_lone_surrogates(msg).expect("lone surrogates should be repaired");
    let parsed: CdpMessage = serde_json::from_str(&repaired).expect("repaired message");
    let result = parsed.result.expect("result");

    assert_eq!(result["high"], "\u{fffd}");
    assert_eq!(result["low"], "\u{fffd}");
    assert_eq!(result["pair"], "😀");
    assert_eq!(result["escaped"], r"\ud800");
    assert_eq!(result["text"], "café 中文");
}

#[test]
fn extracts_only_positive_top_level_command_ids() {
    for (raw, expected) in [
        (r#"{"id":7,"result":{"value":"\ud800"}}"#, Some(7)),
        (r#"{"result":{"id":42,"value":"\ud800"}}"#, None),
        (r#"{"id":-1,"result":{"value":"\ud800"}}"#, None),
        (
            r#"{"method":"Fetch.requestPaused","params":{"value":"\ud800"}}"#,
            None,
        ),
        (r#"{"id":0,"result":{}}"#, None),
    ] {
        assert_eq!(extract_command_id(raw), expected, "{raw}");
    }
}

#[test]
fn reads_response_ids_without_parsing_the_payload() {
    for (raw, expected) in [
        (r#"{"id":42,"result":{"nodes":[]}}"#, Some(42)),
        (
            r#"{"id":42,"result":{"nodes":[]},"sessionId":"s1"}"#,
            Some(42),
        ),
        (r#"{"id":42}"#, Some(42)),
        (r#"{"result":{"id":42}}"#, None),
        (r#"{"method":"Page.loadEventFired","params":{}}"#, None),
        (r#"{"id":0,"result":{}}"#, None),
        (r#"{"id":-1,"result":{}}"#, None),
        (r#"{"id":"42","result":{}}"#, None),
        ("", None),
        (r#"{"id":12345678901234567890123,"result":{}}"#, None),
    ] {
        assert_eq!(leading_response_id(raw), expected, "{raw}");
    }
}

#[tokio::test]
async fn raw_command_parses_leading_id_responses_and_errors() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        while let Some(Ok(message)) = ws.next().await {
            let Ok(text) = message.to_text() else {
                continue;
            };
            let request: Value = serde_json::from_str(text).unwrap();
            let id = request["id"].as_u64().unwrap();
            let reply = match request["method"].as_str().unwrap() {
                "Raw.Ok" => format!(r#"{{"id":{id},"result":{{"nodes":[1,2,3]}}}}"#),
                "Raw.Error" => {
                    format!(r#"{{"id":{id},"error":{{"code":-32000,"message":"boom"}}}}"#)
                }
                // A proxy that puts sessionId first still reaches the waiter.
                "Raw.LateId" => {
                    format!(r#"{{"sessionId":"s1","id":{id},"result":{{"nodes":[4]}}}}"#)
                }
                "Raw.Repaired" => {
                    format!(r#"{{"id":{id},"result":{{"nodes":[5],"name":"\ud800"}}}}"#)
                }
                _ => format!(r#"{{"id":{id},"result":{{}}}}"#),
            };
            ws.send(Message::Text(reply)).await.unwrap();
        }
    });

    let client = CdpClient::connect(&url).await.unwrap();

    let ok: RawNodes = client
        .send_command_typed_raw("Raw.Ok", &json!({}), None)
        .await
        .unwrap();
    assert_eq!(
        ok,
        RawNodes {
            nodes: vec![1, 2, 3]
        }
    );

    let error = client
        .send_command_typed_raw::<_, RawNodes>("Raw.Error", &json!({}), None)
        .await
        .unwrap_err();
    assert!(error.contains("boom"), "unexpected error: {error}");

    let late: RawNodes = client
        .send_command_typed_raw("Raw.LateId", &json!({}), None)
        .await
        .unwrap();
    assert_eq!(late, RawNodes { nodes: vec![4] });

    // A raw waiter whose payload needs surrogate repair still deserializes.
    let repaired: RawNodes = client
        .send_command_typed_raw("Raw.Repaired", &json!({}), None)
        .await
        .unwrap();
    assert_eq!(repaired, RawNodes { nodes: vec![5] });

    client.close().await;
    server.abort();
}

#[tokio::test]
async fn repairs_response_and_event_then_processes_next_command() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;

        let first_id = next_json_command(&mut ws).await["id"].as_u64().unwrap();
        ws.send(Message::Text(format!(
            r#"{{"id":{first_id},"result":{{"value":"\ud800"}}}}"#
        )))
        .await
        .unwrap();
        ws.send(Message::Text(
            r#"{"method":"Fetch.requestPaused","params":{"requestId":"r1","request":{"url":"https://example.test/\udfff"}},"sessionId":"s1"}"#
                .to_string(),
        ))
        .await
        .unwrap();

        let second_id = next_json_command(&mut ws).await["id"].as_u64().unwrap();
        send_json(&mut ws, json!({"id": second_id, "result": {"value": "ok"}})).await;
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let mut events = client.subscribe();

    let first = tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command_no_params("Accessibility.getFullAXTree", None),
    )
    .await
    .expect("surrogate response should complete")
    .unwrap();
    assert_eq!(first["value"], "\u{fffd}");

    let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("surrogate event should arrive")
        .unwrap();
    assert_eq!(event.method, "Fetch.requestPaused");
    assert_eq!(
        event.params["request"]["url"],
        "https://example.test/\u{fffd}"
    );

    let second = client
        .send_command_no_params("Browser.getVersion", None)
        .await
        .unwrap();
    assert_eq!(second["value"], "ok");

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn malformed_response_fails_only_its_top_level_pending_command() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;

        let first_id = next_json_command(&mut ws).await["id"].as_u64().unwrap();
        ws.send(Message::Text(format!(
            r#"{{"id":{first_id},"result":{{"value":"\ud800"}},"method":42}}"#
        )))
        .await
        .unwrap();

        let second_id = next_json_command(&mut ws).await["id"].as_u64().unwrap();
        ws.send(Message::Text(format!(
            r#"{{"result":{{"id":{second_id},"value":"\ud800"}},"method":42}}"#
        )))
        .await
        .unwrap();
        send_json(
            &mut ws,
            json!({"id": second_id, "result": {"value": "still-open"}}),
        )
        .await;
    });

    let client = CdpClient::connect(&url).await.unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        client.send_command_no_params("Broken.response", None),
    )
    .await
    .expect("malformed response should not time out")
    .unwrap_err();
    assert!(error.contains("Malformed CDP response"), "{error}");

    let result = client
        .send_command_no_params("Browser.getVersion", None)
        .await
        .unwrap();
    assert_eq!(result["value"], "still-open");

    client.close().await;
    server.await.unwrap();
}
