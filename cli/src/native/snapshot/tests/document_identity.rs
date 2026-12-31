use super::*;
use crate::native::test_wire::spawn_ws;
use serde_json::json;
use std::sync::Mutex;

async fn observe_documents(documents: &[Option<&str>], sessions: &[&str]) -> Vec<String> {
    let document = Arc::new(Mutex::new(None::<String>));
    let server_document = document.clone();
    let server = spawn_ws(move |request| {
        let result = match request["method"].as_str().unwrap() {
            "Page.getFrameTree" => json!({"frameTree": {"frame": {
                "id": "child", "loaderId": server_document.lock().unwrap().clone()
            }}}),
            "Accessibility.getFullAXTree" => json!({"nodes": [{
                "nodeId": "1", "role": {"type": "role", "value": "button"},
                "name": {"type": "string", "value": "Buy"}, "backendDOMNodeId": 42
            }]}),
            "Runtime.evaluate" => json!({"result": {"type": "object", "value": []}}),
            _ => json!({}),
        };
        Some(json!({"id": request["id"], "result": result}))
    })
    .await;

    let url = format!("ws://127.0.0.1:{}", server.port);
    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let mut refs = RefMap::new();
    let mut observations = Vec::new();
    for (loader, session) in documents.iter().zip(sessions) {
        *document.lock().unwrap() = loader.map(str::to_string);
        refs.begin_snapshot();
        take_snapshot(
            &client,
            "parent-session",
            &SnapshotOptions::default(),
            &mut refs,
            Some("child"),
            &HashMap::from([("child".into(), (*session).to_string())]),
        )
        .await
        .unwrap();
        observations.push(refs.entries_sorted()[0].0.clone());
    }
    client.close().await;
    observations
}

#[tokio::test]
async fn durable_refs_follow_document_identity_across_same_and_rebound_sessions() {
    let cases = [
        (
            "same session",
            ["child-session", "child-session", "child-session"],
        ),
        ("rebound session", ["session-a", "session-b", "session-b"]),
    ];

    for (label, sessions) in cases {
        let refs = observe_documents(&[Some("a"), Some("a"), Some("b")], &sessions).await;
        assert_eq!(
            refs[0], refs[1],
            "{label}: same document should preserve refs"
        );
        assert_ne!(
            refs[1], refs[2],
            "{label}: replacement document must not reuse a ref for backend ID 42"
        );
    }
}

#[tokio::test]
async fn durable_refs_do_not_share_unknown_document() {
    let refs = observe_documents(
        &[None, None, Some("a"), None, Some("a")],
        &["child-session"; 5],
    )
    .await;
    let unique: HashSet<_> = refs.iter().collect();
    assert_eq!(
        unique.len(),
        refs.len(),
        "unknown identity must break continuity: {refs:?}"
    );
}
