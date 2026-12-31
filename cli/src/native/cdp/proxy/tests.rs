use super::*;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// A CA and a server certificate for `cdp.proxy.test`, valid for ten
/// years and generated for these tests only.
const TEST_CA_DER: &str = "MIIBrTCCAVOgAwIBAgIUFWxbDTOg83sjZwAZG+RcJ4HuSYwwCgYIKoZIzj0EAwIwJDEiMCAGA1UEAwwZYWdlbnQtYnJvd3NlciBjZHAgdGVzdCBDQTAeFw0yNjEyMDcyMDUxNDRaFw0zNjEyMDQyMDUxNDRaMCQxIjAgBgNVBAMMGWFnZW50LWJyb3dzZXIgY2RwIHRlc3QgQ0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAR9NzjNYk6i663Pi3Sz364uzZUrI0YiGz38Co+5AHmu2tDvmlVqS0B3uJsRT4cOVUd2R2eQyy3MAYxuVSi+234co2MwYTAdBgNVHQ4EFgQUbqzSFHOOxRM6h4WEvaLyrgyB2l0wHwYDVR0jBBgwFoAUbqzSFHOOxRM6h4WEvaLyrgyB2l0wDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDSAAwRQIgSyAioxiVXn9PyLTcHcliwJUDXBaeTmHw7beZp7DdqggCIQCFz9SHxD6QzV8fTSpygABxqB8e6QajSUNxMdphTVnJJA==";
const TEST_SERVER_CERT_DER: &str = "MIIB4zCCAYigAwIBAgIUUn2qwWMi1IBtfN1C1NVpw70jGn0wCgYIKoZIzj0EAwIwJDEiMCAGA1UEAwwZYWdlbnQtYnJvd3NlciBjZHAgdGVzdCBDQTAeFw0yNjEyMDcyMDUxNDRaFw0zNjEyMDQyMDUxNDRaMBkxFzAVBgNVBAMMDmNkcC5wcm94eS50ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAErx9TZBtj372FyqlDpvwqjBMKTUiXGrNzTM6yZlNUaHIpXwqOEyrHTq/pjCT2QRJR/qaw5X+8Dyo1Yw/CzbPv+KOBojCBnzAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDATBgNVHSUEDDAKBggrBgEFBQcDATAqBgNVHREEIzAhgg5jZHAucHJveHkudGVzdIIJbG9jYWxob3N0hwR/AAABMB0GA1UdDgQWBBSRXeuv0o2ESna6nIiYeATbs5hdcDAfBgNVHSMEGDAWgBRurNIUc47FEzqHhYS9ovKuDIHaXTAKBggqhkjOPQQDAgNJADBGAiEA29nbkpLc5YlZuIOjOoKcR06iECpQhmGQFwP19LIPC/wCIQDYnjmyUJUk9NRPijHtur48oQ+QNYxeV3oaxmUST9WxDw==";
const TEST_SERVER_KEY_DER: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg5COE4FsqfN+QDsmRLA2TYtMxW/vVKsqIX/4W1uyKPaKhRANCAASvH1NkG2PfvYXKqUOm/CqMEwpNSJcas3NMzrJmU1RocilfCo4TKsdOr+mMJPZBElH+prDlf7wPKjVjD8LNs+/4";

fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    }
}

fn tunnel(target: &str, pairs: &[(&str, &str)]) -> Option<String> {
    tunnel_for(&Url::parse(target).unwrap(), &env_from(pairs))
        .unwrap()
        .map(|tunnel| tunnel.endpoint())
}

fn tunnel_error(target: &str, pairs: &[(&str, &str)]) -> String {
    match tunnel_for(&Url::parse(target).unwrap(), &env_from(pairs)) {
        Err(error) => error,
        Ok(Some(_)) => panic!("{target} should not be proxied"),
        Ok(None) => panic!("{target} should report a proxy error"),
    }
}

fn basic(user: &str, password: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
}

async fn connect_via_proxy(
    target: &str,
    var: &str,
    proxy_url: &str,
    connector: Option<Connector>,
) -> Result<WsStream, ConnectError> {
    let request = target.into_client_request().unwrap();
    connect_with(request, None, connector, &|name: &str| {
        (name == var).then(|| proxy_url.to_string())
    })
    .await
}

#[test]
fn proxy_selection_precedence_and_defaults() {
    let scheme_pairs = [
        ("HTTP_PROXY", "http://plain.corp:3128"),
        ("HTTPS_PROXY", "http://secure.corp:3128"),
    ];
    assert_eq!(
        tunnel("wss://cdp.example.com/ws", &scheme_pairs).as_deref(),
        Some("http://secure.corp:3128")
    );
    assert_eq!(
        tunnel("ws://cdp.example.com/ws", &scheme_pairs).as_deref(),
        Some("http://plain.corp:3128")
    );

    let all = [("ALL_PROXY", "http://all.corp:3128")];
    assert_eq!(
        tunnel("wss://cdp.example.com/ws", &all).as_deref(),
        Some("http://all.corp:3128")
    );
    assert_eq!(
        tunnel("ws://cdp.example.com/ws", &all).as_deref(),
        Some("http://all.corp:3128")
    );

    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[("https_proxy", "http://lower.corp:3128")]
        )
        .as_deref(),
        Some("http://lower.corp:3128")
    );
    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[
                ("HTTPS_PROXY", "http://upper.corp:3128"),
                ("https_proxy", "http://lower.corp:3128"),
            ],
        )
        .as_deref(),
        Some("http://upper.corp:3128")
    );
    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[
                ("HTTPS_PROXY", ""),
                ("https_proxy", "http://lower.corp:3128"),
            ],
        )
        .as_deref(),
        Some("http://lower.corp:3128")
    );
    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[("HTTPS_PROXY", "proxy.corp:3128")]
        )
        .as_deref(),
        Some("http://proxy.corp:3128")
    );
    // CGI requests must not trust proxy environment variables (httpoxy).
    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[
                ("REQUEST_METHOD", "GET"),
                ("HTTPS_PROXY", "http://secure.corp:3128"),
            ],
        ),
        None
    );
}

#[test]
fn an_ipv6_proxy_literal_is_dialled_and_reported_with_one_bracket_pair() {
    let pairs = [("HTTPS_PROXY", "http://proxyuser:s3cret@[::1]:8443")];
    let tunnel = tunnel_for(
        &Url::parse("wss://cdp.example.com/ws").unwrap(),
        &env_from(&pairs),
    )
    .unwrap()
    .unwrap();
    assert_eq!(tunnel.endpoint(), "http://[::1]:8443");
    assert_eq!(host_without_brackets(&tunnel.proxy).as_deref(), Some("::1"));
    assert!(!tunnel.endpoint().contains("[["));
    assert!(!tunnel.endpoint().contains("s3cret"));
}

#[test]
fn a_proxy_applies_to_every_endpoint_shape() {
    let secure = [("HTTPS_PROXY", "http://secure.corp:3128")];
    for input in [
        "wss://cdp.example.com/devtools/browser",
        "https://cdp.example.com:9222",
        "https://cdp.example.com",
    ] {
        assert!(applies_to_with(input, &env_from(&secure)), "{input}");
    }
    let plain = [("HTTP_PROXY", "http://plain.corp:3128")];
    for input in [
        "http://cdp.example.com:9222",
        "ws://cdp.example.com/devtools/browser",
    ] {
        assert!(applies_to_with(input, &env_from(&plain)), "{input}");
    }

    // Nothing to route: loopback, a bare port, another scheme, no variable.
    for input in [
        "https://localhost:9222",
        "https://127.0.0.1:9222",
        "wss://[::1]/devtools/browser",
        "wss://[::ffff:127.0.0.1]/devtools/browser",
        "9222",
        "firefox://9333",
        "not a url",
    ] {
        assert!(!applies_to_with(input, &env_from(&secure)), "{input}");
    }
    assert!(!applies_to_with("wss://cdp.example.com/ws", &env_from(&[])));

    // A proxy this module rejects still forbids a direct dial, while an
    // explicit NO_PROXY entry still allows one.
    let socks = [("HTTPS_PROXY", "socks5://proxy.corp:1080")];
    assert!(applies_to_with(
        "https://cdp.example.com:9222",
        &env_from(&socks)
    ));
    let bypassed = [
        ("HTTPS_PROXY", "socks5://proxy.corp:1080"),
        ("NO_PROXY", "cdp.example.com"),
    ];
    assert!(!applies_to_with(
        "https://cdp.example.com:9222",
        &env_from(&bypassed)
    ));
}

#[test]
fn an_http_request_takes_the_same_proxy_decision_as_the_attach() {
    let pairs = [("HTTPS_PROXY", "http://secure.corp:3128")];
    let discovery = Url::parse("https://cdp.example.com:9222/json/version").unwrap();
    let proxy = http_proxy(&discovery, &env_from(&pairs))
        .unwrap()
        .expect("https discovery is proxied");
    assert_eq!(proxy.as_str(), "http://secure.corp:3128/");
    let attach = tunnel_for(
        &Url::parse("wss://cdp.example.com:9222/devtools/browser").unwrap(),
        &env_from(&pairs),
    )
    .unwrap()
    .unwrap();
    assert_eq!(attach.endpoint(), "http://secure.corp:3128");

    for url in [
        "https://localhost:9222/json/version",
        "https://127.0.0.1:9222/json/version",
        "https://[::1]:9222/json/version",
    ] {
        let url = Url::parse(url).unwrap();
        assert!(
            http_proxy(&url, &env_from(&pairs)).unwrap().is_none(),
            "{url}"
        );
    }

    // NO_PROXY port rules and empty variables resolve as they do for the
    // attach, so discovery cannot disagree with the WebSocket.
    let by_port = [
        ("HTTPS_PROXY", "http://secure.corp:3128"),
        ("NO_PROXY", "cdp.example.com:9222"),
    ];
    assert!(http_proxy(&discovery, &env_from(&by_port))
        .unwrap()
        .is_none());
    let other_port = Url::parse("https://cdp.example.com:9443/json/version").unwrap();
    assert!(http_proxy(&other_port, &env_from(&by_port))
        .unwrap()
        .is_some());
    let empty = [("HTTPS_PROXY", ""), ("ALL_PROXY", "http://all.corp:3128")];
    assert_eq!(
        http_proxy(&discovery, &env_from(&empty))
            .unwrap()
            .unwrap()
            .as_str(),
        "http://all.corp:3128/"
    );

    // A proxy this module cannot tunnel through is an error, never a
    // request that leaves the proxy.
    let socks = [("HTTPS_PROXY", "socks5://proxyuser:s3cret@proxy.corp:1080")];
    let error = http_proxy(&discovery, &env_from(&socks)).unwrap_err();
    assert!(error.contains("SOCKS proxy"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
}

#[test]
fn no_proxy_matches_hosts_addresses_wildcards_and_fallback() {
    let host_pairs = [
        ("HTTPS_PROXY", "http://secure.corp:3128"),
        (
            "NO_PROXY",
            "kernel.sh, .internal.test, *.corp.test, Example.COM., other.test:9443",
        ),
    ];
    for target in [
        "wss://kernel.sh/ws",
        "wss://a.b.internal.test/ws",
        "wss://internal.test/ws",
        "wss://api.corp.test/ws",
        "wss://corp.test/ws",
        "wss://example.com/ws",
        "wss://example.com./ws",
        "wss://other.test:9443/ws",
    ] {
        assert_eq!(tunnel(target, &host_pairs), None, "{target}");
    }
    for target in [
        "wss://notkernel.sh/ws",
        "wss://kernel.sh.evil.test/ws",
        "wss://other.test/ws",
        "wss://other.test:9444/ws",
        "wss://example.org/ws",
    ] {
        assert_eq!(
            tunnel(target, &host_pairs).as_deref(),
            Some("http://secure.corp:3128"),
            "{target}"
        );
    }

    let addr_pairs = [
        ("HTTPS_PROXY", "http://secure.corp:3128"),
        ("NO_PROXY", "10.0.0.0/8, 192.168.1.7, [fd00::1], fd10::/16"),
    ];
    for target in [
        "wss://10.4.5.6/ws",
        "wss://192.168.1.7/ws",
        "wss://[fd00::1]/ws",
        "wss://[fd10:1::2]/ws",
    ] {
        assert_eq!(tunnel(target, &addr_pairs), None, "{target}");
    }
    for target in [
        "wss://11.4.5.6/ws",
        "wss://192.168.1.8/ws",
        "wss://[fd00::2]/ws",
    ] {
        assert_eq!(
            tunnel(target, &addr_pairs).as_deref(),
            Some("http://secure.corp:3128"),
            "{target}"
        );
    }

    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[
                ("HTTPS_PROXY", "http://secure.corp:3128"),
                ("NO_PROXY", "*")
            ],
        ),
        None
    );
    assert_eq!(
        tunnel(
            "wss://cdp.example.com/ws",
            &[
                ("HTTPS_PROXY", "http://secure.corp:3128"),
                ("no_proxy", "cdp.example.com"),
            ],
        ),
        None
    );
}

#[test]
fn loopback_endpoints_are_never_proxied() {
    let pairs = [("HTTPS_PROXY", "http://secure.corp:3128")];
    for target in [
        "wss://localhost:9222/devtools/browser",
        "wss://localhost.:9222/devtools/browser",
        "wss://app.localhost/devtools/browser",
        "wss://127.0.0.1:9222/devtools/browser",
        "wss://127.9.9.9:9222/devtools/browser",
        "wss://[::1]:9222/devtools/browser",
        "wss://[::ffff:127.0.0.1]:9222/devtools/browser",
    ] {
        assert_eq!(tunnel(target, &pairs), None, "{target}");
    }
}

#[test]
fn a_malformed_bracketed_no_proxy_entry_does_not_bypass_the_proxy() {
    let pairs = [
        ("HTTPS_PROXY", "http://secure.corp:3128"),
        (
            "NO_PROXY",
            "[fd00::9]junk, [fd00::9]:nope, [not-an-address], fd00::1, [fd00::2]:9443, plain.test:9443",
        ),
    ];
    // Every entry above is either malformed or names another port, so none
    // may widen the bypass to these endpoints.
    for (target, expected) in [
        ("wss://[fd00::9]/ws", Some("http://secure.corp:3128")),
        ("wss://[fd00::9]:9443/ws", Some("http://secure.corp:3128")),
        ("wss://[fd00::2]/ws", Some("http://secure.corp:3128")),
        ("wss://plain.test/ws", Some("http://secure.corp:3128")),
        // The valid entries still match exactly.
        ("wss://[fd00::2]:9443/ws", None),
        ("wss://plain.test:9443/ws", None),
        ("wss://[fd00::1]/ws", None),
    ] {
        assert_eq!(tunnel(target, &pairs).as_deref(), expected, "{target}");
    }
}

#[test]
fn rejected_proxy_urls_report_errors_without_leaking_credentials() {
    let cases: [(&str, &str, &[&str], &[&str]); 4] = [
        (
            "ALL_PROXY",
            "socks5://proxyuser:s3cret@proxy.corp:1080",
            &["SOCKS proxy", "ALL_PROXY"],
            &["s3cret", "proxyuser"],
        ),
        (
            "HTTPS_PROXY",
            "https://proxy.corp:3128",
            &["https:// proxy"],
            &[],
        ),
        (
            "HTTPS_PROXY",
            "http://proxyuser:s3cret@:3128",
            &["invalid proxy URL in HTTPS_PROXY"],
            &["s3cret"],
        ),
        (
            "HTTPS_PROXY",
            "file:///tmp/private-proxy",
            &["HTTPS_PROXY", "HTTP proxy URI"],
            &["private-proxy"],
        ),
    ];
    for (var, value, expected, redacted) in cases {
        let error = tunnel_error("wss://cdp.example.com/ws", &[(var, value)]);
        for needle in expected {
            assert!(error.contains(needle), "{value}: {error}");
        }
        for secret in redacted {
            assert!(!error.contains(secret), "{value}: {error}");
        }
    }
}

#[test]
fn every_accepted_proxy_url_is_an_http_uri() {
    for raw in [
        "proxy.example.com:3128",
        "http://user:pass@proxy.example.com:3128",
        "http://\u{fc}n\u{ef}code.example:3128",
        "http://[::1]:3128",
    ] {
        let proxy = parse_proxy_url(raw, "HTTPS_PROXY").unwrap();
        assert!(proxy.as_str().parse::<Uri>().is_ok(), "{raw}");
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_proxy_variable_fails_closed_as_a_routing_error() {
    use std::os::unix::ffi::OsStrExt;

    const CHILD: &str = "AGENT_BROWSER_TEST_NON_UTF8_PROXY";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::a_non_utf8_proxy_variable_fails_closed_as_a_routing_error");
        let invalid = std::ffi::OsStr::from_bytes(b"h\x80");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HTTP_PROXY", invalid)
            .env("HTTPS_PROXY", invalid)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }

    for target in ["wss://cdp.example.com/ws", "ws://cdp.example.com/ws"] {
        let Err(error) = tunnel_for(&Url::parse(target).unwrap(), &ProcessEnv) else {
            panic!("{target} must report the unreadable variable");
        };
        assert!(is_routing_error(&error), "{error}");
        assert!(error.contains("not valid UTF-8"), "{error}");
    }
}

#[test]
fn the_connect_request_carries_host_and_decoded_credentials() {
    let pairs = [(
        "HTTPS_PROXY",
        "http://proxyuser:s3cret%3Apw@proxy.corp:3128",
    )];
    let tunnel = tunnel_for(
        &Url::parse("wss://cdp.example.com/devtools/browser").unwrap(),
        &env_from(&pairs),
    )
    .unwrap()
    .unwrap();
    let request = tunnel.connect_request();
    assert!(
        request
            .starts_with("CONNECT cdp.example.com:443 HTTP/1.1\r\nHost: cdp.example.com:443\r\n"),
        "{request}"
    );
    let expected = format!(
        "Proxy-Authorization: Basic {}",
        basic("proxyuser", "s3cret:pw")
    );
    assert!(request.contains(&expected), "{request}");
    assert!(request.ends_with("\r\n\r\n"), "{request}");
}

#[test]
fn a_header_cannot_be_injected_through_the_target_host() {
    for target in [
        "wss://evil%0d%0aX-Injected:%201/cdp",
        "wss://a\r\nb/cdp",
        "wss://a b/cdp",
    ] {
        // The URL parser removes or rejects control characters, and the
        // authority guard rejects whatever still reaches it.
        let Ok(url) = Url::parse(target) else {
            continue;
        };
        let Some((host, port)) = target_endpoint(&url) else {
            continue;
        };
        assert!(
            authority_is_safe(&authority(&host, port)),
            "{target} produced an unsafe authority"
        );
    }
    assert_eq!(authority("2001:db8::1", 443), "[2001:db8::1]:443");
    assert_eq!(authority("cdp.example.com", 9222), "cdp.example.com:9222");
    assert!(authority_is_safe("cdp.example.com:9222"));
    assert!(!authority_is_safe("cdp.example.com\r\nX-Injected: 1"));
    assert!(!authority_is_safe("cdp.example.com:9222 extra"));
}

#[tokio::test]
async fn a_tunnel_target_with_a_header_break_is_rejected_before_connecting() {
    let tunnel = ProxyTunnel {
        proxy: Url::parse("http://127.0.0.1:1").unwrap(),
        authority: "evil.test:443\r\nX-Injected: 1".to_string(),
    };
    let error = tunnel.open().await.unwrap_err();
    assert!(error.contains("cannot"), "{error}");
}

#[test]
fn connect_response_status_is_classified_without_reporting_reason_phrases() {
    for (line, success, code, expected) in [
        (
            "HTTP/1.1 200 Connection established",
            true,
            Some(200),
            "HTTP 200",
        ),
        ("HTTP/1.0 204 No Content", true, Some(204), "HTTP 204"),
        ("HTTP/1.1 403 Forbidden", false, Some(403), "HTTP 403"),
        (
            "HTTP/1.1 407 Proxy Authentication Required",
            false,
            Some(407),
            "407 Proxy Authentication Required",
        ),
        ("not http", false, None, "malformed response"),
        ("HTTP/1.1 403 s3cret-token", false, Some(403), "HTTP 403"),
        (
            "HTTP/1.1 403 \u{1b}[31mevil\u{7}",
            false,
            Some(403),
            "HTTP 403",
        ),
        (
            "HTTP/1.1 502 Proxyuser:Passw0rd@internal",
            false,
            Some(502),
            "HTTP 502",
        ),
    ] {
        let response = ProxyResponse::parse(&format!("{line}\r\n\r\n"));
        assert_eq!(response.is_success(), success, "{line}");
        assert_eq!(response.code, code, "{line}");
        let described = response.describe();
        assert_eq!(described, expected, "{line}");
        assert!(!described.contains("s3cret"), "{line}");
        assert!(!described.contains('\u{1b}'), "{line}");
        assert!(!described.contains("Passw0rd"), "{line}");
    }
}

// A proxy that records what it was asked and tunnels to a fixed target.
struct MockProxy {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl MockProxy {
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for MockProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct EchoServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start an HTTP CONNECT proxy in front of `upstream`. It requires
/// `authorization` when given one, and answers `refusal` instead of
/// tunnelling when given one.
async fn mock_proxy(
    upstream: SocketAddr,
    authorization: Option<String>,
    refusal: Option<&'static str>,
) -> MockProxy {
    mock_proxy_bound("127.0.0.1:0", upstream, authorization, refusal).await
}

/// `mock_proxy`, listening on `bind` so a test can reach it over IPv6.
async fn mock_proxy_bound(
    bind: &str,
    upstream: SocketAddr,
    authorization: Option<String>,
    refusal: Option<&'static str>,
) -> MockProxy {
    let listener = TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                return;
            };
            let authorization = authorization.clone();
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while head_end(&head).is_none() {
                    let Ok(read) = client.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    head.extend_from_slice(&chunk[..read]);
                    if head.len() > MAX_RESPONSE_HEAD_BYTES {
                        return;
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                recorded.lock().unwrap().push(head.clone());
                if let Some(refusal) = refusal {
                    let _ = client
                        .write_all(format!("{refusal}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                        .await;
                    return;
                }
                if let Some(expected) = authorization {
                    if !head.contains(&format!("Proxy-Authorization: Basic {expected}")) {
                        let _ = client
                            .write_all(
                                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"cdp\"\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                }
                let Ok(mut server) = TcpStream::connect(upstream).await else {
                    let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    return;
                };
                let _ = client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    MockProxy { addr, seen, task }
}

/// Start a WebSocket server that echoes one message, over TLS when
/// `server_config` is given.
async fn echo_server(server_config: Option<Arc<rustls::ServerConfig>>) -> EchoServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Some(server_config) = server_config.clone() else {
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                        if let Some(Ok(Message::Text(text))) = ws.next().await {
                            let _ = ws.send(Message::Text(text)).await;
                        }
                    }
                });
                continue;
            };
            // The rustls acceptor is not a dependency of the binary, so
            // run the TLS server on its own thread with blocking rustls.
            std::thread::spawn(move || {
                let Ok(stream) = stream.into_std() else {
                    return;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let connection = rustls::ServerConnection::new(server_config).unwrap();
                let tls = rustls::StreamOwned::new(connection, stream);
                if let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(tls) {
                    if let Ok(Message::Text(text)) = ws.read() {
                        let _ = ws.send(Message::Text(text));
                    }
                }
            });
        }
    });
    EchoServer { addr, task }
}

async fn round_trip(stream: WsStream) -> String {
    let (mut sink, mut source) = stream.split();
    sink.send(Message::Text("ping".into())).await.unwrap();
    match tokio::time::timeout(Duration::from_secs(5), source.next())
        .await
        .expect("echo should arrive")
    {
        Some(Ok(Message::Text(text))) => text,
        other => panic!("expected a text echo, got {other:?}"),
    }
}

#[tokio::test]
async fn ws_connects_through_a_local_connect_proxy() {
    let target = echo_server(None).await;
    let proxy = mock_proxy(target.addr, None, None).await;
    let stream = connect_via_proxy(
        &format!(
            "ws://cdp.proxy.test:{}/devtools/browser",
            target.addr.port()
        ),
        "HTTP_PROXY",
        &format!("http://{}", proxy.addr),
        None,
    )
    .await
    .unwrap();
    assert_eq!(round_trip(stream).await, "ping");

    let seen = proxy.seen();
    let head = seen.first().expect("the proxy should see a CONNECT");
    assert!(
        head.starts_with(&format!(
            "CONNECT cdp.proxy.test:{} HTTP/1.1\r\n",
            target.addr.port()
        )),
        "{head}"
    );
    assert!(
        head.contains(&format!("Host: cdp.proxy.test:{}", target.addr.port())),
        "{head}"
    );
}

#[tokio::test]
async fn ws_connects_through_an_ipv6_connect_proxy() {
    let target = echo_server(None).await;
    let proxy = mock_proxy_bound("[::1]:0", target.addr, None, None).await;
    assert!(proxy.addr.is_ipv6(), "{}", proxy.addr);
    // `SocketAddr` keeps the brackets a proxy URL needs, so this is the
    // `http://[::1]:PORT` form that used to fail both the dial and the
    // error text.
    let stream = connect_via_proxy(
        &format!("ws://cdp.proxy.test:{}/cdp", target.addr.port()),
        "HTTP_PROXY",
        &format!("http://{}", proxy.addr),
        None,
    )
    .await
    .unwrap();
    assert_eq!(round_trip(stream).await, "ping");

    let seen = proxy.seen();
    let head = seen.first().expect("the proxy should see a CONNECT");
    assert!(
        head.starts_with(&format!(
            "CONNECT cdp.proxy.test:{} HTTP/1.1\r\n",
            target.addr.port()
        )),
        "{head}"
    );
}

#[tokio::test]
async fn wss_connects_through_a_local_connect_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let ca = crate::tls::test_support::write_pem(dir.path(), "cdp-test-ca.pem", TEST_CA_DER);
    let server_config =
        crate::tls::test_support::server_config(TEST_SERVER_CERT_DER, TEST_SERVER_KEY_DER);
    let target = echo_server(Some(server_config)).await;
    let proxy = mock_proxy(target.addr, None, None).await;
    let trust = crate::tls::TrustOptions {
        ca_cert: Some(ca.to_string_lossy().into_owned()),
        ..crate::tls::TrustOptions::default()
    };
    let connector = crate::tls::tungstenite_connector(&trust).unwrap();

    let stream = connect_via_proxy(
        &format!("wss://cdp.proxy.test:{}/cdp", target.addr.port()),
        "HTTPS_PROXY",
        &format!("http://{}", proxy.addr),
        connector,
    )
    .await
    .unwrap();
    assert_eq!(round_trip(stream).await, "ping");

    let seen = proxy.seen();
    let head = seen.first().expect("the proxy should see a CONNECT");
    assert!(
        head.starts_with(&format!(
            "CONNECT cdp.proxy.test:{} HTTP/1.1\r\n",
            target.addr.port()
        )),
        "{head}"
    );
}

#[tokio::test]
async fn a_proxied_connection_sends_proxy_authorization() {
    let target = echo_server(None).await;
    let expected = basic("proxyuser", "s3cret:pw");
    let proxy = mock_proxy(target.addr, Some(expected), None).await;
    let stream = connect_via_proxy(
        &format!("ws://cdp.proxy.test:{}/cdp", target.addr.port()),
        "HTTP_PROXY",
        &format!("http://proxyuser:s3cret%3Apw@{}", proxy.addr),
        None,
    )
    .await
    .unwrap();
    assert_eq!(round_trip(stream).await, "ping");
    assert!(!proxy.seen()[0].contains("s3cret%3Apw"));
}

#[tokio::test]
async fn a_proxy_that_requires_authentication_reports_it_without_credentials() {
    let target = echo_server(None).await;
    let proxy = mock_proxy(target.addr, Some(basic("proxyuser", "s3cret")), None).await;
    let error = connect_via_proxy(
        &format!("ws://cdp.proxy.test:{}/cdp", target.addr.port()),
        "HTTP_PROXY",
        &format!("http://{}", proxy.addr),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("requires authentication"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
}

#[tokio::test]
async fn a_refused_tunnel_reports_only_the_status_code() {
    let target = echo_server(None).await;
    let proxy = mock_proxy(target.addr, None, Some("HTTP/1.1 403 Forbidden by s3cret")).await;
    let error = connect_via_proxy(
        &format!("ws://cdp.proxy.test:{}/cdp", target.addr.port()),
        "HTTP_PROXY",
        &format!("http://proxyuser:s3cret@{}", proxy.addr),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("refused the tunnel"), "{error}");
    assert!(error.contains("HTTP 403"), "{error}");
    assert!(!error.contains("Forbidden"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
}

#[tokio::test]
async fn an_oversized_connect_response_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            // Never end the head, and keep writing past the bound.
            let _ = socket
                .write_all(&vec![b'x'; MAX_RESPONSE_HEAD_BYTES + 4096])
                .await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    let error = connect_via_proxy(
        "ws://cdp.proxy.test:80/cdp",
        "HTTP_PROXY",
        &format!("http://{addr}"),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    server.abort();
    assert!(error.contains("CONNECT response"), "{error}");
}
