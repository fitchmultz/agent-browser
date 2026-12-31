use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};

use super::super::assert_success;

mod hit_testing;
mod locators;
mod query;

/// Serves one static page for every request on an ephemeral loopback port.
async fn campaign_serve(body: &'static str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://127.0.0.1:{}/",
        listener.local_addr().unwrap().port()
    );
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (url, server)
}

async fn campaign_open(state: &mut DaemonState, url: &str) {
    assert_success(
        &execute_command(
            &json!({"id": "launch", "action": "launch", "headless": true}),
            state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "nav", "action": "navigate", "url": url}),
            state,
        )
        .await,
    );
}
