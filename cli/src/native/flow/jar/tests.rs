use super::*;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-10T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn url(value: &str) -> Url {
    Url::parse(value).unwrap()
}

fn absorb(jar: &mut CookieJar, at: &str, value: &str, policy: &HostPolicy) {
    jar.absorb_set_cookie(&url(at), value, policy, now());
}

fn header(jar: &CookieJar, at: &str, policy: &HostPolicy) -> Option<String> {
    jar.cookie_header(&url(at), policy, now())
}

#[test]
fn domain_scoping_and_host_only_rules() {
    let policy = HostPolicy::from_start("https://app.example.com/");

    // Missing or empty Domain stays host-only.
    for set_cookie in ["sid=1; Path=/", "sid=1; Domain=; Path=/"] {
        let mut jar = CookieJar::default();
        absorb(
            &mut jar,
            "https://app.example.com/login",
            set_cookie,
            &policy,
        );
        assert_eq!(
            header(&jar, "https://app.example.com/cart", &policy).as_deref(),
            Some("sid=1"),
            "{set_cookie}"
        );
        assert_eq!(
            header(&jar, "https://sub.app.example.com/cart", &policy),
            None,
            "{set_cookie}"
        );
    }

    // Leading-dot domain matches the domain and its subdomains.
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=1; Domain=.example.com; Path=/",
        &policy,
    );
    assert_eq!(
        header(&jar, "https://example.com/x", &policy).as_deref(),
        Some("sid=1")
    );
    assert_eq!(
        header(&jar, "https://sub.example.com/x", &policy).as_deref(),
        Some("sid=1")
    );

    // Explicit Domain equal to the response host is not host-only.
    let root_policy = HostPolicy::from_start("https://example.com/");
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://example.com/",
        "sid=1; Domain=example.com; Path=/",
        &root_policy,
    );
    assert_eq!(
        header(&jar, "https://api.example.com/x", &root_policy).as_deref(),
        Some("sid=1")
    );
}

#[test]
fn rejected_domains_policy_and_malformed_headers_are_ignored() {
    let uk_policy = HostPolicy::from_start("https://foo.co.uk/");
    let mut jar = CookieJar::default();
    for value in ["sid=1; Domain=co.uk; Path=/", "sid=1; Domain=uk; Path=/"] {
        absorb(&mut jar, "https://foo.co.uk/", value, &uk_policy);
    }
    assert!(jar.cookies.is_empty());
    assert_eq!(header(&jar, "https://foo.co.uk/x", &uk_policy), None);

    let policy = HostPolicy::from_start("https://app.example.com/");
    let mut jar = CookieJar::default();
    for (origin, value) in [
        (
            "https://app.example.com/",
            "sid=1; Domain=evil.test; Path=/",
        ),
        (
            "https://app.example.com/",
            "sid=1; Domain=other.example.com; Path=/",
        ),
        ("https://evil.test/", "sid=1; Path=/"),
        ("https://app.example.com/", "sid=1\r\nx-evil: 1; Path=/"),
        ("https://app.example.com/", "si\nd=1; Path=/"),
        ("https://app.example.com/", "=1; Path=/"),
    ] {
        absorb(&mut jar, origin, value, &policy);
    }
    assert!(jar.cookies.is_empty());
    for target in [
        "https://app.example.com/x",
        "https://other.example.com/x",
        "https://evil.test/x",
    ] {
        assert_eq!(header(&jar, target, &policy), None, "{target}");
    }
}

#[test]
fn path_scoping_longest_first_and_default_path() {
    let policy = HostPolicy::from_start("https://app.example.com/");

    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=1; Path=/api",
        &policy,
    );
    assert_eq!(
        header(&jar, "https://app.example.com/api", &policy).as_deref(),
        Some("sid=1")
    );
    assert_eq!(
        header(&jar, "https://app.example.com/api/order", &policy).as_deref(),
        Some("sid=1")
    );
    assert_eq!(header(&jar, "https://app.example.com/apiv2", &policy), None);
    assert_eq!(header(&jar, "https://app.example.com/", &policy), None);

    // Longest path comes first.
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "site=1; Path=/",
        &policy,
    );
    absorb(
        &mut jar,
        "https://app.example.com/api/login",
        "api=2; Path=/api",
        &policy,
    );
    assert_eq!(
        header(&jar, "https://app.example.com/api/order", &policy).as_deref(),
        Some("api=2; site=1")
    );

    // Missing Path defaults to the response directory.
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/api/login?x=1",
        "sid=1",
        &policy,
    );
    assert_eq!(
        header(&jar, "https://app.example.com/api/order", &policy).as_deref(),
        Some("sid=1")
    );
    assert_eq!(header(&jar, "https://app.example.com/other", &policy), None);
}

#[test]
fn expiration_deletion_and_max_age_precedence() {
    let policy = HostPolicy::from_start("https://app.example.com/");

    for deletion in [
        "sid=gone; Max-Age=0; Path=/",
        "sid=gone; Max-Age=-5; Path=/",
        "sid=gone; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
    ] {
        let mut jar = CookieJar::default();
        absorb(
            &mut jar,
            "https://app.example.com/",
            "sid=1; Path=/",
            &policy,
        );
        absorb(&mut jar, "https://app.example.com/", deletion, &policy);
        assert!(jar.cookies.is_empty(), "{deletion}");
        assert_eq!(header(&jar, "https://app.example.com/x", &policy), None);
    }

    // Max-Age takes precedence over Expires in both directions.
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=1; Max-Age=-1; Expires=Fri, 01 Jan 2100 00:00:00 GMT; Path=/",
        &policy,
    );
    assert!(jar.cookies.is_empty());
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=2; Max-Age=3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
        &policy,
    );
    assert_eq!(
        header(&jar, "https://app.example.com/x", &policy).as_deref(),
        Some("sid=2")
    );
}

#[test]
fn two_digit_expires_year_cutoff() {
    let policy = HostPolicy::from_start("https://app.example.com/");
    let mut jar = CookieJar::default();
    for set_cookie in [
        "sid=1; Expires=Wed, 01-Jan-30 00:00:00 GMT; Path=/",
        "yr69=2; Expires=Wed, 01 Jan 69 00:00:00 GMT; Path=/",
        "yr50=3; Expires=Wed, 01 Jan 50 00:00:00 GMT; Path=/",
    ] {
        absorb(&mut jar, "https://app.example.com/", set_cookie, &policy);
    }
    assert_eq!(
        header(&jar, "https://app.example.com/x", &policy).as_deref(),
        Some("sid=1; yr69=2; yr50=3")
    );
    // Years 70..=99 map to 1970..=1999 (already expired).
    for expired in [
        "sid=2; Expires=Wed, 01-Jan-99 00:00:00 GMT; Path=/",
        "yr69=x; Expires=Thu, 01 Jan 70 00:00:00 GMT; Path=/",
    ] {
        absorb(&mut jar, "https://app.example.com/", expired, &policy);
    }
    assert_eq!(
        header(&jar, "https://app.example.com/x", &policy).as_deref(),
        Some("yr50=3")
    );
}

#[test]
fn secure_cookies_and_non_secure_protection() {
    let policy = HostPolicy::from_start("https://app.example.com/");
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=1; Secure; Path=/",
        &policy,
    );
    assert_eq!(
        header(&jar, "https://app.example.com/x", &policy).as_deref(),
        Some("sid=1")
    );
    assert_eq!(header(&jar, "http://app.example.com/x", &policy), None);

    // Non-secure answers cannot overwrite or delete an existing Secure cookie.
    for value in ["sid=2; Path=/", "sid=gone; Max-Age=0; Path=/"] {
        absorb(&mut jar, "http://app.example.com/", value, &policy);
    }
    assert_eq!(
        header(&jar, "https://app.example.com/x", &policy).as_deref(),
        Some("sid=1")
    );

    // Plain HTTP cannot set a Secure cookie, whereas loopback is trustworthy.
    let plain = HostPolicy::from_start("http://app.example.com/");
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "http://app.example.com/",
        "sid=1; Secure; Path=/",
        &plain,
    );
    assert!(jar.cookies.is_empty());

    let loopback = HostPolicy::from_start("http://127.0.0.1:8080/");
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "http://127.0.0.1:8080/",
        "sid=1; Secure; Path=/",
        &loopback,
    );
    assert_eq!(
        header(&jar, "http://127.0.0.1:8080/x", &loopback).as_deref(),
        Some("sid=1")
    );
}

#[test]
fn cookie_name_prefixes_enforce_rfc6265bis_rules() {
    let policy = HostPolicy::from_start("https://app.example.com/");
    let mut jar = CookieJar::default();
    for (origin, value) in [
        ("https://app.example.com/", "__Secure-id=1; Path=/"),
        ("http://app.example.com/", "__Secure-id=1; Secure; Path=/"),
        ("https://app.example.com/", "__Host-id=1; Path=/"),
        ("https://app.example.com/", "__Host-id=1; Secure; Path=/api"),
        (
            "https://app.example.com/",
            "__Host-id=1; Secure; Domain=app.example.com; Path=/",
        ),
        ("https://app.example.com/", "__HOST-id=1; Secure; Path=/api"),
    ] {
        absorb(&mut jar, origin, value, &policy);
    }
    assert!(jar.cookies.is_empty());

    for valid in [
        "__Secure-id=1; Secure; Path=/",
        "__Host-id=1; Secure; Path=/",
        "__HOST-ci=1; Secure; Path=/",
    ] {
        absorb(&mut jar, "https://app.example.com/", valid, &policy);
    }
    assert_eq!(
        header(&jar, "https://app.example.com/x", &policy).as_deref(),
        Some("__Secure-id=1; __Host-id=1; __HOST-ci=1")
    );
}

#[test]
fn merge_with_browser_cookies() {
    let policy = HostPolicy::from_start("https://app.example.com/");
    let empty = CookieJar::default();
    assert_eq!(
        empty
            .merge_with_browser_header(
                Some("a=1; b=2"),
                &url("https://app.example.com/x"),
                &policy,
                now()
            )
            .as_deref(),
        Some("a=1; b=2")
    );
    // Same-name browser cookies from distinct paths pass through when the jar has none.
    assert_eq!(
        empty
            .merge_with_browser_header(
                Some("sid=a; sid=b"),
                &url("https://app.example.com/x"),
                &policy,
                now()
            )
            .as_deref(),
        Some("sid=a; sid=b")
    );
    assert_eq!(
        empty.merge_with_browser_header(Some("a=1"), &url("https://evil.test/x"), &policy, now()),
        None
    );

    // Jar value displaces same-name browser cookies while keeping others.
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=run; Path=/",
        &policy,
    );
    assert_eq!(
        jar.merge_with_browser_header(
            Some("sid=browser; sid=other; other=keep"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        )
        .as_deref(),
        Some("sid=run; other=keep")
    );
}

#[test]
fn deletion_tombstone_hides_and_live_cookie_lifts() {
    let policy = HostPolicy::from_start("https://app.example.com/");
    let mut jar = CookieJar::default();
    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=; Max-Age=0; Path=/",
        &policy,
    );
    assert_eq!(
        jar.merge_with_browser_header(
            Some("sid=old; theme=dark"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        )
        .as_deref(),
        Some("theme=dark")
    );

    absorb(
        &mut jar,
        "https://app.example.com/",
        "sid=new; Path=/",
        &policy,
    );
    assert_eq!(
        jar.merge_with_browser_header(
            Some("sid=old"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        )
        .as_deref(),
        Some("sid=new")
    );
}

#[test]
fn insecure_origin_cannot_shadow_or_hide_https_browser_cookies() {
    let policy = HostPolicy::from_start("https://example.com/");

    let mut set_jar = CookieJar::default();
    absorb(
        &mut set_jar,
        "http://example.com/",
        "sid=evil; Path=/",
        &policy,
    );
    assert_eq!(
        set_jar
            .merge_with_browser_header(
                Some("sid=real"),
                &url("https://example.com/x"),
                &policy,
                now()
            )
            .as_deref(),
        Some("sid=real")
    );
    // Still sent on https when the browser offers nothing for the name.
    assert_eq!(
        header(&set_jar, "https://example.com/x", &policy).as_deref(),
        Some("sid=evil")
    );
    assert_eq!(
        set_jar
            .merge_with_browser_header(None, &url("https://example.com/x"), &policy, now())
            .as_deref(),
        Some("sid=evil")
    );

    let mut del_jar = CookieJar::default();
    absorb(
        &mut del_jar,
        "http://example.com/",
        "sid=; Max-Age=0; Path=/",
        &policy,
    );
    assert_eq!(
        del_jar
            .merge_with_browser_header(
                Some("sid=real"),
                &url("https://example.com/x"),
                &policy,
                now()
            )
            .as_deref(),
        Some("sid=real")
    );

    // An https deletion still hides the browser cookie.
    let mut secure = CookieJar::default();
    absorb(
        &mut secure,
        "https://example.com/",
        "sid=; Max-Age=0; Path=/",
        &policy,
    );
    assert_eq!(
        secure.merge_with_browser_header(
            Some("sid=real"),
            &url("https://example.com/x"),
            &policy,
            now()
        ),
        None
    );
}

#[test]
fn jar_stays_within_cookie_and_tombstone_caps() {
    let policy = HostPolicy::from_start("https://app.example.com/");
    let mut jar = CookieJar::default();
    for i in 0..=MAX_COOKIES {
        absorb(
            &mut jar,
            "https://app.example.com/",
            &format!("c{i}=1; Path=/"),
            &policy,
        );
    }
    assert_eq!(jar.cookies.len(), MAX_COOKIES);
    for i in 0..=MAX_COOKIES {
        absorb(
            &mut jar,
            "https://app.example.com/",
            &format!("gone{i}=x; Max-Age=0; Path=/"),
            &policy,
        );
    }
    assert_eq!(jar.deletions.len(), MAX_COOKIES);
}
