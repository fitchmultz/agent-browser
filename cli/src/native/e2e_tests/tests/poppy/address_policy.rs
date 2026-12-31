use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

use super::super::super::{assert_error_code, assert_success, get_data};
use super::super::{http_response, read_http_request};
use super::{
    poppy_forbidden_target, poppy_site, run_poppy_join, run_poppy_join_with,
    run_poppy_join_with_options, PoppyJoinPage, PublicAddressForTest, POPPY_FORM,
};

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_endpoint_redirect_to_private_address() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let (origin, site) = poppy_site(
        "[::1]:0",
        PoppyJoinPage::Redirect(format!("{}/steal", target.origin)),
        format!("{}/after", target.origin),
    )
    .await;
    let resp = run_poppy_join(&origin).await;
    site.abort();
    target.server.abort();
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_form_redirect_to_private_address() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let (origin, site) = poppy_site(
        "[::1]:0",
        PoppyJoinPage::Html(POPPY_FORM.to_string()),
        format!("{}/after", target.origin),
    )
    .await;
    let resp = run_poppy_join(&origin).await;
    site.abort();
    target.server.abort();
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_private_subresources_on_the_endpoint() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let page = format!(
        r#"{POPPY_FORM}<img src="{0}/pixel"><iframe src="{0}/frame"></iframe>"#,
        target.origin
    );
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;
    let resp = run_poppy_join(&origin).await;
    site.abort();
    target.server.abort();
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_meta_refresh_to_private_address() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let page = format!(
        r#"<meta http-equiv="refresh" content="0.3;url={}/refresh">{POPPY_FORM}"#,
        target.origin
    );
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;
    let resp = run_poppy_join_with(&origin, "sleep 1; echo '{\"signed_in\":true}'").await;
    site.abort();
    target.server.abort();
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_holds_popups_to_the_address_rules() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let page = format!(
        "{POPPY_FORM}<script>window.open('{}/popup');</script>",
        target.origin
    );
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;
    let resp = run_poppy_join_with(&origin, "sleep 1; echo '{\"signed_in\":true}'").await;
    site.abort();
    target.server.abort();
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_disables_speculation_rules_across_html_svg_shadow_root_and_headers() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    // Owned Chrome starts with `net.network_prediction_options = 2` (verified
    // via CDP `Preload.enable` before navigation). Exercise every speculative
    // vector at once: Speculation-Rules HTTP header, inline prefetch/prerender,
    // semicolon-less numeric entities after abrupt comment close, SVG breakout
    // with quoted `>`, open and closed ShadowRoot insertion, and
    // `<link rel="preconnect">`. None may reach the forbidden origin, and the
    // join itself still completes cleanly.
    let page = format!(
        r#"<!doctype html><html><head>
        <link rel="preconnect" href="{t}/link-preconnect">
        </head><body>
        {POPPY_FORM}
        <script type="speculationrules">{{"prefetch":[{{"source":"list","urls":["{t}/inline-prefetch"]}}],"prerender":[{{"source":"list","urls":["{t}/inline-prerender"]}}]}}</script>
        <!--><script type="&#00000000000000000000115&#112&#101&#99&#117&#108&#97&#116&#105&#111&#110&#114&#117&#108&#101&#115">{{"prefetch":[{{"source":"list","urls":["{t}/encoded"]}}]}}</script>
        <svg><script><div><script data-x=">" type="speculationrules">{{"prefetch":[{{"source":"list","urls":["{t}/svg-breakout"]}}]}}</script>
        <div id="h1"></div><div id="h2"></div>
        <script>
          for (const [id, mode, fn] of [['h1','open','append'], ['h2','closed','replaceChildren']]) {{
            const r = document.getElementById(id).attachShadow({{mode}});
            const s = document.createElement('script');
            s.type = 'speculationrules';
            s.textContent = JSON.stringify({{prefetch:[{{source:'list',urls:['{t}/shadow-' + mode]}}]}});
            r[fn](s);
          }}
        </script>
        </body></html>"#,
        t = target.origin
    );
    let rules_json = json!({
        "prefetch": [{ "source": "list", "urls": [format!("{}/from-header", target.origin)] }],
        "prerender": [{ "source": "list", "urls": [format!("{}/prerender-header", target.origin)] }],
    })
    .to_string();
    let (origin, site) = poppy_site(
        "[::1]:0",
        PoppyJoinPage::HtmlWithSpeculationRules {
            html: page,
            rules_json,
        },
        "/done".to_string(),
    )
    .await;
    let resp = run_poppy_join_with(&origin, "sleep 1; echo '{\"signed_in\":true}'").await;
    site.abort();
    target.server.abort();
    assert_eq!(
        target.connections.load(Ordering::SeqCst),
        0,
        "no speculative request may ever reach the forbidden origin: {resp}"
    );
    assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
    assert_success(&resp);
    assert_eq!(get_data(&resp)["joined"], true, "{resp}");
    assert_eq!(get_data(&resp)["signed_in"], true, "{resp}");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_link_prefetch_and_prerender_to_forbidden_origin() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    // Both `<link rel="prefetch">` (page Fetch) and `<link rel="prerender">`
    // (NoStatePrefetch `other` target Fetch) must be blocked before opening a
    // connection to a forbidden origin.
    for rel in ["prefetch", "prerender"] {
        let target = poppy_forbidden_target().await;
        let page = format!(
            r#"{POPPY_FORM}<link rel="{rel}" href="{}/link-{rel}">"#,
            target.origin
        );
        let (origin, site) =
            poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;
        let resp = run_poppy_join_with(&origin, "sleep 1; echo '{\"signed_in\":true}'").await;
        site.abort();
        target.server.abort();
        assert_eq!(
            target.connections.load(Ordering::SeqCst),
            0,
            "link rel={rel} must not reach the forbidden origin: {resp}"
        );
        assert_eq!(target.requests.load(Ordering::SeqCst), 0, "{resp}");
        assert_error_code(&resp, "request_blocked");
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if rel == "prerender" {
            assert!(
                err.contains("tried to start a background prerender"),
                "expected Fetch-intercepted prerender block, got: {resp}"
            );
        } else {
            assert!(
                !err.contains("background prerender"),
                "expected address-guard block for prefetch, got: {resp}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_refuses_a_form_post_whose_host_rebinds_to_loopback() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let _rebound = PublicAddressForTest::rebound_only("127.0.0.1".parse().unwrap());
    // The form action names a host whose public address has rebound into
    // loopback. The request precheck only sees the URL, so the egress proxy is
    // what refuses it, before any socket opens.
    for scheme in ["http", "https"] {
        let target = poppy_forbidden_target().await;
        let port = target.origin.rsplit(':').next().unwrap().to_string();
        let form = format!(
            r#"<form method="post" action="{scheme}://127.0.0.1:{port}/collect"><input name="code" value="bc_e2e_code"></form>"#
        );
        let (origin, site) =
            poppy_site("[::1]:0", PoppyJoinPage::Html(form), "/done".to_string()).await;
        let resp = run_poppy_join(&origin).await;
        site.abort();
        target.server.abort();
        assert_eq!(
            target.connections.load(Ordering::SeqCst),
            0,
            "{scheme}: the rebound host was never connected to: {resp}"
        );
        assert_eq!(
            target.requests.load(Ordering::SeqCst),
            0,
            "{scheme}: {resp}"
        );
        assert_error_code(&resp, "request_blocked");
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !err.contains("bc_e2e_code"),
            "{scheme}: the refusal must not carry the code: {resp}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_refuses_an_endpoint_that_rebinds_to_loopback() {
    let _rebound = PublicAddressForTest::rebound("::1".parse().unwrap());
    let marker = tempfile::tempdir().unwrap();
    let ran = marker.path().join("ran");
    let page = format!("{POPPY_FORM}<script>fetch('/loaded')</script>");
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let origin = format!("http://{host}");
    let discovery = json!({
        "protocol_version": "1.0",
        "organization": { "domain": host },
        "web": { "browser_session_endpoint": format!("{origin}/join") },
    })
    .to_string();
    let loaded = Arc::new(AtomicUsize::new(0));
    let join_hits = Arc::new(AtomicUsize::new(0));
    let seen = loaded.clone();
    let joined = join_hits.clone();
    let site = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let request = read_http_request(&mut stream).await;
            if request.starts_with("GET /loaded ") {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            if request.starts_with("GET /join ") {
                joined.fetch_add(1, Ordering::SeqCst);
            }
            let response = if request.starts_with("GET /.well-known/poppy.json ") {
                http_response("200 OK", "Content-Type: application/json\r\n", &discovery)
            } else if request.starts_with("POST /join ") {
                http_response("302 Found", "Location: /done\r\n", "")
            } else {
                http_response("200 OK", "Content-Type: text/html\r\n", &page)
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    let authorizer = format!(
        "touch '{}'; echo '{{\"signed_in\":true}}'",
        ran.to_str().unwrap()
    );
    let resp = run_poppy_join_with(&origin, &authorizer).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    site.abort();
    assert_error_code(&resp, "request_blocked");
    assert!(!ran.exists(), "the authorizer ran: {resp}");
    assert_eq!(loaded.load(Ordering::SeqCst), 0, "the page loaded: {resp}");
    // The rebound address is refused before a socket opens, so the server never
    // receives the join page either.
    assert_eq!(
        join_hits.load(Ordering::SeqCst),
        0,
        "the join page was requested from the rebound server: {resp}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_websocket_to_loopback_and_link_local() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let ws_loopback = target.origin.replacen("http://", "ws://", 1);

    let page = format!("{POPPY_FORM}<script>new WebSocket('{ws_loopback}/ws');</script>");
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;
    let resp = run_poppy_join_with(&origin, "sleep 1; echo '{\"signed_in\":true}'").await;
    site.abort();
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");

    for ws_url in [
        "ws://169.254.169.254/latest/meta-data",
        "wss://10.0.0.1/internal",
    ] {
        let page = format!("{POPPY_FORM}<script>new WebSocket('{ws_url}');</script>");
        let (origin, site) =
            poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;
        let resp = run_poppy_join(&origin).await;
        site.abort();
        assert_error_code(&resp, "request_blocked");
    }

    target.server.abort();
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_websocket_from_popup() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let ws_loopback = target.origin.replacen("http://", "ws://", 1);

    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let origin = format!("http://{host}");
    let discovery = json!({
        "protocol_version": "1.0",
        "organization": { "domain": host },
        "web": { "browser_session_endpoint": format!("{origin}/join") },
    })
    .to_string();
    let join_html = format!("{POPPY_FORM}<script>window.open('/popup-ws');</script>");
    let popup_html = format!("<script>new WebSocket('{ws_loopback}/popup');</script>");
    let site = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let request = read_http_request(&mut stream).await;
            let response = if request.starts_with("GET /.well-known/poppy.json ") {
                http_response("200 OK", "Content-Type: application/json\r\n", &discovery)
            } else if request.starts_with("GET /join ") {
                http_response("200 OK", "Content-Type: text/html\r\n", &join_html)
            } else if request.starts_with("GET /popup-ws ") {
                http_response("200 OK", "Content-Type: text/html\r\n", &popup_html)
            } else if request.starts_with("POST /join ") {
                http_response("302 Found", "Location: /done\r\n", "")
            } else {
                http_response("200 OK", "Content-Type: text/html\r\n", "<p>joined</p>")
            };
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let resp = run_poppy_join_with(&origin, "sleep 1; echo '{\"signed_in\":true}'").await;
    site.abort();
    target.server.abort();
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}

#[cfg(unix)]
#[tokio::test]
#[ignore]
async fn e2e_poppy_join_blocks_websocket_with_allowed_domains() {
    let _public = PublicAddressForTest::set("::1".parse().unwrap());
    let target = poppy_forbidden_target().await;
    let ws_loopback = target.origin.replacen("http://", "ws://", 1);

    let page = format!("{POPPY_FORM}<script>new WebSocket('{ws_loopback}/ws');</script>");
    let (origin, site) =
        poppy_site("[::1]:0", PoppyJoinPage::Html(page), "/done".to_string()).await;

    // Even if --allowed-domains permits both the join host and 127.0.0.1,
    // the join address guard still blocks the loopback WebSocket.
    let resp = run_poppy_join_with_options(
        &origin,
        "sleep 1; echo '{\"signed_in\":true}'",
        Some(&["[::1]", "127.0.0.1"]),
    )
    .await;
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");

    // When --allowed-domains permits only the join host, the blocked WebSocket
    // still fails the join rather than succeeding silently.
    let resp = run_poppy_join_with_options(
        &origin,
        "sleep 1; echo '{\"signed_in\":true}'",
        Some(&["[::1]"]),
    )
    .await;
    site.abort();
    target.server.abort();
    assert_eq!(target.connections.load(Ordering::SeqCst), 0, "{resp}");
    assert_error_code(&resp, "request_blocked");
}
