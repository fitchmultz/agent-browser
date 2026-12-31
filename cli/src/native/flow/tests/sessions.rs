use super::*;
use crate::native::test_wire::{spawn_http, HttpReply};

fn denied(id: &str, tier: Tier, status: u16) -> TierResult {
    let req = PreparedRequest {
        expect: expect_of(json!({ "signature": signature(&json!({})), "strippedAuth": true })),
        ..prepared(id)
    };
    tier_result(
        &req,
        tier,
        Instant::now(),
        Err(Failure::stop(
            Stop::CredentialNotSendable,
            status,
            "x".into(),
        )),
    )
}

#[test]
fn a_401_on_a_request_recorded_with_credentials_falls_through() {
    let http = denied("s1r1", Tier::Http, 401);
    assert_eq!(http.stop, None);
    assert!(http.drift);
    let page = denied("s1r1", Tier::Page, 403);
    assert_eq!(page.stop, None);
    let replay = denied("s1r1", Tier::Replay, 401);
    assert_eq!(replay.stop, Some(Stop::CredentialNotSendable));
    // Without stripped credentials the first 401 still stops the run.
    let req = prepared("s1r1");
    let plain = tier_result(
        &req,
        Tier::Http,
        Instant::now(),
        Err(Failure::stop(Stop::AuthExpired, 401, "x".into())),
    );
    assert_eq!(plain.stop, Some(Stop::AuthExpired));
    // When no way gets through, the run reports that the credential cannot be sent.
    let all = vec![
        denied("s1r1", Tier::Http, 401),
        denied("s1r1", Tier::Page, 403),
    ];
    assert!(denied_everywhere(&all).is_some());
    let recovered = vec![
        denied("s1r1", Tier::Http, 401),
        attempt(
            "s1r1",
            Tier::Page,
            Ok((200, r#"{"data":[{"id":1}]}"#.to_string())),
        ),
    ];
    assert!(denied_everywhere(&recovered).is_none());
}

#[test]
fn a_denied_request_that_needed_a_stripped_credential_is_not_an_expired_session() {
    let mut req = prepared("s1r1");
    for status in [401, 403] {
        let f = check_response(&req, status, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::AuthExpired), "{status}");
    }
    req.expect.stripped_auth = true;
    for status in [401, 403] {
        let f = check_response(&req, status, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::CredentialNotSendable), "{status}");
    }
    assert_eq!(
        Stop::CredentialNotSendable.code(),
        "credential_not_sendable"
    );
    // Other statuses are judged the same either way.
    let f = check_response(&req, 429, "{}").unwrap_err();
    assert_eq!(f.stop, Some(Stop::RateLimited));
}

#[test]
fn a_denied_request_with_a_recorded_signature_is_not_an_expired_session() {
    let mut req = prepared("s1r1");
    req.headers
        .push(("X-Ts".to_string(), "1730000000".to_string()));
    req.headers.push((
        "X-Sig".to_string(),
        "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43".to_string(),
    ));
    for status in [401, 403] {
        let f = check_response(&req, status, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::RequestSigned), "{status}");
        assert!(
            f.reason.contains("X-Ts") && f.reason.contains("X-Sig"),
            "{}",
            f.reason
        );
    }
    assert_eq!(Stop::RequestSigned.code(), "request_signed");
    // A credential the file cannot hold is the more basic problem.
    req.expect.stripped_auth = true;
    let f = check_response(&req, 401, "{}").unwrap_err();
    assert_eq!(f.stop, Some(Stop::CredentialNotSendable));
    // Ordinary headers, including ones that only contain these letters, are not signatures.
    let mut plain = prepared("s1r1");
    plain
        .headers
        .push(("Accepts-Language".to_string(), "en".to_string()));
    plain
        .headers
        .push(("X-Requested-With".to_string(), "fetch".to_string()));
    let f = check_response(&plain, 401, "{}").unwrap_err();
    assert_eq!(f.stop, Some(Stop::AuthExpired));
    // A signature header does not change how other statuses are judged.
    assert!(check_response(&req, 200, r#"{"data":[{"id":1}]}"#).is_ok());
}

#[test]
fn a_header_named_like_a_signature_needs_a_value_that_looks_per_request() {
    let sig = "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43";
    let names = |pairs: &[(&str, &str)]| {
        let headers: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        signature_headers(&headers)
    };
    // Per-request values.
    for (name, value) in [
        ("X-Ts", "1730000000"),
        ("x_timestamp", "1730000000123"),
        ("XSig", sig),
        ("HMACSignature", sig),
        ("X-Request-Nonce", sig),
        ("x-hmac", "aGVsbG8gd29ybGQgdGhpcyBpcyBhIHNpZw=="),
        ("X-Ts", "1730000000.123"),
        ("X-Timestamp", "2026-11-04T10:15:30Z"),
        ("X-Timestamp", "2026-11-04T10:15:30.123+00:00"),
        ("X-Signature", "qZkWvbRtYhGnMcLpXdSfUaJe7"),
        ("X-Nonce", "123e4567-e89b-12d3-a456-426614174000"),
        ("X-Signature", "mQ2vN8xLr4TzKcWb9YdHf3JsPa6UeGo1VtXi5BnRq7A"),
        (
            "X-Sig",
            "9f2c41d8a7b3e6f05c1d2a9b8e7f6a439f2c41d8a7b3e6f05c1d2a9b8e7f6a43",
        ),
        (
            "Stripe-Signature",
            "t=1730000000,v1=5257a869e7ecebeda32affa62cdca3fa51cad7e77a0e56ff536d0ce8e108d8bd",
        ),
    ] {
        assert_eq!(names(&[(name, value)]), vec![name.to_string()], "{name}");
    }
    // Names that share a word with a signature, or a static value.
    for (name, value) in [
        ("x-ts", "web"),
        ("X-Signed-In", "true"),
        ("x-user-signed-in", "1"),
        ("X-Timestamp-Format", "iso"),
        ("X-TS-Env", "prod"),
        ("x-sig-version", "2"),
        ("X-Client-Nonce-Mode", "strict"),
        ("Accept-Signature", "sig1"),
        ("Accepts-Language", "en"),
        ("X-Timestamp", "iso"),
        ("X-Timestamp", "1730000000x"),
        ("X-Signature", "signatureversion"),
        ("X-Signature", "SignatureVersion"),
        ("X-Signature-Version", "SignatureVersion2"),
        ("X-Sig-Alg", "RSASSA-PSS-SHA256"),
        ("X-Signature-Alg", "ECDSA-P256-SHA256"),
        ("X-Signature-Type", "AwsSignatureV4Hmac"),
        ("X-Signature-Key-Id", "AppKeyProduction01"),
        ("X-Nonce-Source", "BrowserCryptoApi"),
        ("X-Signature", "qZkWvbRtYhGnMcLpXdSfUaJe"),
        ("X-Signature", "t=1,v=2"),
        ("X-Signature", "version=2,alg=sha256"),
    ] {
        assert!(names(&[(name, value)]).is_empty(), "{name}");
    }
}

#[test]
fn a_header_value_repeated_across_requests_is_static() {
    let flow = flow_of(json!({
        "name": "f", "origin": "site.example", "output": "s1r2",
        "steps": [{ "requests": [
            { "id": "s1r1", "method": "GET", "url": "https://a.test/x",
              "headers": { "X-Sig": "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43", "X-Ts": "1730000000" } },
            { "id": "s1r2", "method": "GET", "url": "https://a.test/y",
              "headers": { "X-Sig": "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43", "X-Ts": "1730000099" } },
        ] }],
    }));
    let reqs = prepare_all(&flow, &[]).unwrap();
    let f = check_response(&reqs[1], 401, "{}").unwrap_err();
    // X-Sig repeats, so it is static; X-Ts differs, so it is per request.
    assert_eq!(f.stop, Some(Stop::RequestSigned));
    assert!(
        f.reason.contains("X-Ts") && !f.reason.contains("X-Sig"),
        "{}",
        f.reason
    );
    let mut only_sig = reqs[1].clone();
    only_sig.headers.retain(|(k, _)| k == "X-Sig");
    let f = check_response(&only_sig, 401, "{}").unwrap_err();
    assert_eq!(f.stop, Some(Stop::AuthExpired));
    assert!(f.reason.contains("X-Sig"), "{}", f.reason);
}

#[test]
fn a_static_timestamp_style_header_does_not_hide_an_expired_session() {
    let mut req = prepared("s1r1");
    req.headers.push(("x-ts".to_string(), "web".to_string()));
    let f = check_response(&req, 401, "{}").unwrap_err();
    assert_eq!(f.stop, Some(Stop::AuthExpired));
    assert!(f.reason.contains("x-ts"), "{}", f.reason);
    let mut plain = prepared("s1r1");
    plain
        .headers
        .push(("X-Signed-In".to_string(), "true".to_string()));
    let f = check_response(&plain, 401, "{}").unwrap_err();
    assert_eq!(f.stop, Some(Stop::AuthExpired));
}

#[test]
fn a_signed_request_denied_on_http_or_page_falls_to_the_next_tier() {
    let req = signed_request("s1r1");
    for tier in [Tier::Http, Tier::Page] {
        let r = denied_attempt(&req, tier, 401);
        assert_eq!(r.stop, None, "{tier:?}");
        assert!(r.drift, "{tier:?}");
    }
    let http = denied_attempt(&req, Tier::Http, 403);
    let page = denied_attempt(&req, Tier::Page, 403);
    // No replay available: the run reports the signature.
    let outcome = RunOutcome::stopped(&[http.clone(), page.clone()]).unwrap();
    assert!(
        matches!(
            outcome,
            RunOutcome::Stopped {
                stop: Stop::RequestSigned,
                ..
            }
        ),
        "{outcome:?}"
    );
    // The replay got a real 401 with the site's own signing: signed out.
    let replay = denied_attempt(&req, Tier::Replay, 401);
    assert_eq!(replay.stop, Some(Stop::AuthExpired));
    let outcome = RunOutcome::stopped(&[http, page, replay]).unwrap();
    assert!(
        matches!(
            outcome,
            RunOutcome::Stopped {
                stop: Stop::AuthExpired,
                ..
            }
        ),
        "{outcome:?}"
    );
}

/// A denial as the tier that sent the request reports it.
fn denied_by(tier: Tier, status: u16, req: &PreparedRequest) -> TierResult {
    tier_result(req, tier, Instant::now(), Ok((status, "{}".to_string())))
}

#[test]
fn a_denial_with_no_session_open_asks_for_a_session() {
    let req = prepared("s1r1");
    let hints = [
            (
                SessionKind::None,
                "; no browser session is open".to_string(),
            ),
            (
                SessionKind::Other,
                "; the open session is not a Chrome DevTools Protocol session, so its cookies are not sent".to_string(),
            ),
        ];
    for status in [401, 403] {
        for (kind, hint) in &hints {
            let cold = denied_by(Tier::Http, status, &req);
            assert_eq!(cold.stop, Some(Stop::AuthExpired), "{status}");
            let r = require_session(cold, *kind, None, false);
            assert_eq!(r.stop, Some(Stop::SessionRequired), "{status} {kind:?}");
            assert_eq!(r.status, Some(status));
            assert_eq!(r.soft_stop, None);
            assert!(!r.drift, "{status} {kind:?}");
            let reason = r.reason.unwrap_or_default();
            assert!(reason.starts_with(&format!("HTTP {}", status)), "{reason}");
            assert!(reason.ends_with(hint), "{kind:?}: {reason}");
        }
    }
    // A CDP session was asked for its cookies, so the denial is about the session.
    for status in [401, 403] {
        let open = denied_by(Tier::Http, status, &req);
        let before = open.reason.clone().unwrap_or_default();
        let r = require_session(open, SessionKind::Cdp, None, false);
        assert_eq!(r.stop, Some(Stop::AuthExpired), "{status}");
        assert!(!r.drift);
        assert_eq!(r.reason.as_deref(), Some(before.as_str()), "{status}");
    }
    // A configured identity is named, since loading it is what supplies
    // the session and signing in again is not.
    let cold = denied_by(Tier::Http, 401, &req);
    let r = require_session(cold, SessionKind::None, Some("profile"), false);
    assert_eq!(r.stop, Some(Stop::SessionRequired));
    assert!(
        r.reason
            .as_deref()
            .unwrap_or("")
            .ends_with("; --profile is configured but not loaded"),
        "{:?}",
        r.reason
    );
    // A browser this run launched has no session of the user's, so a denial
    // there, even at the HTTP tier the next request starts from, is a
    // missing session. A configured identity in that browser is the user's
    // own session, so its denial stays an expired login.
    for status in [401, 403] {
        let denial = denied_by(Tier::Http, status, &req);
        let launched = require_session(denial.clone(), SessionKind::Cdp, None, true);
        assert_eq!(launched.stop, Some(Stop::SessionRequired), "{status}");
        assert!(
            launched
                .reason
                .as_deref()
                .unwrap_or("")
                .ends_with("(the browser this run launched has no session)"),
            "{status}: {:?}",
            launched.reason
        );
        let configured = require_session(denial, SessionKind::Cdp, Some("profile"), true);
        assert_eq!(configured.stop, Some(Stop::AuthExpired), "{status}");
    }
}

#[test]
fn a_credential_the_file_cannot_send_stays_soft_until_a_tier_supplies_it() {
    let mut req = prepared("s1r1");
    req.expect.stripped_auth = true;
    // Nothing open and nothing configured: the page or the replay may mint
    // a guest token, so the denial stays soft and the run goes on.
    for (kind, identity) in [
        (SessionKind::None, None),
        (SessionKind::None, Some("state")),
        (SessionKind::Other, None),
        (SessionKind::Cdp, None),
    ] {
        for status in [401, 403] {
            let soft = denied_by(Tier::Http, status, &req);
            assert_eq!(soft.stop, None, "{status} {kind:?}");
            assert_eq!(soft.soft_stop, Some(Stop::CredentialNotSendable));
            let r = require_session(soft.clone(), kind, identity, false);
            assert_eq!(r.stop, None, "{status} {kind:?} {identity:?}");
            assert_eq!(
                r.soft_stop,
                Some(Stop::CredentialNotSendable),
                "{status} {kind:?} {identity:?}"
            );
            assert!(r.drift, "{status} {kind:?} {identity:?}");
            assert_eq!(r.reason, soft.reason, "{status} {kind:?}");
        }
    }
    // The same holds for a recorded signature the first tiers cannot make.
    let mut signed = prepared("s1r1");
    signed
        .headers
        .push(("X-Ts".to_string(), "1730000000".to_string()));
    let soft = denied_by(Tier::Http, 401, &signed);
    assert_eq!(soft.soft_stop, Some(Stop::RequestSigned));
    for kind in [SessionKind::None, SessionKind::Other] {
        let r = require_session(soft.clone(), kind, None, false);
        assert_eq!(r.stop, None, "{kind:?}");
        assert_eq!(r.soft_stop, Some(Stop::RequestSigned), "{kind:?}");
    }
}

/// The tiers over a scripted browser and a real HTTP client, so a run
/// stops or falls to the replay the way it does in the daemon.
struct ColdSenders<'a> {
    client: HttpClients,
    flow: &'a Flow,
    browser: &'a mut ScriptBrowser,
    run: Option<ReplayRun>,
}

#[async_trait::async_trait]
impl Senders for ColdSenders<'_> {
    async fn send(&mut self, tier: Tier, req: &PreparedRequest, ctx: &SendCtx<'_>) -> TierResult {
        match tier {
            Tier::Http => http::send(&self.client, self.browser, req, far()).await,
            Tier::Page => tier_result(
                req,
                tier,
                Instant::now(),
                Err(Failure::skipped("no page".to_string())),
            ),
            Tier::Replay => {
                replay::send(self.flow, &[], self.browser, &mut self.run, req, ctx, far()).await
            }
        }
    }

    fn replay_ran(&self) -> bool {
        self.run.is_some()
    }
}

/// A cold write denied for a missing credential can fall back to replay, but
/// an unanswered replay must not trigger another HTTP send.
#[test]
fn a_cold_write_denied_for_its_credential_still_reaches_the_replay() {
    block_on(async {
        let server = spawn_http(|_| HttpReply::status("401 Unauthorized", "{}")).await;
        let url = format!("http://127.0.0.1:{}", server.port);
        let flow = flow_of(json!({
            "output": "s1r1",
            "startUrl": url.clone(),
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": { "action": "click", "selector": "#add" }, "requests": [
                { "id": "s1r1", "method": "POST", "url": url, "body": "{}",
                  "expect": { "signature": signature(&json!({ "ok": true })), "strippedAuth": true } }] }]
        }));
        let reqs = prepare_all(&flow, &[]).unwrap();
        let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).cold();
        browser.tab = None;
        let client = http_client(None, &flow).await.unwrap();
        let results = {
            let mut senders = ColdSenders {
                client,
                flow: &flow,
                browser: &mut browser,
                run: None,
            };
            run_requests(&flow, &reqs, &mut senders, &|_| Ok(()))
                .await
                .unwrap()
        };
        let tiers: Vec<Tier> = results.iter().map(|r| r.tier).collect();
        assert_eq!(tiers, [Tier::Http, Tier::Page, Tier::Replay]);
        assert_eq!(results[0].stop, None, "a soft denial goes on");
        assert_eq!(results[0].soft_stop, Some(Stop::CredentialNotSendable));
        assert!(results[1].skipped, "the page tier was not tried");
        assert!(browser.ran.iter().any(|cmd| cmd["selector"] == "#add"));
        assert_eq!(results[2].stop, Some(Stop::OutcomeUnknown));
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "POST");
    });
}

#[test]
fn a_denial_that_is_not_about_a_session_is_left_alone() {
    let req = prepared("s1r1");
    let cases = [
        (Some(429), Some(Stop::RateLimited)),
        (Some(200), Some(Stop::Blocked)),
        (Some(401), Some(Stop::OutcomeUnknown)),
        (Some(403), Some(Stop::WriteApplied)),
        (None, Some(Stop::AddressRefused)),
    ];
    for (status, stop) in cases {
        let mut result = denied_by(Tier::Http, 401, &req);
        result.status = status;
        result.stop = stop;
        for (kind, identity, launched) in [
            (SessionKind::None, None, false),
            (SessionKind::Other, None, false),
            (SessionKind::Cdp, Some("profile"), true),
        ] {
            let r = require_session(result.clone(), kind, identity, launched);
            assert_eq!(r.stop, stop, "{status:?} {stop:?} {kind:?}");
            assert_eq!(r.reason, result.reason, "{status:?} {stop:?}");
        }
    }
}

#[test]
fn a_route_answer_is_not_a_session_denial() {
    block_on(async {
        let flow = flow_of(json!({ "startUrl": "https://a.test/" }));
        let client = http_client(None, &flow).await.unwrap();
        let req = PreparedRequest {
            url: "https://a.test/api".to_string(),
            ..prepared("s1r1")
        };
        // A mock answers for the page, whatever session is open.
        let mut browser =
            ScriptBrowser::new(Vec::new(), Vec::new())
                .cold()
                .routed(RoutedResponse {
                    abort: false,
                    status: 401,
                    body: "{}".to_string(),
                });
        let r = http::send(&client, &mut browser, &req, far()).await;
        assert_eq!(r.status, Some(401));
        assert_eq!(r.stop, Some(Stop::AuthExpired), "{:?}", r.reason);
    });
}

/// A replay denial says what the session it ran in was: a browser this run
/// launched has no login to lose, while the user's own configured session
/// can only be signed out again.
#[test]
fn a_replay_denial_names_the_session_it_ran_in() {
    let denied_entry = |url: &str, write: bool| {
        let mut denied = entry("p", url, "Fetch", "application/json", "{}");
        denied.status = Some(401);
        if write {
            denied.method = "POST".to_string();
            denied.post_data = Some("{}".to_string());
        }
        denied
    };
    let cases: [(&str, bool, Option<&'static str>, Option<Stop>); 4] = [
        (
            "read in a browser the run launched",
            false,
            None,
            Some(Stop::SessionRequired),
        ),
        (
            "read in the user's configured session",
            false,
            Some("profile"),
            None,
        ),
        (
            "write in a browser the run launched",
            true,
            None,
            Some(Stop::SessionRequired),
        ),
        (
            "write in the user's configured session",
            true,
            Some("restore"),
            None,
        ),
    ];
    for (label, write, identity, expected) in cases {
        let (flow, req, url) = match write {
            true => (
                flow_of(json!({
                    "output": "s1r1",
                    "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
                    "steps": [{ "command": { "action": "click", "selector": "#add" },
                      "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart",
                        "body": "{}", "expect": { "signature": signature(&json!({ "ok": true })) } }] }]
                })),
                PreparedRequest {
                    write: true,
                    method: "POST".to_string(),
                    body: Some("{}".to_string()),
                    url: "https://a.test/cart".to_string(),
                    ..prepared("s1r1")
                },
                "https://a.test/cart",
            ),
            false => (
                flow_of(json!({
                    "output": "s1r1",
                    "steps": [{ "command": { "action": "click", "selector": "#go" },
                      "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/api",
                        "expect": { "signature": signature(&json!({ "ok": true })) } }] }]
                })),
                PreparedRequest {
                    url: "https://a.test/api".to_string(),
                    ..prepared("s1r1")
                },
                "https://a.test/api",
            ),
        };
        let mut browser = ScriptBrowser::new(
            vec![json!({ "success": true })],
            vec![denied_entry(url, write)],
        )
        .launched();
        if let Some(identity) = identity {
            browser = browser.with_identity(identity);
        }
        let ledger = WriteLedger::default();
        let ctx = SendCtx {
            ledger: &ledger,
            wanted: &[],
        };
        let mut run = None;
        let r = block_on(replay::send(
            &flow,
            &[],
            &mut browser,
            &mut run,
            &req,
            &ctx,
            far(),
        ));
        let reason = r.reason.clone().unwrap_or_default();
        match expected {
            Some(stop) => {
                assert_eq!(r.stop, Some(stop), "{label}: {reason}");
                assert!(
                    reason.ends_with("(the browser this run launched has no session)"),
                    "{label}: {reason}"
                );
            }
            None => {
                assert_eq!(r.stop, Some(Stop::AuthExpired), "{label}: {reason}");
                assert!(r.soft_stop.is_none(), "{label}: {reason}");
            }
        }
    }
}

/// A second request in a multi-request flow starts at the HTTP tier, and
/// once an earlier request has fallen back to the replay, the run sends
/// from a browser it launched itself. That browser has no session, so a
/// denial in it asks for one instead of reporting an expired login.
#[tokio::test]
async fn an_http_denial_in_a_browser_the_run_launched_asks_for_a_session() {
    let server = spawn_http(|_| HttpReply::status("401 Unauthorized", "{}")).await;
    let url = format!("http://127.0.0.1:{}", server.port);
    let flow = flow_of(json!({
        "output": "s1r1",
        "startUrl": url.clone(),
        "steps": [{ "command": { "action": "click", "selector": "#go" },
          "requests": [{ "id": "s1r1", "method": "GET", "url": url,
            "expect": { "signature": signature(&json!({})) } }] }]
    }));
    let reqs = prepare_all(&flow, &[]).unwrap();
    let cases: [(Option<&'static str>, Option<Stop>, bool); 3] = [
        (None, Some(Stop::SessionRequired), true),
        (Some("profile"), Some(Stop::AuthExpired), false),
        (None, Some(Stop::AuthExpired), false),
    ];
    for (identity, expected, launched) in cases {
        let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
        if launched {
            browser = browser.launched();
        }
        if let Some(identity) = identity {
            browser = browser.with_identity(identity);
        }
        let client = http_client(None, &flow).await.unwrap();
        let r = http::send(&client, &mut browser, &reqs[0], far()).await;
        let reason = r.reason.clone().unwrap_or_default();
        assert_eq!(
            r.stop, expected,
            "{identity:?} launched={launched}: {reason}"
        );
        if expected == Some(Stop::SessionRequired) {
            assert!(
                reason.ends_with("(the browser this run launched has no session)"),
                "{reason}"
            );
            assert!(r.soft_stop.is_none(), "{reason}");
            assert!(!r.drift, "{reason}");
        }
    }
    assert_eq!(server.requests().len(), 3, "every case reached the server");
}

/// The multi-request case: an earlier request falls back to the replay,
/// which launches a fresh anonymous browser this run owns. The next
/// request starts over at the HTTP tier and sends from that same browser,
/// so a denial there is a missing session, not the user's expired login.
#[tokio::test]
async fn the_request_after_a_replay_launch_asks_for_a_session() {
    let server = spawn_http(|_| HttpReply::status("401 Unauthorized", "{}")).await;
    let url = format!("http://127.0.0.1:{}", server.port);
    let one = format!("{url}/one");
    let two = format!("{url}/two");
    let flow = flow_of(json!({
        "output": "s1r1",
        "startUrl": url.clone(),
        "steps": [{ "command": { "action": "click", "selector": "#go" }, "requests": [
            { "id": "s1r1", "method": "GET", "url": one,
              "expect": { "signature": signature(&json!({ "items": [] })), "strippedAuth": true } },
            { "id": "s1r2", "method": "GET", "url": two,
              "expect": { "signature": signature(&json!({ "items": [] })) } }
        ]}]
    }));
    let reqs = prepare_all(&flow, &[]).unwrap();
    // The replay's capture answers the first request, as a signed-in page
    // would; the server denies both, since that browser has no login.
    let mut browser = ScriptBrowser::new(vec![json!({ "success": true })], vec![replayed(&one)])
        .cold()
        .launching();
    // The replay runs on the flow's own site, so the tab stays on it.
    browser.tab = Some(one.clone());
    let results = {
        let client = http_client(None, &flow).await.unwrap();
        let mut senders = ColdSenders {
            client,
            flow: &flow,
            browser: &mut browser,
            run: None,
        };
        let check = |_: &PreparedRequest| Ok(());
        run_requests(&flow, &reqs, &mut senders, &check)
            .await
            .unwrap()
    };
    // The first request's denial was soft (a credential the file cannot
    // keep), so the replay answered it and the browser is open now.
    let first: Vec<Tier> = results
        .iter()
        .filter(|r| r.id == "s1r1")
        .map(|r| r.tier)
        .collect();
    assert_eq!(
        first,
        vec![Tier::Http, Tier::Page, Tier::Replay],
        "{first:?}"
    );
    assert!(results.iter().any(|r| r.id == "s1r1" && r.ok));
    assert!(browser.launched_by_run(), "the replay launched the browser");
    // The second request starts over at the HTTP tier, and its denial is
    // judged by the browser it sent from.
    let second = results
        .iter()
        .find(|r| r.id == "s1r2")
        .expect("the second request was sent");
    let reason = second.reason.clone().unwrap_or_default();
    assert_eq!(second.tier, Tier::Http, "{reason}");
    assert_eq!(second.stop, Some(Stop::SessionRequired), "{reason}");
    assert_ne!(second.stop, Some(Stop::AuthExpired), "{reason}");
    assert!(
        reason.ends_with("(the browser this run launched has no session)"),
        "{reason}"
    );
    assert!(second.soft_stop.is_none() && !second.drift, "{reason}");
    assert_eq!(
        server.requests().len(),
        2,
        "both requests reached the server"
    );
}

#[test]
fn a_replay_denial_ignores_the_recorded_credential_and_signature_headers() {
    let mut req = signed_request("s1r1");
    req.expect.stripped_auth = true;
    for status in [401, 403] {
        let r = denied_attempt(&req, Tier::Replay, status);
        assert_eq!(r.stop, Some(Stop::AuthExpired), "{status}");
    }
}

#[test]
fn the_run_loop_lets_the_replay_answer_a_signed_request() {
    use memory::{MemorySenders, Scripted};
    let (flow, requests) = run_flow(json!({
        "output": "s1r1", "writes": [],
        "steps": [{ "command": {}, "requests": [{
            "id": "s1r1", "method": "GET", "url": "https://a.test/x",
            "headers": { "X-Ts": "1730000000" }, "expect": ok_expect() }] }]
    }));
    let mut senders = MemorySenders::default()
        .answer(Tier::Http, "s1r1", Scripted::json(401, "{}"))
        .answer(Tier::Page, "s1r1", Scripted::json(401, "{}"))
        .answer(Tier::Replay, "s1r1", Scripted::json(200, OK_JSON));
    let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
    assert!(results.last().unwrap().ok);
    assert_eq!(RunOutcome::stopped(&results), None);
    assert_eq!(senders.times("s1r1"), 3);
}
