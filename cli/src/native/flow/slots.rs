//! Where a recorded value counts as data.
//!
//! A save puts a param's placeholder back where the recorded value stood whole,
//! and then checks that the value did not stay literal anywhere a request would
//! send it. Structural syntax that a param never fills — a request URL's own
//! scheme and host, an existing `{{...}}` placeholder, and browser-formatted
//! protocol headers such as `Accept` — is excluded so a save that parameterized
//! the value correctly is not falsely rejected. Request bodies, custom headers,
//! query strings (including keys), and unreached URL paths are never exempt.

use super::{decoded_forms, holds_secret};

/// Whether `haystack` holds `needle` standing alone, not as part of a longer
/// word: `tea` stands alone in `?q=tea` and in `tea,pot`, never in `team`.
fn contains_at_boundary(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(at, _)| {
        let before = haystack[..at].chars().next_back();
        let after = haystack[at + needle.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Headers whose value the browser formats: a media type, an encoding or
/// language list, or a transport/cache directive. A param is never one of these
/// as a whole, so a recorded value that reads as a token inside one is syntax,
/// not a field.
fn formatted(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "accept-encoding"
            | "accept-language"
            | "cache-control"
            | "connection"
            | "content-encoding"
            | "content-language"
            | "content-type"
            | "dnt"
            | "keep-alive"
            | "pragma"
            | "priority"
            | "range"
            | "te"
            | "transfer-encoding"
            | "upgrade"
            | "upgrade-insecure-requests"
    )
}

/// Length in bytes of the `{{...}}` placeholder opening `text`, when it opens a
/// valid one (`{{name}}` or `{{@id.path}}`), as the template writer accepts it.
fn placeholder_len(text: &str) -> Option<usize> {
    let inner = text.strip_prefix("{{")?;
    let end = inner.find("}}")?;
    let name = &inner[..end];
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '{' | '}'))
    {
        return None;
    }
    Some(end + 4)
}

/// `text` without its existing placeholders: what a placeholder stands for is
/// bound at run time, so the text inside one is no recorded value.
fn drop_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        match placeholder_len(rest) {
            Some(len) => at += len,
            None => {
                let c = rest.chars().next().unwrap_or_default();
                out.push(c);
                at += c.len_utf8().max(1);
            }
        }
    }
    out
}

/// When `text` is a single `http`/`https` URL as a whole, return its path,
/// query and fragment without its scheme and host: a host names a site, and a
/// param never fills one, so `news` typed on `news.app.test` is not a literal
/// value. Anything else stays intact.
fn drop_url_host(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return text.to_string();
    }
    let Some(at) = trimmed.find("://") else {
        return text.to_string();
    };
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return text.to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return text.to_string();
    }
    let after = &trimmed[at + 3..];
    after[after.find(['/', '?', '#']).unwrap_or(after.len())..].to_string()
}

/// One place a request sends or saves a recorded value.
pub(super) enum Field {
    /// A request or write URL: its path, query and fragment, never its own host.
    Url(String),
    /// A request body (JSON, form, multipart, or raw): checked verbatim after
    /// removing existing `{{...}}` placeholders.
    Text(String),
    /// A header value; browser-formatted syntax headers are skipped.
    Header { name: String, value: String },
    /// The `Referer` or `Origin` header: a URL, never sent by an in-page fetch.
    Page(String),
}

impl Field {
    /// The recorded text as it stands, for a search that must not miss a value.
    pub(super) fn raw(&self) -> &str {
        match self {
            Field::Url(text) | Field::Text(text) | Field::Page(text) => text,
            Field::Header { value, .. } => value,
        }
    }

    /// Whether a typed value stayed literal here as a residual copy. Bodies
    /// (including JSON keys, form keys, and strings mentioning URLs), custom
    /// headers, and URL query/fragment strings (including query keys) always
    /// check loose containment. URL path segments also check loose containment
    /// unless `reached` is true and `value` is a pure ASCII-alphabetic word, in
    /// which case a token boundary avoids colliding unrelated paths such as
    /// `/api/team` with a parameterized `tea`.
    pub(super) fn holds_residual(&self, value: &str, reached: bool) -> bool {
        match self {
            Field::Header { name, value: text } => {
                !formatted(name) && held_loose(&drop_placeholders(text), value)
            }
            Field::Text(text) => held_loose(&drop_placeholders(text), value),
            Field::Url(text) | Field::Page(text) => {
                let data = drop_url_host(&drop_placeholders(text));
                let (path, rest) = match data.find(['?', '#']) {
                    Some(at) => (&data[..at], &data[at..]),
                    None => (data.as_str(), ""),
                };
                if !rest.is_empty() && held_loose(rest, value) {
                    return true;
                }
                if reached && value.chars().all(|c| c.is_ascii_alphabetic()) {
                    held_bounded(path, value)
                } else {
                    held_loose(path, value)
                }
            }
        }
    }

    /// Whether the value stayed literal here anywhere, inside a longer value too.
    pub(super) fn holds_loose(&self, value: &str) -> bool {
        match self {
            Field::Header { name, value: text } => {
                !formatted(name) && held_loose(&drop_placeholders(text), value)
            }
            Field::Text(text) => held_loose(&drop_placeholders(text), value),
            Field::Url(text) | Field::Page(text) => {
                held_loose(&drop_url_host(&drop_placeholders(text)), value)
            }
        }
    }

    /// Whether the value stayed literal here at all, as it stands, encoded or
    /// escaped. Nothing is blanked: a personal value must never slip through in
    /// a host, a field name or a formatted header.
    pub(super) fn holds_anywhere(&self, value: &str) -> bool {
        holds_secret(self.raw(), &[value.to_string()]) || held_loose(self.raw(), value)
    }
}

/// Collect all object keys, string values, and numbers from a parsed JSON value
/// so JSON escapes (such as `\u002b` -> `+`) are decoded before form/percent
/// normalization while never skipping JSON keys.
fn collect_json_atoms(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                collect_json_atoms(v, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_atoms(item, out);
            }
        }
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Number(n) => out.push(n.to_string()),
        _ => {}
    }
}

/// Extract and JSON-unescape quoted string literals from text that may not be
/// valid JSON as a whole (for example when an unquoted `{{id}}` placeholder was
/// removed earlier).
fn unescape_json_string_literals(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut escaped = false;
        while i < bytes.len() {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                if let Ok(decoded) = serde_json::from_str::<String>(&text[start..=i]) {
                    out.push(decoded);
                }
                i += 1;
                break;
            }
            i += 1;
        }
    }
    out
}

/// Whether `text` holds `value` standing alone, as it stands, URL-encoded,
/// form-encoded, JSON-escaped or percent-decoded.
fn held_bounded(text: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let encoded = urlencoding::encode(value).into_owned();
    let plus = encoded.replace("%20", "+");
    let escaped = serde_json::to_string(value).unwrap_or_default();
    let escaped = escaped.trim_matches('"');
    let needles = [value, encoded.as_str(), plus.as_str(), escaped];
    needles
        .iter()
        .any(|needle| contains_at_boundary(text, needle))
        || decoded_forms(text)
            .iter()
            .any(|decoded| contains_at_boundary(decoded, value))
}

/// Whether `text` holds `value` anywhere, as it stands, encoded or decoded
/// (including JSON-unescape before form/percent decoding).
fn held_loose(text: &str, value: &str) -> bool {
    held_loose_depth(text, value, 0)
}

fn held_loose_depth(text: &str, value: &str, depth: u8) -> bool {
    if value.is_empty() {
        return false;
    }
    let encoded = urlencoding::encode(value).into_owned();
    let plus = encoded.replace("%20", "+");
    let escaped = serde_json::to_string(value).unwrap_or_default();
    let escaped = escaped.trim_matches('"');
    if text.contains(value)
        || text.contains(&encoded)
        || text.contains(&plus)
        || text.contains(escaped)
    {
        return true;
    }
    let decoded = decoded_forms(text);
    if decoded.iter().any(|d| d.contains(value)) {
        return true;
    }
    if depth >= 2 {
        return false;
    }
    let check_json = |candidate: &str| {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(candidate) {
            let mut atoms = Vec::new();
            collect_json_atoms(&parsed, &mut atoms);
            return atoms
                .iter()
                .any(|atom| held_loose_depth(atom, value, depth + 1));
        }
        if candidate.contains('\\') && candidate.contains('"') {
            return unescape_json_string_literals(candidate)
                .iter()
                .any(|atom| held_loose_depth(atom, value, depth + 1));
        }
        false
    };
    check_json(text) || decoded.iter().any(|d| check_json(d))
}

/// A kept header's value with the param's placeholder where the param stands as
/// the whole value. A value inside a media type or a list is syntax the server
/// parses, not a field, so typing `json` leaves `Accept: application/json` as
/// recorded instead of sending the typed value as the media type.
pub(super) fn templatize_header(name: &str, value: &str, params: &[(String, String)]) -> String {
    let whole = value.trim();
    if whole.is_empty() || formatted(name) {
        return value.to_string();
    }
    match params.iter().find(|(_, param)| param == whole) {
        Some((param, _)) => value.replacen(whole, &format!("{{{{{}}}}}", param), 1),
        None => value.to_string(),
    }
}

#[cfg(test)]
mod tests;
