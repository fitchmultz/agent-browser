use super::*;
use crate::native::flow::{flow_of, http_client_with, run_http, PreparedRequest};
use serde_json::json;
use std::str::FromStr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A run deadline no test reaches.
fn far() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(60)
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn sock(s: &str) -> SocketAddr {
    SocketAddr::new(ip(s), 0)
}

#[test]
fn classifier_table() {
    let non_public = [
        "0.0.0.0",
        "0.1.2.3",
        "127.0.0.1",
        "127.255.0.1",
        "10.0.0.5",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "169.254.169.254",
        "169.254.0.1",
        "100.64.0.1",
        "100.127.255.255",
        "192.0.0.8",
        "192.0.2.1",
        "198.18.0.1",
        "198.19.255.255",
        "198.51.100.7",
        "203.0.113.9",
        "224.0.0.1",
        "239.255.255.250",
        "240.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "fc00::1",
        "fd12:3456::1",
        "fe80::1",
        "febf::1",
        "fec0::1",
        "ff02::1",
        "2001:db8::1",
        "::ffff:127.0.0.1",
        "::ffff:10.0.0.5",
        "::ffff:169.254.169.254",
        "::127.0.0.1",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "2002:7f00:1::1",
        "64:ff9b:1::1",
        "64:ff9b:1:ffff::808:808",
        "::ffff:0:127.0.0.1",
        "::ffff:0:10.0.0.5",
        "::ffff:0:169.254.169.254",
        "100::",
        "100::1",
        "2002:0a00:0001::",
    ];
    for s in non_public {
        assert!(is_non_public(ip(s)), "{s} should be non-public");
    }
    let public = [
        "1.1.1.1",
        "8.8.8.8",
        "93.184.216.34",
        "100.63.255.255",
        "100.128.0.1",
        "172.15.255.255",
        "172.32.0.1",
        "192.169.0.1",
        "198.17.255.255",
        "198.20.0.1",
        "223.255.255.255",
        "2606:4700::1111",
        "2001:4860:4860::8888",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
        "::ffff:0:8.8.8.8",
        "100:0:0:1::1",
        "101::1",
        "2002:0808:0808::1",
    ];
    for s in public {
        assert!(!is_non_public(ip(s)), "{s} should be public");
    }
}

#[test]
fn reach_follows_the_start_url() {
    for (url, reach) in [
        ("https://shop.example.com/", Reach::Public),
        ("https://8.8.8.8/", Reach::Public),
        ("http://localhost:3000/", Reach::Loopback),
        ("http://LOCALHOST./", Reach::Loopback),
        ("http://app.localhost:3000/", Reach::Loopback),
        ("http://127.0.0.1:8080/", Reach::Local),
        ("http://192.168.1.20/", Reach::Local),
        ("http://[::1]:3000/", Reach::Local),
        ("http://localhost.example.com/", Reach::Public),
        ("http://notlocalhost/", Reach::Public),
        ("not a url", Reach::Public),
    ] {
        assert_eq!(Reach::of_start(url), reach, "{url}");
    }
}

#[test]
fn admit_filters_addresses() {
    let r = admit(
        "a.test",
        vec![sock("10.0.0.5")],
        Reach::Public,
        is_non_public,
    );
    assert_eq!(
        r.unwrap_err().0,
        "a.test resolved to a non-public address (10.0.0.5); flow run does not send requests there"
    );
    let kept = admit(
        "a.test",
        vec![sock("127.0.0.1"), sock("93.184.216.34")],
        Reach::Public,
        is_non_public,
    )
    .unwrap();
    assert_eq!(kept, vec![sock("93.184.216.34")]);
    assert!(admit("a.test", vec![], Reach::Public, is_non_public).is_err());
    assert!(admit(
        "localhost",
        vec![sock("127.0.0.1")],
        Reach::Local,
        is_non_public
    )
    .is_ok());
    assert!(admit(
        "localhost",
        vec![sock("8.8.8.8")],
        Reach::Local,
        is_non_public
    )
    .is_err());
}

struct Fixed(Vec<SocketAddr>);
impl Resolve for Fixed {
    fn resolve(&self, _name: Name) -> Resolving {
        let addrs = self.0.clone();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

#[tokio::test]
async fn resolver_filters() {
    let name = || Name::from_str("a.test").unwrap();
    let rebound = ReachResolver {
        inner: Arc::new(Fixed(vec![sock("127.0.0.1")])),
        reach: Reach::Public,
        non_public: is_non_public,
        trusted: vec![],
        stand_ins: vec![],
        no_recorded_reach: false,
    };
    let err = match rebound.resolve(name()).await {
        Ok(_) => panic!("loopback must be refused"),
        Err(e) => e,
    };
    assert!(refusal_in(err.as_ref()).unwrap().contains("127.0.0.1"));
    let ok = ReachResolver {
        inner: Arc::new(Fixed(vec![sock("93.184.216.34")])),
        reach: Reach::Public,
        non_public: is_non_public,
        trusted: vec![],
        stand_ins: vec![],
        no_recorded_reach: false,
    };
    assert_eq!(ok.resolve(name()).await.unwrap().count(), 1);
}

// Test seam: 127.0.0.1 is the only address treated as public.
fn loopback_is_public(ip: IpAddr) -> bool {
    ip != IpAddr::from([127, 0, 0, 1]) && is_non_public(ip)
}

/// Binds an ephemeral loopback listener, builds `reply` from its port, and
/// counts incoming connections.
async fn serve_with(
    make_reply: impl FnOnce(u16) -> String,
) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let reply = make_reply(port);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    (port, hits)
}

async fn serve(reply: &str) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let reply = reply.to_string();
    serve_with(move |_| reply).await
}

fn request(url: &str) -> PreparedRequest {
    PreparedRequest {
        id: "r".into(),
        step: 1,
        method: "GET".into(),
        url: url.into(),
        headers: vec![],
        body: None,
        expect: Default::default(),
        write: false,
        parts: None,
        repeated_headers: vec![],
    }
}

fn client_for(
    start: &str,
    mapped: Vec<SocketAddr>,
    non_public: fn(IpAddr) -> bool,
) -> crate::native::flow::HttpClients {
    let flow = flow_of(json!({ "startUrl": start, "origin": "example.com" }));
    let resolver = ReachResolver {
        inner: Arc::new(Fixed(mapped)),
        reach: Reach::of_start(start),
        non_public,
        trusted: vec![],
        stand_ins: vec![],
        no_recorded_reach: false,
    };
    http_client_with(None, &flow, Arc::new(resolver), vec![]).unwrap()
}

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";

#[tokio::test]
async fn rebound_read_and_write_are_refused_before_connecting() {
    let (port, hits) = serve(OK).await;
    let client = client_for(
        "https://app.example.com/",
        vec![SocketAddr::new(ip("127.0.0.1"), port)],
        is_non_public,
    );

    let read = run_http(
        &client,
        &request(&format!("http://app.example.com:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(!read.ok);
    let reason = read.reason.unwrap();
    assert!(
        reason.contains("resolved to a non-public address (127.0.0.1)"),
        "{reason}"
    );
    assert!(!read.drift);
    assert_eq!(read.stop, Some(crate::native::flow::Stop::AddressRefused));

    // A rebound write is refused before connecting, not reported as unknown outcome.
    let mut write_req = request(&format!("http://app.example.com:{port}/"));
    write_req.method = "POST".into();
    write_req.write = true;
    write_req.body = Some("{}".into());
    let write = run_http(&client, &write_req, None, None, far()).await;
    let reason = write.reason.unwrap();
    assert!(reason.contains("non-public address"), "{reason}");
    assert_eq!(write.stop, Some(crate::native::flow::Stop::AddressRefused));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn redirect_to_a_name_that_resolves_to_loopback_is_refused() {
    // ok.example.com resolves to the test server, which the seam treats as
    // public; the redirect target resolves to ::1, which is not.
    let (port, hits) = serve_with(|port| {
        format!(
            "HTTP/1.1 302 Found\r\nlocation: http://evil.example.com:{port}/secret\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
    })
    .await;

    struct ByName(u16);
    impl Resolve for ByName {
        fn resolve(&self, name: Name) -> Resolving {
            let port = self.0;
            let addr = if name.as_str() == "evil.example.com" {
                SocketAddr::new(IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1]), port)
            } else {
                SocketAddr::new(IpAddr::from([127, 0, 0, 1]), port)
            };
            Box::pin(async move { Ok(Box::new(vec![addr].into_iter()) as Addrs) })
        }
    }
    let flow = flow_of(json!({ "startUrl": "https://ok.example.com/", "origin": "example.com" }));
    let resolver = ReachResolver {
        inner: Arc::new(ByName(port)),
        reach: Reach::Public,
        non_public: loopback_is_public,
        trusted: vec![],
        stand_ins: vec![],
        no_recorded_reach: false,
    };
    let client = http_client_with(None, &flow, Arc::new(resolver), vec![]).unwrap();
    let res = run_http(
        &client,
        &request(&format!("http://ok.example.com:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.ok);
    let reason = res.reason.unwrap();
    assert!(
        reason.contains("evil.example.com resolved to a non-public address (::1)"),
        "{reason}"
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only the first hop connected"
    );
}

#[tokio::test]
async fn loopback_flow_admits_loopback_and_refuses_public() {
    let (port, hits) = serve(OK).await;
    let client = client_for(
        "http://localhost:3000/",
        vec![SocketAddr::new(ip("127.0.0.1"), port)],
        is_non_public,
    );
    let res = run_http(
        &client,
        &request(&format!("http://localhost:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(
        !res.reason.unwrap_or_default().contains("resolved to"),
        "the resolver admitted loopback for a local flow"
    );
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    let public_client = client_for(
        "http://localhost:3000/",
        vec![sock("8.8.8.8")],
        is_non_public,
    );
    let res = run_http(
        &public_client,
        &request("http://localhost:1/"),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.ok);
    let reason = res.reason.unwrap();
    assert!(
        reason.contains("resolved to 8.8.8.8") && reason.contains("loopback"),
        "{reason}"
    );
}

fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
    }
}

#[test]
fn env_proxies_precedence_and_cgi_guard() {
    let p = env_proxies(env_of(&[
        ("HTTPS_PROXY", "http://User:pw@Proxy.Corp:3128"),
        ("all_proxy", "10.0.0.9:1080"),
    ]))
    .unwrap();
    let got: Vec<(bool, String)> = p.iter().map(|p| (p.for_https, p.url.to_string())).collect();
    assert_eq!(
        got,
        vec![
            (false, "http://10.0.0.9:1080/".to_string()),
            (true, "http://User:pw@proxy.corp:3128/".to_string()),
        ]
    );
    assert!(env_proxies(env_of(&[])).unwrap().is_empty());
    assert!(env_proxies(env_of(&[("HTTP_PROXY", "  ")]))
        .unwrap()
        .is_empty());
    assert!(env_proxies(env_of(&[("HTTP_PROXY", "http://[bad")])).is_err());

    // CGI httpoxy guard suppresses proxies when REQUEST_METHOD is present.
    assert!(env_proxies(env_of(&[
        ("REQUEST_METHOD", "GET"),
        ("HTTP_PROXY", "http://attacker:1"),
    ]))
    .unwrap()
    .is_empty());

    // First variable set wins even when empty (uppercase hides lowercase).
    let hosts = |pairs: &[(&str, &str)]| {
        env_proxies(env_of(pairs))
            .unwrap()
            .iter()
            .map(|p| (p.for_https, p.url.host_str().unwrap().to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        hosts(&[
            ("HTTP_PROXY", ""),
            ("http_proxy", "a.corp"),
            ("ALL_PROXY", "all.corp"),
        ]),
        vec![
            (false, "all.corp".to_string()),
            (true, "all.corp".to_string()),
        ]
    );
    assert_eq!(
        hosts(&[("HTTP_PROXY", "a.corp"), ("http_proxy", "b.corp")]),
        vec![(false, "a.corp".to_string())]
    );
    assert_eq!(
        hosts(&[("http_proxy", "b.corp")]),
        vec![(false, "b.corp".to_string())]
    );
}

#[test]
fn an_http_proxy_by_name_gets_a_stand_in_name() {
    let u = url::Url::parse("http://user:pw@Proxy.Corp:3128").unwrap();
    let (url, name) = stand_in_proxy(u, "p0-abc");
    assert_eq!(url.as_str(), "http://user:pw@p0-abc.proxy.invalid:3128/");
    assert_eq!(
        name,
        Some(ProxyName::StandIn(
            "p0-abc.proxy.invalid".to_string(),
            "proxy.corp".to_string()
        ))
    );
    let (same, name) = stand_in_proxy(url::Url::parse("http://127.0.0.1:7890").unwrap(), "t");
    assert_eq!(same.as_str(), "http://127.0.0.1:7890/");
    assert!(name.is_none());
    // https: the name stays for TLS, so the resolver trusts it.
    let (kept, name) = stand_in_proxy(url::Url::parse("https://proxy.corp:443").unwrap(), "t");
    assert_eq!(kept.host_str(), Some("proxy.corp"));
    assert_eq!(name, Some(ProxyName::Trusted("proxy.corp".to_string())));
    // Each run has its own stand-ins.
    let (_, a) = client_proxies(env_of(&[("HTTP_PROXY", "http://proxy.corp:1")]), None).unwrap();
    let (_, b) = client_proxies(env_of(&[("HTTP_PROXY", "http://proxy.corp:1")]), None).unwrap();
    assert_ne!(a.stand_ins[0].0, b.stand_ins[0].0);
    assert_eq!(a.stand_ins[0].1, "proxy.corp");
}

/// Answers every name with `addrs` and records the names asked for.
struct Asked(Vec<SocketAddr>, Arc<std::sync::Mutex<Vec<String>>>);

impl Resolve for Asked {
    fn resolve(&self, name: Name) -> Resolving {
        self.1.lock().unwrap().push(name.as_str().to_string());
        let addrs = self.0.clone();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

#[tokio::test]
async fn a_proxy_name_is_looked_up_only_when_a_request_uses_it() {
    let (port, hits) = serve(OK).await;
    let flow = flow_of(json!({ "startUrl": "http://127.0.0.1:3000/", "origin": "127.0.0.1" }));
    let proxy = format!("http://proxy.corp:{port}");
    let (proxies, names) = client_proxies(
        env_of(&[("HTTP_PROXY", proxy.as_str())]),
        reqwest::NoProxy::from_string("127.0.0.1"),
    )
    .unwrap();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let resolver = ReachResolver {
        inner: Arc::new(Asked(
            vec![SocketAddr::new(ip("127.0.0.1"), port)],
            asked.clone(),
        )),
        reach: Reach::Local,
        non_public: is_non_public,
        trusted: names.trusted,
        stand_ins: names.stand_ins,
        no_recorded_reach: false,
    };
    let client = http_client_with(None, &flow, Arc::new(resolver), proxies).unwrap();
    // NO_PROXY sends this one direct: the proxy's name is never asked.
    let res = run_http(
        &client,
        &request(&format!("http://127.0.0.1:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.reason.unwrap_or_default().contains("proxy"));
    assert!(
        asked.lock().unwrap().is_empty(),
        "{:?}",
        asked.lock().unwrap()
    );
    // A request through the proxy looks up the real name, unfiltered.
    let res = run_http(
        &client,
        &request("http://app.localhost/"),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.reason.unwrap_or_default().contains("resolved to"));
    assert_eq!(*asked.lock().unwrap(), vec!["proxy.corp".to_string()]);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A public flow's client with a proxy at a private address, built the
/// way `http_client` builds it.
fn proxied_client(
    proxy_env: &[(&str, &str)],
    no_proxy: &str,
    port: u16,
) -> crate::native::flow::HttpClients {
    let flow = flow_of(json!({ "startUrl": "https://app.example.com/", "origin": "example.com" }));
    let (proxies, names) =
        client_proxies(env_of(proxy_env), reqwest::NoProxy::from_string(no_proxy)).unwrap();
    // Every name resolves to loopback, which a public flow may not use.
    let resolver = ReachResolver {
        inner: Arc::new(Fixed(vec![SocketAddr::new(ip("127.0.0.1"), port)])),
        reach: Reach::Public,
        non_public: is_non_public,
        trusted: names.trusted,
        stand_ins: names.stand_ins,
        no_recorded_reach: false,
    };
    http_client_with(None, &flow, Arc::new(resolver), proxies).unwrap()
}

#[tokio::test]
async fn proxied_requests_trust_proxy_while_bypassed_and_same_named_targets_are_filtered() {
    let (port, hits) = serve(OK).await;
    let proxy = format!("http://proxy.corp:{port}");

    // Traffic sent through the configured proxy reaches its private address.
    let client = proxied_client(&[("HTTP_PROXY", proxy.as_str())], "", port);
    let res = run_http(
        &client,
        &request("http://app.example.com/"),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.reason.unwrap_or_default().contains("resolved to"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // A target bypassing the proxy via NO_PROXY is still filtered.
    let bypassed = proxied_client(&[("HTTP_PROXY", proxy.as_str())], "app.example.com", port);
    let res = run_http(
        &bypassed,
        &request(&format!("http://app.example.com:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    let reason = res.reason.unwrap_or_default();
    assert!(
        reason.contains("app.example.com resolved to a non-public address (127.0.0.1)"),
        "{reason}"
    );

    // Because http:// proxies use a stand-in, a direct request to the proxy's
    // own hostname is still filtered as an ordinary target.
    let same_name = format!("http://proxy.example.com:{port}");
    let direct_to_proxy = proxied_client(
        &[("HTTP_PROXY", same_name.as_str())],
        "proxy.example.com",
        port,
    );
    let res = run_http(
        &direct_to_proxy,
        &request(&format!("http://proxy.example.com:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(res
        .reason
        .unwrap_or_default()
        .contains("non-public address"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn no_proxy_bypasses_local_and_unreachable_proxies() {
    struct Offline;
    impl Resolve for Offline {
        fn resolve(&self, _: Name) -> Resolving {
            Box::pin(async { Err("DNS unavailable".into()) })
        }
    }

    let (port, hits) = serve(OK).await;
    let flow = flow_of(json!({ "startUrl": "http://127.0.0.1:3000/", "origin": "127.0.0.1" }));

    // IP-literal proxies with NO_PROXY=127.0.0.1 send direct traffic cleanly.
    let (proxies, names) = client_proxies(
        env_of(&[
            ("HTTPS_PROXY", "http://127.0.0.1:7890"),
            ("http_proxy", "http://127.0.0.1:7890"),
        ]),
        reqwest::NoProxy::from_string("127.0.0.1"),
    )
    .unwrap();
    let resolver = ReachResolver {
        inner: Arc::new(Fixed(vec![])),
        reach: Reach::Local,
        non_public: is_non_public,
        trusted: names.trusted,
        stand_ins: names.stand_ins,
        no_recorded_reach: false,
    };
    let client = http_client_with(None, &flow, Arc::new(resolver), proxies).unwrap();
    let res = run_http(
        &client,
        &request(&format!("http://127.0.0.1:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.reason.unwrap_or_default().contains("proxy"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // An unresolvable hostname proxy still allows NO_PROXY targets and fails
    // only the requests routed through it.
    let (proxies, names) = client_proxies(
        env_of(&[("HTTP_PROXY", "http://proxy.offvpn.invalid:3128")]),
        reqwest::NoProxy::from_string("127.0.0.1"),
    )
    .unwrap();
    let resolver = ReachResolver {
        inner: Arc::new(Offline),
        reach: Reach::Local,
        non_public: is_non_public,
        trusted: names.trusted,
        stand_ins: names.stand_ins,
        no_recorded_reach: false,
    };
    let client = http_client_with(None, &flow, Arc::new(resolver), proxies).unwrap();
    let res = run_http(
        &client,
        &request(&format!("http://127.0.0.1:{port}/")),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.reason.unwrap_or_default().contains("proxy"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

    let res = run_http(&client, &request("http://localhost:9/"), None, None, far()).await;
    let reason = res.reason.unwrap_or_default();
    assert!(
        reason.contains("could not resolve proxy proxy.offvpn.invalid: DNS unavailable"),
        "{reason}"
    );
    assert!(!res.drift);
}

#[test]
fn a_recording_is_local_only_at_addresses_the_name_resolves_to() {
    let r = |a: &[&str]| {
        a.iter()
            .map(|s| s.parse().unwrap())
            .collect::<Vec<SocketAddr>>()
    };
    let lo = [ip("127.0.0.1"), ip("::1")];
    assert!(local_recording(
        &r(&["127.0.0.1:3000", "[::1]:3000"]),
        3000,
        &lo
    ));
    assert!(local_recording(
        &r(&["10.0.0.4:443"]),
        443,
        &[ip("10.0.0.4")]
    ));
    // A proxy on loopback: the site's DNS answers 127.0.0.1, but the
    // browser recorded the proxy's port, not the URL's.
    assert!(!local_recording(&r(&["127.0.0.1:8080"]), 3000, &lo));
    // A proxy elsewhere records an address the name does not resolve to.
    assert!(!local_recording(
        &r(&["127.0.0.1:3000"]),
        3000,
        &[ip("10.0.0.4")]
    ));
    assert!(!local_recording(&r(&["10.9.9.9:3000"]), 3000, &lo));
    // A public address on either side, or nothing recorded, is not local.
    assert!(!local_recording(
        &r(&["93.184.216.34:443"]),
        443,
        &[ip("93.184.216.34")]
    ));
    assert!(!local_recording(
        &r(&["127.0.0.1:80"]),
        80,
        &[ip("127.0.0.1"), ip("93.184.216.34")]
    ));
    assert!(!local_recording(&[], 80, &lo));
    assert!(!local_recording(&r(&["127.0.0.1:80"]), 80, &[]));
}

#[tokio::test]
async fn a_name_counts_as_local_only_if_it_still_resolves_locally() {
    let lo = vec!["127.0.0.1:3000".parse().unwrap()];
    // localhost is local by its name, so the file needs no reach.
    assert_eq!(
        recorded_local_host("localhost", 3000, &lo).await,
        RecordedReach::Unknown
    );
    // A local IP literal resolves without DNS and confirms loopback reach.
    assert_eq!(
        recorded_local_host("127.0.0.1", 3000, &lo).await,
        RecordedReach::Local(Reach::Loopback)
    );
    // A public address reached through a local proxy does not resolve locally.
    assert_eq!(
        recorded_local_host("93.184.216.34", 3000, &lo).await,
        RecordedReach::Unknown
    );
}

#[test]
fn a_local_host_reached_through_a_proxy_says_why_it_is_not_local() {
    let at = |a: &str| vec![a.parse::<SocketAddr>().unwrap()];
    let lo = [ip("127.0.0.1")];
    match recorded_reach_of("lvh.me", 4719, &at("127.0.0.1:4720"), &lo) {
        RecordedReach::Unconfirmed(note) => {
            assert!(note.contains("127.0.0.1:4720"), "{note}");
            assert!(note.contains("connecting directly"), "{note}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        recorded_reach_of("lvh.me", 4719, &at("127.0.0.1:4719"), &lo),
        RecordedReach::Local(Reach::Loopback)
    );
    assert_eq!(
        recorded_reach_of("wiki.corp", 443, &at("10.0.0.4:443"), &[ip("10.0.0.4")]),
        RecordedReach::Local(Reach::Local)
    );
    // No direct connection recorded, or a proxy at a public address:
    // the note still says why.
    for recorded in [vec![], at("93.184.216.34:8080")] {
        match recorded_reach_of("lvh.me", 4719, &recorded, &lo) {
            RecordedReach::Unconfirmed(note) => {
                assert!(note.contains("connecting directly"), "{note}")
            }
            other => panic!("{other:?}"),
        }
    }
    // A name that resolves to a metadata address is never local.
    match recorded_reach_of(
        "meta.test",
        80,
        &at("169.254.169.254:80"),
        &[ip("169.254.169.254")],
    ) {
        RecordedReach::Unconfirmed(note) => assert!(note.contains("metadata"), "{note}"),
        other => panic!("{other:?}"),
    }
    // A public site through a local proxy is an ordinary public flow.
    assert_eq!(
        recorded_reach_of(
            "example.com",
            443,
            &at("127.0.0.1:8080"),
            &[ip("93.184.216.34")]
        ),
        RecordedReach::Unknown
    );
    // localhost is local by name.
    assert_eq!(
        recorded_reach_of("localhost", 3000, &at("127.0.0.1:8080"), &lo),
        RecordedReach::Unknown
    );
}

#[test]
fn the_recorded_reach_overrides_the_start_url() {
    let local = flow_of(json!({ "startUrl": "http://lvh.me:3000/", "reach": "local" }));
    assert_eq!(Reach::of_flow(&local), Reach::Local);
    let old = flow_of(json!({ "startUrl": "http://lvh.me:3000/" }));
    assert_eq!(Reach::of_flow(&old), Reach::Public);
    assert_eq!(
        serde_json::to_value(&local).unwrap()["reach"],
        json!("local")
    );
    assert!(serde_json::to_value(&old).unwrap().get("reach").is_none());
}

#[tokio::test]
async fn a_flow_recorded_against_a_name_resolving_to_loopback_runs() {
    let (port, hits) = serve(OK).await;
    let url = format!("http://lvh.me:{port}/");
    let client_for = |flow: &crate::native::flow::Flow| {
        let resolver = ReachResolver {
            inner: Arc::new(Fixed(vec![SocketAddr::new(ip("127.0.0.1"), port)])),
            reach: Reach::of_flow(flow),
            non_public: is_non_public,
            trusted: vec![],
            stand_ins: vec![],
            no_recorded_reach: flow.reach.is_none(),
        };
        http_client_with(None, flow, Arc::new(resolver), vec![]).unwrap()
    };
    let recorded_local = flow_of(json!({ "startUrl": url, "reach": "local" }));
    let res = run_http(
        &client_for(&recorded_local),
        &request(&url),
        None,
        None,
        far(),
    )
    .await;
    assert!(!res.reason.unwrap_or_default().contains("resolved to"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A flow recorded against a public address is still refused when
    // the name later resolves to loopback.
    let recorded_public = flow_of(json!({ "startUrl": url }));
    let res = run_http(
        &client_for(&recorded_public),
        &request(&url),
        None,
        None,
        far(),
    )
    .await;
    let reason = res.reason.unwrap_or_default();
    assert!(
        reason.contains("resolved to a non-public address"),
        "{reason}"
    );
    // A file without a recorded reach may predate it: the refusal says
    // how to record one.
    assert!(reason.contains(r#""reach": "local""#), "{reason}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn a_local_reach_never_admits_link_local_or_metadata_addresses() {
    for meta in [
        "169.254.169.254",
        "169.254.0.1",
        "fe80::1",
        "fd00:ec2::254",
        "100.100.100.200",
        "::ffff:169.254.169.254",
    ] {
        assert!(!Reach::Local.admits(ip(meta), is_non_public), "{meta}");
        assert!(!Reach::Loopback.admits(ip(meta), is_non_public), "{meta}");
        assert!(Reach::Local
            .refusal("a.test", ip(meta))
            .contains("metadata"));
    }
    assert!(Reach::Local.admits(ip("10.0.0.4"), is_non_public));
    assert!(Reach::Local.admits(ip("127.0.0.1"), is_non_public));
    // A flow recorded against this machine reaches only loopback.
    assert!(Reach::Loopback.admits(ip("127.0.0.1"), is_non_public));
    assert!(Reach::Loopback.admits(ip("::1"), is_non_public));
    assert!(Reach::Loopback.admits(ip("::ffff:127.0.0.1"), is_non_public));
    assert!(!Reach::Loopback.admits(ip("10.0.0.4"), is_non_public));
    assert!(!Reach::Loopback.admits(ip("93.184.216.34"), is_non_public));
    assert_eq!(
        serde_json::to_value(Reach::Loopback).unwrap(),
        json!("loopback")
    );
}

#[test]
fn a_link_local_literal_is_refused_before_the_resolver() {
    for start in [
        "http://169.254.169.254/latest/meta-data",
        "http://[fe80::1]/",
        "http://[fd00:ec2::254]/",
        "http://100.100.100.200/",
        "http://[::ffff:169.254.169.254]/",
    ] {
        let flow = flow_of(json!({ "startUrl": start }));
        let err = crate::native::flow::HostPolicy::of(&flow)
            .check(start)
            .unwrap_err();
        assert!(
            err.contains("link-local or cloud metadata"),
            "{start}: {err}"
        );
    }
    for start in [
        "http://10.0.0.5/",
        "http://127.0.0.1:3000/",
        "http://[::1]:3000/",
    ] {
        let flow = flow_of(json!({ "startUrl": start }));
        assert!(
            crate::native::flow::HostPolicy::of(&flow)
                .check(start)
                .is_ok(),
            "{start}"
        );
    }
}
