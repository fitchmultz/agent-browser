use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, USER_AGENT};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::time::Duration;
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const BODY_LIMIT: usize = 2 * 1024 * 1024;
const READ_ACCEPT: &str = "text/markdown, text/plain;q=0.9, text/html;q=0.7, */*;q=0.1";
const USER_AGENT_VALUE: &str = concat!("agent-browser/", env!("CARGO_PKG_VERSION"), " read");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmsMode {
    Index,
    Full,
}

pub fn parse_llms_mode(raw: &str) -> Result<LlmsMode, String> {
    match raw {
        "index" => Ok(LlmsMode::Index),
        "full" => Ok(LlmsMode::Full),
        _ => Err(format!(
            "Invalid read --llms value '{}': expected index or full",
            raw
        )),
    }
}

#[derive(Debug, Clone)]
pub struct ReadOptions {
    /// Return the fetched response body without markdown or HTML extraction.
    pub raw: bool,
    /// Fail unless the selected response is served as Content-Type: text/markdown.
    pub require_md: bool,
    /// Return the nearest ancestor llms.txt or llms-full.txt view.
    pub llms: Option<LlmsMode>,
    /// Return a heading outline for the selected page content.
    pub outline: bool,
    /// Filter page sections, /llms.txt links, /llms-full.txt sections, or outline headings.
    pub filter: Option<String>,
    /// HTTP request timeout in milliseconds.
    pub timeout_ms: u64,
    /// Extra HTTP headers. A supplied Accept header disables markdown negotiation fallbacks.
    pub headers: HashMap<String, String>,
    /// Allowed domain patterns, using the same exact and wildcard semantics as --allowed-domains.
    pub allowed_domains: Vec<String>,
    /// Additional allowlists inherited from daemon state. URLs must match every non-empty allowlist.
    pub enforced_allowed_domains: Vec<Vec<String>>,
    /// Trust roots resolved by the CLI for this request.
    pub trust: crate::tls::TrustOptions,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            raw: false,
            require_md: false,
            llms: None,
            outline: false,
            filter: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            headers: HashMap::new(),
            allowed_domains: Vec::new(),
            enforced_allowed_domains: Vec::new(),
            trust: crate::tls::TrustOptions::default(),
        }
    }
}

pub fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

pub fn parse_timeout_ms(raw: &str) -> Result<u64, String> {
    let ms = raw
        .parse::<u64>()
        .map_err(|_| format!("Invalid read timeout: {}", raw))?;
    if ms == 0 {
        return Err("Read timeout must be greater than 0".to_string());
    }
    Ok(ms)
}

pub fn options_from_command(cmd: &Value) -> Result<ReadOptions, String> {
    let timeout_ms = cmd
        .get("timeout")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 {
        return Err("Read timeout must be greater than 0".to_string());
    }
    let llms = cmd
        .get("llms")
        .and_then(|v| v.as_str())
        .map(parse_llms_mode)
        .transpose()?;
    let headers = match cmd.get("headers") {
        Some(value) => crate::validation::headers_from_value(value)?,
        None => HashMap::new(),
    };
    // An absent key means no containment; a supplied one must list a domain.
    let allowed_domains = match cmd.get("allowedDomains") {
        Some(value) => {
            let domains = value
                .as_array()
                .map(|domains| {
                    domains
                        .iter()
                        .filter_map(|domain| domain.as_str())
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            crate::native::network::ensure_allowed_domains_not_empty(&domains)?;
            domains
        }
        None => Vec::new(),
    };
    let trust = match cmd.get("tls") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| format!("Invalid read TLS options: {e}"))?,
        None => crate::tls::TrustOptions::default(),
    };

    Ok(ReadOptions {
        raw: cmd.get("raw").and_then(|v| v.as_bool()).unwrap_or(false),
        require_md: cmd
            .get("requireMd")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        llms,
        outline: cmd
            .get("outline")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        filter: cmd
            .get("filter")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        timeout_ms,
        headers,
        allowed_domains,
        enforced_allowed_domains: Vec::new(),
        trust,
    })
}

pub fn normalize_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Read URL is empty".to_string());
    }

    let candidate = if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.contains("://")
    {
        trimmed.to_string()
    } else {
        format!("https://{}", trimmed)
    };

    let mut url = Url::parse(&candidate).map_err(|e| format!("Invalid read URL: {}", e))?;
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(format!(
                "Unsupported read URL scheme '{}': use http or https",
                scheme
            ))
        }
    }
    if url.host_str().is_none() {
        return Err("Read URL must include a host".to_string());
    }
    url.set_fragment(None);
    Ok(url)
}

struct ReadFetch {
    final_url: String,
    status: u16,
    content_type: String,
    success: bool,
    body: String,
    truncated: bool,
}

#[derive(Clone)]
struct LlmsLink {
    title: String,
    url: Url,
}

pub async fn run_read(raw_url: &str, options: ReadOptions) -> Result<Value, String> {
    let target = normalize_url(raw_url)?;
    check_allowed_url_for_options(&target, &options)?;
    let redirect_allowed_domain_sets = allowed_domain_sets_for_options(&options);
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else if let Err(e) = check_allowed_url_sets(attempt.url(), &redirect_allowed_domain_sets)
        {
            attempt.error(e)
        } else {
            attempt.follow()
        }
    });
    let client = crate::tls::apply_to_reqwest(Client::builder(), &options.trust)?
        .timeout(Duration::from_millis(options.timeout_ms))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    match options.llms {
        Some(LlmsMode::Index) => return run_llms_index(&client, &target, &options).await,
        Some(LlmsMode::Full) => return run_llms_full(&client, &target, &options).await,
        None => {}
    }

    let primary = fetch_read_url(&client, target.clone(), &options)
        .await
        .map_err(|e| format!("Read request failed: {}", e))?;

    if primary.success && direct_primary_response_is_usable(&primary, &options) {
        let (source, content) = content_from_fetch(&primary, &options)?;
        return Ok(read_json_from_content(
            &target, &primary, source, content, &options,
        ));
    }

    if !options.raw && !is_markdown_content_type(&primary.content_type) && should_try_md(&options) {
        if let Some(md_url) = markdown_fallback_url(&target) {
            match fetch_read_url(&client, md_url.clone(), &options).await {
                Ok(md)
                    if md.success
                        && markdown_fallback_content_type_is_usable(&md.content_type, &options) =>
                {
                    return Ok(read_json_from_content(
                        &target,
                        &md,
                        "path-markdown",
                        md.body.clone(),
                        &options,
                    ));
                }
                Ok(_) | Err(_) => {}
            }
        }
    }

    if primary.success && !options.require_md && is_plain_text_content_type(&primary.content_type) {
        let (source, content) = content_from_fetch(&primary, &options)?;
        return Ok(read_json_from_content(
            &target, &primary, source, content, &options,
        ));
    }

    if !options.raw && should_try_md(&options) {
        if let Some(llms) = try_llms_link(&client, &target, &options).await {
            return llms;
        }
    }

    if !primary.success {
        return Err(format!("Read failed with HTTP {}", primary.status));
    }

    let (source, content) = content_from_fetch(&primary, &options)?;
    Ok(read_json_from_content(
        &target, &primary, source, content, &options,
    ))
}

async fn run_llms_index(
    client: &Client,
    target: &Url,
    options: &ReadOptions,
) -> Result<Value, String> {
    let fetch = fetch_first_llms_file(client, target, "llms.txt", options).await?;
    let content = format_llms_index(&fetch.body, &fetch.final_url, options.filter.as_deref())?;
    Ok(read_json(target, &fetch, "llms-index", content))
}

async fn run_llms_full(
    client: &Client,
    target: &Url,
    options: &ReadOptions,
) -> Result<Value, String> {
    let fetch = fetch_first_llms_file(client, target, "llms-full.txt", options).await?;
    let content = if let Some(filter) = options.filter.as_deref() {
        filter_markdown_sections(&fetch.body, filter, "No matching llms-full.txt sections")
    } else {
        fetch.body.clone()
    };
    Ok(read_json(target, &fetch, "llms-full", content))
}

async fn try_llms_link(
    client: &Client,
    target: &Url,
    options: &ReadOptions,
) -> Option<Result<Value, String>> {
    let (llms_url, llms) = fetch_optional_llms_file(client, target, "llms.txt", options).await?;
    let link = find_llms_link_for_target(&llms.body, &llms_url, target)?;
    let fetch = fetch_read_url(client, link.url.clone(), options)
        .await
        .ok()?;
    if !fetch.success {
        return None;
    }
    if options.require_md && !is_markdown_content_type(&fetch.content_type) {
        return None;
    }
    let content = if is_html_content_type(&fetch.content_type) {
        html_to_markdownish(&fetch.body)
    } else {
        fetch.body.clone()
    };
    Some(Ok(read_json_from_content(
        target,
        &fetch,
        "llms-link",
        content,
        options,
    )))
}

async fn fetch_read_url(
    client: &Client,
    target: Url,
    options: &ReadOptions,
) -> Result<ReadFetch, String> {
    check_allowed_url_for_options(&target, options)?;
    let mut request = client
        .get(target.clone())
        .header(USER_AGENT, USER_AGENT_VALUE);
    let has_accept_header = options
        .headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("accept"));
    if !has_accept_header {
        request = request.header(ACCEPT, READ_ACCEPT);
    }
    for (key, value) in &options.headers {
        request = request.header(key, value);
    }

    let response = request.send().await.map_err(format_reqwest_error)?;
    let status = response.status().as_u16();
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let success = response.status().is_success();
    let (bytes, truncated) = read_limited_body(response).await?;
    let body = decode_read_body(&bytes, &content_type);

    Ok(ReadFetch {
        final_url,
        status,
        content_type,
        success,
        body,
        truncated,
    })
}

fn content_from_fetch(
    fetch: &ReadFetch,
    options: &ReadOptions,
) -> Result<(&'static str, String), String> {
    let content_type_base = fetch.content_type.split(';').next().unwrap_or("").trim();
    let content_type_lower = content_type_base.to_ascii_lowercase();
    if options.require_md && !is_markdown_content_type(&fetch.content_type) {
        Err(expected_markdown_error(&fetch.content_type))
    } else if options.raw {
        Ok(("raw", fetch.body.clone()))
    } else if is_markdown_like_content_type(&fetch.content_type) {
        Ok(("accept-markdown", fetch.body.clone()))
    } else if content_type_lower == "text/plain" {
        Ok(("text", fetch.body.clone()))
    } else if content_type_lower == "text/html" || content_type_lower == "application/xhtml+xml" {
        Ok(("html-fallback", html_to_markdownish(&fetch.body)))
    } else {
        Ok(("raw", fetch.body.clone()))
    }
}

fn format_reqwest_error(error: reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(err) = source {
        let part = err.to_string();
        if !part.is_empty() && !message.contains(&part) {
            message.push_str(": ");
            message.push_str(&part);
        }
        source = err.source();
    }
    message
}

fn read_json(target: &Url, fetch: &ReadFetch, source: &str, content: String) -> Value {
    json!({
        "url": target.to_string(),
        "finalUrl": fetch.final_url.clone(),
        "status": fetch.status,
        "contentType": fetch.content_type.clone(),
        "source": source,
        "truncated": fetch.truncated,
        "content": content,
    })
}

fn read_json_from_content(
    target: &Url,
    fetch: &ReadFetch,
    source: &str,
    content: String,
    options: &ReadOptions,
) -> Value {
    if options.outline {
        let outline = format_page_outline(&content, &fetch.final_url, options.filter.as_deref());
        read_json(target, fetch, &format!("{}-outline", source), outline)
    } else if let Some(filter) = options.filter.as_deref() {
        let filtered = filter_page_sections(&content, filter);
        read_json(target, fetch, &format!("{}-filtered", source), filtered)
    } else {
        read_json(target, fetch, source, content)
    }
}

pub fn read_json_from_active_html(active_url: &str, html: String, options: &ReadOptions) -> Value {
    let (source, content) = if options.raw {
        ("active-tab-raw", html)
    } else {
        ("active-tab-html", html_to_markdownish(&html))
    };
    let content = if options.outline {
        format_page_outline(&content, active_url, options.filter.as_deref())
    } else if let Some(filter) = options.filter.as_deref() {
        filter_page_sections(&content, filter)
    } else {
        content
    };
    let source = if options.outline {
        format!("{}-outline", source)
    } else if options.filter.is_some() {
        format!("{}-filtered", source)
    } else {
        source.to_string()
    };
    json!({
        "url": active_url,
        "finalUrl": active_url,
        "contentType": "text/html",
        "source": source,
        "truncated": false,
        "content": content,
    })
}

fn is_markdown_content_type(content_type: &str) -> bool {
    content_type_base(content_type).eq_ignore_ascii_case("text/markdown")
}

fn is_markdown_like_content_type(content_type: &str) -> bool {
    matches!(
        content_type_base(content_type).as_str(),
        "text/markdown" | "text/x-markdown" | "application/markdown"
    )
}

fn is_plain_text_content_type(content_type: &str) -> bool {
    content_type_base(content_type) == "text/plain"
}

fn content_type_base(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn direct_primary_response_is_usable(fetch: &ReadFetch, options: &ReadOptions) -> bool {
    options.raw
        || is_markdown_content_type(&fetch.content_type)
        || (!options.require_md && is_markdown_like_content_type(&fetch.content_type))
}

fn markdown_fallback_content_type_is_usable(content_type: &str, options: &ReadOptions) -> bool {
    if options.require_md {
        is_markdown_content_type(content_type)
    } else {
        is_markdown_like_content_type(content_type) || is_plain_text_content_type(content_type)
    }
}

fn expected_markdown_error(content_type: &str) -> String {
    let base = content_type.split(';').next().unwrap_or("").trim();
    format!(
        "Expected text/markdown, got {}",
        if base.is_empty() {
            "unknown content type"
        } else {
            base
        }
    )
}

fn is_html_content_type(content_type: &str) -> bool {
    let base = content_type_base(content_type);
    base == "text/html" || base == "application/xhtml+xml"
}

fn should_try_md(options: &ReadOptions) -> bool {
    !options
        .headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("accept"))
}

fn check_allowed_url(url: &Url, allowed_domains: &[String]) -> Result<(), String> {
    if allowed_domains.is_empty() {
        return Ok(());
    }
    let hostname = url
        .host_str()
        .ok_or_else(|| format!("No hostname in URL: {}", url))?;
    let hostname_lower = hostname.to_ascii_lowercase();
    for pattern in allowed_domains {
        let pattern = pattern.trim().to_ascii_lowercase();
        if pattern.is_empty() {
            continue;
        }
        if let Some(suffix) = pattern.strip_prefix("*.") {
            if hostname_lower == suffix || hostname_lower.ends_with(&format!(".{}", suffix)) {
                return Ok(());
            }
        } else if hostname_lower == pattern {
            return Ok(());
        }
    }
    Err(format!(
        "Domain '{}' is not in the allowed domains list",
        hostname
    ))
}

fn allowed_domain_sets_for_options(options: &ReadOptions) -> Vec<Vec<String>> {
    let mut sets = Vec::new();
    if !options.allowed_domains.is_empty() {
        sets.push(options.allowed_domains.clone());
    }
    sets.extend(options.enforced_allowed_domains.iter().cloned());
    sets
}

fn check_allowed_url_for_options(url: &Url, options: &ReadOptions) -> Result<(), String> {
    check_allowed_url(url, &options.allowed_domains)?;
    check_allowed_url_sets(url, &options.enforced_allowed_domains)
}

/// Every set here is an enforced allowlist, so an empty one allows nothing.
fn check_allowed_url_sets(url: &Url, allowed_domain_sets: &[Vec<String>]) -> Result<(), String> {
    for domains in allowed_domain_sets {
        if domains.is_empty() {
            return Err(crate::native::network::EMPTY_ALLOWED_DOMAINS_ERROR.to_string());
        }
        check_allowed_url(url, domains)?;
    }
    Ok(())
}

pub fn check_allowed_active_url_for_options(
    raw_url: &str,
    options: &ReadOptions,
) -> Result<(), String> {
    if options.allowed_domains.is_empty() && options.enforced_allowed_domains.is_empty() {
        return Ok(());
    }

    let url = Url::parse(raw_url).map_err(|e| format!("Invalid active tab URL: {}", e))?;
    match url.scheme() {
        "http" | "https" => check_allowed_url_for_options(&url, options),
        scheme => Err(format!(
            "Active tab URL scheme '{}' is not allowed by domain filter",
            scheme
        )),
    }
}

fn markdown_fallback_url(url: &Url) -> Option<Url> {
    if url.path().ends_with(".md") {
        return None;
    }
    let mut md_url = url.clone();
    let path = url.path();
    let next_path = if path == "/" || path.is_empty() {
        "/index.md".to_string()
    } else {
        format!("{}.md", path.trim_end_matches('/'))
    };
    md_url.set_path(&next_path);
    Some(md_url)
}

async fn fetch_first_llms_file(
    client: &Client,
    target: &Url,
    filename: &str,
    options: &ReadOptions,
) -> Result<ReadFetch, String> {
    let mut last_status = None;
    for url in llms_file_candidates(target, filename) {
        let fetch = fetch_read_url(client, url, options)
            .await
            .map_err(|e| format!("Read request failed: {}", e))?;
        if fetch.success {
            if is_html_content_type(&fetch.content_type) {
                last_status = Some(fetch.status);
                continue;
            }
            if options.require_md && !is_markdown_content_type(&fetch.content_type) {
                return Err(expected_markdown_error(&fetch.content_type));
            }
            return Ok(fetch);
        }
        last_status = Some(fetch.status);
    }

    match last_status {
        Some(status) => Err(format!("{} failed with HTTP {}", filename, status)),
        None => Err(format!("{} not found", filename)),
    }
}

async fn fetch_optional_llms_file(
    client: &Client,
    target: &Url,
    filename: &str,
    options: &ReadOptions,
) -> Option<(Url, ReadFetch)> {
    for url in llms_file_candidates(target, filename) {
        let fetch = fetch_read_url(client, url.clone(), options).await.ok()?;
        if fetch.success && !is_html_content_type(&fetch.content_type) {
            return Some((url, fetch));
        }
    }
    None
}

fn llms_file_candidates(url: &Url, filename: &str) -> Vec<Url> {
    let mut candidates = Vec::new();
    let mut prefixes = Vec::new();
    let path = url.path().trim_matches('/');
    if !path.is_empty() {
        let segments = path.split('/').collect::<Vec<_>>();
        for len in (1..=segments.len()).rev() {
            prefixes.push(format!("/{}", segments[..len].join("/")));
        }
    }
    prefixes.push(String::new());

    for prefix in prefixes {
        let mut candidate = url.clone();
        let path = if prefix.is_empty() {
            format!("/{}", filename)
        } else {
            format!("{}/{}", prefix.trim_end_matches('/'), filename)
        };
        candidate.set_path(&path);
        candidate.set_query(None);
        candidate.set_fragment(None);
        if !candidates
            .iter()
            .any(|existing: &Url| existing == &candidate)
        {
            candidates.push(candidate);
        }
    }

    candidates
}

fn parse_llms_links(body: &str, base_url: &Url) -> Vec<LlmsLink> {
    let mut links = Vec::new();
    for line in body.lines() {
        let Some(line) = markdown_list_item_text(line) else {
            continue;
        };
        let mut cursor = 0;
        while let Some(label_start_rel) = line[cursor..].find('[') {
            let label_start = cursor + label_start_rel;
            if label_start > 0 && line.as_bytes().get(label_start - 1) == Some(&b'!') {
                cursor = label_start + 1;
                continue;
            }
            let Some(label_end_rel) = line[label_start + 1..].find("](") else {
                break;
            };
            let label_end = label_start + 1 + label_end_rel;
            let href_start = label_end + 2;
            let Some(href_end_rel) = line[href_start..].find(')') else {
                break;
            };
            let href_end = href_start + href_end_rel;
            let title = line[label_start + 1..label_end].trim();
            let href = line[href_start..href_end]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('<')
                .trim_matches('>');
            if !title.is_empty() && !href.is_empty() {
                if let Ok(url) = base_url.join(href) {
                    links.push(LlmsLink {
                        title: title.to_string(),
                        url,
                    });
                }
            }
            cursor = href_end + 1;
        }
    }
    links
}

fn find_llms_link_for_target(body: &str, base_url: &Url, target: &Url) -> Option<LlmsLink> {
    let target_key = doc_match_key(target)?;
    let links = dedupe_llms_links(parse_llms_links(body, base_url));
    if let Some(exact) = links
        .iter()
        .find(|link| doc_match_key(&link.url).as_ref() == Some(&target_key))
    {
        return Some(exact.clone());
    }

    let target_origin = origin_key(target)?;
    let target_segment = last_doc_segment(target)?;
    let mut candidates = links
        .into_iter()
        .filter(|link| origin_key(&link.url).as_ref() == Some(&target_origin))
        .filter(|link| {
            last_doc_segment(&link.url).as_ref() == Some(&target_segment)
                || slugify_label(&link.title) == target_segment
        })
        .collect::<Vec<_>>();
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

fn markdown_list_item_text(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some(rest);
        }
    }

    let marker_end = trimmed.find(['.', ')'])?;
    if marker_end == 0 || !trimmed[..marker_end].chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    trimmed[marker_end + 1..].strip_prefix(' ')
}

fn dedupe_llms_links(mut links: Vec<LlmsLink>) -> Vec<LlmsLink> {
    let mut seen = HashSet::new();
    links.retain(|link| {
        seen.insert(format!(
            "{}\0{}",
            link.title.to_ascii_lowercase(),
            link.url.as_str()
        ))
    });
    links
}

fn doc_match_key(url: &Url) -> Option<String> {
    Some(format!("{}{}", origin_key(url)?, normalized_doc_path(url)))
}

fn origin_key(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let authority = if let Some(port) = url.port() {
        format!("{}:{}", host, port)
    } else {
        host.to_string()
    };
    Some(format!("{}://{}", url.scheme(), authority))
}

fn normalized_doc_path(url: &Url) -> String {
    let mut path = url.path().trim_end_matches('/').to_string();
    if path.is_empty() {
        path = "/".to_string();
    }
    if let Some(stripped) = path.strip_suffix(".md") {
        path = stripped.to_string();
    }
    if path.ends_with("/index") {
        path.truncate(path.len() - "/index".len());
        if path.is_empty() {
            path = "/".to_string();
        }
    }
    path
}

fn last_doc_segment(url: &Url) -> Option<String> {
    normalized_doc_path(url)
        .trim_matches('/')
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(|segment| segment.to_ascii_lowercase())
}

fn slugify_label(label: &str) -> String {
    let mut slug = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_string()
}

fn format_llms_index(body: &str, final_url: &str, filter: Option<&str>) -> Result<String, String> {
    let base = Url::parse(final_url).map_err(|e| format!("Invalid llms.txt URL: {}", e))?;
    let mut links = dedupe_llms_links(parse_llms_links(body, &base));
    if let Some(filter) = filter {
        let needle = filter.to_ascii_lowercase();
        links.retain(|link| {
            link.title.to_ascii_lowercase().contains(&needle)
                || link.url.as_str().to_ascii_lowercase().contains(&needle)
        });
    }
    if links.is_empty() {
        if filter.is_some() {
            return Ok("No matching llms.txt links".to_string());
        }
        return Ok(normalize_markdownish(body));
    }

    let mut out = format!("# llms.txt\n\nSource: {}\n", final_url);
    for link in links {
        out.push_str(&format!("\n- [{}]({})", link.title, link.url));
    }
    Ok(out)
}

struct Heading {
    level: usize,
    title: String,
}

fn format_page_outline(content: &str, final_url: &str, filter: Option<&str>) -> String {
    let mut headings = parse_markdown_headings(content);
    if let Some(filter) = filter {
        let needle = filter.to_ascii_lowercase();
        headings.retain(|heading| heading.title.to_ascii_lowercase().contains(&needle));
    }
    if headings.is_empty() {
        if filter.is_some() {
            return "No matching headings".to_string();
        }
        return "No headings found".to_string();
    }

    let mut out = format!("# Outline\n\nSource: {}\n", final_url);
    for heading in headings {
        out.push('\n');
        out.push_str(&"  ".repeat(heading.level.saturating_sub(1)));
        out.push_str("- ");
        out.push_str(&heading.title);
    }
    out
}

fn parse_markdown_headings(content: &str) -> Vec<Heading> {
    content.lines().filter_map(parse_markdown_heading).collect()
}

fn filter_page_sections(content: &str, filter: &str) -> String {
    let needle = filter.to_ascii_lowercase();
    let lines = content.lines().collect::<Vec<_>>();
    let headings = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| parse_markdown_heading(line).map(|heading| (index, heading)))
        .collect::<Vec<_>>();

    let mut sections = Vec::new();
    let mut captured_until = 0;
    for (i, (start, heading)) in headings.iter().enumerate() {
        if *start < captured_until || !heading.title.to_ascii_lowercase().contains(&needle) {
            continue;
        }
        let end = headings[i + 1..]
            .iter()
            .find(|(_, next)| next.level <= heading.level)
            .map(|(index, _)| *index)
            .unwrap_or(lines.len());
        captured_until = end;
        sections.push(lines[*start..end].join("\n").trim().to_string());
    }

    if !sections.is_empty() {
        return sections.join("\n\n");
    }

    filter_markdown_sections(content, filter, "No matching page sections")
}

fn parse_markdown_heading(line: &str) -> Option<Heading> {
    let trimmed = line.trim_start();
    let level = trimmed.chars().take_while(|ch| *ch == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.is_empty()
        && !rest
            .chars()
            .next()
            .map(char::is_whitespace)
            .unwrap_or(false)
    {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim();
    if title.is_empty() {
        None
    } else {
        Some(Heading {
            level,
            title: title.to_string(),
        })
    }
}

fn filter_markdown_sections(body: &str, filter: &str, no_match_message: &str) -> String {
    let needle = filter.to_ascii_lowercase();
    let mut sections: Vec<String> = Vec::new();
    let mut current = String::new();

    for line in body.lines() {
        if line.trim_start().starts_with('#') && !current.trim().is_empty() {
            if current.to_ascii_lowercase().contains(&needle) {
                sections.push(current.trim().to_string());
            }
            current.clear();
        }
        current.push_str(line);
        current.push('\n');
    }

    if !current.trim().is_empty() && current.to_ascii_lowercase().contains(&needle) {
        sections.push(current.trim().to_string());
    }

    if !sections.is_empty() {
        return sections.join("\n\n");
    }

    let matching_lines = body
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains(&needle))
        .collect::<Vec<_>>();
    if matching_lines.is_empty() {
        no_match_message.to_string()
    } else {
        matching_lines.join("\n")
    }
}

async fn read_limited_body(response: reqwest::Response) -> Result<(Vec<u8>, bool), String> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        let remaining = BODY_LIMIT.saturating_sub(bytes.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((bytes, truncated))
}

/// Bytes inspected for an early `<meta>` charset declaration.
const META_PRESCAN_LIMIT: usize = 4096;

/// Decodes the capped body once. Precedence: BOM, HTTP charset, an early
/// HTML-only `<meta>` declaration, then lossy UTF-8.
fn decode_read_body(bytes: &[u8], content_type: &str) -> String {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _) = encoding.decode_without_bom_handling(&bytes[bom_len..]);
        return text.into_owned();
    }
    if let Some(encoding) = charset_from_content_type(content_type)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
    {
        let (text, _) = encoding.decode_without_bom_handling(bytes);
        return text.into_owned();
    }
    if is_html_content_type(content_type) {
        if let Some(encoding) = charset_from_html_meta(bytes)
            .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
            .map(html_meta_encoding)
        {
            let (text, _) = encoding.decode_without_bom_handling(bytes);
            return text.into_owned();
        }
    }
    String::from_utf8_lossy(bytes).to_string()
}

/// The `<meta>` prescan can only match bytes that are ASCII-compatible, so a
/// UTF-16 declaration cannot describe the stream it appears in. The HTML5
/// prescan rule maps it to UTF-8 instead of decoding the page as mojibake.
fn html_meta_encoding(encoding: &'static encoding_rs::Encoding) -> &'static encoding_rs::Encoding {
    if encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE {
        encoding_rs::UTF_8
    } else {
        encoding
    }
}

/// Splits on `separator` while ignoring separators inside quoted values.
fn split_quoted(value: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quote = None;
    for (index, ch) in value.char_indices() {
        match quote {
            Some(expected) if ch == expected => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == separator => {
                parts.push(&value[start..index]);
                start = index + ch.len_utf8();
            }
            None => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

/// The `charset` parameter of a Content-Type header, ignoring text inside
/// quoted parameter values.
fn charset_from_content_type(content_type: &str) -> Option<String> {
    let mut parameters = split_quoted(content_type, ';').into_iter();
    parameters.next()?;
    parameters.find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
            })
            .unwrap_or(value)
            .trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// Scans the start of the document for a complete `<meta>` tag declaring a
/// charset. A quote-aware tokenizer skips comments and quoted attribute values
/// of other tags, `<script>` and `<style>` bodies are skipped as raw text, and
/// a `<meta>` tag only counts when its `>` closes inside the window.
fn charset_from_html_meta(bytes: &[u8]) -> Option<String> {
    let window = &bytes[..bytes.len().min(META_PRESCAN_LIMIT)];
    let mut cursor = 0;
    while cursor < window.len() {
        if window[cursor] != b'<' {
            cursor += 1;
            continue;
        }
        let rest = &window[cursor..];
        if rest.starts_with(b"<!--") {
            cursor += find_subslice(&rest[4..], b"-->")? + 4 + 3;
            continue;
        }
        if rest.starts_with(b"<!") || rest.starts_with(b"<?") {
            let (_, consumed) = read_tag(&rest[2..])?;
            cursor += 2 + consumed;
            continue;
        }
        let after = &rest[1..];
        let name_len = after
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-' || **byte == b':')
            .count();
        if name_len == 0 {
            cursor += 1;
            continue;
        }
        let name = &after[..name_len];
        // Script and style bodies are raw text, not markup: a `<meta>` string
        // inside one must not win, and an unbalanced `<` or quote inside one
        // must not end the prescan.
        if name.eq_ignore_ascii_case(b"script") || name.eq_ignore_ascii_case(b"style") {
            cursor += 1 + name_len + skip_raw_text_element(&after[name_len..], name)?;
            continue;
        }
        let (tag, consumed) = read_tag(&after[name_len..])?;
        if name.eq_ignore_ascii_case(b"meta") {
            if let Some(label) = charset_from_meta_tag(tag) {
                return Some(label);
            }
        }
        cursor += 1 + name_len + consumed;
    }
    None
}

/// Advances past a `<script>` or `<style>` body to just after its closing tag,
/// or `None` when the raw-text element does not close inside the slice.
fn skip_raw_text_element(after_name: &[u8], name: &[u8]) -> Option<usize> {
    let mut needle = Vec::with_capacity(name.len() + 2);
    needle.extend_from_slice(b"</");
    needle.extend_from_slice(name);
    let mut from = 0;
    while let Some(at) = find_subslice(&after_name[from..], &needle) {
        let after_needle = from + at + needle.len();
        match after_name.get(after_needle) {
            None => return None,
            Some(byte) if byte.is_ascii_whitespace() || *byte == b'/' || *byte == b'>' => {
                let close = after_name[after_needle..]
                    .iter()
                    .position(|byte| *byte == b'>')?;
                return Some(after_needle + close + 1);
            }
            Some(_) => from = after_needle,
        }
    }
    None
}

/// Returns the tag body up to `>` and how many bytes it consumed, or `None`
/// when the tag does not close inside the slice.
fn read_tag(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let mut quote = None;
    for (index, byte) in bytes.iter().enumerate() {
        match quote {
            Some(expected) if *byte == expected => quote = None,
            Some(_) => {}
            None if *byte == b'"' || *byte == b'\'' => quote = Some(*byte),
            None if *byte == b'>' => return Some((&bytes[..index], index + 1)),
            None => {}
        }
    }
    None
}

fn parse_attributes(tag: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(tag);
    let bytes = text.as_bytes();
    let mut attributes = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
            && bytes[index] != b'/'
        {
            index += 1;
        }
        if name_start == index {
            index += 1;
            continue;
        }
        let name = String::from_utf8_lossy(&bytes[name_start..index]).to_string();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
                let quote = bytes[index];
                index += 1;
                let value_start = index;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
                value = String::from_utf8_lossy(&bytes[value_start..index]).to_string();
                index += 1;
            } else {
                let value_start = index;
                while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                value = String::from_utf8_lossy(&bytes[value_start..index]).to_string();
            }
        }
        attributes.push((name, value));
    }
    attributes
}

fn charset_from_meta_tag(tag: &[u8]) -> Option<String> {
    let attributes = parse_attributes(tag);
    let attribute = |wanted: &str| {
        attributes
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.as_str())
    };
    if let Some(label) = attribute("charset") {
        let label = label.trim();
        if !label.is_empty() {
            return Some(label.to_string());
        }
    }
    if !attribute("http-equiv")?
        .trim()
        .eq_ignore_ascii_case("content-type")
    {
        return None;
    }
    charset_from_content_type(attribute("content").unwrap_or(""))
}

fn html_to_markdownish(html: &str) -> String {
    let stripped = strip_ignored_html_blocks(html);
    let mut out = String::new();
    let mut chars = stripped.chars().peekable();
    let mut in_pre = false;

    while let Some(ch) = chars.next() {
        if ch != '<' {
            out.push(ch);
            continue;
        }

        let mut tag = String::new();
        for next in chars.by_ref() {
            if next == '>' {
                break;
            }
            tag.push(next);
        }
        handle_html_tag(&tag, &mut out, &mut in_pre);
    }

    let decoded = decode_html_entities(&out);
    if in_pre {
        normalize_markdownish(&format!("{}\n```", decoded))
    } else {
        normalize_markdownish(&decoded)
    }
}

fn strip_ignored_html_blocks(html: &str) -> String {
    let mut remaining = html.to_string();
    for tag in ["script", "style", "noscript", "svg", "head"] {
        remaining = strip_tag_block(&remaining, tag);
    }
    remaining
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    let lower = input.to_ascii_lowercase();
    let close = format!("</{}>", tag);

    while let Some(start) = find_open_tag(&lower, tag, cursor) {
        out.push_str(&input[cursor..start]);
        let after_start = lower[start..]
            .find('>')
            .map(|idx| start + idx + 1)
            .unwrap_or(input.len());
        if let Some(close_rel) = lower[after_start..].find(&close) {
            cursor = after_start + close_rel + close.len();
        } else {
            cursor = input.len();
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn find_open_tag(lower: &str, tag: &str, cursor: usize) -> Option<usize> {
    let needle = format!("<{}", tag);
    let mut search = cursor;
    while let Some(rel) = lower[search..].find(&needle) {
        let start = search + rel;
        let after_name = start + needle.len();
        let is_boundary = lower
            .as_bytes()
            .get(after_name)
            .map(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'))
            .unwrap_or(true);
        if is_boundary {
            return Some(start);
        }
        search = after_name;
    }
    None
}

fn handle_html_tag(raw: &str, out: &mut String, in_pre: &mut bool) {
    let tag = raw.trim();
    if tag.is_empty() || tag.starts_with('!') || tag.starts_with('?') {
        return;
    }
    let closing = tag.starts_with('/');
    let name = tag
        .trim_start_matches('/')
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_ascii_lowercase();

    if closing {
        match name.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section" | "article"
            | "main" | "header" | "footer" | "nav" | "blockquote" | "li" | "tr" | "table"
            | "ul" | "ol" => out.push_str("\n\n"),
            "pre" => {
                out.push_str("\n```\n\n");
                *in_pre = false;
            }
            _ => {}
        }
        return;
    }

    match name.as_str() {
        "br" => out.push('\n'),
        "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav"
        | "blockquote" | "table" | "tr" | "ul" | "ol" => out.push_str("\n\n"),
        "li" => out.push_str("\n- "),
        "h1" => out.push_str("\n\n# "),
        "h2" => out.push_str("\n\n## "),
        "h3" => out.push_str("\n\n### "),
        "h4" => out.push_str("\n\n#### "),
        "h5" => out.push_str("\n\n##### "),
        "h6" => out.push_str("\n\n###### "),
        "pre" => {
            out.push_str("\n\n```\n");
            *in_pre = true;
        }
        _ => {}
    }
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }

        let mut entity = String::new();
        while let Some(&next) = chars.peek() {
            if next == ';' {
                chars.next();
                break;
            }
            if entity.len() >= 16 || next.is_whitespace() || next == '&' {
                break;
            }
            entity.push(next);
            chars.next();
        }

        match decode_entity(&entity) {
            Some(decoded) => out.push(decoded),
            None => {
                out.push('&');
                out.push_str(&entity);
            }
        }
    }
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

fn normalize_markdownish(input: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_count = 0;
    let mut in_fence = false;

    for raw in input.lines() {
        let line = if in_fence {
            raw.trim_end().to_string()
        } else {
            raw.split_whitespace().collect::<Vec<_>>().join(" ")
        };

        if line.trim() == "```" {
            in_fence = !in_fence;
        }

        if line.trim().is_empty() {
            blank_count += 1;
            if blank_count <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_count = 0;
            lines.push(line);
        }
    }

    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests;
