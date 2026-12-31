use super::super::*;
use super::mock_route;
use crate::native::actions::RouteResponse;
use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply, Messages};

#[test]
fn auth_response_cancels_origin_challenges_and_respects_proxy_retry_limit() {
    let creds = || Some(("proxy-user".into(), "proxy-pass".into()));

    let origin_with_creds = auth_response("request", 401, creds(), true);
    assert_eq!(origin_with_creds["action"], "cancel");
    assert!(origin_with_creds.get("credentials").is_none());
    assert_eq!(
        auth_response("request", 401, None, false)["action"],
        "cancel"
    );

    let proxy = auth_response("request", 407, creds(), true);
    assert_eq!(proxy["action"], "provideCredentials");
    assert_eq!(proxy["credentials"]["username"], "proxy-user");
    assert_eq!(proxy["credentials"]["password"], "proxy-pass");
    assert_eq!(
        auth_response("request", 407, creds(), false)["action"],
        "cancel"
    );
}

#[test]
fn decide_request_enforces_domain_filter_and_route_precedence() {
    let filter = DomainFilter::new("allowed.example");
    let empty = HashMap::new();
    let wildcard = vec![mock_route("*", "mocked", 200)];

    assert_eq!(
        decide_request(
            "https://blocked.example/page",
            "document",
            &empty,
            Some(&filter),
            &wildcard,
            &HashMap::new(),
        ),
        NetworkDecision::Fail
    );
    assert_eq!(
        decide_request(
            "file:///etc/hosts",
            "Document",
            &empty,
            Some(&filter),
            &[],
            &HashMap::new(),
        ),
        NetworkDecision::Fail
    );
    assert_eq!(
        decide_request(
            "about:blank",
            "Document",
            &empty,
            Some(&filter),
            &[],
            &HashMap::new(),
        ),
        NetworkDecision::Continue { headers: None }
    );
    assert_eq!(
        decide_request(
            "https://allowed.example/page",
            "document",
            &empty,
            Some(&filter),
            &[mock_route("*.json", "mocked", 200)],
            &HashMap::new(),
        ),
        NetworkDecision::Continue { headers: None }
    );

    let ordered = vec![
        mock_route("*", "first", 200),
        mock_route("*", "second", 200),
    ];
    match decide_request(
        "https://example.com/page",
        "document",
        &empty,
        None,
        &ordered,
        &HashMap::new(),
    ) {
        NetworkDecision::Fulfill { body, .. } => assert_eq!(body, "Zmlyc3Q="),
        other => panic!("expected fulfill, got {other:?}"),
    }

    let custom = vec![RouteEntry {
        url_pattern: "*".to_string(),
        response: Some(RouteResponse {
            status: Some(201),
            body: Some("hello".to_string()),
            content_type: Some("text/plain".to_string()),
            headers: Some(HashMap::from([("X-Test".to_string(), "yes".to_string())])),
            allow_origin: None,
        }),
        abort: false,
        resource_types: Vec::new(),
    }];
    assert_eq!(
        decide_request(
            "https://example.com/page",
            "document",
            &empty,
            None,
            &custom,
            &HashMap::new(),
        ),
        NetworkDecision::Fulfill {
            status: 201,
            headers: vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("X-Test".to_string(), "yes".to_string()),
            ],
            body: "aGVsbG8=".to_string(),
        }
    );
}

#[test]
fn decide_request_merges_origin_headers_on_continue() {
    let origin_headers = HashMap::from([(
        "https://example.com".to_string(),
        HashMap::from([("X-Extra".to_string(), "new".to_string())]),
    )]);
    let headers = HashMap::from([
        ("Accept".to_string(), "text/html".to_string()),
        ("x-extra".to_string(), "old".to_string()),
    ]);

    let decision = decide_request(
        "https://example.com/page",
        "document",
        &headers,
        None,
        &[],
        &origin_headers,
    );

    assert_eq!(
        decision,
        NetworkDecision::Continue {
            headers: Some(vec![
                ("Accept".to_string(), "text/html".to_string()),
                ("X-Extra".to_string(), "new".to_string()),
            ]),
        }
    );
}

#[tokio::test]
async fn blank_context_bypasses_abort_route() {
    let sent = Messages::default();
    let log = sent.clone();
    let (ff, _tx, _) = fake_session_with_replies(move |message: &Value| {
        log.lock().unwrap().push(message.clone());
        FakeReply::Result(json!({}))
    })
    .await;
    let net = NetContext::default();
    net.blank_contexts
        .write()
        .await
        .insert("storage-tab".into());
    let mut route = mock_route("*", "", 200);
    route.response = None;
    route.abort = true;
    net.routes.write().await.push(route);
    before_request(
        &ff.bidi,
        &net,
        &json!({"request": "r1", "url": "https://example.com/", "headers": []}),
        Some("storage-tab"),
    )
    .await
    .unwrap();
    let sent = sent.lock().unwrap().last().unwrap().clone();
    assert_eq!(sent["method"], "network.provideResponse");
    assert_eq!(sent["params"]["body"]["value"], "PGh0bWw+PC9odG1sPg==");
}

#[tokio::test]
async fn mocked_responses_preserve_json_cors_and_base64_over_bidi() {
    let sent = Messages::default();
    let log = sent.clone();
    let (ff, _tx, _) = fake_session_with_replies(move |message: &Value| {
        log.lock().unwrap().push(message.clone());
        FakeReply::Result(json!({}))
    })
    .await;
    let net = NetContext::default();
    let mut route = mock_route("*", r#"{"mock":true}"#, 201);
    route.response.as_mut().unwrap().allow_origin = Some("https://page.example".to_string());
    net.routes.write().await.push(route);

    for (headers, preflight, allowed) in [
        (json!({"oRiGiN": "https://page.example"}), false, true),
        (
            json!({
                "Referer": "https://page.example/form",
                "Access-Control-Request-Method": "POST",
                "Access-Control-Request-Headers": "content-type,x-client"
            }),
            true,
            true,
        ),
        (json!({"Origin": "https://other.example"}), false, false),
        (
            json!({
                "Origin": "https://other.example",
                "Access-Control-Request-Method": "POST"
            }),
            true,
            false,
        ),
    ] {
        let headers = headers
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
            .collect();
        before_request(
            &ff.bidi,
            &net,
            &json!({"request": "r1", "url": "https://api.example/data", "headers": bidi_headers(headers)}),
            None,
        )
        .await
        .unwrap();
        let sent = sent.lock().unwrap().last().unwrap().clone();
        assert_eq!(sent["method"], "network.provideResponse");
        let params = &sent["params"];
        assert_eq!(params["request"], "r1");
        assert_eq!(
            params["statusCode"],
            if preflight && allowed { 204 } else { 201 }
        );
        assert_eq!(params["body"]["type"], "base64");
        assert_eq!(
            params["body"]["value"],
            if preflight && allowed {
                ""
            } else {
                "eyJtb2NrIjp0cnVlfQ=="
            }
        );
        let mut expected_headers = json!({"Content-Type": "application/json"});
        if allowed {
            expected_headers["Access-Control-Allow-Origin"] = json!("https://page.example");
            expected_headers["Access-Control-Allow-Credentials"] = json!("true");
            if preflight {
                expected_headers["Access-Control-Allow-Methods"] = json!("POST");
                expected_headers["Access-Control-Allow-Headers"] = json!("content-type,x-client");
            }
        }
        assert_eq!(
            clip_bidi_header_object(&params["headers"]),
            expected_headers
        );
    }
}
