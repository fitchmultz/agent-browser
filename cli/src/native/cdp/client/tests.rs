use super::*;
use tokio::net::TcpListener;

mod events;
mod lifecycle;
mod protocol;
mod screenshot_gate;
mod transport;

type MockWsStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

#[derive(Debug, PartialEq, serde::Deserialize)]
struct RawNodes {
    nodes: Vec<u32>,
}

async fn bind_loopback_ws() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    (listener, url)
}

async fn accept_ws(listener: &TcpListener) -> MockWsStream {
    let (stream, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_async(stream).await.unwrap()
}

async fn next_json_command(ws: &mut MockWsStream) -> Value {
    let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
    serde_json::from_str(&text).unwrap()
}

async fn send_json(ws: &mut MockWsStream, payload: Value) {
    ws.send(Message::Text(payload.to_string())).await.unwrap();
}
