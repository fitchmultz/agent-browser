use super::*;
use crate::native::bidi::session::tests::{
    fake_session, fake_session_with, fake_session_with_replies, FakeReply, Messages,
};

/// A session whose BiDi socket reports `tree` for `browsingContext.getTree` and
/// `script_result` for `script.callFunction`, recording every request it received.
async fn fake_storage_session(tree: Value, script_result: Value) -> (BidiSession, Messages) {
    let requests = Messages::default();
    let log = requests.clone();
    let (ff, _tx, _) = fake_session_with(move |request| {
        log.lock().unwrap().push(request.clone());
        match request["method"].as_str().unwrap_or_default() {
            "browsingContext.getTree" => tree.clone(),
            "script.callFunction" => {
                json!({"type": "success", "result": script_result.clone()})
            }
            _ => json!({}),
        }
    })
    .await;
    (ff, requests)
}

fn storage_reply(origin: &str) -> Value {
    json!({"type": "object", "value": [
        ["origin", {"type": "string", "value": origin}],
        ["localStorage", {"type": "array", "value": [
            {"type": "object", "value": [
                ["name", {"type": "string", "value": "token"}],
                ["value", {"type": "string", "value": "secret"}]
            ]}
        ]}],
        ["sessionStorage", {"type": "array", "value": []}]
    ]})
}

fn write_state_file(dir: &std::path::Path, value: &Value) -> std::path::PathBuf {
    let path = dir.join("state.json");
    std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    path
}

#[tokio::test]
async fn collect_origins_drops_a_reply_claiming_another_origin() {
    let (mut ff, requests) = fake_storage_session(
        json!({"contexts": [{"context": "ctx-active", "url": "https://real.example/page"}]}),
        storage_reply("https://bank.example"),
    )
    .await;

    let (origins, seen, _) = collect_origins(&mut ff, "ctx-active").await.unwrap();

    assert!(origins.is_empty());
    assert!(!seen.contains("https://bank.example"));
    assert_eq!(
        requests
            .lock()
            .unwrap()
            .iter()
            .find(|request| request["method"] == "script.callFunction")
            .unwrap()["params"]["target"],
        json!({"context": "ctx-active", "sandbox": "agent-browser"})
    );
}

#[tokio::test]
async fn collect_origins_reads_in_a_sandbox_with_the_browser_origin() {
    let (mut ff, requests) = fake_storage_session(
        json!({"contexts": [{"context": "ctx-active", "url": "https://real.example/page"}]}),
        storage_reply("https://real.example"),
    )
    .await;

    let (origins, _, _) = collect_origins(&mut ff, "ctx-active").await.unwrap();

    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0].origin, "https://real.example");
    assert_eq!(origins[0].local_storage[0].value, "secret");
    let requests = requests.lock().unwrap();
    let call = requests
        .iter()
        .find(|request| request["method"] == "script.callFunction")
        .unwrap();
    assert_eq!(call["params"]["target"]["sandbox"], "agent-browser");
    assert_eq!(
        call["params"]["arguments"],
        json!([{"type": "string", "value": "https://real.example"}])
    );
}

#[tokio::test]
async fn cookie_urls_use_the_top_page_and_its_frames() {
    let requests = Messages::default();
    let seen = requests.clone();
    let (mut ff, _tx, _) = fake_session_with(move |request| {
        seen.lock().unwrap().push(request.clone());
        json!({"contexts": [{
            "context": "ctx-page",
            "url": "https://page.example/",
            "children": [{"context": "ctx-frame", "url": "https://frame.example/"}]
        }]})
    })
    .await;
    ff.contexts
        .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
    ff.contexts.activate("ctx-frame");

    let urls = cookie_urls(&ff, ff.storage_tab().unwrap()).await.unwrap();

    assert_eq!(
        urls.iter().map(url::Url::as_str).collect::<Vec<_>>(),
        ["https://page.example/", "https://frame.example/"]
    );
    assert_eq!(requests.lock().unwrap()[0]["params"]["root"], "ctx-active");
}

#[tokio::test]
async fn temporary_storage_intercept_survives_an_unrelated_event_flood() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let requests = Messages::default();
    let log = requests.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut navigate = None;
        let mut responded = false;
        while let Some(Ok(message)) = ws.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let request: Value = serde_json::from_str(&text).unwrap();
            log.lock().unwrap().push(request.clone());
            let id = request["id"].clone();
            let reply = match request["method"].as_str().unwrap_or_default() {
                "browsingContext.create" => {
                    json!({"type":"success","id":id,"result":{"context":"ctx-temp"}})
                }
                "browsingContext.navigate" if !responded => {
                    for _ in 0..1_500 {
                        let noise = json!({"type":"event","method":"log.entryAdded","params":{"text":"noise"}});
                        ws.send(Message::Text(noise.to_string())).await.unwrap();
                    }
                    let event = json!({"type":"event","method":"network.beforeRequestSent","params":{
                        "context":"ctx-temp","isBlocked":true,"request":{"request":"req-1","url":"https://kept.example/"}
                    }});
                    ws.send(Message::Text(event.to_string())).await.unwrap();
                    navigate = Some(id);
                    continue;
                }
                "network.provideResponse" => {
                    responded = true;
                    if let Some(navigate) = navigate.take() {
                        let reply = json!({"type":"success","id":navigate,"result":{"url":"https://kept.example/"}});
                        ws.send(Message::Text(reply.to_string())).await.unwrap();
                    }
                    json!({"type":"success","id":id,"result":{}})
                }
                "script.callFunction" => {
                    json!({"type":"success","id":id,"result":{
                        "type":"success","result": storage_reply("https://kept.example")
                    }})
                }
                _ => json!({"type":"success","id":id,"result":{}}),
            };
            ws.send(Message::Text(reply.to_string())).await.unwrap();
        }
    });
    let (mut ff, _tx, _) = fake_session().await;
    ff.bidi = super::super::client::BidiClient::connect(&url)
        .await
        .unwrap()
        .into();

    let _dispatcher = super::super::network::spawn_dispatcher(
        ff.bidi.clone(),
        ff.net.clone(),
        super::super::network::subscribe_dispatcher(&ff.bidi),
        ff.emulation.clone(),
        ff.permissions.clone(),
    );

    let found =
        collect_via_temp_context(&mut ff, "ctx-active", &["https://kept.example".to_string()])
            .await
            .unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].local_storage[0].name, "token");
    assert!(ff.net.blank_contexts.read().await.is_empty());
    let requests = requests.lock().unwrap();
    let provided = requests
        .iter()
        .find(|request| request["method"] == "network.provideResponse")
        .unwrap();
    assert_eq!(provided["params"]["request"], "req-1");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "network.addIntercept")
            .count(),
        1
    );
    assert!(requests
        .iter()
        .any(|request| request["method"] == "browsingContext.close"
            && request["params"]["context"] == "ctx-temp"));
}

#[tokio::test]
async fn explicit_state_load_clears_failed_restore() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_state_file(dir.path(), &json!({"cookies": [], "origins": []}));
    let mut state = DaemonState::new();
    let (mut ff, _tx, _) = fake_session().await;
    // A browser agent-browser launched keeps `state load`; the attached
    // refusal is covered by `test_state_load_refuses_an_attached_bidi_browser`.
    ff.mark_owned();
    state.bidi = Some(ff);
    state.session_name = Some("test".into());
    state.restore_load_failed = true;
    state.restore_status = "failed".into();
    state_load(&json!({"path": path}), &mut state)
        .await
        .unwrap();
    assert!(!state.restore_load_failed);
    assert_eq!(state.restore_status, "loaded");
}

#[tokio::test]
async fn unreachable_origin_is_skipped_and_restore_continues() {
    let (ff, _tx, _) = fake_session_with_replies(|request| {
        if request["method"] == "browsingContext.navigate"
            && request["params"]["url"] == "https://unreachable.example/"
        {
            FakeReply::Error {
                error: "unknown error",
                message: "unreachable",
            }
        } else if request["method"] == "script.callFunction" {
            FakeReply::Result(json!({
                "type": "success",
                "result": {"type": "boolean", "value": true}
            }))
        } else {
            FakeReply::Result(json!({}))
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = write_state_file(
        dir.path(),
        &json!({
            "cookies": [],
            "origins": [
                {
                    "origin": "https://unreachable.example",
                    "localStorage": [{"name": "a", "value": "1"}],
                    "sessionStorage": []
                },
                {
                    "origin": "https://reachable.example",
                    "localStorage": [{"name": "b", "value": "2"}],
                    "sessionStorage": []
                }
            ]
        }),
    );

    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    let skipped = load_state_path(&mut state, path.to_str().unwrap())
        .await
        .unwrap();

    assert_eq!(skipped, vec!["https://unreachable.example".to_string()]);
    assert!(state
        .bidi
        .as_ref()
        .unwrap()
        .visited_origins
        .contains("https://reachable.example"));
}

#[tokio::test]
async fn restore_navigates_and_checks_the_canonical_origin() {
    let (ff, requests) = fake_storage_session(
        json!({"contexts": [{"context": "ctx-active", "url": "https://example.com/"}]}),
        json!({"type": "boolean", "value": true}),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = write_state_file(
        dir.path(),
        &json!({
            "cookies": [],
            "origins": [
                {
                    "origin": "null",
                    "localStorage": [{"name": "opaque", "value": "secret"}],
                    "sessionStorage": []
                },
                {
                    "origin": "HTTPS://Example.COM:443/",
                    "localStorage": [{"name": "token", "value": "secret"}],
                    "sessionStorage": []
                }
            ]
        }),
    );

    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    let skipped = load_state_path(&mut state, path.to_str().unwrap())
        .await
        .unwrap();

    assert_eq!(skipped, vec!["null".to_string()]);
    let requests = requests.lock().unwrap();
    let navigations: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "browsingContext.navigate")
        .collect();
    assert_eq!(navigations.len(), 1);
    assert_eq!(
        navigations[0]["params"]["url"],
        json!("https://example.com/")
    );
    let call = requests
        .iter()
        .find(|request| request["method"] == "script.callFunction")
        .unwrap();
    assert_eq!(
        call["params"]["arguments"][0],
        json!({"type": "string", "value": "https://example.com"})
    );
}

#[test]
fn autosave_merges_previous_origins_by_canonical_origin() {
    let mut current = StorageState {
        cookies: Vec::new(),
        origins: vec![OriginStorage {
            origin: "https://example.com".into(),
            local_storage: Vec::new(),
            session_storage: Vec::new(),
        }],
    };
    let entry = |name: &str| state::StorageEntry {
        name: name.into(),
        value: "1".into(),
    };
    let previous = vec![
        OriginStorage {
            origin: "HTTPS://Example.COM:443/".into(),
            local_storage: Vec::new(),
            session_storage: vec![entry("tab")],
        },
        OriginStorage {
            origin: "HTTPS://New.Example:443/path/".into(),
            local_storage: vec![entry("keep")],
            session_storage: Vec::new(),
        },
        OriginStorage {
            origin: "https://new.example".into(),
            local_storage: Vec::new(),
            session_storage: vec![entry("duplicate")],
        },
        OriginStorage {
            origin: "null".into(),
            local_storage: vec![entry("opaque")],
            session_storage: Vec::new(),
        },
        OriginStorage {
            origin: "not a url/".into(),
            local_storage: vec![entry("malformed")],
            session_storage: Vec::new(),
        },
    ];
    let temporary = HashSet::from(["https://example.com".to_string()]);
    let mut seen = HashSet::from(["https://example.com".to_string()]);

    merge_previous_origins(&mut current, previous, &temporary, &mut seen);

    assert_eq!(current.origins.len(), 4);
    assert_eq!(current.origins[0].session_storage.len(), 1);
    assert_eq!(current.origins[0].session_storage[0].name, "tab");
    assert_eq!(current.origins[1].origin, "https://new.example");
    assert_eq!(current.origins[1].local_storage[0].name, "keep");
    assert_eq!(current.origins[2].origin, "null");
    assert_eq!(current.origins[2].local_storage[0].name, "opaque");
    assert_eq!(current.origins[3].origin, "not a url/");
    assert_eq!(current.origins[3].local_storage[0].name, "malformed");
}

#[test]
fn state_cookie_to_bidi_maps_persistent_and_session_cookies() {
    let parsed: StorageState = serde_json::from_value(json!({
        "cookies": [{
            "name": "sid",
            "value": "abc",
            "domain": ".example.com",
            "path": "/app",
            "expires": 1700000000.0,
            "size": 12,
            "httpOnly": true,
            "secure": true,
            "session": false,
            "sameSite": "Lax",
            "priority": "Medium",
            "sourceScheme": "Secure",
            "sourcePort": 443,
            "sameParty": false,
            "partitionKey": {"topLevelSite": "https://example.com"},
            "url": "https://example.com/app"
        }],
        "origins": []
    }))
    .unwrap();
    let persistent = state_cookie_to_bidi(&parsed.cookies[0]);
    assert_eq!(
        persistent,
        json!({
            "name": "sid",
            "value": {"type": "string", "value": "abc"},
            "domain": ".example.com",
            "path": "/app",
            "httpOnly": true,
            "secure": true,
            "expiry": 1700000000u64,
            "sameSite": "lax",
        })
    );
    for field in [
        "priority",
        "sourceScheme",
        "sourcePort",
        "sameParty",
        "partitionKey",
        "size",
        "url",
    ] {
        assert!(persistent.get(field).is_none(), "{field} must be dropped");
    }

    let session = state_cookie_to_bidi(&Cookie {
        name: "a".into(),
        value: "b".into(),
        domain: "example.com".into(),
        path: "/".into(),
        expires: -1.0,
        size: 1,
        http_only: false,
        secure: false,
        session: true,
        same_site: None,
    });
    assert!(session.get("expiry").is_none());
    assert!(session.get("sameSite").is_none());
}

#[test]
fn cookies_set_sends_the_current_page_host_and_a_string_bytes_value() {
    let params = command_cookie_to_bidi(
        &json!({"name": "demo", "value": "42"}),
        Some("https://example.com"),
    )
    .unwrap();
    assert_eq!(
        params,
        json!({
            "name": "demo",
            "value": {"type": "string", "value": "42"},
            "domain": "example.com",
            "path": "/",
            "httpOnly": false,
            "secure": true,
        })
    );
}

#[test]
fn bidi_cookie_to_state_decodes_values_and_maps_persistent_and_session_cookies() {
    for value in [
        json!({"type": "string", "value": "42"}),
        json!({"type": "base64", "value": "NDI="}),
    ] {
        let decoded = bidi_cookie_to_state(&json!({
            "name": "demo",
            "value": value,
            "domain": "example.com",
            "path": "/",
        }));
        assert_eq!(decoded.value, "42");
    }

    let persistent = bidi_cookie_to_state(&json!({
        "name": "sid",
        "value": "abc",
        "domain": "example.com",
        "path": "/",
        "size": 3,
        "httpOnly": true,
        "secure": true,
        "sameSite": "strict",
        "expiry": 1700000000u64,
    }));
    assert_eq!(
        serde_json::to_value(&persistent).unwrap(),
        json!({
            "name": "sid",
            "value": "abc",
            "domain": "example.com",
            "path": "/",
            "expires": 1700000000.0,
            "size": 3,
            "httpOnly": true,
            "secure": true,
            "session": false,
            "sameSite": "Strict",
        })
    );

    let session = bidi_cookie_to_state(&json!({
        "name": "temp",
        "value": "v",
        "domain": "example.com",
        "path": "/",
        "size": 1,
        "httpOnly": false,
        "secure": false,
    }));
    assert_eq!(session.expires, -1.0);
    assert!(session.session);
    assert!(session.same_site.is_none());
}

#[tokio::test]
async fn pinned_gone_tab_never_reads_default_jar_or_overwrites_state_file() {
    let (mut ff, requests) = fake_storage_session(
        json!({"contexts": [{"context": "ctx-default", "url": "https://default.example/"}]}),
        storage_reply("https://default.example"),
    )
    .await;
    ff.contexts.record(&json!({
        "context": "ctx-isolated",
        "parent": null,
        "userContext": "jar-1",
        "url": "https://isolated.example/dashboard"
    }));
    ff.contexts.activate("ctx-isolated");
    ff.set_pin(true);
    ff.contexts.remove("ctx-isolated");

    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state.json");
    let original = "{\"cookies\":[{\"name\":\"keep\"}],\"origins\":[]}";
    std::fs::write(&state_path, original).unwrap();
    let path_str = state_path.to_str().unwrap();

    let err = write_state_to(&mut ff, path_str, Some(path_str))
        .await
        .unwrap_err();
    assert!(
        err.starts_with(crate::native::browser::TAB_GONE_PREFIX),
        "{err}"
    );
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), original);
}
