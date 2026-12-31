//! Saved flows: record a task once in the browser, then replay its
//! first-party API requests directly over HTTP.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::actions::HarEntry;
use slots::Field;

mod auto;
mod hint;
mod hosts;
pub mod http;
mod jar;
#[cfg(test)]
mod memory;
mod model;
pub mod net;
mod outcome;
pub mod page;
mod recorder;
#[cfg(test)]
pub(crate) use recorder::stable_command;
pub mod replay;
mod send;
mod slots;
mod template;

pub use auto::{auto_candidate_starts, auto_save, AutoInput};
pub use hint::*;
pub use hosts::*;
pub use http::*;
pub use model::*;
pub use net::{is_local_by_name, is_non_public_ip, recorded_local_host, Reach, RecordedReach};
pub use outcome::*;
pub use recorder::*;
pub use replay::*;
pub use send::*;
pub use template::{Body, Parts, Slot};

// ---------------------------------------------------------------------------
// Request selection
// ---------------------------------------------------------------------------

/// Shortest typed value that is templated into a request. A shorter one is not
/// distinctive enough to replace safely (a bare digit turns up in paths, ids,
/// and unrelated fields), so it is no param at all: it stays literal in the
/// requests, and the recorded command keeps the value instead of its
/// placeholder.
const MIN_TEMPLATED_VALUE_CHARS: usize = 3;

const TELEMETRY_PATH_MARKERS: &[&str] = &[
    "/collect",
    "/track",
    "/beacon",
    "/analytics",
    "/pixel",
    "/telemetry",
    "/metrics",
    "/log",
    "/rum",
    "/sentry",
];

/// How a recorded request header is treated.
#[derive(Debug, PartialEq)]
enum HeaderClass {
    /// Carries a credential the session supplies at run time. Never saved; a
    /// request recorded with one may get a 401 or 403 over HTTP.
    Credential,
    /// Per-connection or session-owned. Never saved.
    Dropped,
    /// Set by the browser itself; saved, but not sent by an in-page fetch.
    BrowserSet,
    Kept,
}

/// The slot a header value is written in. A header that carries a URL holds
/// percent-encoded text, so its placeholders bind the way a URL's do.
fn header_slot(lower: &str) -> Slot {
    if matches!(lower, "referer" | "origin") {
        Slot::Url
    } else {
        Slot::Raw
    }
}

/// API-key headers a site hands every visitor, so a flow sends them as
/// recorded: Algolia's searchable key rides in a header the same way it rides
/// in a query, which is why `is_credential_param` leaves the name alone too.
/// Any other API-key header is treated as a credential, because a key a page
/// sends can be a secret and dropping it fails a run where leaking it does not.
pub(crate) const PUBLISHABLE_KEY_HEADERS: &[&str] = &["x-algolia-api-key"];

fn classify_header(name: &str) -> HeaderClass {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "authorization" | "proxy-authorization" => HeaderClass::Credential,
        // Kept in step with `is_credential_header` in `actions.rs`, which asks
        // the same question of the headers a command sets: a page that sends an
        // `X-Api-Key` on a first-party call carries a credential there too, and
        // a saved flow must not keep it.
        _ if lower.contains("token") || lower.contains("csrf") => HeaderClass::Credential,
        _ if (lower.contains("api-key") || lower.contains("apikey"))
            && !PUBLISHABLE_KEY_HEADERS.contains(&lower.as_str()) =>
        {
            HeaderClass::Credential
        }
        "cookie" | "host" | "content-length" | "connection" | "accept-encoding" => {
            HeaderClass::Dropped
        }
        "user-agent" | "referer" | "origin" | "accept-language" | "priority" | "dnt" => {
            HeaderClass::BrowserSet
        }
        _ if lower.starts_with("sec-") => HeaderClass::BrowserSet,
        // Per-request tracing and client identity: not part of what a flow replays.
        "x-client-ip" | "x-forwarded-for" | "x-real-ip" | "forwarded" | "traceparent"
        | "tracestate" | "x-request-id" | "request-id" | "x-amzn-trace-id" | "sentry-trace"
        | "baggage" | "cf-connecting-ip" | "true-client-ip" => HeaderClass::Dropped,
        _ => HeaderClass::Kept,
    }
}

fn is_telemetry(url: &str) -> bool {
    let path = url::Url::parse(url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    TELEMETRY_PATH_MARKERS
        .iter()
        .any(|m| path == *m || path.starts_with(&format!("{}/", m)) || path.ends_with(m))
}

fn is_api_entry(e: &HarEntry, policy: &HostPolicy) -> bool {
    matches!(e.resource_type.as_str(), "XHR" | "Fetch")
        && e.mime_type.contains("json")
        && e.status.map(|s| (200..300).contains(&s)).unwrap_or(false)
        && policy.allows_url(&e.url)
        && !is_telemetry(&e.url)
}

// ---------------------------------------------------------------------------
// Response signatures
// ---------------------------------------------------------------------------

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

const SIGNATURE_DEPTH: usize = 3;

/// Shape of a JSON body, a few levels deep: object keys with their types,
/// and the element shape for arrays.
pub fn signature(v: &Value) -> Value {
    signature_at(v, SIGNATURE_DEPTH)
}

fn signature_at(v: &Value, depth: usize) -> Value {
    match v {
        Value::Object(map) if depth > 0 => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sig = Map::new();
            for k in keys {
                sig.insert(k.clone(), signature_at(&map[k], depth - 1));
            }
            json!({ "object": sig })
        }
        Value::Array(items) if depth > 0 => match items.first() {
            Some(first) => json!({ "array": signature_at(first, depth - 1) }),
            None => json!({ "array": null }),
        },
        other => json!({ "scalar": type_name(other) }),
    }
}

/// The `ok`/`success` booleans a recorded body reports as `true` at its root.
/// A recorded `false` says the call failed, so it is never kept as an expected
/// value.
fn ok_flags(body: &Value) -> Vec<(String, bool)> {
    let Some(map) = body.as_object() else {
        return Vec::new();
    };
    ["ok", "success"]
        .iter()
        .filter(|key| map.get(**key).and_then(Value::as_bool) == Some(true))
        .map(|key| (key.to_string(), true))
        .collect()
}

fn signature_type(sig: &Value) -> &str {
    if sig.get("object").is_some() {
        "object"
    } else if sig.get("array").is_some() {
        "array"
    } else {
        sig.get("scalar")
            .and_then(|t| t.as_str())
            .unwrap_or("unknown")
    }
}

/// Every key the recording saw must still be there with the same type. New
/// keys are fine; a missing or retyped key means the contract moved.
pub fn signature_matches(recorded: &Value, current: &Value) -> Result<(), String> {
    matches_at(recorded, current, "", false)
}

/// Like `signature_matches`, but a recorded count may be missing: many APIs
/// drop the totals when a list is empty. A missing list is never accepted.
fn matches_without_counts(recorded: &Value, current: &Value) -> bool {
    matches_at(recorded, current, "", true).is_ok()
}

/// A non-empty list in `body` under a key the recording did not have, to name
/// as where a missing recorded list went. A list whose elements are the same
/// type as the missing one's comes first.
pub(crate) fn moved_list(recorded: &Value, body: &Value) -> Option<String> {
    let current = signature_at(body, 8);
    let mut lost = Vec::new();
    missing_lists(recorded, &current, "", &mut lost);
    let mut found = Vec::new();
    appeared_lists(recorded, &current, "", &mut found);
    let same_type = |elem: &Value| {
        lost.iter()
            .any(|l| signature_type(l) == signature_type(elem))
    };
    found
        .iter()
        .find(|(_, elem)| same_type(elem))
        .or(found.first())
        .map(|(p, _)| p.clone())
}

/// Element shapes of the recorded lists that `current` no longer has.
fn missing_lists(recorded: &Value, current: &Value, path: &str, out: &mut Vec<Value>) {
    let Some(rec) = recorded.get("object").and_then(|v| v.as_object()) else {
        return;
    };
    let cur = current.get("object").and_then(|v| v.as_object());
    for (key, sig) in rec {
        let child = if path.is_empty() {
            key.clone()
        } else {
            format!("{}.{}", path, key)
        };
        match cur.and_then(|c| c.get(key)) {
            Some(cur_sig) => missing_lists(sig, cur_sig, &child, out),
            None => lists_within(sig, &child, &mut |_, elem| out.push(elem.clone())),
        }
    }
}

/// Non-empty lists in `current` under keys the recording did not have, with their element shape.
fn appeared_lists(recorded: &Value, current: &Value, path: &str, out: &mut Vec<(String, Value)>) {
    let Some(cur) = current.get("object").and_then(|v| v.as_object()) else {
        return;
    };
    let rec = recorded.get("object").and_then(|v| v.as_object());
    for (key, sig) in cur {
        let child = if path.is_empty() {
            key.clone()
        } else {
            format!("{}.{}", path, key)
        };
        match rec.and_then(|r| r.get(key)) {
            None => lists_within(sig, &child, &mut |p, elem| {
                if !elem.is_null() {
                    out.push((p.to_string(), elem.clone()))
                }
            }),
            Some(rec_sig) => appeared_lists(rec_sig, sig, &child, out),
        }
    }
}

/// Calls `f` with the path and element shape of each list at or under `sig`.
/// A recorded list that was cut off by the signature depth has no element shape.
fn lists_within(sig: &Value, path: &str, f: &mut dyn FnMut(&str, &Value)) {
    if signature_type(sig) == "array" {
        f(path, sig.get("array").unwrap_or(&Value::Null));
    } else if let Some(map) = sig.get("object").and_then(|v| v.as_object()) {
        for (k, v) in map {
            let child = if path.is_empty() {
                k.clone()
            } else {
                format!("{}.{}", path, k)
            };
            lists_within(v, &child, f);
        }
    }
}

fn matches_at(
    recorded: &Value,
    current: &Value,
    path: &str,
    counts_optional: bool,
) -> Result<(), String> {
    let (rec_ty, cur_ty) = (signature_type(recorded), signature_type(current));
    if rec_ty == "null" || cur_ty == "null" {
        return Ok(());
    }
    if rec_ty != cur_ty {
        let at = if path.is_empty() {
            "response".to_string()
        } else {
            format!("'{}'", path)
        };
        return Err(format!("{} changed from {} to {}", at, rec_ty, cur_ty));
    }
    if let (Some(rec), Some(cur)) = (
        recorded.get("object").and_then(|v| v.as_object()),
        current.get("object").and_then(|v| v.as_object()),
    ) {
        for (key, sig) in rec {
            let child = if path.is_empty() {
                key.clone()
            } else {
                format!("{}.{}", path, key)
            };
            match cur.get(key) {
                // Counts and totals often go with an empty list.
                None if counts_optional && signature_type(sig) == "number" => {}
                None => return Err(format!("key '{}' is missing", child)),
                Some(cur_sig) => matches_at(sig, cur_sig, &child, counts_optional)?,
            }
        }
    }
    if let (Some(rec), Some(cur)) = (recorded.get("array"), current.get("array")) {
        if !rec.is_null() && !cur.is_null() {
            matches_at(rec, cur, &format!("{}[]", path), counts_optional)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Params
// ---------------------------------------------------------------------------

pub fn parse_params(cmd: &Value) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    if let Some(obj) = cmd.get("params").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let value = v
                .as_str()
                .ok_or(format!("param '{}' must be a string", k))?;
            out.push((k.clone(), value.to_string()));
        }
    }
    Ok(out)
}

fn map_strings(v: &mut Value, f: &dyn Fn(&str) -> Result<String, String>) -> Result<(), String> {
    match v {
        Value::String(s) => *s = f(s)?,
        Value::Array(items) => {
            for item in items {
                map_strings(item, f)?;
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                map_strings(item, f)?;
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

pub struct SaveInput<'a> {
    pub name: &'a str,
    pub recorder: &'a FlowRecorder,
    /// The recorded steps this flow covers.
    pub commands: &'a [(u64, Value)],
    pub description: Option<&'a str>,
    pub entries: &'a [HarEntry],
    pub params: &'a [(String, String)],
    pub output: Option<&'a str>,
    pub created_at: String,
    /// The page shows a password field at save time.
    pub login_wall: bool,
    /// Hosts the browser reached only at non-public addresses, which still
    /// resolve only to non-public addresses at save time.
    pub local_names: &'a [(String, net::Reach)],
}

/// `Local` for a start host named by a domain that the recording reached
/// only at non-public addresses; a host the URL already marks local, or a
/// public one, records nothing.
fn recorded_reach(start: &str, local_names: &[(String, net::Reach)]) -> Option<net::Reach> {
    let host = url::Url::parse(start)
        .ok()?
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if net::Reach::of_start(start) != net::Reach::Public {
        return None;
    }
    local_names
        .iter()
        .find(|(h, _)| *h == host)
        .map(|(_, reach)| *reach)
}

fn start_url(commands: &[(u64, Value)]) -> Option<String> {
    commands.iter().find_map(|(_, c)| {
        (c.get("action").and_then(|a| a.as_str()) == Some("navigate"))
            .then(|| c.get("url").and_then(|u| u.as_str()).map(String::from))
            .flatten()
    })
}

pub fn describe_command(cmd: &Value) -> String {
    let action = cmd.get("action").and_then(|a| a.as_str()).unwrap_or("?");
    let target = cmd
        .get("locator")
        .and_then(|l| l.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["url", "selector", "name", "text", "value"]
                .iter()
                .find_map(|k| cmd.get(*k).and_then(|v| v.as_str()))
        });
    match target {
        Some(t) => format!("{} {}", action, t),
        None => action.to_string(),
    }
}

/// How a dropped request is named: its path without the query, with any
/// segment that holds a secret hidden. When the secret is unknown, only the host.
pub(super) fn dropped_name(e: &HarEntry, secrets: &[String], known: bool) -> String {
    let Ok(url) = url::Url::parse(&e.url) else {
        return format!("{} ?", e.method);
    };
    if !known {
        return format!("{} {}", e.method, url.host_str().unwrap_or("?"));
    }
    let path: Vec<String> = url
        .path()
        .split('/')
        .map(|seg| {
            let decoded = percent_decode_lossless(seg);
            let hit = secrets.iter().any(|s| {
                let escaped = serde_json::to_string(s).unwrap_or_default();
                seg.contains(s.as_str())
                    || seg.contains(urlencoding::encode(s).as_ref())
                    || seg.contains(escaped.trim_matches('"'))
                    || decoded.contains(s.as_str())
            });
            if hit { "<redacted>" } else { seg }.to_string()
        })
        .collect();
    let path = path.join("/");
    if holds_secret(&path, secrets) {
        return format!("{} {}", e.method, url.host_str().unwrap_or("?"));
    }
    format!("{} {}", e.method, path)
}

pub(super) fn carries_secret(e: &HarEntry, secrets: &[String]) -> bool {
    holds_secret(&e.url, secrets)
        || e.post_data
            .as_deref()
            .is_some_and(|t| holds_secret(t, secrets))
        || e.request_headers
            .iter()
            .any(|(_, v)| holds_secret(v, secrets))
}

/// Whether `text` holds a secret as is, form-encoded, percent-encoded or JSON-escaped.
fn holds_secret(text: &str, secrets: &[String]) -> bool {
    secrets.iter().any(|secret| {
        let encoded = urlencoding::encode(secret);
        let escaped = serde_json::to_string(secret).unwrap_or_default();
        let escaped = escaped.trim_matches('"');
        text.contains(secret.as_str())
            || text.contains(encoded.as_ref())
            || text.contains(escaped)
            || decoded_forms(text)
                .iter()
                .any(|d| d.contains(secret.as_str()))
    })
}

/// Percent decoding that never fails: an escape that does not form valid
/// UTF-8 stays exactly as written, so the rest of the text is still compared.
fn percent_decode_lossless(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    // Decoded bytes of a run of escapes, each with the source it came from.
    let mut run: Vec<(u8, &str)> = Vec::new();
    let flush = |run: &mut Vec<(u8, &str)>, out: &mut String| {
        let raw: Vec<u8> = run.iter().map(|(b, _)| *b).collect();
        let mut at = 0;
        while at < raw.len() {
            match std::str::from_utf8(&raw[at..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(e) => {
                    let good = at + e.valid_up_to();
                    out.push_str(std::str::from_utf8(&raw[at..good]).unwrap_or(""));
                    let end = good + e.error_len().unwrap_or(raw.len() - good);
                    for (_, src) in &run[good..end] {
                        out.push_str(src);
                    }
                    at = end;
                }
            }
        }
        run.clear();
    };
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                run.push(((h * 16 + l) as u8, &text[i..i + 3]));
                i += 3;
                continue;
            }
        }
        flush(&mut run, &mut out);
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    flush(&mut run, &mut out);
    out
}

/// A request text as the server reads it: form encoding (`+` is a space),
/// percent encoding, and the strings inside a JSON body, whose escapes the
/// parser resolves.
fn decoded_forms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    out.push(percent_decode_lossless(&text.replace('+', " ")));
    out.push(percent_decode_lossless(text));
    if let Ok(json) = serde_json::from_str::<Value>(text) {
        let mut strings = Vec::new();
        collect_scalars(&json, &mut strings);
        out.extend(strings);
    }
    out
}

/// Data a recorded request can answer with: the JSON body of an API call,
/// or each JSON block embedded in a first-party HTML document (Next.js
/// `__NEXT_DATA__`, JSON-LD, framework state), for sites that render on the
/// server.
fn candidates<'a>(
    tagged: &[&'a HarEntry],
    policy: &HostPolicy,
) -> Vec<(&'a HarEntry, Value, Option<Value>)> {
    let mut out = Vec::new();
    for e in tagged.iter().copied() {
        let Some(body) = e
            .response_body
            .as_deref()
            .filter(|_| !e.response_body_base64)
        else {
            continue;
        };
        if is_api_entry(e, policy) {
            if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                out.push((e, parsed, None));
            }
        } else if is_document_entry(e, policy) {
            for (spec, parsed) in embedded_json(body) {
                out.push((e, parsed, Some(spec)));
            }
        }
    }
    out
}

fn is_document_entry(e: &HarEntry, policy: &HostPolicy) -> bool {
    e.resource_type == "Document"
        && e.method == "GET"
        && e.mime_type.contains("html")
        && e.status.map(|s| (200..300).contains(&s)).unwrap_or(false)
        && policy.allows_url(&e.url)
}

/// `<script>` blocks whose whole content is a JSON object or array, each with
/// a spec that finds it again: its `id` if it has one, else its position.
pub fn embedded_json(html: &str) -> Vec<(Value, Value)> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    let mut index = 0;
    while let Some(start) = lower[pos..].find("<script") {
        let open = pos + start;
        let Some(tag_end) = lower[open..].find('>').map(|i| open + i) else {
            break;
        };
        let Some(close) = lower[tag_end..].find("</script").map(|i| tag_end + i) else {
            break;
        };
        let attrs = &html[open + 7..tag_end];
        let content = html[tag_end + 1..close].trim();
        pos = close + 8;
        let ty = attr(attrs, "type").unwrap_or_default().to_ascii_lowercase();
        if !(ty.is_empty() || ty.contains("json")) {
            continue;
        }
        let content = assigned_value(content).unwrap_or(content);
        if !(content.starts_with('{') || content.starts_with('[')) {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(content) else {
            continue;
        };
        let spec = match attr(attrs, "id") {
            Some(id) => json!({ "scriptId": id }),
            None => json!({ "scriptIndex": index }),
        };
        index += 1;
        out.push((spec, parsed));
    }
    out
}

/// The JSON in a script that only assigns it: `window.__context__ = {...};`.
fn assigned_value(content: &str) -> Option<&str> {
    let eq = content.find('=')?;
    let target = content[..eq].trim();
    let target = ["window.", "self.", "var ", "let ", "const "]
        .iter()
        .find_map(|p| target.strip_prefix(p))
        .unwrap_or(target)
        .trim();
    let simple = !target.is_empty()
        && target.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '[' | ']' | '"' | '\'')
        });
    simple.then(|| content[eq + 1..].trim().trim_end_matches(';').trim())
}

fn attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let at = lower.find(&format!("{}=", name))?;
    let rest = &attrs[at + name.len() + 1..];
    let (quote, rest) = match rest.chars().next()? {
        q @ ('"' | '\'') => (q, &rest[1..]),
        _ => (' ', rest),
    };
    let end = rest
        .find(|c: char| c == quote || (quote == ' ' && c == '>'))
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Pull the recorded JSON block back out of a document body.
pub fn extract_embedded(html: &str, spec: &Value) -> Option<String> {
    embedded_json(html)
        .into_iter()
        .find(|(s, _)| {
            (spec.get("scriptId").is_some() && s.get("scriptId") == spec.get("scriptId"))
                || (spec.get("scriptIndex").is_some()
                    && s.get("scriptIndex") == spec.get("scriptIndex"))
        })
        .map(|(_, v)| v.to_string())
}

/// Params the agent passed, plus query values of the start URL that the
/// recorded requests sent too (`?q=tea` -> param `q`), including the page
/// itself when its HTML embeds the data.
fn with_page_query_params(
    start: &str,
    policy: &HostPolicy,
    given: &[(String, String)],
    entries: &[HarEntry],
) -> Vec<(String, String)> {
    let mut out = given.to_vec();
    let Ok(url) = url::Url::parse(start) else {
        return out;
    };
    for (key, value) in url.query_pairs() {
        let (key, value) = (key.into_owned(), value.into_owned());
        if value.chars().count() < 3 || out.iter().any(|(k, v)| *k == key || *v == value) {
            continue;
        }
        let encoded = urlencoding::encode(&value).into_owned();
        let sent = entries.iter().any(|e| {
            (is_api_entry(e, policy)
                || (is_document_entry(e, policy)
                    && e.response_body
                        .as_deref()
                        .is_some_and(|b| !embedded_json(b).is_empty())))
                && (e.url.contains(&encoded)
                    || e.post_data.as_deref().is_some_and(|b| b.contains(&value)))
        });
        if sent {
            out.push((key, value));
        }
    }
    out
}

/// The first `--param` whose value never stood whole in a request the flow
/// sends, with the reason. Such a param fills nothing, so a run would send the
/// recorded value and the save refuses instead. Only the places a request
/// carries data count: its URL, its body, and a header that is not the
/// browser's `Referer` or `Origin`, which repeat a page rather than send a
/// field. A placeholder in a recorded command is no use either, since the
/// requests a run sends are what the param has to reach. What a value would
/// fill is read through `Field`, so a host, a field name, a placeholder and a
/// header the client formats hold no data and cannot count as a literal copy.
fn unreached_param(
    flow: &Flow,
    explicit: &[(String, String)],
    typed: &[(String, String)],
) -> Option<String> {
    let mut sent: Vec<Field> = Vec::new();
    let mut persisted: Vec<Field> = Vec::new();
    for request in flow.requests() {
        sent.push(Field::Url(request.url.clone()));
        persisted.push(Field::Url(request.url.clone()));
        for (k, v) in &request.headers {
            let page = matches!(k.to_ascii_lowercase().as_str(), "referer" | "origin");
            let field = if page {
                Field::Page(v.clone())
            } else {
                Field::Header {
                    name: k.to_ascii_lowercase(),
                    value: v.clone(),
                }
            };
            persisted.push(field);
            if !page {
                sent.push(Field::Header {
                    name: k.to_ascii_lowercase(),
                    value: v.clone(),
                });
            }
        }
        if let Some(body) = &request.body {
            sent.push(Field::Text(body.clone()));
            persisted.push(Field::Text(body.clone()));
        }
    }
    for write in &flow.writes {
        persisted.push(Field::Url(write.url.clone()));
    }
    for (name, value) in explicit {
        let placeholder = format!("{{{{{}}}}}", name);
        if sent.iter().any(|field| field.raw().contains(&placeholder)) {
            continue;
        }
        return Some(if sent.iter().any(|field| field.holds_loose(value)) {
            format!(
                "--param {} was only recorded inside a longer value, never as a whole path segment, query value, header or field, so it would fill nothing; nothing was saved",
                name
            )
        } else {
            format!(
                "--param {} was not recorded as a whole path segment, query value, header or field in any saved request, so it would fill nothing; nothing was saved",
                name
            )
        });
    }
    for (name, value) in typed {
        // A value shorter than [`MIN_TEMPLATED_VALUE_CHARS`] is never a param:
        // it is too common to replace inside a request, so its requests keep it
        // literal and the step keeps the recorded value. Nothing to check.
        if value.chars().count() < MIN_TEMPLATED_VALUE_CHARS {
            continue;
        }
        let placeholder = format!("{{{{{}}}}}", name);
        let reached = sent.iter().any(|field| field.raw().contains(&placeholder));
        let personal = is_pii_param_name(name) || looks_like_email(value);
        // A typed value that still sits literally inside any saved request URL,
        // header, body, or write URL would be persisted and sent verbatim even
        // when another request parameterized it. Personal values fail on any
        // raw/encoded match; all other typed values fail on any residual match
        // (keeping a path-segment word boundary only for pure ASCII-alphabetic
        // words that already reached a placeholder, so `/api/team` does not
        // collide with a parameterized `tea`).
        let leaked = if personal {
            persisted.iter().any(|field| field.holds_anywhere(value))
        } else {
            persisted
                .iter()
                .any(|field| field.holds_residual(value, reached))
        };
        if leaked {
            return Some(format!(
                "typed param {} was only recorded inside a longer value, never as a whole path segment, query value, header or field, so it would remain literal in the saved request; nothing was saved",
                name
            ));
        }
    }
    None
}

/// The page a saved range starts on: its first `open`, else the page the
/// first step ran on, else the page open when capture began.
pub(super) fn save_start_url(commands: &[(u64, Value)], recorder: &FlowRecorder) -> Option<String> {
    start_url(commands)
        .or_else(|| {
            commands
                .first()
                .and_then(|(seq, _)| recorder.meta.get(seq))
                .and_then(|m| m.from_url.clone())
                .filter(|u| u.starts_with("http"))
        })
        .or_else(|| recorder.page_url.clone().filter(|u| u.starts_with("http")))
}

/// An unfinished entry that could still become a flow request: it is
/// first-party, not telemetry, an XHR/Fetch or a document, and its response
/// (if the headers already arrived) is not a stream.
pub(super) fn may_become_candidate(e: &HarEntry, policy: &HostPolicy) -> bool {
    if !policy.allows_url(&e.url) || is_telemetry(&e.url) {
        return false;
    }
    let mime = e.mime_type.to_ascii_lowercase();
    match e.resource_type.as_str() {
        "XHR" | "Fetch" => mime.is_empty() || mime.contains("json"),
        "Document" => mime.is_empty() || mime.contains("html"),
        _ => false,
    }
}

/// Build the flow file and the save report from what was recorded.
pub fn build_flow(input: SaveInput<'_>) -> Result<(Flow, Value), String> {
    let start = save_start_url(input.commands, input.recorder)
        .ok_or("nothing to save: the flow has no `open <url>` command and no page was open")?;
    let host = host_of(&start).ok_or("the flow's start URL has no host")?;
    let base = base_domain(&host);
    let policy = HostPolicy::from_start(&start);
    // Values typed into ordinary fields are params: the step keeps a
    // placeholder, and a `--param` with the same value names it. `all_typed`
    // keeps every typed value in the saved range (even when `--param` also
    // names it) so residual-literal checks cover every typed input.
    //
    // A value shorter than [`MIN_TEMPLATED_VALUE_CHARS`] is not a param: it is
    // too common to replace inside a request, so the requests keep it literal,
    // and a param that fills nothing would let a run name a value the flow
    // keeps sending the recorded one for. Such a step keeps the recorded value
    // instead, which is what the request carries.
    let mut typed: Vec<(String, String)> = Vec::new();
    let mut all_typed: Vec<(String, String)> = Vec::new();
    let mut literal_typed: Vec<(String, String)> = Vec::new();
    let mut renames: Vec<(String, String)> = Vec::new();
    for (name, value, seq) in &input.recorder.typed {
        if !input.commands.iter().any(|(s, _)| s == seq) {
            continue;
        }
        let mut name = name.clone();
        if let Some((explicit, _)) = input.params.iter().find(|(_, v)| v == value) {
            if *explicit != name && !renames.iter().any(|(from, _)| *from == name) {
                renames.push((name, explicit.clone()));
            }
            if !all_typed.iter().any(|(n, v)| n == explicit && v == value) {
                all_typed.push((explicit.clone(), value.clone()));
            }
            continue;
        }
        if input.params.iter().any(|(n, _)| *n == name) {
            let renamed = format!("{}_typed", name);
            renames.push((name, renamed.clone()));
            name = renamed;
        }
        if value.chars().count() < MIN_TEMPLATED_VALUE_CHARS {
            if !literal_typed.iter().any(|(n, _)| *n == name) {
                literal_typed.push((name.clone(), value.clone()));
            }
        } else if !typed.iter().any(|(n, _)| *n == name) {
            typed.push((name.clone(), value.clone()));
        }
        if !all_typed.iter().any(|(n, v)| *n == name && v == value) {
            all_typed.push((name, value.clone()));
        }
    }
    let commands: Vec<(u64, Value)> = input
        .commands
        .iter()
        .map(|(seq, cmd)| {
            let mut cmd = cmd.clone();
            let _ = map_strings(&mut cmd, &|text| {
                let mut text = text.to_string();
                for (name, value) in &literal_typed {
                    text = text.replace(&format!("{{{{{}}}}}", name), value);
                }
                for (from, to) in &renames {
                    text = text.replace(&format!("{{{{{}}}}}", from), &format!("{{{{{}}}}}", to));
                }
                Ok(text)
            });
            (*seq, cmd)
        })
        .collect();
    let mut explicit_and_typed = input.params.to_vec();
    explicit_and_typed.extend(typed.iter().cloned());
    // The names the agent passed or typed itself, which name what a run is
    // asked for: a request that carries one of them is the flow's default
    // answer, ahead of a request that only carries a value read from a
    // response.
    let mut user_params: Vec<String> = input.params.iter().map(|(n, _)| n.clone()).collect();
    for (name, _) in &typed {
        if !user_params.contains(name) {
            user_params.push(name.clone());
        }
    }
    let mut given = with_page_query_params(&start, &policy, &explicit_and_typed, input.entries);

    let mut steps: Vec<Step> = Vec::new();
    let mut gaps = Vec::new();
    let mut dropped_headers: Vec<String> = Vec::new();
    let mut request_ids: Vec<String> = Vec::new();
    let mut bodies: Vec<(String, Value)> = Vec::new();
    let mut secret_requests: Vec<String> = Vec::new();
    let mut secret_dropped: Vec<String> = Vec::new();
    let mut har_ids: HashMap<String, String> = HashMap::new();
    // The id each request had in the capture (`s<seq>r<n>`), which `flow
    // steps` numbering gives, next to its id in the saved range.
    let mut capture_ids: Vec<(String, String)> = Vec::new();
    // Recorded Referer values, to restore if a page-query param turns out to
    // be carried by the Referer alone.
    let mut referers: Vec<(String, String, String)> = Vec::new();

    for (index, (seq, cmd)) in commands.iter().enumerate() {
        let tagged: Vec<&HarEntry> = input
            .entries
            .iter()
            .filter(|e| input.recorder.request_tags.get(&e.request_id) == Some(seq))
            .collect();
        let mut requests: Vec<Request> = Vec::new();
        let mut seen = Vec::new();
        for (e, parsed, extract) in candidates(&tagged, &policy) {
            let known = carries_secret(e, &input.recorder.secrets);
            if known || input.recorder.unknown_secret_seqs.contains(seq) {
                if !secret_requests.contains(&e.request_id) {
                    secret_requests.push(e.request_id.clone());
                    let what = dropped_name(e, &input.recorder.secrets, known);
                    let verb = if known { "carried" } else { "may carry" };
                    secret_dropped.push(format!("{} {}", what, verb));
                    gaps.push(json!({
                        "step": index + 1,
                        "command": describe_command(cmd),
                        "reason": format!(
                            "{} {} a value typed or pasted into a secret field, so it was not saved; fill a non-secret field or use a declared tool for a reusable flow",
                            what, verb
                        ),
                    }));
                }
                continue;
            }
            let key = format!(
                "{} {} {} {}",
                e.method,
                e.url,
                e.post_data.as_deref().unwrap_or(""),
                extract.as_ref().map(|x| x.to_string()).unwrap_or_default()
            );
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let body_len = serde_json::to_string(&parsed).map(|t| t.len()).unwrap_or(0);
            let mut headers = BTreeMap::new();
            let mut stripped_auth = false;
            for (k, v) in &e.request_headers {
                let lower = k.to_ascii_lowercase();
                if lower.starts_with(':') {
                    continue;
                }
                let class = classify_header(&lower);
                if matches!(class, HeaderClass::Credential | HeaderClass::Dropped) {
                    if class == HeaderClass::Credential {
                        stripped_auth = true;
                    }
                    if !dropped_headers.contains(&lower) && lower != "host" {
                        dropped_headers.push(lower);
                    }
                    continue;
                }
                if lower == "referer" {
                    referers.push((
                        format!("s{}r{}", index + 1, requests.len() + 1),
                        k.clone(),
                        v.clone(),
                    ));
                }
                // A header that repeats a page binds placeholders inside its
                // URL; any other header carries a param only as its whole
                // value, so a typed word that reads as a token inside a media
                // type or a list is left as recorded.
                headers.insert(
                    k.clone(),
                    match header_slot(&lower) {
                        Slot::Url => template::templatize(v, &given, Slot::Url),
                        _ => slots::templatize_header(&lower, v, &given),
                    },
                );
            }
            let item_fields = item_fields(&parsed);
            let id = format!("s{}r{}", index + 1, requests.len() + 1);
            // A write's response is not a source: the flow would have to send it.
            if !is_write(&e.method, e.post_data.as_deref()) {
                bodies.push((id.clone(), parsed.clone()));
            }
            request_ids.push(id.clone());
            capture_ids.push((format!("s{}r{}", seq, requests.len() + 1), id.clone()));
            har_ids.insert(id.clone(), e.request_id.clone());
            requests.push(Request {
                id,
                method: e.method.clone(),
                url: template::templatize(&e.url, &given, Slot::Url),
                headers,
                body: e
                    .post_data
                    .as_deref()
                    .map(|b| template::templatize_body(b, &given, &e.request_headers)),
                tier: None,
                expect: Expect {
                    status: e.status.map(|s| s as u16),
                    mime: e.mime_type.clone(),
                    signature: signature(&parsed),
                    bytes: body_len as u64,
                    item_fields,
                    extract,
                    ok_flags: ok_flags(&parsed),
                    // A key with a dot in it cannot be told from a nested path.
                    list: main_list(&parsed)
                        .and_then(|(path, _)| path)
                        .filter(|path| !list_gone(path, &parsed)),
                    stripped_auth,
                },
            });
        }
        let action = cmd.get("action").and_then(|a| a.as_str()).unwrap_or("");
        let interactive = matches!(
            action,
            "navigate"
                | "click"
                | "dblclick"
                | "fill"
                | "type"
                | "press"
                | "select"
                | "check"
                | "uncheck"
                | "submit"
                | "getbyrole"
        );
        if requests.is_empty() && interactive {
            let reason = if input.login_wall && index + 1 == input.commands.len() {
                "the page asked for a login; this step needs an account, and the flow stops before it"
            } else if tagged.is_empty() {
                "no network traffic while this command ran"
            } else if tagged.iter().any(|e| policy.allows_url(&e.url)) {
                "first-party traffic was documents or static files, not a JSON API"
            } else {
                "only third-party traffic"
            };
            // `kind` marks the reason a step with no request gets, so a save
            // can replace it; the save report does not carry it.
            let kind = if reason.starts_with("the page asked") {
                "login-wall"
            } else {
                "no-requests"
            };
            gaps.push(json!({
                "step": index + 1,
                "command": describe_command(cmd),
                "reason": reason,
                "kind": kind,
            }));
        }
        steps.push(Step {
            seq: *seq,
            ok: input.recorder.is_ok(*seq),
            command: cmd.clone(),
            requests,
        });
    }

    if request_ids.is_empty() && !secret_dropped.is_empty() {
        return Err(format!(
            "no first-party JSON requests could be saved for {}: {} a value typed into a secret field, so not saved. To make a reusable flow, fill a non-secret field or use a declared tool",
            base,
            secret_dropped.join(" and ")
        ));
    }
    if request_ids.is_empty() {
        return Err(format!(
            "no first-party JSON requests were recorded for {}; this flow has nothing to replay over HTTP",
            base
        ));
    }
    // A page-query value that only a Referer carries is the page's address,
    // not an input of the requests: keep the recorded Referer.
    let unused: Vec<String> = given
        .iter()
        .filter(|(k, _)| {
            !input.params.iter().any(|(n, _)| n == k) && !typed.iter().any(|(n, _)| n == k)
        })
        .map(|(k, _)| k.clone())
        .filter(|k| {
            let placeholder = format!("{{{{{}}}}}", k);
            let used = steps.iter().flat_map(|s| s.requests.iter()).any(|r| {
                r.url.contains(&placeholder)
                    || r.body.as_deref().is_some_and(|b| b.contains(&placeholder))
                    || r.headers.iter().any(|(h, v)| {
                        !h.eq_ignore_ascii_case("referer") && v.contains(&placeholder)
                    })
            });
            !used
        })
        .collect();
    if !unused.is_empty() {
        given.retain(|(k, _)| !unused.contains(k));
        for req in steps.iter_mut().flat_map(|s| s.requests.iter_mut()) {
            for (id, key, original) in &referers {
                if *id == req.id {
                    let kept = template::templatize(
                        original,
                        &given,
                        header_slot(&key.to_ascii_lowercase()),
                    );
                    req.headers.insert(key.clone(), kept);
                }
            }
        }
    }
    let page_segments: Vec<String> = url::Url::parse(&start)
        .ok()
        .and_then(|u| u.path_segments().map(|p| p.map(String::from).collect()))
        .unwrap_or_default();
    let links = link_requests(&mut steps, &bodies, &har_ids, &page_segments, &given);
    let mut params: Vec<Param> = given
        .iter()
        .map(|(k, v)| {
            if input.params.iter().any(|(n, _)| n == k) {
                Param {
                    name: k.clone(),
                    example: Some(v.clone()),
                    source: ParamSource::Typed,
                    from: None,
                }
            } else if typed.iter().any(|(n, _)| n == k) {
                Param {
                    name: k.clone(),
                    example: None,
                    source: ParamSource::Typed,
                    from: None,
                }
            } else {
                Param {
                    name: k.clone(),
                    example: Some(v.clone()),
                    source: ParamSource::Query,
                    from: Some(ParamFrom {
                        page_query: Some(k.clone()),
                        ..ParamFrom::default()
                    }),
                }
            }
        })
        .collect();
    for (name, _) in &typed {
        if !given.iter().any(|(n, _)| n == name) {
            params.push(Param {
                name: name.clone(),
                example: None,
                source: ParamSource::Typed,
                from: None,
            });
        }
    }
    params.extend(links.params);
    let output = match input.output {
        Some(id) if request_ids.iter().any(|r| r == id) => {
            let url_of = |saved: &str| {
                steps
                    .iter()
                    .flat_map(|s| s.requests.iter())
                    .find(|r| r.id == saved)
                    .map(|r| r.url.clone())
                    .unwrap_or_default()
            };
            match capture_ids.iter().find(|(c, saved)| c == id && saved != id) {
                Some((_, other)) => {
                    return Err(format!(
                        "{id} is ambiguous: saved {id} ({}) or capture {id}, saved as {other} ({}); \
                         use --output with one of them after renumbering the range, or save from step 1",
                        url_of(id),
                        url_of(other)
                    ));
                }
                None => id.to_string(),
            }
        }
        Some(id) => match capture_ids.iter().find(|(c, _)| c == id) {
            Some((_, saved)) => saved.clone(),
            None => {
                let mut valid: Vec<String> = request_ids.clone();
                for (c, s) in &capture_ids {
                    if c != s {
                        valid.push(c.clone());
                    }
                }
                return Err(format!(
                    "unknown request id '{}' for --output; valid ids: {}",
                    id,
                    valid.join(", ")
                ));
            }
        },
        None => default_output(&steps, &user_params),
    };

    let item_fields = steps
        .iter()
        .flat_map(|s| s.requests.iter())
        .find(|r| r.id == output)
        .map(|r| r.expect.item_fields.clone())
        .unwrap_or_default();
    // A recorded flag is part of the format a run checks, so a file that keeps
    // one says so in its version.
    let version = if steps
        .iter()
        .flat_map(|s| &s.requests)
        .any(|r| !r.expect.ok_flags.is_empty())
    {
        FLOW_VERSION_OK_FLAGS
    } else {
        FLOW_VERSION
    };
    let (writes, pinning_writes) = collect_writes(&input, &policy, &given, &har_ids);
    let flow = Flow {
        version,
        name: input.name.to_string(),
        origin: host.clone(),
        start_url: start.clone(),
        allowed_hosts: policy.hosts().to_vec(),
        reach: recorded_reach(&start, input.local_names),
        created_at: input.created_at.clone(),
        created_by: Some(CreatedBy {
            tool: "agent-browser".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }),
        description: input.description.map(String::from),
        redacted_steps: commands
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| c["redacted"] == true)
            .map(|(i, _)| i + 1)
            .collect(),
        params,
        output: output.clone(),
        item_fields,
        provenance: "observed".to_string(),
        verified_at: None,
        writes,
        steps,
    };
    let mut flow = flow;
    scrub(&mut flow, &input.recorder.secrets);
    // A `--param` that no saved request or replayed command can carry would be
    // dropped from the run, so the save refuses instead of writing a flow that
    // quietly sends the recorded value.
    if let Some(message) = unreached_param(&flow, input.params, &all_typed) {
        return Err(message);
    }

    // A write the flow does not keep as a request (a form post, a non-JSON
    // mutation) cannot be repeated over HTTP: its effect stays in the site's
    // session, so every request a run sends starts on the replay tier, which
    // repeats the recorded steps, and the report says why. Only a write the
    // site answered can change that session: a beacon still loading at save
    // (a `keepalive` fetch) or a one-way `navigator.sendBeacon` set no state a
    // later response reads. A write to another site changes nothing the flow
    // reads back, so it pins nothing.
    let output_step = flow
        .steps
        .iter()
        .position(|s| s.requests.iter().any(|r| r.id == output));
    let unkept: Vec<(usize, String, String)> = flow
        .writes
        .iter()
        .filter(|w| flow.request(&w.id).is_none() && policy.allows_url(&w.url))
        .filter(|w| pinning_writes.contains(&w.id))
        .filter(|w| output_step.is_some_and(|at| w.step <= at + 1))
        .map(|w| (w.step, w.method.clone(), w.url.clone()))
        .collect();
    if !unkept.is_empty() {
        // Pinning only the output would leave an earlier kept write on HTTP,
        // where it lands before the replay and makes the replay refuse.
        let sent = dependencies(&flow, &output);
        for req in flow.steps.iter_mut().flat_map(|s| s.requests.iter_mut()) {
            if sent.contains(&req.id) {
                req.tier = Some(Tier::Replay);
            }
        }
        for (step, method, url) in &unkept {
            let command = flow
                .steps
                .get(step.saturating_sub(1))
                .map(|s| describe_command(&s.command))
                .unwrap_or_default();
            gaps.push(json!({
                "step": step,
                "command": command,
                "reason": format!(
                    "step {} sent {} {}, which a run cannot repeat over HTTP: the site kept it in the session, so the flow answers {} from the replay tier, which repeats the recorded steps",
                    step, method, url, output
                ),
            }));
        }
    }

    let requests_report: Vec<Value> = flow
        .requests()
        .map(|r| {
            json!({
                "id": r.id,
                "method": r.method,
                "url": r.url,
                "bytes": r.expect.bytes,
            })
        })
        .collect();

    let mut report = json!({
        "name": input.name,
        "origin": host,
        "steps": input.commands.len(),
        "requests": requests_report,
        "output": output,
        "params": flow.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "detectedParams": flow.params.iter().filter(|p| p.from.is_some()).collect::<Vec<_>>(),
        "references": links.references,
        "writes": flow.writes,
        "gaps": gaps,
        "droppedHeaders": dropped_headers,
        "verified": false,
    });
    // The report names commands from the recording; they pass the same
    // scrub as the file.
    if let Some(gaps) = report["gaps"].as_array_mut() {
        for g in gaps {
            if let Some(text) = g["command"].as_str() {
                let clean = scrub_command_text(text, &input.recorder.secrets);
                g["command"] = json!(clean);
            }
        }
    }
    Ok((flow, report))
}

/// A `describe_command` line with its URL and any known secret scrubbed.
fn scrub_command_text(text: &str, secrets: &[String]) -> String {
    if holds_secret(text, secrets) {
        let action = text.split(' ').next().unwrap_or("");
        return format!("{action} {REDACTED}");
    }
    match text.split_once(' ') {
        Some((action, target)) => match scrub_url(target) {
            Some(clean) => format!("{action} {clean}"),
            None => text.to_string(),
        },
        None => text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Params and references found in the recording
// ---------------------------------------------------------------------------

struct Links {
    /// Values that came from an item of an earlier list: the agent picks one.
    params: Vec<Param>,
    /// Values that came from a single field of an earlier response: filled in
    /// at run time from that response.
    references: Vec<Value>,
}

/// Values a request sends: query values, path segments and JSON body scalars.
fn sent_values(req: &Request) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(url) = url::Url::parse(&req.url) {
        out.extend(url.query_pairs().map(|(_, v)| v.into_owned()));
        if let Some(segs) = url.path_segments() {
            out.extend(segs.map(|s| {
                urlencoding::decode(s)
                    .map(|d| d.into_owned())
                    .unwrap_or_default()
            }));
        }
    }
    if let Some(body) = req
        .body
        .as_deref()
        .and_then(|b| serde_json::from_str::<Value>(b).ok())
    {
        collect_scalars(&body, &mut out);
    }
    // Short values (ids like "1", flags like "es") match unrelated fields by chance.
    out.retain(|v| v.chars().count() >= 3 && !v.contains("{{"));
    out.sort();
    out.dedup();
    out
}

fn collect_scalars(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => m.values().for_each(|c| collect_scalars(c, out)),
        Value::Array(a) => a.iter().for_each(|c| collect_scalars(c, out)),
        Value::String(s) => out.push(s.clone()),
        Value::Number(n) => out.push(n.to_string()),
        _ => {}
    }
}

fn looks_generated(v: &str) -> bool {
    let mixed_case =
        v.chars().any(|c| c.is_ascii_uppercase()) && v.chars().any(|c| c.is_ascii_lowercase());
    v.chars().count() >= 6 && (v.chars().any(|c| c.is_ascii_digit()) || mixed_case)
}

/// Replace a value, plain or URL-encoded, with a placeholder.
fn replace_value(text: &str, value: &str, placeholder: &str) -> String {
    let encoded = urlencoding::encode(value).into_owned();
    replace_token(
        &replace_token(text, &encoded, placeholder),
        value,
        placeholder,
    )
}

/// Replace `needle` only where it stands alone, not inside a longer word:
/// `401` in `theater=401`, never in `14011`.
fn replace_token(text: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(needle) {
        let before = rest[..i].chars().next_back();
        let after = rest[i + needle.len()..].chars().next();
        let bounded = !before.is_some_and(word) && !after.is_some_and(word);
        out.push_str(&rest[..i]);
        out.push_str(if bounded { with } else { needle });
        rest = &rest[i + needle.len()..];
    }
    out.push_str(rest);
    out
}

/// Where `needle` sits in `body`, as a path like `token` or `data[].sessionId`,
/// and whether the path crosses a list.
fn find_value(body: &Value, needle: &str, path: &str) -> Option<(String, bool)> {
    match body {
        Value::Object(m) => m.iter().find_map(|(k, v)| {
            let child = if path.is_empty() {
                k.clone()
            } else {
                format!("{}.{}", path, k)
            };
            find_value(v, needle, &child)
        }),
        Value::Array(a) => a
            .iter()
            .find_map(|v| find_value(v, needle, &format!("{}[]", path)))
            .map(|(p, _)| (p, true)),
        Value::String(s) if s == needle => Some((path.to_string(), false)),
        Value::Number(n) if n.to_string() == needle => Some((path.to_string(), false)),
        _ => None,
    }
}

fn link_requests(
    steps: &mut [Step],
    bodies: &[(String, Value)],
    har_ids: &HashMap<String, String>,
    page_segments: &[String],
    given: &[(String, String)],
) -> Links {
    let mut links = Links {
        params: Vec::new(),
        references: Vec::new(),
    };
    let given_values: Vec<&str> = given.iter().map(|(_, v)| v.as_str()).collect();
    // Path segments of each request, to tell a response value that is the
    // site's own structure (`api`, `v10`) from one the run chooses.
    let segments: HashMap<String, Vec<String>> = steps
        .iter()
        .flat_map(|s| s.requests.iter())
        .map(|r| {
            let segs = url::Url::parse(&r.url)
                .ok()
                .and_then(|u| u.path_segments().map(|p| p.map(String::from).collect()))
                .unwrap_or_default();
            (r.id.clone(), segs)
        })
        .collect();
    // Position of every request, writes included, so a write can take a value
    // from any response that came before it.
    let rank: HashMap<String, usize> = steps
        .iter()
        .flat_map(|s| s.requests.iter())
        .enumerate()
        .map(|(i, r)| (r.id.clone(), i))
        .collect();
    for step in steps.iter_mut() {
        for req in step.requests.iter_mut() {
            let id = req.id.clone();
            let own = rank.get(&id).copied().unwrap_or(0);
            let earlier: Vec<(String, Value)> = bodies
                .iter()
                .filter(|(from, _)| rank.get(from).is_some_and(|r| *r < own))
                .cloned()
                .collect();
            for value in sent_values(req) {
                // The page's own path (owner, repo, section) is the site's
                // structure, not a choice the run makes.
                if given_values.contains(&value.as_str()) || page_segments.contains(&value) {
                    continue;
                }
                // Blocks of the same document are one response, not a chain.
                let same_response = |from: &str| {
                    har_ids.get(from).is_some() && har_ids.get(from) == har_ids.get(&id)
                };
                // The latest response that holds the value supplies it, except
                // an echo: a response whose own request path already has the
                // value just repeats it. A list is preferred over a single field.
                let sources: Vec<(String, String, bool)> = earlier
                    .iter()
                    .rev()
                    .filter(|(from, _)| !same_response(from))
                    .filter(|(from, _)| {
                        !segments.get(from).is_some_and(|segs| segs.contains(&value))
                    })
                    .filter_map(|(from, body)| {
                        find_value(body, &value, "").map(|(p, l)| (from.clone(), p, l))
                    })
                    .collect();
                let Some((from, path, in_list)) = sources
                    .iter()
                    .find(|(_, _, l)| *l)
                    .or(sources.first())
                    .cloned()
                else {
                    continue;
                };
                // A value in the path of a request sent before that response
                // could have supplied it, or of the request it came from, is
                // structure rather than data from that response.
                let own_rank = rank.get(&from).copied().unwrap_or(0);
                let structural = segments.iter().any(|(rid, segs)| {
                    rank.get(rid).is_some_and(|r| *r <= own_rank) && segs.contains(&value)
                });
                if structural {
                    continue;
                }
                // Words and codes like "es-AR" or "public" repeat across a site's
                // responses; only generated values (ids, keys) are worth chaining.
                if !in_list && !looks_generated(&value) {
                    continue;
                }
                let placeholder = if in_list {
                    let field = path
                        .rsplit(['.', ']'])
                        .next()
                        .map(|f| {
                            f.chars()
                                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect::<String>()
                        })
                        .filter(|f| !f.is_empty())
                        .unwrap_or_else(|| "value".to_string());
                    let name = match links
                        .params
                        .iter()
                        .find(|p| p.example.as_deref() == Some(value.as_str()))
                    {
                        Some(p) => p.name.clone(),
                        None => {
                            let mut name = field.clone();
                            let mut n = 2;
                            while links.params.iter().any(|p| p.name == name)
                                || given.iter().any(|(k, _)| *k == name)
                            {
                                name = format!("{}{}", field, n);
                                n += 1;
                            }
                            links.params.push(Param {
                                name: name.clone(),
                                example: Some(value.clone()),
                                source: ParamSource::Response,
                                from: Some(ParamFrom {
                                    request: Some(from.clone()),
                                    list: Some(path.clone()),
                                    ..ParamFrom::default()
                                }),
                            });
                            name
                        }
                    };
                    format!("{{{{{}}}}}", name)
                } else {
                    links
                        .references
                        .push(json!({ "request": id, "from": from, "path": path }));
                    format!("{{{{@{}.{}}}}}", from, path)
                };
                req.url = replace_value(&req.url, &value, &placeholder);
                req.body = req
                    .body
                    .as_deref()
                    .map(|b| replace_value(b, &value, &placeholder));
            }
        }
    }
    links
}

/// Request ids a request needs answers from, in run order.
pub fn dependencies(flow: &Flow, id: &str) -> Vec<String> {
    // A flow with no output answers with nothing in particular, so a run
    // sends every request and every write goes through the gate.
    if id.is_empty() {
        return flow.requests().map(|r| r.id.clone()).collect();
    }
    let refs_of = |rid: &str| -> Vec<String> {
        flow.request(rid)
            .map(|r| {
                let text = format!("{} {}", r.url, r.body.as_deref().unwrap_or(""));
                text.match_indices("{{@")
                    .filter_map(|(i, _)| text[i + 3..].split('.').next().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let expand = |needed: &mut Vec<String>| {
        let mut i = 0;
        while i < needed.len() {
            for dep in refs_of(&needed[i].clone()) {
                if !needed.contains(&dep) {
                    needed.push(dep);
                }
            }
            i += 1;
        }
    };
    let mut needed = vec![id.to_string()];
    // A site keeps what a write changed in its session, not only in a value a
    // later request reads back, so every kept write before the output request
    // is a prerequisite the run sends first. When a request this run needs,
    // the output's own dependencies included, already starts at replay, the
    // replay repeats the recorded steps and sends those writes itself: sending
    // an earlier unpinned write over HTTP first makes that replay refuse to
    // repeat it.
    if let Some(at) = flow.requests().position(|r| r.id == id) {
        let mut prereqs: Vec<String> = flow
            .requests()
            .take(at)
            .filter(|r| flow.write(&r.id).is_some())
            .map(|r| r.id.clone())
            .collect();
        loop {
            let mut candidate = needed.clone();
            candidate.extend(prereqs.iter().cloned());
            expand(&mut candidate);
            let replay_pins: Vec<String> = candidate
                .iter()
                .filter(|req| send::starts_at_replay(flow, req))
                .cloned()
                .collect();
            let kept: Vec<String> = prereqs
                .iter()
                .filter(|req| replay_pins.is_empty() || send::starts_at_replay(flow, req))
                .cloned()
                .collect();
            let mut next = needed.clone();
            for pin in &replay_pins {
                if !next.contains(pin) {
                    next.push(pin.clone());
                }
            }
            if kept.len() == prereqs.len() && next.len() == needed.len() {
                needed = candidate;
                break;
            }
            needed = next;
            prereqs = kept;
        }
    } else {
        expand(&mut needed);
    }
    flow.requests()
        .map(|r| r.id.clone())
        .filter(|r| needed.iter().any(|n| n == r))
        .collect()
}

/// Field names an agent can pass to `--where` and `--fields`: the keys of the
/// first item of the response's main list, with one level of dotted paths.
fn item_fields(body: &Value) -> Vec<String> {
    let Some((_, items)) = main_list(body) else {
        return Vec::new();
    };
    let Some(first) = items.first().and_then(|i| i.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, v) in first {
        match v.as_object() {
            Some(child) if !child.is_empty() => {
                out.extend(child.keys().map(|c| format!("{}.{}", k, c)))
            }
            _ => out.push(k.clone()),
        }
    }
    out
}

/// The request the flow answers with when the agent does not pick one: a
/// request that carries a param the agent passed or typed, else one that uses
/// any param, else the largest response. A value read from a response is not
/// what the run was asked for, so a step that only repeats them never wins
/// over a step that carries the agent's own.
fn default_output(steps: &[Step], user_params: &[String]) -> String {
    let requests: Vec<&Request> = steps.iter().flat_map(|s| s.requests.iter()).collect();
    let uses = |r: &Request, name: &str| {
        let slot = format!("{{{{{}}}}}", name);
        r.url.contains(&slot) || r.body.as_deref().is_some_and(|b| b.contains(&slot))
    };
    let own_params = |r: &Request| user_params.iter().filter(|n| uses(r, n)).count();
    let uses_param =
        |r: &&Request| r.url.contains("{{") || r.body.as_deref().is_some_and(|b| b.contains("{{"));
    let pool: Vec<&Request> = if requests.iter().any(|r| own_params(r) > 0) {
        requests
            .iter()
            .copied()
            .filter(|r| own_params(r) > 0)
            .collect()
    } else if requests.iter().any(uses_param) {
        requests.iter().copied().filter(uses_param).collect()
    } else {
        requests
    };
    pool.iter()
        .max_by_key(|r| (own_params(r), r.expect.bytes))
        .map(|r| r.id.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Output shaping
// ---------------------------------------------------------------------------

/// `--where field=value` (case-insensitive substring), `--fields a,b.c`, `--limit n`.
#[derive(Default)]
pub struct Shape {
    pub filters: Vec<(String, String)>,
    pub fields: Vec<String>,
    pub limit: Option<usize>,
}

impl Shape {
    pub fn from_cmd(cmd: &Value) -> Shape {
        let filters = cmd
            .get("where")
            .and_then(|v| v.as_object())
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_lowercase()))
                    .collect()
            })
            .unwrap_or_default();
        let fields = cmd
            .get("fields")
            .and_then(|v| v.as_str())
            .map(|f| {
                f.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let limit = cmd
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        Shape {
            filters,
            fields,
            limit,
        }
    }

    fn is_empty(&self) -> bool {
        self.filters.is_empty() && self.fields.is_empty() && self.limit.is_none()
    }
}

fn lookup<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |cur, key| cur.get(key))
}

fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The list the response is about: the body itself if it is an array, else
/// the heaviest list of objects anywhere in it (GraphQL nests it under `data`).
fn main_list(body: &Value) -> Option<(Option<String>, &Vec<Value>)> {
    if let Some(items) = body.as_array() {
        return Some((None, items));
    }
    let mut best: Option<(String, &Vec<Value>)> = None;
    collect_lists(body, "", &mut best);
    best.map(|(k, v)| (Some(k), v))
}

fn collect_lists<'a>(v: &'a Value, path: &str, best: &mut Option<(String, &'a Vec<Value>)>) {
    let Some(map) = v.as_object() else { return };
    for (k, child) in map {
        let here = if path.is_empty() {
            k.clone()
        } else {
            format!("{}.{}", path, k)
        };
        match child {
            Value::Array(items) if items.first().is_some_and(|i| i.is_object()) => {
                // The heaviest list, not the longest: GraphQL metadata (cache
                // hints, errors) can have more entries than the data.
                let weight =
                    |l: &Vec<Value>| serde_json::to_string(l).map(|t| t.len()).unwrap_or(0);
                if best.as_ref().is_none_or(|(_, b)| weight(items) > weight(b)) {
                    *best = Some((here, items));
                }
            }
            Value::Object(_) => collect_lists(child, &here, best),
            _ => {}
        }
    }
}

/// Whether the list at the recorded path in `body` is gone: absent or no
/// longer an array. A list that is present and empty is not gone.
pub(crate) fn list_gone(path: &str, body: &Value) -> bool {
    !lookup(body, path).is_some_and(|v| v.is_array())
}

/// Field names used in `--where` or `--fields` that no item has.
pub fn unknown_fields(body: &Value, shape: &Shape) -> Vec<String> {
    let Some((_, items)) = main_list(body) else {
        return Vec::new();
    };
    if items.is_empty() {
        return Vec::new();
    }
    shape
        .filters
        .iter()
        .map(|(f, _)| f)
        .chain(shape.fields.iter())
        .filter(|f| !items.iter().any(|item| lookup(item, f).is_some()))
        .cloned()
        .collect()
}

pub fn apply_shape(body: Value, shape: &Shape) -> Value {
    if shape.is_empty() {
        return body;
    }
    let Some((key, items)) = main_list(&body) else {
        return body;
    };
    let total = items.len();
    let mut matched = 0usize;
    let mut kept = Vec::new();
    for item in items.iter().filter(|item| {
        shape.filters.iter().all(|(path, needle)| {
            lookup(item, path)
                .map(|v| as_text(v).to_lowercase().contains(needle.as_str()))
                .unwrap_or(false)
        })
    }) {
        matched += 1;
        if shape.limit.is_some_and(|limit| kept.len() >= limit) {
            continue;
        }
        if shape.fields.is_empty() {
            kept.push(item.clone());
        } else {
            let mut out = Map::new();
            for f in &shape.fields {
                if let Some(v) = lookup(item, f) {
                    out.insert(f.clone(), v.clone());
                }
            }
            kept.push(Value::Object(out));
        }
    }
    json!({ "list": key, "total": total, "matched": matched, "items": kept })
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

pub fn flows_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AGENT_BROWSER_FLOWS_DIR") {
        return PathBuf::from(dir);
    }
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".agent-browser")
        .join("flows")
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid flow name '{}': use letters, digits, '-' or '_'",
            name
        ));
    }
    Ok(())
}

pub fn flow_path(origin: &str, name: &str) -> Result<PathBuf, String> {
    validate_origin(origin)?;
    validate_name(name)?;
    Ok(flows_dir().join(origin).join(format!("{}.json", name)))
}

/// Flow files hold recorded URLs and form values, so only the owner can read
/// them, from the moment they are created.
#[cfg(unix)]
fn create_private_dirs(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    for d in [dir, flows_dir().as_path()] {
        if d.starts_with(flows_dir()) && d.exists() {
            // Strip group/other permissions without adding write bits back to
            // a directory the owner explicitly made read-only (e.g. 0o500).
            let current = std::fs::metadata(d)?.permissions().mode() & 0o777;
            let narrowed = current & 0o700;
            if narrowed != current {
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(narrowed))?;
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dirs(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Write the flow file in one atomic step: a private temporary file in the
/// same directory is written and synced, then renamed over `path`. A failed
/// write removes the temp file and leaves the previous flow file intact; a
/// crash before the rename can leave a `.flow-*.tmp` file, which loaders
/// ignore.
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_file() && meta.permissions().readonly() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is read-only", path.display()),
            ));
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let temp = tempfile::Builder::new()
        .prefix(".flow-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    {
        let mut file = temp.as_file();
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    // Dropping the failed `NamedTempFile` in `PersistError` removes it.
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

pub fn write_flow(flow: &Flow) -> Result<PathBuf, String> {
    // Whatever produced the flow, nothing sensitive reaches the file.
    let mut flow = flow.clone();
    scrub(&mut flow, &[]);
    let flow = &flow;
    let path = flow_path(&flow.origin, &flow.name)?;
    if let Some(parent) = path.parent() {
        create_private_dirs(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    let text = serde_json::to_string_pretty(flow).map_err(|e| e.to_string())?;
    write_private(&path, &text)
        .map_err(|e| format!("Failed to write {}: {}", path.display(), e))?;
    Ok(path)
}

/// The one pass over everything a flow file stores, run before it is
/// written. A known secret, in any encoding, anywhere in a command, a
/// request or a write becomes `<redacted>`. Credential query parameters
/// (a token in a navigation's query) are redacted where the browser went,
/// not where the run must send: in commands, the start URL, the Referer and
/// Origin headers and the writes, never in a saved request's URL, which the
/// run sends as recorded. A param named like a credential keeps no recorded
/// value, so a run must pass it. A step whose command it touches is marked
/// redacted, so the command replay never sends it.
pub(super) fn scrub(flow: &mut Flow, secrets: &[String]) {
    flow.start_url = scrub_url(&flow.start_url).unwrap_or_else(|| flow.start_url.clone());
    for (index, step) in flow.steps.iter_mut().enumerate() {
        let hit = scrub_strings(&mut step.command, secrets);
        for r in &mut step.requests {
            if holds_secret(&r.url, secrets) {
                r.url = REDACTED.to_string();
            }
            if r.body.as_deref().is_some_and(|b| holds_secret(b, secrets)) {
                r.body = Some(REDACTED.to_string());
            }
            for (name, v) in r.headers.iter_mut() {
                if holds_secret(v, secrets) {
                    *v = REDACTED.to_string();
                } else if matches!(name.to_ascii_lowercase().as_str(), "referer" | "origin") {
                    // The page the browser was on, not something the run sends.
                    if let Some(clean) = scrub_url(v) {
                        *v = clean;
                    }
                }
            }
        }
        if hit {
            step.command["redacted"] = json!(true);
            if !flow.redacted_steps.contains(&(index + 1)) {
                flow.redacted_steps.push(index + 1);
            }
        }
    }
    flow.redacted_steps.sort_unstable();
    for w in &mut flow.writes {
        if holds_secret(&w.url, secrets) {
            w.url = REDACTED.to_string();
        } else if let Some(clean) = scrub_url(&w.url) {
            w.url = clean;
        }
    }
    for p in &mut flow.params {
        if p.example.as_deref().is_some_and(|e| e != REDACTED)
            && (is_credential_param(&p.name)
                || p.example
                    .as_deref()
                    .is_some_and(|e| holds_secret(e, secrets)))
        {
            p.example = None;
        }
    }
}

/// Whether a URL had a credential parameter redacted by the scrub.
pub(super) fn is_redacted_url(url: &str) -> bool {
    url.contains(REDACTED) || url.contains(urlencoding::encode(REDACTED).as_ref())
}

/// Replace every string under `v` that holds a secret; true if any did.
fn scrub_strings(v: &mut Value, secrets: &[String]) -> bool {
    match v {
        Value::String(s) if s != REDACTED && holds_secret(s, secrets) => {
            *s = REDACTED.to_string();
            true
        }
        Value::String(s) => match scrub_url(s) {
            Some(clean) => {
                *s = clean;
                true
            }
            None => false,
        },
        // Every item is visited: stopping at the first hit would leave the
        // rest unscrubbed.
        Value::Array(items) => {
            let mut hit = false;
            for item in items {
                hit |= scrub_strings(item, secrets);
            }
            hit
        }
        Value::Object(map) => {
            let mut hit = false;
            for item in map.values_mut() {
                hit |= scrub_strings(item, secrets);
            }
            hit
        }
        _ => false,
    }
}

/// The URL with credential parameter values redacted, if it had any, in
/// its query or in a fragment of `k=v` pairs (an OAuth implicit-grant
/// callback). Only those values change; the rest stays byte for byte, so a
/// template (`{{name}}`, `{{@s1r1.token}}`), which a run fills, is kept, and
/// so is a name with no value.
fn scrub_url(url: &str) -> Option<String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let (before_fragment, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let (head, query) = match before_fragment.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (before_fragment, None),
    };
    let query = query.map(scrub_pairs);
    // A hash-router fragment (`#/callback?k=v`) carries its pairs after `?`.
    let fragment = fragment.map(|f| match f.split_once('?') {
        Some((route, pairs)) => {
            let (pairs, hit) = scrub_pairs(pairs);
            (format!("{route}?{pairs}"), hit)
        }
        None => scrub_pairs(f),
    });
    let changed = query.as_ref().is_some_and(|q| q.1) || fragment.as_ref().is_some_and(|f| f.1);
    changed.then(|| {
        let mut out = head.to_string();
        if let Some((q, _)) = query {
            out.push('?');
            out.push_str(&q);
        }
        if let Some((f, _)) = fragment {
            out.push('#');
            out.push_str(&f);
        }
        out
    })
}

/// `k=v&k=v` with credential values redacted, and whether any were.
fn scrub_pairs(pairs: &str) -> (String, bool) {
    let redacted = urlencoding::encode(REDACTED);
    let mut changed = false;
    let parts: Vec<String> = pairs
        .split('&')
        .map(|part| {
            let Some((k, v)) = part.split_once('=') else {
                return part.to_string();
            };
            let name = url::form_urlencoded::parse(k.as_bytes())
                .next()
                .map(|(k, _)| k.into_owned())
                .unwrap_or_default();
            let value = percent_decode_lossless(&v.replace('+', " "));
            if is_credential_param(&name)
                && !value.is_empty()
                && value != REDACTED
                && !value.contains("{{")
            {
                changed = true;
                format!("{k}={redacted}")
            } else {
                part.to_string()
            }
        })
        .collect();
    (parts.join("&"), changed)
}

/// A query parameter that carries a credential: named like a credential
/// header (`authorization`, anything with `token` or `csrf`) except a
/// pagination cursor (`pageToken`, `nextPageToken`, `continuation_token`), or
/// one word of its name is a secret-field marker (`pass`, `secret`, `otp`,
/// `pin`, `cvv`, `card`), `password`, or a common credential name (`auth`,
/// `apikey`, `signature`, `jwt`). Bare `key`, `sig` and `sid` are left out:
/// publishable keys (Algolia, Google) ride in the query. Words split on
/// punctuation and match whole, so `passengers` and `shipping` are not
/// secrets.
fn is_credential_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let squashed: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let cursor = squashed.ends_with("pagetoken")
        || squashed.contains("continuation")
        || squashed.contains("cursor");
    if cursor {
        return false;
    }
    if classify_header(name) == HeaderClass::Credential {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            recorder::SECRET_MARKERS.contains(&word)
                || matches!(word, "password" | "auth" | "apikey" | "signature" | "jwt")
        })
}

/// A flow file on disk, with the directory it was found in.
struct StoredFlow {
    dir_origin: String,
    flow: Flow,
}

impl StoredFlow {
    /// The directory, the file's origin and its start URL must agree.
    fn is_consistent(&self) -> bool {
        self.flow.origin == self.dir_origin
            && host_of(&self.flow.start_url).as_deref() == Some(self.dir_origin.as_str())
    }
}

/// A saved flow is a visible `<name>.json` file. A temp file from a save that
/// is still running, or one a crash left behind, is not a flow.
fn is_flow_file(entry: &std::fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    !name.starts_with('.') && entry.path().extension().and_then(|e| e.to_str()) == Some("json")
}

fn newer_version(name: &str, version: u64) -> String {
    format!(
        "flow '{}' has unsupported version {}: saved by a newer agent-browser, upgrade to run it",
        name, version
    )
}

/// Checks the declared `version` field before any strict schema decode, without
/// narrowing away high bits. A future version names the upgrade path; a
/// non-integer, zero, or out-of-range version fails closed instead of falling
/// through to another origin's flow.
fn check_declared_version(name: &str, value: &Value) -> Result<(), String> {
    let Some(raw) = value.get("version") else {
        return Err(format!("flow '{}' is missing a version; re-save it", name));
    };
    match raw.as_u64() {
        Some(v) if v > u64::from(FLOW_VERSION_OK_FLAGS) => Err(newer_version(name, v)),
        Some(v) if v == u64::from(FLOW_VERSION) || v == u64::from(FLOW_VERSION_OK_FLAGS) => Ok(()),
        _ => Err(format!(
            "flow '{}' has unsupported version {}; re-save it",
            name, raw
        )),
    }
}

/// Whether any request's expectation lists `okFlags`, even an empty list that
/// decodes to nothing.
fn carries_flags(value: &Value) -> bool {
    let steps = value.get("steps").and_then(Value::as_array);
    steps.is_some_and(|steps| {
        steps.iter().any(|step| {
            let requests = step.get("requests").and_then(Value::as_array);
            requests.is_some_and(|requests| {
                requests.iter().any(|req| {
                    req.get("expect")
                        .and_then(Value::as_object)
                        .is_some_and(|expect| expect.contains_key("okFlags"))
                })
            })
        })
    })
}

/// A recorded flag must be one a run can check: `ok` or `success`, `true`, and
/// listed once per request. The first format has no flags at all.
fn validate_flags(name: &str, value: &Value, flow: &Flow) -> Result<(), String> {
    if flow.version == FLOW_VERSION && carries_flags(value) {
        return Err(format!(
            "flow '{}' is version {} but records okFlags; re-save it",
            name, FLOW_VERSION
        ));
    }
    for req in flow.requests() {
        let mut seen: Vec<&str> = Vec::new();
        for (key, value) in &req.expect.ok_flags {
            if !matches!(key.as_str(), "ok" | "success") || !value {
                return Err(format!(
                    "flow '{}' records an okFlags entry that is not ok=true or success=true; re-save it",
                    name
                ));
            }
            if seen.contains(&key.as_str()) {
                return Err(format!(
                    "flow '{}' records the same okFlags key twice for one request; re-save it",
                    name
                ));
            }
            seen.push(key.as_str());
        }
    }
    Ok(())
}

/// The saved flows named like `name`. A file is read once: its version is
/// checked before the strict decode, so a file from a newer release is named
/// instead of skipped in favor of another origin's flow.
fn flow_candidates(name: &str, origin: Option<&str>) -> Result<Vec<StoredFlow>, String> {
    let mut out = Vec::new();
    let Ok(origins) = std::fs::read_dir(flows_dir()) else {
        return Ok(out);
    };
    let mut dirs: Vec<_> = origins.flatten().filter(|d| d.path().is_dir()).collect();
    dirs.sort_by_key(|d| d.file_name());
    let file_name = format!("{}.json", name);
    for dir in dirs {
        let dir_origin = dir.file_name().to_string_lossy().to_string();
        if let Some(o) = origin {
            if base_domain(o) != base_domain(&dir_origin) {
                continue;
            }
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        let mut files: Vec<_> = files.flatten().filter(is_flow_file).collect();
        files.sort_by_key(|f| f.file_name());
        for f in files {
            let Ok(text) = std::fs::read_to_string(f.path()) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let named = value.get("name").and_then(Value::as_str) == Some(name);
            // A file can say it is this flow by its JSON or by its name on disk.
            if !named && f.file_name().to_string_lossy() != file_name {
                continue;
            }
            check_declared_version(name, &value)?;
            if !named {
                continue;
            }
            let Ok(flow) = serde_json::from_value::<Flow>(value.clone()) else {
                continue;
            };
            validate_flags(name, &value, &flow)?;
            out.push(StoredFlow {
                dir_origin: dir_origin.clone(),
                flow,
            });
        }
    }
    Ok(out)
}

fn stored_flows(origin: Option<&str>) -> Vec<StoredFlow> {
    let mut out = Vec::new();
    let Ok(origins) = std::fs::read_dir(flows_dir()) else {
        return out;
    };
    let mut dirs: Vec<_> = origins.flatten().filter(|d| d.path().is_dir()).collect();
    dirs.sort_by_key(|d| d.file_name());
    for dir in dirs {
        let dir_origin = dir.file_name().to_string_lossy().to_string();
        if let Some(o) = origin {
            if base_domain(o) != base_domain(&dir_origin) {
                continue;
            }
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        let mut files: Vec<_> = files.flatten().filter(is_flow_file).collect();
        files.sort_by_key(|f| f.file_name());
        for f in files {
            let Ok(text) = std::fs::read_to_string(f.path()) else {
                continue;
            };
            let Ok(flow) = serde_json::from_str::<Flow>(&text) else {
                continue;
            };
            out.push(StoredFlow {
                dir_origin: dir_origin.clone(),
                flow,
            });
        }
    }
    out
}

/// Param names that hold personal data. Their recorded example stays in the
/// flow file, but hints, errors and schemas show a placeholder instead of
/// echoing the value into every model turn.
pub(crate) fn is_pii_param_name(name: &str) -> bool {
    const PII: &[&str] = &[
        "email",
        "e_mail",
        "mail",
        "phone",
        "phonenumber",
        "telephone",
        "telefono",
        "tel",
        "mobile",
        "name",
        "first_name",
        "last_name",
        "full_name",
        "firstname",
        "lastname",
        "fullname",
        "surname",
        "username",
        "nombre",
        "apellido",
        "address",
        "emailaddress",
        "direccion",
        "street",
        "postcode",
        "postal",
        "postalcode",
        "zip",
        "zipcode",
        "ssn",
        "dob",
        "birth",
        "birthday",
        "passport",
        "license",
        "correo",
    ];
    let tokens = param_name_tokens(name);
    if tokens.is_empty() {
        return false;
    }
    let joined = tokens.join("_");
    let compact = tokens.join("");
    PII.contains(&joined.as_str())
        || PII.contains(&compact.as_str())
        || tokens.iter().any(|t| PII.contains(&t.as_str()))
}

/// `first_name`, `firstName` and `first-name` all become `first`, `name`.
fn param_name_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut after_lower = false;
    for ch in name.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            after_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && after_lower {
            tokens.push(std::mem::take(&mut current));
        }
        after_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// A value shaped like an email address, whatever the param is called.
fn looks_like_email(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && !trimmed.contains(char::is_whitespace)
        && trimmed
            .split_once('@')
            .is_some_and(|(user, host)| !user.is_empty() && host.contains('.'))
}

/// Whether a recorded example must not be shown for this param.
fn hides_example(name: &str, example: &str) -> bool {
    is_pii_param_name(name) || looks_like_email(example)
}

/// The recorded example a hint or an error may show, if any.
pub(crate) fn hint_example(name: &str, example: Option<&str>) -> Option<String> {
    match example {
        Some(value) if !hides_example(name, value) => Some(value.to_string()),
        Some(_) => Some("<value>".to_string()),
        None => None,
    }
}

/// A URL as a hint may show it: a personal query value becomes `<value>`. The
/// flow keeps the real URL, since the run sends it.
pub(crate) fn mask_pii_query_in_url(url: &str) -> String {
    let Some((head, rest)) = url.split_once('?') else {
        return url.to_string();
    };
    let (query, fragment) = match rest.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (rest, None),
    };
    let masked: Vec<String> = query
        .split('&')
        .map(|pair| {
            let Some((key, value)) = pair.split_once('=') else {
                return pair.to_string();
            };
            let decoded = |text: &str| {
                urlencoding::decode(text)
                    .map(|v| v.into_owned())
                    .unwrap_or_else(|_| text.to_string())
            };
            if hides_example(&decoded(key), &decoded(value)) {
                format!("{}=<value>", key)
            } else {
                pair.to_string()
            }
        })
        .collect();
    let mut out = format!("{}?{}", head, masked.join("&"));
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// One saved flow as the summary `flow list`, the hint and WebMCP show.
fn flow_summary(stored: &StoredFlow) -> Value {
    let flow = &stored.flow;
    json!({
        "name": flow.name,
        "origin": stored.dir_origin,
        "valid": stored.is_consistent(),
        "params": flow.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "examples": flow.params.iter()
            .map(|p| (
                p.name.clone(),
                json!(hint_example(&p.name, p.example.as_deref()).unwrap_or_else(|| "<value>".to_string())),
            ))
            .collect::<Map<String, Value>>(),
        "description": tool_description(flow),
        "inputSchema": input_schema(flow),
        "paramSources": flow.params.iter()
            .filter_map(|p| {
                let from = p.from.as_ref()?;
                Some((p.name.clone(), json!(format!("{} {}", from.request.as_ref()?, from.list.as_ref()?))))
            })
            .collect::<Map<String, Value>>(),
        "itemFields": flow.item_fields,
        "recordedOn": mask_pii_query_in_url(&flow.start_url),
        "provenance": flow.provenance,
        "verifiedAt": flow.verified_at,
    })
}

/// Saved flows as the summaries `flow list`, the hint and WebMCP show.
pub fn list_flows(origin: Option<&str>) -> Vec<Value> {
    stored_flows(origin).iter().map(flow_summary).collect()
}

/// A one-line description in the shape of a WebMCP tool's.
fn tool_description(flow: &Flow) -> String {
    if let Some(text) = flow.description.as_deref().filter(|t| !t.trim().is_empty()) {
        return text.chars().take(300).collect();
    }
    let mut out = format!(
        "Runs the task recorded on {}",
        mask_pii_query_in_url(&flow.start_url)
    );
    if !flow.item_fields.is_empty() {
        out.push_str(&format!(
            "; returns items with {}",
            flow.item_fields.join(", ")
        ));
    }
    out
}

/// The flow's params as a JSON Schema, the same shape WebMCP tools declare.
/// A param with a recorded value is optional; a typed one must be passed.
pub fn input_schema(flow: &Flow) -> Value {
    let mut properties = Map::new();
    for p in &flow.params {
        let mut description = match p.example.as_deref() {
            Some(example) if hides_example(&p.name, example) => {
                "Recorded value hidden; omit to reuse it or pass your own".to_string()
            }
            Some(example) => format!("Recorded value: {}", example),
            None => "Typed during the recording; pass a value".to_string(),
        };
        if let Some(list) = p.from.as_ref().and_then(|f| f.list.as_deref()) {
            description.push_str(&format!(". One of the site's {} values", list));
        }
        properties.insert(
            p.name.clone(),
            json!({ "type": "string", "description": description }),
        );
    }
    json!({ "type": "object", "properties": properties, "additionalProperties": false })
}

/// Why a file named like the flow cannot be read, when one exists.
fn unreadable_flow(name: &str, origin: Option<&str>) -> Option<String> {
    let dirs = std::fs::read_dir(flows_dir()).ok()?;
    for dir in dirs.flatten().filter(|d| d.path().is_dir()) {
        let host = dir.file_name().to_string_lossy().to_string();
        if origin.is_some_and(|o| base_domain(o) != base_domain(&host)) {
            continue;
        }
        let path = dir.path().join(format!("{}.json", name));
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Err(e) = serde_json::from_str::<Flow>(&text) {
            return Some(format!("{} is not a valid flow: {}", path.display(), e));
        }
    }
    None
}

pub fn load_flow(name: &str, origin: Option<&str>) -> Result<Flow, String> {
    validate_name(name)?;
    let mut matches = flow_candidates(name, origin)?;
    match matches.len() {
        0 => Err(unreadable_flow(name, origin).unwrap_or_else(|| {
            format!(
                "no saved flow named '{}'. Run `flow list` to see saved flows",
                name
            )
        })),
        1 => {
            let stored = matches.remove(0);
            if !stored.is_consistent() {
                return Err(format!(
                    "flow '{}' does not match its origin directory {}; re-save it",
                    name, stored.dir_origin
                ));
            }
            if !matches!(stored.flow.version, FLOW_VERSION | FLOW_VERSION_OK_FLAGS) {
                return Err(if stored.flow.version > FLOW_VERSION_OK_FLAGS {
                    newer_version(name, u64::from(stored.flow.version))
                } else {
                    format!(
                        "flow '{}' has unsupported version {}",
                        name, stored.flow.version
                    )
                });
            }
            // A request that changes state must be listed as a write, or a run
            // would send it with no gate.
            if let Some(r) = stored.flow.requests().find(|r| {
                is_write(&r.method, r.body.as_deref()) && stored.flow.write(&r.id).is_none()
            }) {
                return Err(format!(
                    "flow '{}' sends {} {} without listing it as a write; re-save it",
                    name, r.method, r.url
                ));
            }
            Ok(stored.flow)
        }
        _ => Err(format!(
            "flow '{}' exists for several origins ({}); pass --origin",
            name,
            matches
                .iter()
                .map(|m| m.dir_origin.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PreparedRequest {
    pub id: String,
    pub step: usize,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub expect: Expect,
    /// A run needs this request allowed before it sends it.
    pub write: bool,
    /// The templates the text above was bound from; references stay
    /// unbound until the run has the responses.
    pub parts: Option<Parts>,
    /// Headers (lowercase name, value) that the flow records identically on two
    /// or more requests: those do not change per request.
    pub repeated_headers: Vec<(String, String)>,
}

/// Requests to send for a run: the one the flow answers with, and the ones
/// whose responses it takes values from.
pub fn prepare(
    flow: &Flow,
    cmd_params: &[(String, String)],
) -> Result<Vec<PreparedRequest>, String> {
    let needed = dependencies(flow, &flow.output);
    Ok(prepare_all(flow, cmd_params)?
        .into_iter()
        .filter(|r| needed.contains(&r.id))
        .collect())
}

pub fn prepare_all(
    flow: &Flow,
    cmd_params: &[(String, String)],
) -> Result<Vec<PreparedRequest>, String> {
    let mut params: HashMap<String, String> = flow
        .params
        .iter()
        .filter_map(|p| Some((p.name.clone(), p.example.clone()?)))
        .collect();
    let known: Vec<String> = flow.params.iter().map(|p| p.name.clone()).collect();
    for (k, v) in cmd_params {
        if !known.contains(k) {
            return Err(format!(
                "flow '{}' has no param '{}' (params: {})",
                flow.name,
                k,
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            ));
        }
        params.insert(k.clone(), v.clone());
    }

    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for r in flow.requests() {
        for (k, v) in &r.headers {
            *seen.entry((k.to_ascii_lowercase(), v.clone())).or_default() += 1;
        }
    }
    let repeated: Vec<(String, String)> = seen
        .into_iter()
        .filter(|(_, n)| *n >= 2)
        .map(|(kv, _)| kv)
        .collect();

    let mut out = Vec::new();
    for (index, step) in flow.steps.iter().enumerate() {
        for r in &step.requests {
            let header_list: Vec<(String, String)> = r
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let headers = header_list
                .iter()
                .filter_map(|(k, v)| {
                    let slot = header_slot(&k.to_ascii_lowercase());
                    let bound = template::bind_params(&template::parse(v), slot, None, &params);
                    Some((k.clone(), template::show(&bound.ok()?)))
                })
                .collect();
            let url = template::bind_params(&template::parse(&r.url), Slot::Url, None, &params)?;
            let body = match &r.body {
                Some(b) => Some(Body::parse(b, &header_list).bind_params(&params)?),
                None => None,
            };
            let url_text = template::show(&url);
            let body_text = body.as_ref().map(|b| b.show());
            let write = flow.write(&r.id).is_some();
            if !write && becomes_write(&r.method, &url_text, body_text.as_deref()) {
                return Err(not_listed_as_write(&r.id));
            }
            out.push(PreparedRequest {
                id: r.id.clone(),
                step: index + 1,
                method: r.method.clone(),
                url: url_text,
                headers,
                body: body_text,
                expect: r.expect.clone(),
                write,
                parts: Some(Parts { url, body }),
                repeated_headers: repeated.clone(),
            });
        }
    }
    Ok(out)
}

impl PreparedRequest {
    /// Fill reference placeholders from the responses received so far.
    pub fn resolve(&self, bodies: &HashMap<String, Value>) -> Result<PreparedRequest, String> {
        let parts = self
            .parts
            .clone()
            .unwrap_or_else(|| Parts::of_text(&self.url, self.body.as_deref(), &self.headers));
        let mut out = self.clone();
        out.url = template::bind_refs(&parts.url, Slot::Url, None, bodies)?;
        if let Some(body) = &parts.body {
            out.body = Some(body.bind_refs(bodies)?);
        }
        if !out.write && becomes_write(&out.method, &out.url, out.body.as_deref()) {
            return Err(not_listed_as_write(&out.id));
        }
        Ok(out)
    }
}

/// A request that is a write, or a GET whose path names a state change.
fn becomes_write(method: &str, url: &str, body: Option<&str>) -> bool {
    is_write(method, body) || (method == "GET" && has_mutating_segment(url))
}

fn not_listed_as_write(id: &str) -> String {
    format!(
        "request {} is a write once its values are filled in, but the flow does not list it as one; it was not sent",
        id
    )
}

const MUTATING_SEGMENTS: &[&str] = &["logout", "signout", "unsubscribe", "delete", "remove"];

/// Whether a path has a whole segment that names a state change. Substrings
/// do not count: `/address` is not `/add`.
fn has_mutating_segment(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.path_segments().is_some_and(|mut segments| {
            segments.any(|s| MUTATING_SEGMENTS.contains(&s.to_ascii_lowercase().as_str()))
        })
    })
}

/// Whether a request is a write even though a passive recording keeps no
/// entry for it. Passive recording keeps only the first-party JSON calls a
/// flow replays, so a native form POST, a beacon, or a write to another
/// origin leaves no entry and no request behind. A flow built from the
/// session still has to list every non-telemetry mutating request regardless
/// of destination domain or resource type: replaying the recorded step sends
/// it again, and nothing else would ask for approval.
pub(crate) fn is_unkept_write(method: &str, url: &str, post_data: Option<&str>) -> bool {
    if is_telemetry(url) {
        return false;
    }
    is_write(method, post_data) || (method == "GET" && has_mutating_segment(url))
}

/// The writes a recording caused, kept as requests or not: each one is
/// sent again by a run (or by the command replay) and must be allowed.
/// `suspected` marks a GET whose path has a whole mutating segment. The ids
/// beside them are the writes that changed the site's session: the recorded
/// entry got a server response and is not a one-way beacon.
fn collect_writes(
    input: &SaveInput<'_>,
    policy: &HostPolicy,
    given: &[(String, String)],
    har_ids: &HashMap<String, String>,
) -> (Vec<Write>, Vec<String>) {
    let mut writes: Vec<Write> = Vec::new();
    let mut pinning: Vec<String> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (index, (seq, _)) in input.commands.iter().enumerate() {
        let mut extra = 0;
        for e in input
            .entries
            .iter()
            .filter(|e| input.recorder.request_tags.get(&e.request_id) == Some(seq))
        {
            if carries_secret(e, &input.recorder.secrets)
                || input.recorder.unknown_secret_seqs.contains(seq)
                || is_telemetry(&e.url)
            {
                continue;
            }
            let kept = har_ids
                .iter()
                .find(|(_, har)| **har == e.request_id)
                .map(|(id, _)| id.clone());
            let first_party = policy.allows_url(&e.url);
            let explicit = is_write(&e.method, e.post_data.as_deref());
            let suspected =
                !explicit && e.method == "GET" && first_party && has_mutating_segment(&e.url);
            if !explicit && !suspected {
                continue;
            }
            let key = format!(
                "{} {} {}",
                e.method,
                e.url,
                e.post_data.as_deref().unwrap_or("")
            );
            // A run treats an unkept write as a session-changing prerequisite
            // when the browser finished receiving a 2xx/3xx response from a
            // non-Ping request, or when a 2xx/3xx response carried `Set-Cookie`
            // (which arrives with headers via `Network.responseReceivedExtraInfo`
            // even if a `keepalive` fetch never emits `loadingFinished`, and
            // even for a one-way `Ping` beacon a site answers with a cookie).
            let sets_cookie = input.recorder.set_cookie_requests.contains(&e.request_id)
                || e.response_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie"));
            let answered = e.status.is_some_and(|s| (200..400).contains(&s));
            let pinning_entry = answered
                && ((e.resource_type != "Ping" && e.loading_finished_timestamp.is_some())
                    || sets_cookie);
            // A repeat that only the replay sends is listed once; a saved
            // request is always listed, or the flow would not load.
            if let Some((_, listed)) = seen.iter().find(|(k, _)| *k == key) {
                if kept.is_none() {
                    if pinning_entry && !pinning.contains(listed) {
                        pinning.push(listed.clone());
                    }
                    continue;
                }
            }
            let id = kept.unwrap_or_else(|| {
                extra += 1;
                format!("s{}w{}", index + 1, extra)
            });
            if pinning_entry && !pinning.contains(&id) {
                pinning.push(id.clone());
            }
            seen.push((key, id.clone()));
            writes.push(Write {
                id,
                method: e.method.clone(),
                url: template::templatize(&e.url, given, Slot::Url),
                kind: if explicit {
                    WriteKind::Explicit
                } else {
                    WriteKind::Suspected
                },
                step: index + 1,
            });
        }
        // A write the recording kept no request for has no entry of its own:
        // a form the step submitted, a beacon, a request to another origin.
        // Replaying the step sends it again, so the flow lists it too.
        for (_, method, url) in input
            .recorder
            .unkept_writes
            .iter()
            .filter(|(s, _, _)| s == seq)
        {
            let explicit = is_write(method, None);
            let suspected = !explicit && method == "GET" && has_mutating_segment(url);
            if !explicit && !suspected {
                continue;
            }
            let key = format!("{method} {url} ");
            if seen.iter().any(|(k, _)| *k == key) {
                continue;
            }
            extra += 1;
            let id = format!("s{}w{}", index + 1, extra);
            seen.push((key, id.clone()));
            writes.push(Write {
                id,
                method: method.clone(),
                url: template::templatize(url, given, Slot::Url),
                kind: if explicit {
                    WriteKind::Explicit
                } else {
                    WriteKind::Suspected
                },
                step: index + 1,
            });
        }
    }
    (writes, pinning)
}

impl Flow {
    /// The writes a run sends over HTTP or from the page: the ones among the
    /// requests the output needs, plus the kept writes before the output
    /// request. Each must be allowed or confirmed first.
    pub fn run_writes(&self) -> Vec<&Write> {
        let needed = dependencies(self, &self.output);
        self.writes
            .iter()
            .filter(|w| needed.contains(&w.id))
            .collect()
    }

    /// Writes the command replay would send beyond the ones a run sends itself.
    pub fn replay_only_writes(&self) -> Vec<&Write> {
        let own = self.run_writes();
        self.writes
            .iter()
            .filter(|w| !own.iter().any(|o| o.id == w.id))
            .collect()
    }
}

/// Which writes `--allow-write` covers: `all`, or a list of write ids.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct AllowWrite {
    pub all: bool,
    pub ids: Vec<String>,
}

impl AllowWrite {
    pub fn parse(value: Option<&Value>) -> Result<AllowWrite, String> {
        let usage = "--allow-write takes `all` or comma-separated write ids";
        let items: Vec<String> = match value {
            None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(AllowWrite::default()),
            Some(Value::String(text)) => text.split(',').map(|t| t.trim().to_string()).collect(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|i| i.as_str().map(|t| t.trim().to_string()).ok_or(usage))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(usage.to_string()),
        };
        let items: Vec<String> = items.into_iter().filter(|i| !i.is_empty()).collect();
        if items.is_empty() {
            return Err(usage.to_string());
        }
        if items.iter().any(|i| i == "all") {
            return Ok(AllowWrite {
                all: true,
                ids: Vec::new(),
            });
        }
        Ok(AllowWrite {
            all: false,
            ids: items,
        })
    }

    pub fn covers(&self, id: &str) -> bool {
        self.all || self.ids.iter().any(|i| i == id)
    }

    /// Every id given must name a write of the flow.
    pub fn check(&self, flow: &Flow) -> Result<(), String> {
        for id in &self.ids {
            if flow.write(id).is_none() {
                let known: Vec<&str> = flow.writes.iter().map(|w| w.id.as_str()).collect();
                return Err(format!(
                    "--allow-write names '{}', which is not a write of this flow. Writes: {}",
                    id,
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                ));
            }
        }
        Ok(())
    }
}

pub fn is_write(method: &str, body: Option<&str>) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS") && !(method == "POST" && is_graphql_query(body))
}

/// A GraphQL POST that only runs queries reads data; mutations still count
/// as writes, and so does an operation with a placeholder in its text, since
/// a value could turn it into one.
fn is_graphql_query(body: Option<&str>) -> bool {
    let Some(parsed) = body.and_then(|b| serde_json::from_str::<Value>(b).ok()) else {
        return false;
    };
    let ops: Vec<&Value> = match &parsed {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    !ops.is_empty()
        && ops.iter().all(|op| {
            op["query"].as_str().is_some_and(|q| {
                let q = q.trim_start();
                (q.starts_with("query") || q.starts_with('{'))
                    && !q.contains("mutation")
                    && !q.contains("{{")
            })
        })
}

/// A flow from a partial fixture: the required fields are filled in.
#[cfg(test)]
pub(crate) fn flow_of(mut v: Value) -> Flow {
    let o = v.as_object_mut().unwrap();
    for (k, d) in [
        ("version", json!(FLOW_VERSION)),
        ("name", json!("f")),
        ("origin", json!("a.test")),
        ("startUrl", json!("https://a.test/")),
        ("steps", json!([])),
    ] {
        o.entry(k).or_insert(d);
    }
    serde_json::from_value(v).unwrap_or_else(|e| panic!("fixture is not a flow: {e}"))
}

#[cfg(test)]
mod tests;
