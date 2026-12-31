use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

#[test]
fn page_error_message_carries_the_source_when_known() {
    let with_source = page_error_message(
        "Error: boom",
        Some("https://example.test/app.js"),
        Some(3),
        Some(7),
    );
    assert_eq!(with_source["type"], "page_error");
    assert_eq!(with_source["url"], "https://example.test/app.js");
    assert_eq!(
        (with_source["line"].as_i64(), with_source["column"].as_i64()),
        (Some(3), Some(7))
    );

    let without_source = page_error_message("Error: boom", None, None, None);
    assert!(without_source.get("url").is_none());
}

#[test]
fn screencast_config_uses_the_viewport_until_dimensions_are_set() {
    let defaults = ScreencastConfig::parse(None, None, None);
    assert_eq!(defaults, ScreencastConfig::default());
    assert_eq!((defaults.max_width, defaults.max_height), (None, None));

    assert_eq!(
        ScreencastConfig::parse(Some(" 30 "), Some(" 640 "), Some("360")),
        ScreencastConfig {
            quality: 30,
            max_width: Some(640),
            max_height: Some(360),
        }
    );

    // Zero, negative, non-numeric, and beyond CDP's signed limit.
    for invalid in ["0", "-100", "wide", "2147483648"] {
        assert_eq!(
            ScreencastConfig::parse(None, Some(invalid), Some(invalid)),
            defaults,
            "{invalid}"
        );
    }
}

#[test]
fn screencast_quality_clamps_numbers_and_ignores_typos() {
    for (raw, expected) in [
        ("-5", 0),
        ("0", 0),
        ("500", 100),
        ("high", ScreencastConfig::default().quality),
    ] {
        assert_eq!(
            ScreencastConfig::parse(Some(raw), None, None).quality,
            expected,
            "{raw}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn websocket_upgrade_refuses_every_foreign_origin_and_allows_same_origin() {
    use super::origin::invariant::{refused_origins, same_origin};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};

    let server = start_server().await;
    let port = server.port();

    for (origin, allowed) in refused_origins(port)
        .into_iter()
        .map(|origin| (origin, false))
        .chain([(same_origin(port), true)])
    {
        let mut request = format!("ws://127.0.0.1:{port}/")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        let result = tokio_tungstenite::connect_async(request).await;
        if allowed {
            result.expect("same origin connects");
        } else {
            assert!(
                matches!(result, Err(Error::Http(ref response)) if response.status() == 403),
                "{origin} must be refused with 403: {result:?}"
            );
        }
    }
    connect_client(port).await;

    server.shutdown().await;
}

/// The legacy entry point reads the id out of its payload; no id means the
/// writer never holds for an ack.
#[test]
fn test_seq_read_back_from_a_legacy_payload() {
    let frame = json!({"type": "frame", "seq": 7, "data": "abc"}).to_string();
    assert_eq!(seq_in_serialized_frame(&frame), Some(7));
    assert_eq!(
        seq_in_serialized_frame(&json!({"type": "frame"}).to_string()),
        None
    );
    assert_eq!(seq_in_serialized_frame("not json"), None);
}

type WsClient =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn start_server() -> StreamServer {
    StreamServer::start_without_client(0, "test".into(), true, Arc::new(IdleActivity::new()))
        .await
        .expect("server start")
        .0
}

async fn connect_client(port: u16) -> WsClient {
    connect_client_to(port, "/").await
}

async fn connect_client_to(port: u16, target: &str) -> WsClient {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}{}", port, target))
        .await
        .expect("client connect");
    ws
}

async fn read_message(ws: &mut WsClient, kind: &str) -> Value {
    loop {
        let msg = ws.next().await.expect("stream ended").expect("ws error");
        if let Message::Text(text) = msg {
            let parsed: Value = serde_json::from_str(&text).expect("valid json");
            if parsed["type"] == kind {
                return parsed;
            }
        }
    }
}

async fn next_message(ws: &mut WsClient, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), read_message(ws, kind))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
}

async fn next_frame(ws: &mut WsClient) -> Value {
    next_message(ws, "frame").await
}

async fn send_text(ws: &mut WsClient, text: &str) {
    ws.send(Message::Text(text.into())).await.expect("ws send");
}

/// A pong shows the reader has processed earlier config and ack messages.
async fn sync_reader(ws: &mut WsClient) {
    ws.send(Message::Ping(vec![1])).await.expect("send ping");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = ws.next().await.expect("stream ended").expect("ws error");
            if message == Message::Pong(vec![1]) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for pong");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_broadcast_tabs_caches_and_sends_the_full_payload_including_empty_lists() {
    let server = start_server().await;
    server
        .bind_cdp_session_and_broadcast_tabs(Some("unchanged".into()), &[])
        .await;
    server.broadcast_frame(r#"{"type":"frame","data":"unchanged"}"#);
    let mut ws = connect_client(server.port()).await;
    assert_eq!(next_frame(&mut ws).await["data"], "unchanged");
    let tabs = [json!({"tabId":"t1", "targetId":"ctx", "label":null,
            "title":"Page", "url":"https://example.test/", "type":"page", "active":true})];

    for expected in [&tabs[..], &[][..]] {
        server.broadcast_tabs(expected).await;
        let msg = next_message(&mut ws, "tabs").await;
        assert_eq!(msg["tabs"], json!(expected));
        assert!(msg["timestamp"].as_u64().is_some());
        assert_eq!(server.cached_tabs().await, expected);
    }
    assert_eq!(
        server.cdp_session_id.read().await.as_deref(),
        Some("unchanged")
    );
    let mut newcomer = connect_client(server.port()).await;
    assert_eq!(next_frame(&mut newcomer).await["data"], "unchanged");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_new_client_receives_latest_frame_only() {
    let server = start_server().await;

    server.broadcast_frame(r#"{"type":"frame","data":"stale"}"#);
    server.broadcast_frame(r#"{"type":"frame","data":"fresh"}"#);

    let mut ws = connect_client(server.port()).await;
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("data").and_then(|v| v.as_str()), Some("fresh"));

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn firefox_tab_switch_and_disconnect_clear_cached_frames() {
    let (ff, _events, _) = crate::native::bidi::session::tests::fake_session().await;
    let server = start_server().await;
    let live = FirefoxLive {
        bidi: ff.bidi.clone(),
        context: "ctx-old".into(),
        contexts: Default::default(),
        modifiers: Default::default(),
    };
    server.set_firefox_live(Some(live.clone())).await;
    server.broadcast_frame(r#"{"type":"frame","data":"old-tab"}"#);
    server.set_firefox_live(Some(live.clone())).await;
    let mut ws = connect_client(server.port()).await;
    assert_eq!(next_frame(&mut ws).await["data"], "old-tab");

    live.modifiers.lock().await.insert("ctx-old".into(), 8);
    server
        .set_firefox_live(Some(FirefoxLive {
            context: "ctx-new".into(),
            modifiers: Default::default(),
            ..live.clone()
        }))
        .await;
    let current = server.firefox_live.read().await.clone().unwrap();
    assert!(Arc::ptr_eq(&current.modifiers, &live.modifiers));
    assert_eq!(current.modifiers.lock().await.get("ctx-old"), Some(&8));
    next_message(&mut ws, "frame_clear").await;
    let mut newcomer = connect_client(server.port()).await;
    expect_no_frame(&mut newcomer, 200).await;
    server.broadcast_frame(r#"{"type":"frame","data":"new-tab"}"#);
    assert_eq!(next_frame(&mut newcomer).await["data"], "new-tab");

    server.set_firefox_live(None).await;
    next_message(&mut newcomer, "frame_clear").await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_session_rebind_does_not_seed_new_client_with_previous_frame() {
    let server = start_server().await;

    server
        .bind_cdp_session_and_broadcast_tabs(Some("S-OLD".to_string()), &[])
        .await;
    server.broadcast_frame(r#"{"type":"frame","data":"old-tab"}"#);
    server
        .bind_cdp_session_and_broadcast_tabs(Some("S-NEW".to_string()), &[])
        .await;

    let mut ws = connect_client(server.port()).await;
    expect_no_frame(&mut ws, 200).await;

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_viewport_rebind_does_not_seed_new_client_with_previous_frame() {
    let server = start_server().await;

    server.broadcast_frame(r#"{"type":"frame","data":"old-size"}"#);
    server.set_viewport(800, 600).await;

    let mut ws = connect_client(server.port()).await;
    expect_no_frame(&mut ws, 200).await;

    server.shutdown().await;
}

/// Guards the `StreamFrame` invariant: the id ack pacing waits on is the id
/// the client sees on the wire. No other test reads both, so offsetting one
/// of them is invisible to them and wedges ack pacing in production.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ack_of_the_wire_id_releases_the_next_frame() {
    let server = start_server().await;
    let meta = FrameMetadata::default();

    let mut ws = connect_client_to(server.port(), "/?pacing=ack").await;
    server.broadcast_screencast_frame("aaa", &meta);
    let first = next_frame(&mut ws).await;
    let wire_seq = first
        .get("seq")
        .and_then(|v| v.as_u64())
        .expect("frame carries an id");

    server.broadcast_screencast_frame("bbb", &meta);
    expect_no_frame(&mut ws, 200).await;

    ws.send(Message::Text(format!(
        r#"{{"type":"ack","seq":{}}}"#,
        wire_seq
    )))
    .await
    .expect("send ack");
    let second = next_frame(&mut ws).await;
    assert_eq!(second.get("data").and_then(|v| v.as_str()), Some("bbb"));

    server.shutdown().await;
}

/// Teardown must leave no per-connection task alive. The connection task and
/// its reader both hold a clone of the daemon activity clock, so its
/// reference count is a liveness probe that needs no reading.
///
/// Not reading is the point: reading un-parks a writer blocked in
/// `ws_tx.send()`, which then exits on its own and hides whether anything
/// owned it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_shutdown_leaves_no_connection_task_alive() {
    let idle = Arc::new(IdleActivity::new());
    let (server, _slot) =
        StreamServer::start_without_client(0, "t13".to_string(), true, idle.clone())
            .await
            .expect("server start");

    let connected_floor = Arc::strong_count(&idle);
    let _ws = connect_client(server.port()).await;

    // Park the writer: frames pile up and nothing is ever read.
    let big = "x".repeat(256 * 1024);
    for seq in 1..=20 {
        server.broadcast_frame(&format!(
            r#"{{"type":"frame","seq":{},"data":"{}"}}"#,
            seq, big
        ));
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        Arc::strong_count(&idle) > connected_floor,
        "a connected client should hold the activity clock"
    );

    let teardown = tokio::time::Instant::now();
    server.shutdown().await;
    let took = teardown.elapsed();
    assert!(
        took < std::time::Duration::from_secs(5),
        "teardown blocked {:?} on a client that is not reading",
        took
    );

    // Dropping the server releases its clone, so this test should be the
    // only holder left. Anything above one outlived teardown.
    drop(server);
    for _ in 0..100 {
        if Arc::strong_count(&idle) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        Arc::strong_count(&idle),
        1,
        "a per-connection task outlived shutdown and still holds the activity clock"
    );
}

/// The cached opening frame is charged against the cap like any other
/// delivery. Asserted on the gap between the first two frames, because a
/// rate averaged over seconds absorbs one mistimed frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_url_cap_charges_the_cached_opening_frame() {
    let server = start_server().await;

    server.broadcast_frame(r#"{"type":"frame","seq":1,"data":"seed"}"#);
    let mut ws = connect_client_to(server.port(), "/?maxFps=2").await;

    let seed = next_frame(&mut ws).await;
    assert_eq!(seed.get("seq").and_then(|v| v.as_u64()), Some(1));

    server.broadcast_frame(r#"{"type":"frame","seq":2,"data":"two"}"#);
    // 500ms cap: the next frame may not arrive inside 300ms of the seed.
    expect_no_frame(&mut ws, 300).await;
    let second = next_frame(&mut ws).await;
    assert_eq!(second.get("seq").and_then(|v| v.as_u64()), Some(2));

    server.shutdown().await;
}

/// A cap may not postpone a delivery that never happened, so a connection
/// with no cached frame gets its first frame immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cap_does_not_delay_the_first_frame_without_a_cache() {
    let server = start_server().await;

    let mut ws = connect_client_to(server.port(), "/?maxFps=1").await;
    // A live tab update arrives after the server finishes seeding this client.
    server.broadcast_tabs(&[]).await;
    next_message(&mut ws, "tabs").await;

    let sent_at = tokio::time::Instant::now();
    server.broadcast_frame(r#"{"type":"frame","seq":1,"data":"first"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(1));
    let waited = sent_at.elapsed();
    assert!(
        waited < std::time::Duration::from_millis(500),
        "first frame waited {:?} on a send that never happened",
        waited
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_max_fps_cap_skips_stale_frames() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    send_text(&mut ws, r#"{"type":"config","maxFps":1}"#).await;
    sync_reader(&mut ws).await;

    server.broadcast_frame(r#"{"type":"frame","data":"first"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("data").and_then(|v| v.as_str()), Some("first"));

    // Two frames inside one throttle window: the older one is skipped.
    server.broadcast_frame(r#"{"type":"frame","data":"skipped"}"#);
    server.broadcast_frame(r#"{"type":"frame","data":"latest"}"#);
    expect_no_frame(&mut ws, 300).await;
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("data").and_then(|v| v.as_str()), Some("latest"));

    server.shutdown().await;
}

async fn expect_no_frame(ws: &mut WsClient, ms: u64) {
    if let Ok(frame) =
        tokio::time::timeout(Duration::from_millis(ms), read_message(ws, "frame")).await
    {
        panic!("unexpected frame: {frame}");
    }
}

/// Ack pacing keeps one frame in flight, and frames produced while the
/// client owes an ack collapse to the newest. Without it latest-frame-wins
/// stops at the socket and a stalled client drains a stale backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ack_pacing_holds_one_frame_and_skips_to_newest() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    send_text(&mut ws, r#"{"type":"config","pacing":"ack"}"#).await;
    sync_reader(&mut ws).await;

    server.broadcast_frame(r#"{"type":"frame","seq":1,"data":"one"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(1));

    // Two more frames while frame 1 is unacknowledged: neither may be sent.
    server.broadcast_frame(r#"{"type":"frame","seq":2,"data":"two"}"#);
    server.broadcast_frame(r#"{"type":"frame","seq":3,"data":"three"}"#);
    expect_no_frame(&mut ws, 300).await;

    // Acknowledging releases exactly one frame, and it is the newest, not
    // the next in order.
    send_text(&mut ws, r#"{"type":"ack","seq":1}"#).await;
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(3));

    server.shutdown().await;
}

/// Ack pacing declared on the URL covers the opening frame. A `config`
/// message cannot: the cached frame is written before it arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_url_ack_pacing_covers_the_opening_frame() {
    let server = start_server().await;

    server.broadcast_frame(r#"{"type":"frame","seq":1,"data":"seed"}"#);
    let mut ws = connect_client_to(server.port(), "/?pacing=ack").await;

    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(1));

    // Nothing else may follow while the seed is unacknowledged.
    server.broadcast_frame(r#"{"type":"frame","seq":2,"data":"two"}"#);
    server.broadcast_frame(r#"{"type":"frame","seq":3,"data":"three"}"#);
    expect_no_frame(&mut ws, 300).await;

    send_text(&mut ws, r#"{"type":"ack","seq":1}"#).await;
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(3));

    server.shutdown().await;
}

/// A client that acks an id ahead of the stream must not wedge itself. The
/// watermark only moves forward, so a premature high ack would swallow every
/// later ack and the writer would wait on a notification that never comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ack_ahead_of_the_stream_does_not_wedge_the_writer() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    send_text(&mut ws, r#"{"type":"config","pacing":"ack"}"#).await;
    send_text(&mut ws, r#"{"type":"ack","seq":9999999}"#).await;
    sync_reader(&mut ws).await;

    // Delivery continues: each frame is covered by the watermark already
    // banked, so the writer never blocks on it.
    for (seq, data) in [(1, "one"), (2, "two"), (3, "three")] {
        server.broadcast_frame(&format!(
            r#"{{"type":"frame","seq":{},"data":"{}"}}"#,
            seq, data
        ));
        let frame = next_frame(&mut ws).await;
        assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(seq));
    }

    server.shutdown().await;
}

/// Returning to push pacing must release a frame that is still waiting on
/// an acknowledgement the client will now never send.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_leaving_ack_pacing_releases_the_held_frame() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    send_text(&mut ws, r#"{"type":"config","pacing":"ack"}"#).await;
    sync_reader(&mut ws).await;

    server.broadcast_frame(r#"{"type":"frame","seq":1,"data":"one"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(1));

    server.broadcast_frame(r#"{"type":"frame","seq":2,"data":"two"}"#);
    expect_no_frame(&mut ws, 200).await;

    send_text(&mut ws, r#"{"type":"config","pacing":"push"}"#).await;
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(2));

    server.shutdown().await;
}

/// Frame ids keep climbing across server restarts. A per-server counter
/// would restart at 1, and an ack pacing client that banked a higher id
/// would treat every later frame as stale and stop receiving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_frame_ids_survive_a_stream_server_restart() {
    let meta = FrameMetadata::default();

    let first = start_server().await;
    let mut ws = connect_client(first.port()).await;
    first.broadcast_screencast_frame("aaa", &meta);
    let before = next_frame(&mut ws)
        .await
        .get("seq")
        .and_then(|v| v.as_u64())
        .expect("frame carries an id");
    first.shutdown().await;

    let second = start_server().await;
    let mut ws2 = connect_client(second.port()).await;
    second.broadcast_screencast_frame("bbb", &meta);
    let after = next_frame(&mut ws2)
        .await
        .get("seq")
        .and_then(|v| v.as_u64())
        .expect("frame carries an id");

    assert!(
        after > before,
        "frame id went backwards across a restart: {} then {}",
        before,
        after
    );

    second.shutdown().await;
}

/// A config message must not deadlock the reader against its own watch
/// channel: a read guard held across `send_replace` silences the connection
/// from the first config message onward.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_repeated_config_messages_keep_the_connection_live() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    for msg in [
        r#"{"type":"config","maxFps":30}"#,
        r#"{"type":"config","pacing":"ack"}"#,
        r#"{"type":"config","pacing":"push"}"#,
        r#"{"type":"config","maxFps":0}"#,
    ] {
        send_text(&mut ws, msg).await;
    }
    sync_reader(&mut ws).await;

    server.broadcast_frame(r#"{"type":"frame","seq":9,"data":"live"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("seq").and_then(|v| v.as_u64()), Some(9));

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_uncapped_client_receives_consecutive_frames() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    // Timed, because asserting only that both frames arrive passes at any
    // rate: a 1 fps default still delivers two, a second apart.
    let started = tokio::time::Instant::now();
    server.broadcast_frame(r#"{"type":"frame","data":"one"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("data").and_then(|v| v.as_str()), Some("one"));

    server.broadcast_frame(r#"{"type":"frame","data":"two"}"#);
    let frame = next_frame(&mut ws).await;
    assert_eq!(frame.get("data").and_then(|v| v.as_str()), Some("two"));

    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "two frames took {:?}: delivery is being throttled, so the default is not uncapped",
        elapsed
    );

    server.shutdown().await;
}

/// Loosening a cap mid-stream takes effect immediately, rather than leaving
/// the writer asleep on the deadline the old, slower rate computed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_loosening_cap_midstream_takes_effect_immediately() {
    let server = start_server().await;

    let mut ws = connect_client(server.port()).await;
    send_text(&mut ws, r#"{"type":"config","maxFps":1}"#).await;
    sync_reader(&mut ws).await;

    // First frame is immediate and arms next_allowed = now + 1s (1 fps).
    server.broadcast_frame(r#"{"type":"frame","data":"a"}"#);
    assert_eq!(
        next_frame(&mut ws)
            .await
            .get("data")
            .and_then(|v| v.as_str()),
        Some("a")
    );

    server.broadcast_frame(r#"{"type":"frame","data":"b"}"#);
    expect_no_frame(&mut ws, 200).await;
    // A queued frame must not wait out the stale 1 fps deadline.
    send_text(&mut ws, r#"{"type":"config","maxFps":0}"#).await;
    let released = tokio::time::timeout(Duration::from_millis(500), read_message(&mut ws, "frame"))
        .await
        .expect("uncapped frame still waiting on the old deadline");
    assert_eq!(released["data"], "b");

    server.shutdown().await;
}
