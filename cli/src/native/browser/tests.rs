use super::*;

mod attach;
mod errors;
mod file_input;
mod frame_evaluation;
mod launch;
mod navigation;
mod tab_binding;
mod tab_recovery;

/// Build a `BrowserManager` backed by a dummy WebSocket server that
/// accepts the connection and then stays silent. Enough for the binding
/// logic, which never awaits a CDP response in these tests.
async fn test_manager(pages: Vec<PageInfo>) -> BrowserManager {
    use futures_util::StreamExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                while ws.next().await.is_some_and(|message| message.is_ok()) {}
            }
        }
    });
    let client = CdpClient::connect(&url).await.unwrap();
    test_manager_from(client, url, pages)
}

/// Wraps an already connected client in a `BrowserManager` for mock CDP
/// servers, which own their own socket handling.
fn test_manager_from(client: CdpClient, ws_url: String, pages: Vec<PageInfo>) -> BrowserManager {
    let mut manager = BrowserManager::for_test(client, ws_url);
    manager.pages = pages;
    manager.next_tab_id = 100;
    manager
}
