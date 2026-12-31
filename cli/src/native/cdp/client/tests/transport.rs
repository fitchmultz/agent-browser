use super::*;
use base64::Engine;
use rustls::pki_types::CertificateDer;
use serde_json::json;
use std::io::Read;
use std::net::TcpListener as StdTcpListener;
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn close_releases_pending_and_rejects_all_write_paths() {
    let (listener, url) = bind_loopback_ws().await;
    let (commands_seen_tx, commands_seen_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _ = ws.next().await;
        let _ = ws.next().await;
        let _ = commands_seen_tx.send(());
        while ws.next().await.is_some() {}
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let inspect = client.inspect_handle();
    let command = {
        let client = client.clone();
        tokio::spawn(async move { client.send_command_no_params("Never.responds", None).await })
    };
    let raw_command = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send_command_typed_raw::<_, RawNodes>("Never.responds", &json!({}), None)
                .await
        })
    };

    commands_seen_rx.await.unwrap();
    assert_eq!(client.pending_len().await, 1);
    assert_eq!(client.raw_pending_len().await, 1);
    client.close().await;

    let command_error = tokio::time::timeout(Duration::from_secs(1), command)
        .await
        .expect("pending command should be released")
        .unwrap()
        .unwrap_err();
    assert_eq!(command_error, "CDP response channel closed");
    let raw_error = tokio::time::timeout(Duration::from_secs(1), raw_command)
        .await
        .expect("raw pending command should be released")
        .unwrap()
        .unwrap_err();
    assert_eq!(raw_error, "CDP response channel closed");
    assert_eq!(client.pending_len().await, 0);
    assert_eq!(client.raw_pending_len().await, 0);

    assert_eq!(
        client
            .send_command_no_params("Browser.getVersion", None)
            .await
            .unwrap_err(),
        CONNECTION_CLOSED_ERROR
    );
    assert_eq!(
        client
            .send_command_typed_raw::<_, RawNodes>("Browser.getVersion", &json!({}), None)
            .await
            .unwrap_err(),
        CONNECTION_CLOSED_ERROR
    );
    assert_eq!(
        client
            .send_command_no_wait("Browser.getVersion", None, None)
            .await
            .unwrap_err(),
        CONNECTION_CLOSED_ERROR
    );
    assert_eq!(
        client.send_raw("{}".to_string()).await.unwrap_err(),
        CONNECTION_CLOSED_ERROR
    );
    assert_eq!(
        inspect.send_raw("{}".to_string()).await.unwrap_err(),
        CONNECTION_CLOSED_ERROR
    );
    assert_eq!(client.raw_pending_len().await, 0);

    server.await.unwrap();
}

#[tokio::test]
async fn peer_close_notifies_current_and_late_subscribers() {
    let (listener, url) = bind_loopback_ws().await;
    let (client, mut peer) = tokio::join!(CdpClient::connect(&url), accept_ws(&listener));
    let client = client.unwrap();
    let mut closed = client.disconnect_signal();
    assert!(!*closed.borrow());
    peer.close(None).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), closed.wait_for(|&closed| closed))
        .await
        .expect("peer close should wake subscribers")
        .unwrap();
    assert!(!client.is_transport_open());
    let mut late = client.disconnect_signal();
    let wait = std::pin::pin!(late.wait_for(|&closed| closed));
    assert!(futures_util::poll!(wait).is_ready());
}

#[tokio::test]
async fn reader_eof_releases_raw_pending_commands() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _ = ws.next().await;
        // Drop the connection without answering the command.
        drop(ws);
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let command_client = client.clone();
    let command = tokio::spawn(async move {
        command_client
            .send_command_typed_raw::<_, RawNodes>("Never.responds", &json!({}), None)
            .await
    });

    let command_error = tokio::time::timeout(Duration::from_secs(1), command)
        .await
        .expect("reader EOF should release the raw command")
        .unwrap()
        .unwrap_err();
    assert_eq!(command_error, "CDP response channel closed");
    assert_eq!(client.raw_pending_len().await, 0);

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn cancelled_raw_command_leaves_no_pending_entry() {
    let (listener, url) = bind_loopback_ws().await;
    let (command_seen_tx, command_seen_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _ = ws.next().await;
        let _ = command_seen_tx.send(());
        while ws.next().await.is_some() {}
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let params = json!({});
    let mut command =
        Box::pin(client.send_command_typed_raw::<_, RawNodes>("Never.responds", &params, None));

    tokio::select! {
        _ = command_seen_rx => {}
        result = &mut command => panic!("raw command should not complete: {result:?}"),
    }
    assert_eq!(client.raw_pending_len().await, 1);

    // Drop the future mid-await, as an outer timeout would. The guard
    // clears the entry from a spawned task, so give it a moment to run.
    drop(command);
    tokio::time::timeout(Duration::from_secs(1), async {
        while client.raw_pending_len().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled raw command should leave no pending entry");
    assert_eq!(client.pending_len().await, 0);

    client.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn concurrent_close_sends_close_and_forces_tcp_eof_with_inspect_alive() {
    let (listener, url) = bind_loopback_ws().await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let close = tokio::time::timeout(Duration::from_secs(1), ws.next())
            .await
            .expect("server should receive close")
            .expect("stream should yield close")
            .expect("close frame should parse");
        assert!(matches!(close, Message::Close(_)));

        let mut byte = [0u8; 1];
        let count = tokio::time::timeout(Duration::from_secs(1), ws.get_mut().read(&mut byte))
            .await
            .expect("server should observe TCP shutdown")
            .expect("server TCP read should succeed");
        assert_eq!(count, 0);
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    let inspect = client.inspect_handle();
    let close_a = {
        let client = client.clone();
        tokio::spawn(async move { client.close().await })
    };
    let close_b = {
        let client = client.clone();
        tokio::spawn(async move { client.close().await })
    };

    tokio::time::timeout(Duration::from_secs(2), async {
        close_a.await.unwrap();
        close_b.await.unwrap();
        client.close().await;
    })
    .await
    .expect("concurrent close should be bounded");

    server.await.unwrap();
    drop(inspect);
}

#[tokio::test]
async fn close_is_bounded_when_the_sink_is_busy() {
    let (listener, url) = bind_loopback_ws().await;
    let (accepted_tx, accepted_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _ = accepted_tx.send(());
        while ws.next().await.is_some() {}
    });

    let client = Arc::new(CdpClient::connect(&url).await.unwrap());
    accepted_rx.await.unwrap();
    let sink_guard = client.ws_tx.lock().await;
    let close_client = client.clone();
    tokio::time::timeout(Duration::from_secs(1), async move {
        close_client.close().await;
    })
    .await
    .expect("close should not wait indefinitely for the sink");
    drop(sink_guard);
    server.await.unwrap();
}

#[tokio::test]
async fn rustls_close_forces_underlying_tcp_eof() {
    let server_config = crate::tls::test_support::server_config(
        crate::tls::test_support::LOCALHOST_CERT_DER,
        crate::tls::test_support::LOCALHOST_KEY_DER,
    );

    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let connection = rustls::ServerConnection::new(server_config).unwrap();
        let tls = rustls::StreamOwned::new(connection, stream);
        let mut ws = tokio_tungstenite::tungstenite::accept(tls).unwrap();
        assert!(matches!(ws.read().unwrap(), Message::Close(_)));

        let mut byte = [0u8; 1];
        let count = ws
            .get_mut()
            .get_mut()
            .read(&mut byte)
            .expect("server TCP read should succeed");
        assert_eq!(count, 0);
    });

    let certificate = CertificateDer::from(
        base64::engine::general_purpose::STANDARD
            .decode(crate::tls::test_support::LOCALHOST_CERT_DER)
            .unwrap(),
    );
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).unwrap();
    let client_config = Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let request = format!("wss://127.0.0.1:{port}")
        .into_client_request()
        .unwrap();
    let config = WebSocketConfig {
        max_message_size: None,
        max_frame_size: None,
        ..Default::default()
    };
    let client =
        CdpClient::connect_request(request, config, Some(Connector::Rustls(client_config)))
            .await
            .unwrap();

    client.close().await;
    server.join().unwrap();
}

#[tokio::test]
async fn wss_connect_honors_custom_ca_and_rejects_untrusted_and_hostname_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let localhost_ca = crate::tls::test_support::write_pem(
        dir.path(),
        "localhost-ca.pem",
        crate::tls::test_support::LOCALHOST_CERT_DER,
    );
    let wrong_host_ca = crate::tls::test_support::write_pem(
        dir.path(),
        "wrong-host-ca.pem",
        crate::tls::test_support::WRONG_HOST_CERT_DER,
    );

    let server_config = crate::tls::test_support::server_config(
        crate::tls::test_support::LOCALHOST_CERT_DER,
        crate::tls::test_support::LOCALHOST_KEY_DER,
    );
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let connection = rustls::ServerConnection::new(server_config.clone()).unwrap();
            let tls = rustls::StreamOwned::new(connection, stream);
            if let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(tls) {
                let _ = ws.read();
            }
        }
    });

    let url = format!("wss://127.0.0.1:{port}");
    let untrusted = crate::tls::TrustOptions::default();
    assert!(
        CdpClient::connect_with_headers_and_tls(&url, None, &untrusted)
            .await
            .is_err(),
        "wss connect should fail without custom CA"
    );

    let trusted = crate::tls::TrustOptions {
        ca_cert: Some(localhost_ca.to_string_lossy().into_owned()),
        ..crate::tls::TrustOptions::default()
    };
    let client = CdpClient::connect_with_headers_and_tls(&url, None, &trusted)
        .await
        .expect("wss connect should succeed with custom CA");
    client.close().await;
    server.join().unwrap();

    let wrong_config = crate::tls::test_support::server_config(
        crate::tls::test_support::WRONG_HOST_CERT_DER,
        crate::tls::test_support::WRONG_HOST_KEY_DER,
    );
    let wrong_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let wrong_port = wrong_listener.local_addr().unwrap().port();
    let wrong_server = std::thread::spawn(move || {
        if let Ok((stream, _)) = wrong_listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let connection = rustls::ServerConnection::new(wrong_config).unwrap();
            let tls = rustls::StreamOwned::new(connection, stream);
            let _ = tokio_tungstenite::tungstenite::accept(tls);
        }
    });

    let wrong_trust = crate::tls::TrustOptions {
        ca_cert: Some(wrong_host_ca.to_string_lossy().into_owned()),
        ..crate::tls::TrustOptions::default()
    };
    assert!(
        CdpClient::connect_with_headers_and_tls(
            &format!("wss://127.0.0.1:{wrong_port}"),
            None,
            &wrong_trust
        )
        .await
        .is_err(),
        "wss connect must reject hostname mismatch even with trusted CA"
    );
    wrong_server.join().unwrap();
}

#[test]
fn normalizes_only_root_websocket_queries() {
    for (input, expected) in [
        (
            "wss://browser.example?token=a%2Fb",
            "wss://browser.example/?token=a%2Fb",
        ),
        ("ws://[::1]:9222?token=test", "ws://[::1]:9222/?token=test"),
        (
            "wss://user:pass@browser.example?token=test",
            "wss://user:pass@browser.example/?token=test",
        ),
        ("wss://browser.example?", "wss://browser.example/?"),
        (
            "wss://browser.example/?token=a%2Fb",
            "wss://browser.example/?token=a%2Fb",
        ),
        (
            "wss://browser.example/cdp?token=a%2Fb",
            "wss://browser.example/cdp?token=a%2Fb",
        ),
    ] {
        assert_eq!(normalize_websocket_root_path(input), expected, "{input}");
    }
}

#[tokio::test]
async fn root_websocket_url_with_query_sends_slash_request_target() {
    let (listener, _) = bind_loopback_ws().await;
    let port = listener.local_addr().unwrap().port();
    let (path_tx, path_rx) = oneshot::channel();

    #[allow(clippy::result_large_err)]
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut path_tx = Some(path_tx);
        let _ = tokio_tungstenite::accept_hdr_async(
            stream,
            move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                  response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                if let Some(tx) = path_tx.take() {
                    let path = request
                        .uri()
                        .path_and_query()
                        .map(|value| value.as_str().to_string())
                        .unwrap_or_default();
                    let _ = tx.send(path);
                }
                Ok(response)
            },
        )
        .await
        .unwrap();
    });

    let url = format!("ws://127.0.0.1:{port}?token=a%2Fb&scope=browser%20test");
    let _client = CdpClient::connect(&url).await.unwrap();

    assert_eq!(path_rx.await.unwrap(), "/?token=a%2Fb&scope=browser%20test");
    server.await.unwrap();
}

#[tokio::test]
async fn loopback_gets_keepalive_and_drop_closes_the_transport() {
    let (listener, url) = bind_loopback_ws().await;
    let (client, mut peer) = tokio::join!(CdpClient::connect(&url), accept_ws(&listener));
    let client = client.unwrap();
    // A local port can be a tunnel to a remote browser.
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(WS_KEEPALIVE_INTERVAL_SECS + 1)).await;
    tokio::time::resume();
    let frame = tokio::time::timeout(Duration::from_secs(1), peer.next())
        .await
        .expect("loopback should receive a keepalive")
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Message::Ping(_)));

    let inspect = client.inspect_handle();
    let closed = client.disconnect_signal();
    drop(client);
    assert!(*closed.borrow());
    let mut byte = [0; 1];
    let count = tokio::time::timeout(Duration::from_secs(1), peer.get_mut().read(&mut byte))
        .await
        .expect("dropping the client should shut down the socket even with an inspect handle")
        .unwrap();
    assert_eq!(count, 0);
    drop(inspect);
}
