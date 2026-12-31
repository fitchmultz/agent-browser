use super::*;

use crate::poppy::PublicAddressForTest;

async fn send_request(port: u16, request: &str) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

async fn exchange(port: u16, request: &str) -> String {
    let mut stream = send_request(port, request).await;
    let mut response = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

fn test_guard() -> JoinGuard {
    JoinGuard::for_test("s1")
}

fn authorization(proxy: &PoppyProxy) -> String {
    let (user, pass) = proxy.credentials();
    format!(
        "Proxy-Authorization: Basic {}\r\n",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

fn listening_origin(host: &str) -> std::net::TcpListener {
    let listener = std::net::TcpListener::bind((host, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn assert_no_connection(listener: &std::net::TcpListener) {
    assert_eq!(
        listener
            .accept()
            .expect_err("an upstream socket was opened")
            .kind(),
        io::ErrorKind::WouldBlock
    );
}

fn connect_request(proxy: &PoppyProxy, origin: &std::net::TcpListener) -> String {
    let addr = origin.local_addr().unwrap();
    format!("CONNECT {addr} HTTP/1.1\r\n{}\r\n", authorization(proxy))
}

async fn open_tunnel(proxy: &PoppyProxy, request: &str) -> TcpStream {
    let mut stream = send_request(proxy.port(), request).await;
    let response = timeout(Duration::from_secs(5), read_head(&mut stream))
        .await
        .unwrap()
        .unwrap();
    let head = std::str::from_utf8(&response.head).unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    stream
}

async fn forward_http(proxy: &PoppyProxy, origin: &TcpListener, request: &str) -> (String, String) {
    let serve_once = async {
        let (mut stream, _) = origin.accept().await.unwrap();
        let mut seen = String::new();
        stream.read_to_string(&mut seen).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .unwrap();
        seen
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(exchange(proxy.port(), request), serve_once)
    })
    .await
    .unwrap()
}

async fn join_proxy(local: bool, guard: JoinGuard) -> PoppyProxy {
    let filter: Arc<RwLock<Option<DomainFilter>>> = Arc::new(RwLock::new(None));
    PoppyProxy::start(
        local,
        filter,
        guard,
        Instant::now() + Duration::from_secs(30),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_missing_or_wrong_secret_gets_407() {
    let proxy = join_proxy(false, test_guard()).await;
    let port = proxy.port();
    let missing = exchange(
        port,
        "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
    )
    .await;
    assert!(missing.starts_with("HTTP/1.1 407"), "{missing}");
    assert!(missing.contains("Proxy-Authenticate: Basic"), "{missing}");
    let wrong = exchange(
        port,
        "CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: Basic cG9wcHk6d3Jvbmc=\r\n\r\n",
    )
    .await;
    assert!(wrong.starts_with("HTTP/1.1 407"), "{wrong}");
}

#[tokio::test]
async fn a_loopback_address_is_refused_before_a_socket_opens() {
    let guard = test_guard();
    let proxy = join_proxy(false, guard.clone()).await;
    let origin = listening_origin("127.0.0.1");
    let response = exchange(proxy.port(), &connect_request(&proxy, &origin)).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(guard.blocked().is_some(), "the refusal fails the join");
    assert_no_connection(&origin);
}

#[tokio::test]
async fn a_link_local_address_is_refused_even_for_a_local_join() {
    let guard = test_guard();
    let proxy = join_proxy(true, guard.clone()).await;
    let head = format!(
        "CONNECT 169.254.169.254:80 HTTP/1.1\r\n{}\r\n",
        authorization(&proxy)
    );
    let response = exchange(proxy.port(), &head).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(guard.blocked().is_some());
}

#[tokio::test]
async fn a_rebound_address_is_refused_before_a_socket_opens() {
    let guard = test_guard();
    let proxy = join_proxy(false, guard.clone()).await;
    let origin = listening_origin("::1");
    let ip = origin.local_addr().unwrap().ip();
    let request = connect_request(&proxy, &origin);
    let _public = PublicAddressForTest::set(ip);
    drop(open_tunnel(&proxy, &request).await);
    drop(origin.accept().unwrap());

    {
        let _rebound = PublicAddressForTest::rebound(ip);
        let response = exchange(proxy.port(), &request).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(guard.blocked().is_some());
        assert_no_connection(&origin);
    }

    // A fresh proxy no longer under the failed join sees the restored override.
    let proxy = join_proxy(false, test_guard()).await;
    drop(open_tunnel(&proxy, &connect_request(&proxy, &origin)).await);
    drop(origin.accept().unwrap());
}

#[tokio::test]
async fn a_disallowed_domain_is_refused_without_failing_the_join() {
    let guard = test_guard();
    let filter = Arc::new(RwLock::new(Some(DomainFilter::new("example.com"))));
    let proxy = PoppyProxy::start(
        false,
        filter,
        guard.clone(),
        Instant::now() + Duration::from_secs(30),
    )
    .await
    .unwrap();
    let head = format!(
        "CONNECT telemetry.other.com:443 HTTP/1.1\r\n{}\r\n",
        authorization(&proxy)
    );
    let response = exchange(proxy.port(), &head).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(
        guard.blocked().is_none(),
        "Chrome's own traffic must not fail the join"
    );
}

#[tokio::test]
async fn plain_http_is_refused_for_a_public_join() {
    let guard = test_guard();
    let proxy = join_proxy(false, guard.clone()).await;
    let head = format!(
        "GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n{}\r\n",
        authorization(&proxy)
    );
    let response = exchange(proxy.port(), &head).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(guard.blocked().is_some());
}

#[tokio::test]
async fn a_local_http_request_is_forwarded_without_proxy_headers() {
    let proxy = join_proxy(true, test_guard()).await;
    let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = origin.local_addr().unwrap();
    let head = format!(
        "GET http://{addr}/hello?x=1 HTTP/1.1\r\nHost: spoofed.example\r\nProxy-Connection: keep-alive\r\n{}\r\n",
        authorization(&proxy)
    );
    let (response, seen) = forward_http(&proxy, &origin, &head).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("hello"), "{response}");

    assert!(
        seen.starts_with("GET /hello?x=1 HTTP/1.1\r\n"),
        "the request line is origin-form: {seen}"
    );
    let seen = seen.to_ascii_lowercase();
    assert!(
        seen.contains(&format!("host: {addr}\r\n")),
        "the Host header comes from the validated URL: {seen}"
    );
    assert!(seen.contains("\r\nconnection: close\r\n"), "{seen}");
    for forbidden in ["spoofed.example", "proxy-authorization", "proxy-connection"] {
        assert!(!seen.contains(forbidden), "{seen}");
    }
}

#[tokio::test]
async fn a_post_join_proxy_still_pins_addresses() {
    let guard = test_guard();
    let proxy = join_proxy(false, guard.clone()).await;
    proxy.switch_to_post_join(false).await;
    let origin = listening_origin("127.0.0.1");
    let response = exchange(proxy.port(), &connect_request(&proxy, &origin)).await;
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(
        guard.blocked().is_none(),
        "a post-join refusal has no join to fail"
    );
    assert_no_connection(&origin);
}

#[tokio::test]
async fn a_post_join_proxy_still_requires_the_secret() {
    let proxy = join_proxy(true, test_guard()).await;
    proxy.switch_to_post_join(true).await;
    let origin = listening_origin("127.0.0.1");
    let addr = origin.local_addr().unwrap();

    let missing = exchange(proxy.port(), &format!("CONNECT {addr} HTTP/1.1\r\n\r\n")).await;
    assert!(missing.starts_with("HTTP/1.1 407"), "{missing}");
    assert_no_connection(&origin);
    drop(open_tunnel(&proxy, &connect_request(&proxy, &origin)).await);
    drop(origin.accept().unwrap());
}

#[tokio::test]
async fn stopping_the_proxy_closes_an_open_tunnel() {
    let mut proxy = join_proxy(true, test_guard()).await;
    let origin = listening_origin("127.0.0.1");
    let mut stream = open_tunnel(&proxy, &connect_request(&proxy, &origin)).await;
    let _upstream = origin.accept().unwrap();

    proxy.stop();

    let mut buf = [0u8; 64];
    let closed = timeout(Duration::from_secs(2), stream.read(&mut buf)).await;
    assert!(
        matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
        "the tunnel is closed at once: {closed:?}"
    );
}

#[tokio::test]
async fn a_duplicate_authorization_header_is_refused() {
    let proxy = join_proxy(false, test_guard()).await;
    let head = format!(
        "CONNECT example.com:443 HTTP/1.1\r\n{}{}\r\n",
        authorization(&proxy),
        authorization(&proxy)
    );
    let response = exchange(proxy.port(), &head).await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
}

#[tokio::test]
async fn conflicting_framing_is_refused() {
    let proxy = join_proxy(true, test_guard()).await;
    let auth = authorization(&proxy);
    for (name, extra) in [
        (
            "conflicting content lengths",
            "Content-Length: 5\r\nContent-Length: 6\r\n",
        ),
        (
            "length and coding",
            "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
        ),
        ("invalid length", "Content-Length: 5x\r\n"),
        ("split coding", "Transfer-Encoding: gzip\r\n"),
        ("upgrade", "Upgrade: websocket\r\n"),
    ] {
        let head = format!(
            "POST http://127.0.0.1:9/x HTTP/1.1\r\nHost: 127.0.0.1:9\r\n{extra}{auth}\r\nHELLO"
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(
            response.starts_with("HTTP/1.1 400"),
            "{name} was accepted: {response}"
        );
    }
}

#[tokio::test]
async fn trailing_request_bytes_never_reach_the_origin() {
    let proxy = join_proxy(true, test_guard()).await;
    let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = origin.local_addr().unwrap().port();
    let head = format!(
            "POST http://127.0.0.1:{port}/upload HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 5\r\n{}\r\nHELLOGET /smuggled HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
            authorization(&proxy)
        );
    let (response, seen) = forward_http(&proxy, &origin, &head).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let (_, body) = seen.split_once("\r\n\r\n").unwrap();
    assert_eq!(body, "HELLO", "only the framed request body was forwarded");
}

#[test]
fn request_lines_are_parsed_strictly() {
    let parse = |line: &str| Request::parse(format!("{line}\r\nHost: a\r\n\r\n").as_bytes());
    assert!(parse("GET http://a.b/ HTTP/1.1").is_ok());
    assert!(parse("GET http://a.b/ HTTP/1.0").is_ok());
    for rejected in [
        "GET  http://a.b/ HTTP/1.1",
        "GET http://a.b/",
        "GET http://a.b/ HTTP/1.1 extra",
        "GET http://a.b/ HTTP/2",
        "GET http://a.b/ http/1.1",
    ] {
        assert!(parse(rejected).is_err(), "{rejected}");
    }
    assert!(Request::parse(b"GET http://a.b/ HTTP/1.1\r\n folded: x\r\n\r\n").is_err());
}

#[test]
fn authorities_and_paths_are_parsed_strictly() {
    assert_eq!(
        parse_authority("example.com:443"),
        Some(("example.com".to_string(), 443))
    );
    assert_eq!(parse_authority("[::1]:443"), Some(("::1".to_string(), 443)));
    for rejected in [
        "example.com",
        "example.com:0",
        "user@example.com:443",
        "example.com:443/path",
        "example.com:443?x",
        "example.com:443#f",
        "example.com:44 3",
        "::1:443",
        "[]:443",
        ":443",
        // A bracketed host has to be a literal IPv6 address.
        "[example.com]:443",
        "[::1]",
        "[::1]:0",
    ] {
        assert_eq!(parse_authority(rejected), None, "{rejected}");
    }
    assert_eq!(
        path_and_query(&Url::parse("http://a.b/c?d=1").unwrap()),
        "/c?d=1"
    );
    assert_eq!(path_and_query(&Url::parse("http://a.b").unwrap()), "/");
    assert_eq!(
        canonical_host(&Url::parse("http://[::1]:8080/a").unwrap()).as_deref(),
        Some("[::1]:8080")
    );
    assert_eq!(
        canonical_host(&Url::parse("http://[::1]/a").unwrap()).as_deref(),
        Some("[::1]")
    );
    assert_eq!(
        canonical_host(&Url::parse("http://example.com:8080/a").unwrap()).as_deref(),
        Some("example.com:8080")
    );
}
