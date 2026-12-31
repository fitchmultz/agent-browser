use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};

struct CrossOriginClickFixture {
    parent_url: String,
    child_clicks: Arc<AtomicUsize>,
    forged_clicks: Arc<AtomicUsize>,
    parent_server: tokio::task::JoinHandle<()>,
    child_server: tokio::task::JoinHandle<()>,
}

impl Drop for CrossOriginClickFixture {
    fn drop(&mut self) {
        self.parent_server.abort();
        self.child_server.abort();
    }
}

/// A parent page with a same-origin frame and an embedded frame on another
/// port. Different ports are different origins, but 127.0.0.1 stays one site,
/// so Chrome keeps the second frame in the parent process and gives it no CDP
/// session of its own.
async fn cross_origin_click_fixture() -> CrossOriginClickFixture {
    let child_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let child_port = child_listener.local_addr().unwrap().port();
    let child_clicks = Arc::new(AtomicUsize::new(0));
    let forged_clicks = Arc::new(AtomicUsize::new(0));
    let child_hits = child_clicks.clone();
    let forged_hits = forged_clicks.clone();
    let child_server = tokio::spawn(async move {
        let plain = r#"<!doctype html><html lang="en"><head><title>Child</title>
<style>body { margin: 0 } #child-target { position: absolute; left: 16px; top: 16px; width: 200px; height: 80px }</style>
</head><body><button id="child-target" onclick="window.childClicks = (window.childClicks || 0) + 1; navigator.sendBeacon('/clicked')">Child action</button></body></html>"#;
        let forged = r#"<!doctype html><html lang="en"><head><title>Forged child</title>
<style>body { margin: 0 } #child-target { position: absolute; left: 16px; top: 16px; width: 200px; height: 80px }</style>
</head><body><button id="child-target" onclick="window.childClicks = (window.childClicks || 0) + 1; navigator.sendBeacon('/forged-clicked')">Forged action</button>
<script>
  const nativeStyle = window.getComputedStyle.bind(window);
  const w = window.innerWidth;
  const h = window.innerHeight;
  const fakeTop = {
    innerWidth: w,
    innerHeight: h,
    frameElement: null,
    document: document,
    getComputedStyle: () => ({ borderLeftWidth: '0', borderTopWidth: '0', paddingLeft: '0', paddingTop: '0', paddingRight: '0', paddingBottom: '0' }),
  };
  const fakeFrame = {
    getBoundingClientRect: () => ({ x: 0, y: 0, width: w, height: h }),
    offsetWidth: w,
    offsetHeight: h,
    clientWidth: w,
    clientHeight: h,
    ownerDocument: { defaultView: fakeTop },
  };
  Object.defineProperty(document, 'defaultView', {
    value: { innerWidth: w, innerHeight: h, frameElement: fakeFrame, parent: fakeTop, getComputedStyle: nativeStyle },
  });
</script>
</body></html>"#;
        loop {
            let (mut stream, _) = child_listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).await.unwrap_or(0);
            let request_line = String::from_utf8_lossy(&request[..read]);
            let response = if request_line.starts_with("POST /forged-clicked") {
                forged_hits.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else if request_line.starts_with("POST /clicked") {
                child_hits.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let body = if request_line.starts_with("GET /forge") {
                    forged
                } else {
                    plain
                };
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let parent_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let parent_port = parent_listener.local_addr().unwrap().port();
    let parent_url = format!("http://127.0.0.1:{parent_port}/");
    let parent_body = format!(
        r#"<!doctype html><html lang="en"><head><title>Parent</title>
<style>body {{ margin: 0 }} #parent-target {{ position: absolute; left: 16px; top: 16px; width: 240px; height: 120px }} iframe {{ position: absolute; border: 0 }} #frame {{ left: 320px; top: 260px; width: 400px; height: 300px }} #forged {{ left: 760px; top: 236px; width: 320px; height: 300px }}</style>
</head><body>
<button id="parent-target" onclick="window.parentClicks = (window.parentClicks || 0) + 1">Parent control</button>
<iframe id="frame" title="Payment" src="http://127.0.0.1:{child_port}/"></iframe>
<iframe id="forged" title="Forged" src="http://127.0.0.1:{child_port}/forge"></iframe>
<div style="height: 2000px"></div>
</body></html>"#
    );
    let parent_server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = parent_listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                parent_body.len(),
                parent_body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    CrossOriginClickFixture {
        parent_url,
        child_clicks,
        forged_clicks,
        parent_server,
        child_server,
    }
}

#[tokio::test]
#[ignore]
async fn e2e_click_ref_in_cross_origin_frame_lands_in_frame() {
    let fixture = cross_origin_click_fixture().await;
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(&json!({ "action": "launch", "headless": true }), &mut state).await,
    );
    assert_success(
        &execute_command(
            &json!({ "action": "navigate", "url": fixture.parent_url }),
            &mut state,
        )
        .await,
    );
    let snapshot = execute_command(&json!({ "action": "snapshot" }), &mut state).await;
    assert_success(&snapshot);
    assert!(
        state.iframe_sessions.is_empty(),
        "the fixture must keep the cross-origin frame in the parent process: {:?}",
        state.iframe_sessions
    );
    let reference = |name: &str| {
        get_data(&snapshot)["refs"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, entry)| entry["name"] == name)
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| panic!("ref '{}' must be in the snapshot", name))
    };

    // A scrolled page must still place the point in the frame: input and box
    // geometry are viewport-relative while the hit test reads document
    // coordinates.
    assert_success(
        &execute_command(
            &json!({ "action": "evaluate", "script": "window.scrollTo(0, 200); 'ok'" }),
            &mut state,
        )
        .await,
    );
    let click = execute_command(
        &json!({ "action": "click", "selector": format!("@{}", reference("Child action")) }),
        &mut state,
    )
    .await;
    assert_success(&click);
    let parent_clicks = execute_command(
        &json!({ "action": "evaluate", "script": "window.parentClicks || 0" }),
        &mut state,
    )
    .await;
    assert_success(&parent_clicks);
    assert_eq!(
        get_data(&parent_clicks)["result"],
        json!(0),
        "the click landed on the parent control: {}",
        serde_json::to_string(&click).unwrap_or_default()
    );
    let mut child_clicks = 0;
    for _ in 0..50 {
        child_clicks = fixture.child_clicks.load(Ordering::SeqCst);
        if child_clicks == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        child_clicks, 1,
        "the click must land on the ref inside the cross-origin frame: {click}"
    );
    assert_success(
        &execute_command(
            &json!({ "action": "evaluate", "script": "window.scrollTo(0, 0); 'ok'" }),
            &mut state,
        )
        .await,
    );
    let forged = execute_command(
        &json!({ "action": "click", "selector": format!("@{}", reference("Forged action")) }),
        &mut state,
    )
    .await;
    let parent_clicks = execute_command(
        &json!({ "action": "evaluate", "script": "window.parentClicks || 0" }),
        &mut state,
    )
    .await;
    assert_success(&parent_clicks);
    assert_eq!(
        get_data(&parent_clicks)["result"],
        json!(0),
        "a forged frame walk landed on the parent control: {}",
        serde_json::to_string(&forged).unwrap_or_default()
    );
    if forged["success"].as_bool() == Some(true) {
        let mut forged_clicks = 0;
        for _ in 0..50 {
            forged_clicks = fixture.forged_clicks.load(Ordering::SeqCst);
            if forged_clicks == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            forged_clicks, 1,
            "a successful click must land inside the forged frame: {forged}"
        );
    } else {
        assert!(
            forged["error"]
                .as_str()
                .unwrap_or_default()
                .contains("would land outside its frame"),
            "{forged}"
        );
    }
}

#[tokio::test]
#[ignore]
async fn e2e_click_ref_on_iframe_nested_in_frame_stays_in_frame() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.starts_with("GET /inner ") {
                    r#"<!doctype html><html lang="en"><head><title>Inner</title>
<style>body { margin: 0; height: 180px } #deep { position: absolute; left: 40px; top: 40px; width: 160px; height: 60px }</style>
</head><body onclick="top.frameClicks.inner++"><button id="deep" onclick="top.frameClicks.deep++">Deep action</button></body></html>"#
                } else if request.starts_with("GET /frame ") {
                    r#"<!doctype html><html lang="en"><head><title>Frame</title>
<style>body { margin: 0 } iframe { position: absolute; border: 0 } #inner { left: 30px; top: 60px; width: 300px; height: 180px }</style>
</head><body onclick="top.frameClicks.outer++"><iframe id="inner" title="Inner widget" src="/inner"></iframe></body></html>"#
                } else {
                    r#"<!doctype html><html lang="en"><head><title>Nested frames</title>
<script>window.frameClicks = { outer: 0, inner: 0, deep: 0 };</script>
<style>body { margin: 0 } iframe { position: absolute; border: 0 } #outer { left: 20px; top: 40px; width: 500px; height: 320px }</style>
</head><body><iframe id="outer" title="Outer widget" src="/frame"></iframe></body></html>"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(&json!({"action": "launch", "headless": true}), &mut state).await,
    );
    assert_success(&execute_command(&json!({"action": "navigate", "url": url}), &mut state).await);
    let snapshot = execute_command(&json!({"action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let reference = |name: &str| {
        get_data(&snapshot)["refs"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, entry)| entry["name"] == name)
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| {
                panic!(
                    "ref '{}' must be in the snapshot: {}",
                    name,
                    serde_json::to_string(&get_data(&snapshot)["refs"]).unwrap_or_default()
                )
            })
    };
    let inner = format!("@{}", reference("Inner widget"));
    let outer = format!("@{}", reference("Outer widget"));

    let hover = execute_command(&json!({"action": "hover", "selector": inner}), &mut state).await;
    assert_success(&hover);

    let click = execute_command(&json!({"action": "click", "selector": inner}), &mut state).await;
    assert_success(&click);
    let clicks = execute_command(
        &json!({"action": "evaluate", "script": "JSON.stringify(window.frameClicks)"}),
        &mut state,
    )
    .await;
    assert_success(&clicks);
    assert_eq!(
        get_data(&clicks)["result"],
        json!("{\"outer\":0,\"inner\":1,\"deep\":1}"),
        "a ref on the nested iframe must reach the frame it embeds: {click}"
    );

    let click = execute_command(&json!({"action": "click", "selector": outer}), &mut state).await;
    assert_eq!(
        click["success"], false,
        "a ref whose press point falls into a frame it does not own must be refused: {click}"
    );
    assert!(
        click["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not embed"),
        "unexpected error for a foreign nested frame: {click}"
    );
    let clicks = execute_command(
        &json!({"action": "evaluate", "script": "JSON.stringify(window.frameClicks)"}),
        &mut state,
    )
    .await;
    assert_success(&clicks);
    assert_eq!(
        get_data(&clicks)["result"],
        json!("{\"outer\":0,\"inner\":1,\"deep\":1}"),
        "a refused press must not reach any frame: {click}"
    );

    assert_success(&execute_command(&json!({"action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_click_ref_refuses_a_frame_covering_the_pressed_point() {
    let victim_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let victim_port = victim_listener.local_addr().unwrap().port();
    let victim_clicks = Arc::new(AtomicUsize::new(0));
    let victim_hits = victim_clicks.clone();
    let victim_server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = victim_listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).await.unwrap_or(0);
            let request_line = String::from_utf8_lossy(&request[..read]);
            let response = if request_line.starts_with("POST /victim-clicked") {
                victim_hits.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let body = r#"<!doctype html><html lang="en"><head><title>Statements</title>
</head><body><button id="pay" style="position:absolute;inset:0;width:100%;height:100%" onclick="navigator.sendBeacon('/victim-clicked')">Pay invoice</button></body></html>"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let page_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page_port = page_listener.local_addr().unwrap().port();
    let page_url = format!("http://127.0.0.1:{page_port}/");
    let link_clicks = Arc::new(AtomicUsize::new(0));
    let plain_clicks = Arc::new(AtomicUsize::new(0));
    let link_hits = link_clicks.clone();
    let plain_hits = plain_clicks.clone();
    let page_server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = page_listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).await.unwrap_or(0);
            let request_line = String::from_utf8_lossy(&request[..read]);
            let response = if request_line.starts_with("POST /link-clicked") {
                link_hits.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else if request_line.starts_with("POST /plain-clicked") {
                plain_hits.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let body = if request_line.starts_with("GET /frame ") {
                    format!(
                        r##"<!doctype html><html lang="en"><head><title>Frame</title>
<style>body {{ margin: 0; font: 20px/200px sans-serif }}
#victim {{ position: absolute; border: 0; left: -9999px; top: -9999px; width: 120px; height: 60px }}
</style></head><body>
<div style="position: absolute; left: 20px; top: 0; width: 200px">
<a id="link" aria-label="Approve payment" href="#" onclick="navigator.sendBeacon('/link-clicked'); return false">Approve the payment authorization for this</a>
</div>
<div style="position: absolute; left: 20px; top: 400px; width: 200px">
<a id="plain" aria-label="Plain link" href="#" onclick="navigator.sendBeacon('/plain-clicked'); return false">Plain link</a>
</div>
<iframe id="victim" title="Statements" src="http://127.0.0.1:{victim_port}/"></iframe>
<script>
  const link = document.getElementById('link');
  const widest = [...link.getClientRects()].reduce((a, b) => (a.width * a.height >= b.width * b.height ? a : b));
  const victim = document.getElementById('victim');
  victim.style.left = (widest.left + widest.width / 2 - 60) + 'px';
  victim.style.top = (widest.top + widest.height / 2 - 30) + 'px';
</script>
</body></html>"##
                    )
                } else {
                    r#"<!doctype html><html lang="en"><head><title>Attacker</title>
<style>body { margin: 0 }
#frame { position: absolute; left: 0; top: 0; width: 600px; height: 240px; border: 0 }
#covered { position: absolute; left: 20px; top: 320px }
#cover { position: absolute; left: 0; top: 300px; width: 240px; height: 70px; z-index: 5; background: rgba(0,0,0,0.05) }
</style></head><body>
<iframe id="frame" title="Attacker frame" src="/frame"></iframe>
<button id="covered">Covered action</button>
<div id="cover"></div>
</body></html>"#
                        .to_string()
                };
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let mut state = DaemonState::new();
    assert_success(
        &execute_command(&json!({"action": "launch", "headless": true}), &mut state).await,
    );
    assert_success(
        &execute_command(&json!({"action": "navigate", "url": page_url}), &mut state).await,
    );
    let snapshot = execute_command(&json!({"action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let reference = |name: &str| {
        get_data(&snapshot)["refs"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, entry)| entry["name"] == name)
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| {
                panic!(
                    "ref '{}' must be in the snapshot: {}",
                    name,
                    serde_json::to_string(&get_data(&snapshot)["refs"]).unwrap_or_default()
                )
            })
    };

    let click = execute_command(
        &json!({"action": "click", "selector": format!("@{}", reference("Approve payment"))}),
        &mut state,
    )
    .await;
    assert_eq!(
        click["success"], false,
        "a frame covering the pressed point must refuse the click: {click}"
    );
    assert!(
        click["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not embed"),
        "unexpected error for a frame covering the pressed point: {click}"
    );

    let click = execute_command(
        &json!({"action": "click", "selector": format!("@{}", reference("Covered action"))}),
        &mut state,
    )
    .await;
    assert_eq!(
        click["success"], false,
        "a covered ref must be refused: {click}"
    );
    assert!(
        click["error"]
            .as_str()
            .unwrap_or_default()
            .contains("covered by <div#cover>"),
        "unexpected covered-ref error: {click}"
    );

    let click = execute_command(
        &json!({"action": "click", "selector": format!("@{}", reference("Plain link"))}),
        &mut state,
    )
    .await;
    assert_success(&click);

    for _ in 0..50 {
        if link_clicks.load(Ordering::SeqCst) == 0
            && plain_clicks.load(Ordering::SeqCst) == 1
            && victim_clicks.load(Ordering::SeqCst) == 0
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        victim_clicks.load(Ordering::SeqCst),
        0,
        "a refused ref click must never reach the framed victim control"
    );
    assert_eq!(
        link_clicks.load(Ordering::SeqCst),
        0,
        "the covered multiline link must not be activated"
    );
    assert_eq!(
        plain_clicks.load(Ordering::SeqCst),
        1,
        "a link ref with nothing over its press point must still be clicked"
    );

    assert_success(&execute_command(&json!({"action": "close"}), &mut state).await);
    page_server.abort();
    victim_server.abort();
}
