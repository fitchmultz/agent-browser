use super::*;

use serde_json::json;

fn doc(extra: Value) -> String {
    let mut doc = json!({
        "protocol_version": "1.0",
        "organization": { "domain": "example.com" },
        "web": { "browser_session_endpoint": "https://example.com/join" },
    });
    for (key, value) in extra.as_object().unwrap() {
        doc[key] = value.clone();
    }
    doc.to_string()
}

fn code(status: u16, body: &str) -> &'static str {
    interpret("example.com", status, body, false)
        .unwrap_err()
        .code
}

#[test]
fn a_valid_document_yields_the_endpoint() {
    assert_eq!(
        interpret("example.com", 200, &doc(json!({})), false).unwrap(),
        "https://example.com/join"
    );
    let minor = doc(json!({ "protocol_version": "1.7" }));
    assert!(interpret("example.com", 200, &minor, false).is_ok());
}

#[test]
fn missing_documents_are_not_supported() {
    assert_eq!(code(404, ""), "not_supported");
    assert_eq!(code(410, ""), "not_supported");
}

#[test]
fn other_failures_are_discovery_failed() {
    assert_eq!(code(500, ""), "discovery_failed");
    assert_eq!(code(200, "not json"), "discovery_failed");
    for version in ["2.0", "1.invalid", "1", "1.", "1.+7"] {
        assert_eq!(
            code(200, &doc(json!({ "protocol_version": version }))),
            "discovery_failed",
            "{version}"
        );
    }
    assert_eq!(
        code(
            200,
            &doc(json!({ "organization": { "domain": "other.example" } }))
        ),
        "discovery_failed"
    );
    let plain = doc(json!({ "web": { "browser_session_endpoint": "http://example.com/j" } }));
    assert_eq!(code(200, &plain), "discovery_failed");
}

#[test]
fn web_settings_are_reported() {
    assert_eq!(
        code(200, &doc(json!({ "web": { "disabled": true } }))),
        "web_disabled"
    );
    assert_eq!(
        code(200, &doc(json!({ "web": {} }))),
        "no_browser_session_endpoint"
    );
}

#[test]
fn a_remote_document_cannot_name_an_endpoint_on_this_machine() {
    let loopback = doc(json!({ "web": { "browser_session_endpoint": "http://127.0.0.1:8080/" } }));
    assert_eq!(code(200, &loopback), "discovery_failed");

    let local = json!({
        "protocol_version": "1.0",
        "organization": { "domain": "127.0.0.1:8080" },
        "web": { "browser_session_endpoint": "http://127.0.0.1:8080/join" },
    })
    .to_string();
    assert!(interpret("127.0.0.1:8080", 200, &local, false).is_err());
    assert_eq!(
        interpret("127.0.0.1:8080", 200, &local, true).unwrap(),
        "http://127.0.0.1:8080/join"
    );
}

#[tokio::test]
async fn a_remote_document_cannot_name_a_non_public_endpoint_address() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    for endpoint in [
        "https://127.0.0.1:8080/",
        "https://[::1]/",
        "https://10.0.0.7/",
        "https://169.254.169.254/",
    ] {
        let url = parse_endpoint(endpoint).unwrap();
        let err = check_endpoint(&url, false, deadline).await.unwrap_err();
        assert_eq!(err.code, "discovery_failed", "{endpoint}");
    }
    let local = parse_endpoint("https://127.0.0.1:8080/").unwrap();
    assert!(check_endpoint(&local, true, deadline).await.is_ok());
}

/// A guard that refuses a host must refuse it before that host is looked
/// up, so a document cannot turn a name into a DNS query.
#[tokio::test]
async fn the_endpoint_passes_the_caller_check_before_it_is_resolved() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).await;
        let body = json!({
            "protocol_version": "1.0",
            "organization": { "domain": format!("127.0.0.1:{}", port) },
            "web": { "browser_session_endpoint": "https://unresolvable.invalid/join" },
        })
        .to_string();
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(body.as_bytes()).await;
    });

    let target = target(&format!("http://127.0.0.1:{}/", port)).unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let err = fetch(
        target,
        deadline,
        &TrustOptions::default(),
        |url| match url.host_str() {
            Some("unresolvable.invalid") => Err(JoinError {
                code: "domain_not_allowed",
                message: "not in the allowlist".to_string(),
            }),
            _ => Ok(()),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "domain_not_allowed", "{err:?}");
}

#[test]
fn the_target_is_the_well_known_url_of_the_origin() {
    let target = target("http://127.0.0.1:3000/some/page").unwrap();
    assert_eq!(target.origin, "http://127.0.0.1:3000");
    assert_eq!(
        target.well_known,
        "http://127.0.0.1:3000/.well-known/poppy.json"
    );
    assert_eq!(target.host, "127.0.0.1:3000");
    assert!(super::target("http://example.com/").is_err());
}

#[tokio::test]
async fn egress_checks_refuse_addresses_that_must_not_be_reached() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    // Loopback is not a public join's egress, and needs no socket to refuse.
    assert!(
        resolve_and_validate_egress_host("127.0.0.1", 443, false, deadline)
            .await
            .is_err()
    );
    assert!(
        resolve_and_validate_egress_host("127.0.0.1", 443, true, deadline)
            .await
            .is_ok()
    );
    // Link-local and metadata addresses are refused even for a local join.
    let err = resolve_and_validate_egress_host("169.254.169.254", 80, true, deadline)
        .await
        .unwrap_err();
    assert!(err.message.contains("link-local"), "{err:?}");
    // An IPv6 literal is validated without a lookup.
    assert_eq!(
        resolve_and_validate_egress_host("[::1]", 443, true, deadline)
            .await
            .unwrap(),
        vec!["[::1]:443".parse::<SocketAddr>().unwrap()]
    );
    assert!(
        check_egress_scheme(&Url::parse("http://127.0.0.1/").unwrap(), false).is_err(),
        "plain HTTP needs a local start"
    );
    assert!(check_egress_scheme(&Url::parse("https://example.com/").unwrap(), false).is_ok());
}

/// A name whose public address rebounded into loopback passes the request
/// precheck that only sees the URL, and is refused once the address is
/// resolved for egress.
#[tokio::test]
async fn a_rebound_only_address_passes_the_precheck_and_fails_egress() {
    let dl = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let _public = PublicAddressForTest::set(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST));
    let _rebound = PublicAddressForTest::rebound(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));

    let precheck = check_request("http://127.0.0.1:9/x", false, dl).await;
    let egress = resolve_and_validate_egress_host("127.0.0.1", 9, false, dl).await;
    let public_precheck = check_request("http://[::1]:9/x", false, dl).await;
    let public_egress = resolve_and_validate_egress_host("::1", 9, false, dl).await;

    assert!(precheck.is_ok(), "{precheck:?}");
    let err = egress.expect_err("a rebound address never reaches a socket");
    assert_eq!(err.code, "request_blocked");
    assert!(public_precheck.is_ok(), "{public_precheck:?}");
    assert!(public_egress.is_ok(), "{public_egress:?}");
}

#[test]
fn a_public_join_refuses_a_non_public_connected_address() {
    assert!(super::connected_address_refused("127.0.0.1", true).is_none());
    assert_eq!(
        super::connected_address_refused("127.0.0.1", false),
        Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
    );
    assert!(super::connected_address_refused("[::1]", false).is_some());
    assert!(super::connected_address_refused("169.254.169.254", false).is_some());
    assert!(super::connected_address_refused("93.184.216.34", false).is_none());
    assert!(super::connected_address_refused("not-an-address", false).is_none());
}

#[test]
fn plain_http_is_only_for_a_local_join_on_a_loopback_host() {
    for allowed in [
        "http://localhost/",
        "http://[::1]:8080/",
        "http://127.0.0.2:8080/",
        "http://app.localhost:8080/",
        "http://localhost.:8080/",
        "http://app.localhost.:8080/",
    ] {
        assert!(
            check_scheme(&Url::parse(allowed).unwrap(), true).is_ok(),
            "{allowed} is loopback"
        );
        assert!(
            check_scheme(&Url::parse(allowed).unwrap(), false).is_err(),
            "{allowed} needs a local start for plain HTTP"
        );
    }
    for url in ["http://evil-localhost.com/", "http://localhost.example/"] {
        assert!(
            check_scheme(&Url::parse(url).unwrap(), true).is_err(),
            "{url} is not loopback"
        );
    }
    assert!(check_scheme(&Url::parse("https://example.com/").unwrap(), false).is_ok());
}

#[test]
fn localhost_aliases_and_private_ip_starts_are_local() {
    for url in [
        "http://127.0.0.1:3000/",
        "http://localhost:3000/",
        "http://app.localhost./",
        "https://[::1]/",
        "https://10.0.0.7/",
    ] {
        assert!(started_locally(&Url::parse(url).unwrap()), "{url}");
    }
    assert!(!started_locally(
        &Url::parse("https://example.com/").unwrap()
    ));
}

#[test]
fn a_refused_hop_says_which_address_it_reached() {
    let err = check_address("evil.example", "10.0.0.7".parse().unwrap(), false).unwrap_err();
    assert_eq!(err.code, "discovery_failed");
    assert!(
        err.message.contains("non-public address 10.0.0.7"),
        "{err:?}"
    );
    let err = check_address("evil.example", "169.254.169.254".parse().unwrap(), true).unwrap_err();
    assert!(err.message.contains("link-local"), "{err:?}");
}

#[tokio::test]
async fn a_document_larger_than_the_limit_is_refused() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).await;
        let body = format!("{{\"padding\":\"{}\"}}", "x".repeat(BODY_LIMIT));
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(body.as_bytes()).await;
    });

    let target = target(&format!("http://127.0.0.1:{}/", port)).unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let err = fetch(target, deadline, &TrustOptions::default(), |_| Ok(()))
        .await
        .unwrap_err();
    assert_eq!(err.code, "discovery_failed");
    assert!(err.message.contains("larger than"), "{err:?}");
}

#[tokio::test]
async fn a_join_request_is_held_to_the_endpoint_rules() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    for (url, local) in [
        ("http://127.0.0.1:8080/steal", false),
        ("http://93.184.216.34/", false),
        ("https://10.0.0.1/", false),
        ("https://169.254.169.254/latest/meta-data", false),
        ("https://169.254.169.254/latest/meta-data", true),
        ("http://192.168.1.10/", true),
        ("not a url", false),
    ] {
        let err = check_request(url, local, deadline).await.unwrap_err();
        assert_eq!(err.code, "request_blocked", "{url}");
        assert!(err.message.contains("The join would request"), "{url}");
    }
    for (url, local) in [
        ("https://93.184.216.34/join", false),
        ("http://127.0.0.1:8080/after", true),
        ("https://10.0.0.1/", true),
        ("data:text/html,hi", false),
        ("blob:https://example.com/1", false),
    ] {
        assert_eq!(check_request(url, local, deadline).await, Ok(()), "{url}");
    }
}

#[tokio::test]
async fn a_join_websocket_is_held_to_the_endpoint_rules() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    for (url, local) in [
        ("ws://127.0.0.1:9222/devtools", false),
        ("wss://127.0.0.1:8080/ws", false),
        ("wss://[::1]/ws", false),
        ("wss://10.0.0.1/internal", false),
        ("ws://169.254.169.254/latest/meta-data", false),
        ("ws://169.254.169.254/latest/meta-data", true),
        ("wss://[fe80::1]/ws", false),
        ("wss://[fe80::1]/ws", true),
        ("wss://[fd00:ec2::254]/ws", false),
        ("wss://100.100.100.200/ws", true),
        ("ws://93.184.216.34/ws", false),
        ("not a url", false),
    ] {
        let err = check_websocket_request(url, local, deadline)
            .await
            .unwrap_err();
        assert_eq!(err.code, "request_blocked", "{url}");
        assert!(
            err.message.contains("The join would open a WebSocket"),
            "{url}"
        );
    }
    for (url, local) in [
        ("wss://93.184.216.34/socket", false),
        ("ws://127.0.0.1:8080/socket", true),
        ("wss://10.0.0.1/socket", true),
    ] {
        assert_eq!(
            check_websocket_request(url, local, deadline).await,
            Ok(()),
            "{url}"
        );
    }
}

#[tokio::test]
async fn a_refused_join_request_does_not_repeat_its_url() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    for (url, local) in [
        (
            "http://127.0.0.1:8080/steal/bc_secret?c=bc_secret#bc_secret",
            false,
        ),
        ("https://169.254.169.254/bc_secret?c=bc_secret", true),
        ("bc_secret not a url", false),
    ] {
        let err = check_request(url, local, deadline).await.unwrap_err();
        assert_eq!(err.code, "request_blocked", "{url}");
        assert!(!err.message.contains("bc_secret"), "{url}: {err:?}");
    }
    let err = check_websocket_request(
        "ws://user:bc_secret@127.0.0.1:9222/bc_secret?c=bc_secret#bc_secret",
        false,
        deadline,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "request_blocked");
    assert!(!err.message.contains("bc_secret"), "{err:?}");
    let err = check_connected_address(
        "https://example.com/bc_secret?c=bc_secret",
        "169.254.169.254",
    )
    .unwrap_err();
    assert!(!err.message.contains("bc_secret"), "{err:?}");
}

#[test]
fn a_direct_response_from_a_non_public_address_space_is_refused() {
    for space in ["Loopback", "Local", "Private"] {
        let err = check_address_space(space, false).unwrap_err();
        assert_eq!(err.code, "request_blocked", "{space}");
        assert_eq!(check_address_space(space, true), Ok(()), "{space}");
    }
    for space in ["Public", "Unknown", ""] {
        assert_eq!(check_address_space(space, false), Ok(()), "{space}");
    }
}

#[test]
fn a_response_from_a_metadata_address_is_refused() {
    for remote in ["169.254.169.254", "[fe80::1]", "100.100.100.200"] {
        let err = check_connected_address("https://example.com/", remote).unwrap_err();
        assert_eq!(err.code, "request_blocked", "{remote}");
    }
    for remote in ["93.184.216.34", "127.0.0.1", "10.0.0.5", "[::1]", ""] {
        assert_eq!(
            check_connected_address("https://example.com/", remote),
            Ok(()),
            "{remote}"
        );
    }
}
