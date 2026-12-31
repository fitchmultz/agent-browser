//! Firefox cookies, web storage and saved state. Formats must match `cookies.rs` and `state.rs`.

use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashSet;

use super::client::SANDBOX;
use super::daemon::session;
use super::navigation::{self, Load, Wait};
use super::session::BidiSession;
use crate::native::actions::DaemonState;
use crate::native::cookies::Cookie;
use crate::native::state::{self, OriginStorage, StorageState};

/// Reads one origin's storage through a sandbox and returns `null` unless the page is still on
/// `expectedOrigin`, checked in the same call so a navigation cannot race the read.
const ORIGIN_STORAGE_JS: &str = r#"(expectedOrigin) => {
    if (location.origin !== expectedOrigin) {
        return null;
    }
    const result = { origin: location.origin, localStorage: [], sessionStorage: [] };
    try {
        for (let i = 0; i < localStorage.length; i++) {
            const key = localStorage.key(i);
            result.localStorage.push({ name: key, value: localStorage.getItem(key) });
        }
    } catch(e) { return null; }
    try {
        for (let i = 0; i < sessionStorage.length; i++) {
            const key = sessionStorage.key(i);
            result.sessionStorage.push({ name: key, value: sessionStorage.getItem(key) });
        }
    } catch(e) { return null; }
    return result;
}"#;

fn same_site_to_state(value: &Value) -> Option<String> {
    match value.as_str()?.to_ascii_lowercase().as_str() {
        "strict" => Some("Strict".to_string()),
        "lax" => Some("Lax".to_string()),
        "none" => Some("None".to_string()),
        _ => None,
    }
}

fn same_site_to_bidi(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "strict" | "lax" | "none"))
}

/// Wraps a cookie value in the BiDi `BytesValue` shape expected by `storage.setCookie`.
fn bidi_bytes_value(value: &str) -> Value {
    json!({ "type": "string", "value": value })
}

/// Decodes a BiDi `BytesValue` (`string` or `base64`) back to plain text.
fn decode_bytes_value(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    let Some(object) = value.as_object() else {
        return String::new();
    };
    let text = object.get("value").and_then(Value::as_str).unwrap_or("");
    match object.get("type").and_then(Value::as_str) {
        Some("base64") => base64::engine::general_purpose::STANDARD
            .decode(text)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default(),
        _ => text.to_string(),
    }
}

/// Converts a BiDi `storage.getCookies` cookie to the `state.rs` cookie shape.
fn bidi_cookie_to_state(cookie: &Value) -> Cookie {
    let expiry = cookie.get("expiry").and_then(Value::as_f64);
    Cookie {
        name: cookie["name"].as_str().unwrap_or("").to_string(),
        value: decode_bytes_value(&cookie["value"]),
        domain: cookie["domain"].as_str().unwrap_or("").to_string(),
        path: cookie["path"]
            .as_str()
            .filter(|p| !p.is_empty())
            .unwrap_or("/")
            .to_string(),
        expires: expiry.unwrap_or(-1.0),
        size: cookie["size"].as_i64().unwrap_or(0),
        http_only: cookie["httpOnly"].as_bool().unwrap_or(false),
        secure: cookie["secure"].as_bool().unwrap_or(false),
        session: expiry.is_none(),
        same_site: cookie.get("sameSite").and_then(same_site_to_state),
    }
}

/// Converts a `state.rs` cookie to the BiDi `storage.setCookie` cookie shape.
/// Chrome-only fields are absent from the source struct and therefore dropped.
fn state_cookie_to_bidi(cookie: &Cookie) -> Value {
    let mut out = json!({
        "name": cookie.name,
        "value": bidi_bytes_value(&cookie.value),
        "domain": cookie.domain,
        "path": if cookie.path.is_empty() { "/" } else { cookie.path.as_str() },
        "httpOnly": cookie.http_only,
        "secure": cookie.secure,
    });
    if cookie.expires > 0.0 {
        out["expiry"] = json!(cookie.expires as u64);
    }
    if let Some(same_site) = cookie.same_site.as_deref() {
        out["sameSite"] = json!(same_site.to_ascii_lowercase());
    }
    out
}

/// Converts a `cookies set` payload to BiDi `storage.setCookie` params. Fields Chrome knows
/// but BiDi does not (`priority`, `sourceScheme`, `sameParty`, `partitionKey`) are ignored.
fn command_cookie_to_bidi(cookie: &Value, current_url: Option<&str>) -> Result<Value, String> {
    let name = cookie
        .get("name")
        .and_then(Value::as_str)
        .ok_or("Missing cookie 'name'")?;
    let value = cookie.get("value").and_then(Value::as_str).unwrap_or("");
    let explicit_domain = cookie
        .get("domain")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty());
    let explicit_path = cookie
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty());
    let source_url = cookie
        .get("url")
        .and_then(Value::as_str)
        .or(if explicit_domain.is_none() {
            current_url
        } else {
            None
        });
    let parsed = source_url.and_then(|u| url::Url::parse(u).ok());
    let domain = explicit_domain
        .map(String::from)
        .or_else(|| parsed.as_ref().and_then(|u| u.host_str().map(String::from)))
        .ok_or("Cookie requires a 'domain' or a current page URL")?;
    let url_path = parsed.as_ref().map_or("/", |u| u.path());
    let default_path = url_path
        .rsplit_once('/')
        .map(|(prefix, _)| prefix)
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or("/");
    let path = explicit_path.unwrap_or(default_path).to_string();

    let mut out = json!({
        "name": name,
        "value": bidi_bytes_value(value),
        "domain": domain,
        "path": path,
        "httpOnly": cookie.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
        "secure": cookie.get("secure").and_then(Value::as_bool).unwrap_or_else(|| {
            parsed.as_ref().is_some_and(|u| u.scheme() == "https")
        }),
    });
    if let Some(expires) = cookie.get("expires").and_then(Value::as_f64) {
        if expires > 0.0 {
            out["expiry"] = json!(expires as u64);
        }
    }
    if let Some(same_site) = same_site_to_bidi(&cookie["sameSite"]) {
        out["sameSite"] = json!(same_site);
    }
    Ok(out)
}

fn cookie_applies_to_url(cookie: &Cookie, url: &url::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let domain = cookie.domain.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    let domain_matches = host.as_str() == domain.strip_prefix('.').unwrap_or(&domain)
        || (domain.starts_with('.') && host.ends_with(&domain));
    let path = if cookie.path.is_empty() {
        "/"
    } else {
        cookie.path.as_str()
    };
    let url_path = url.path();
    let path_matches = url_path == path
        || url_path
            .strip_prefix(path)
            .is_some_and(|suffix| path.ends_with('/') || suffix.starts_with('/'));
    let secure_transport = matches!(url.scheme(), "https" | "wss");
    let supported_scheme = secure_transport || matches!(url.scheme(), "http" | "ws");
    domain_matches && path_matches && supported_scheme && (!cookie.secure || secure_transport)
}

fn append_context_urls(contexts: &[Value], urls: &mut Vec<url::Url>) {
    for context in contexts {
        if let Some(value) = context["url"].as_str() {
            if let Ok(url) = url::Url::parse(value) {
                urls.push(url);
            }
        }
        if let Some(children) = context["children"].as_array() {
            append_context_urls(children, urls);
        }
    }
}

async fn cookie_urls(ff: &BidiSession, tab: &str) -> Result<Vec<url::Url>, String> {
    let tree = ff
        .bidi
        .send("browsingContext.getTree", json!({"root": tab}))
        .await?;
    let contexts = tree["contexts"]
        .as_array()
        .ok_or("Failed to read active browsing contexts")?;
    let mut urls = Vec::new();
    append_context_urls(contexts, &mut urls);
    Ok(urls)
}

async fn get_all_cookies(ff: &BidiSession, tab: &str) -> Result<Vec<Cookie>, String> {
    let params = json!({ "partition": ff.contexts.partition(tab) });
    let result = ff.bidi.send("storage.getCookies", params).await?;
    Ok(result["cookies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(bidi_cookie_to_state)
        .collect())
}

/// Returns cookies for requested URLs or active page and frames when omitted.
pub async fn cookies_get(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let ff = session(state)?;
    let tab = ff.storage_tab()?.to_string();
    let urls = match cmd.get("urls") {
        Some(value) => value
            .as_array()
            .ok_or("Invalid 'urls' parameter: expected an array")?
            .iter()
            .map(|value| {
                let value = value
                    .as_str()
                    .ok_or("Invalid URL in 'urls': expected a string")?;
                url::Url::parse(value).map_err(|error| format!("Invalid URL '{value}': {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => cookie_urls(ff, &tab).await?,
    };
    let mut cookies = get_all_cookies(ff, &tab).await?;
    cookies.retain(|cookie| urls.iter().any(|url| cookie_applies_to_url(cookie, url)));
    Ok(json!({ "cookies": cookies }))
}

/// Sets cookies like Chrome's `handle_cookies_set` (via `storage.setCookie`).
pub async fn cookies_set(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let ff = session(state)?;
    let partition = ff.active_partition()?;
    let current_url = ff.url().await.ok();
    let cookie_values = if let Some(arr) = cmd.get("cookies").and_then(Value::as_array) {
        arr.clone()
    } else {
        let mut cookie = serde_json::Map::new();
        for key in &[
            "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite", "url",
        ] {
            if let Some(v) = cmd.get(*key) {
                if !v.is_null() {
                    cookie.insert(key.to_string(), v.clone());
                }
            }
        }
        vec![Value::Object(cookie)]
    };

    let mut command = json!({ "partition": partition });
    for cookie in &cookie_values {
        command["cookie"] = command_cookie_to_bidi(cookie, current_url.as_deref())?;
        ff.bidi.send("storage.setCookie", command.clone()).await?;
    }
    Ok(json!({ "set": true }))
}

/// Clears cookies like Chrome's `handle_cookies_clear` (via `storage.deleteCookies`).
pub async fn cookies_clear(_cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let ff = session(state)?;
    let params = json!({ "filter": {}, "partition": ff.active_partition()? });
    ff.bidi.send("storage.deleteCookies", params).await?;
    Ok(json!({ "cleared": true }))
}

/// Reads the storage the browser attributes to `expected_origin` in a sandbox realm, so page
/// scripts cannot alter the result and a reply claiming another origin is dropped.
async fn read_origin_storage(
    ff: &BidiSession,
    context: &str,
    expected_origin: &str,
) -> Result<Option<OriginStorage>, String> {
    let data = ff
        .bidi
        .call_function_in_sandbox(
            context,
            SANDBOX,
            ORIGIN_STORAGE_JS,
            vec![json!(expected_origin)],
        )
        .await?;
    Ok(state::parse_origin_storage(&data).filter(|storage| storage.origin == expected_origin))
}

fn collect_context_origins(
    contexts: &[Value],
    context_origins: &mut Vec<(String, String)>,
    active: &mut HashSet<String>,
) {
    for context in contexts {
        if let Some(url) = context["url"]
            .as_str()
            .and_then(|url| url::Url::parse(url).ok())
        {
            let origin = url.origin();
            if matches!(url.scheme(), "http" | "https") {
                active.insert(origin.ascii_serialization());
            }
            if origin.is_tuple() {
                if let Some(id) = context["context"].as_str() {
                    context_origins.push((id.to_string(), origin.ascii_serialization()));
                }
            }
        }
        if let Some(children) = context["children"].as_array() {
            collect_context_origins(children, context_origins, active);
        }
    }
}

async fn collect_origins(
    ff: &mut BidiSession,
    tab: &str,
) -> Result<(Vec<OriginStorage>, HashSet<String>, HashSet<String>), String> {
    let tree = ff.bidi.send("browsingContext.getTree", json!({})).await?;
    let contexts = tree["contexts"]
        .as_array()
        .ok_or("Failed to read active browsing contexts")?;
    let mut context_origins = Vec::new();
    let mut active = HashSet::new();
    for info in contexts
        .iter()
        .filter(|info| ff.contexts.in_jar_of(tab, info))
    {
        collect_context_origins(
            std::slice::from_ref(info),
            &mut context_origins,
            &mut active,
        );
    }
    let mut seen = HashSet::new();
    let mut temporary = HashSet::new();
    let mut origins = Vec::new();
    for (context, expected_origin) in context_origins {
        let Ok(Some(origin)) = read_origin_storage(ff, &context, &expected_origin).await else {
            continue;
        };
        if !seen.insert(origin.origin.clone()) {
            continue;
        }
        if !origin.local_storage.is_empty() || !origin.session_storage.is_empty() {
            origins.push(origin);
        }
    }

    let remaining: Vec<_> = ff
        .visited_origins
        .difference(&active)
        .filter(|origin| origin.starts_with("http://") || origin.starts_with("https://"))
        .cloned()
        .collect();
    if !remaining.is_empty() {
        for mut storage in collect_via_temp_context(ff, tab, &remaining).await? {
            seen.insert(storage.origin.clone());
            temporary.insert(storage.origin.clone());
            storage.session_storage.clear();
            if !storage.local_storage.is_empty() {
                origins.push(storage);
            }
        }
    }

    Ok((origins, seen, temporary))
}

async fn collect_via_temp_context(
    ff: &mut BidiSession,
    tab: &str,
    origins: &[String],
) -> Result<Vec<OriginStorage>, String> {
    super::network::ensure_intercept(ff).await?;
    let mut params = json!({"type": "tab", "background": true});
    if let Some(user_context) = ff.contexts.user_context(tab) {
        params["userContext"] = json!(user_context);
    }
    let created = ff.bidi.send("browsingContext.create", params).await?;
    let context = created["context"]
        .as_str()
        .ok_or("Firefox did not return a context id for the storage tab")?
        .to_string();
    ff.net.blank_contexts.write().await.insert(context.clone());
    let result = async {
        let mut found = Vec::new();
        for origin in origins {
            let allowed = {
                let filter = ff.net.domain_filter.read().await;
                crate::native::network::check_navigation_allowed(filter.as_ref(), origin).is_ok()
            };
            if !allowed {
                continue;
            }
            ff.bidi
                .send(
                    "browsingContext.navigate",
                    json!({"context": context, "url": format!("{origin}/"), "wait": "complete"}),
                )
                .await?;
            if let Some(storage) = read_origin_storage(ff, &context, origin).await? {
                found.push(storage);
            }
        }
        Ok(found)
    }
    .await;
    ff.net.blank_contexts.write().await.remove(&context);
    let _ = ff
        .bidi
        .send("browsingContext.close", json!({"context": context}))
        .await;
    result
}

/// Merges origins from the previous autosave file under their canonical origin when they have
/// one, so a saved noncanonical form still matches the origin collected in this save.
fn merge_previous_origins(
    current: &mut StorageState,
    previous: Vec<OriginStorage>,
    temporary: &HashSet<String>,
    seen: &mut HashSet<String>,
) {
    for mut origin in previous {
        if let Some(canonical) = state::canonical_origin(&origin.origin) {
            origin.origin = canonical;
        }
        if temporary.contains(&origin.origin) {
            if let Some(existing) = current
                .origins
                .iter_mut()
                .find(|existing| existing.origin == origin.origin)
            {
                existing.session_storage = origin.session_storage;
            } else if !origin.session_storage.is_empty() {
                current.origins.push(OriginStorage {
                    origin: origin.origin,
                    local_storage: Vec::new(),
                    session_storage: origin.session_storage,
                });
            }
        } else if seen.insert(origin.origin.clone()) {
            current.origins.push(origin);
        }
    }
}

async fn write_state_to(
    ff: &mut BidiSession,
    path: &str,
    previous_path: Option<&str>,
) -> Result<String, String> {
    let tab = ff.storage_tab()?.to_string();
    let cookies = get_all_cookies(ff, &tab).await?;
    let (origins, mut seen, temporary) = collect_origins(ff, &tab).await?;
    let mut state = StorageState { cookies, origins };
    if let Some(previous_path) = previous_path.filter(|path| {
        std::path::Path::new(path).exists() || std::path::Path::new(&format!("{path}.enc")).exists()
    }) {
        let json = state::read_state_json(previous_path)?;
        let previous: StorageState =
            serde_json::from_str(&json).map_err(|e| format!("Invalid state file: {e}"))?;
        merge_previous_origins(&mut state, previous.origins, &temporary, &mut seen);
    }
    let json = serde_json::to_string_pretty(&state)
        .map_err(|e| format!("Failed to serialize state: {e}"))?;
    state::write_state_json(path, &json)
}

pub async fn validate_restore(
    ff: &BidiSession,
    url_pattern: Option<&str>,
    text: Option<&str>,
    expression: Option<&str>,
    timeout_ms: u64,
) -> Result<(), String> {
    let _ = ff.storage_tab()?;
    if let Some(pattern) = url_pattern {
        let url = ff.url().await?;
        if !crate::native::actions::route_url_matches(pattern, &url) {
            return Err(format!(
                "restore URL validation failed: '{}' did not match '{}'",
                url, pattern
            ));
        }
    }
    if let Some(text) = text {
        let check = format!(
            "(document.body.innerText || '').includes({})",
            serde_json::to_string(text).unwrap_or_default()
        );
        super::page::poll_until_true(ff, &check, timeout_ms).await?;
    }
    if let Some(expression) = expression {
        super::page::poll_until_true(ff, &format!("!!({expression})"), timeout_ms).await?;
    }
    Ok(())
}

/// Saves cookies and origin storage in the `state.rs` JSON format, like Chrome's `handle_state_save`.
pub async fn state_save(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    super::network::drain(state).await;
    let explicit_path = cmd.get("path").and_then(Value::as_str);
    let session_name = state.session_name.clone();
    let session_id = state.session_id.clone();
    let ff = session(state)?;
    let path = match explicit_path {
        Some(path) => path.to_string(),
        None => {
            let name = session_name.as_deref().unwrap_or("default");
            let base_name = state::state_base_name(name, &session_id)?;
            let dir = state::get_sessions_dir();
            let _ = state::create_private_dir(&dir);
            dir.join(format!("{base_name}.json"))
                .to_string_lossy()
                .to_string()
        }
    };
    let saved_path = write_state_to(ff, &path, None).await?;
    Ok(json!({ "saved": true, "path": saved_path }))
}

/// Saves the `--session-name` state file used by restore-on-close/autosave.
pub async fn save_auto_state(
    ff: &mut BidiSession,
    session_name: &str,
    session_id: &str,
) -> Result<String, String> {
    let _ = ff.storage_tab()?;
    let (candidate_path, final_path) = state::auto_state_paths(session_name, session_id)?;
    let candidate_path = candidate_path.to_string_lossy().to_string();
    let final_path = final_path.to_string_lossy().to_string();
    let candidate_path = write_state_to(ff, &candidate_path, Some(&final_path)).await?;
    state::promote_auto_state_candidate(&candidate_path, std::path::Path::new(&final_path))
}

/// Run in a BiDi sandbox so page scripts never see the payload. The origin is checked in the same call so a redirect cannot race it, and the call returns false when the page landed elsewhere.
const RESTORE_STORAGE_JS: &str = r#"(expectedOrigin, payload) => {
    if (location.origin !== expectedOrigin) {
        return false;
    }
    const p = JSON.parse(payload);
    for (const e of p.localStorage) localStorage.setItem(e.name, e.value);
    for (const e of p.sessionStorage) sessionStorage.setItem(e.name, e.value);
    return true;
}"#;

/// Loads the cookies and origin storage in a `state.rs` JSON file, dropping fields BiDi
/// does not support, like Chrome's `handle_state_load`. Origins that cannot be loaded, or that
/// land somewhere else, are skipped and returned.
pub async fn load_state_path(state: &mut DaemonState, path: &str) -> Result<Vec<String>, String> {
    let json_str = state::read_state_json(path)?;
    let saved: StorageState =
        serde_json::from_str(&json_str).map_err(|e| format!("Invalid state file: {e}"))?;

    let mut command = json!({ "partition": session(state)?.active_partition()? });
    for cookie in &saved.cookies {
        command["cookie"] = state_cookie_to_bidi(cookie);
        session(state)?
            .bidi
            .send("storage.setCookie", command.clone())
            .await?;
    }

    let mut skipped = Vec::new();
    for origin in &saved.origins {
        if origin.local_storage.is_empty() && origin.session_storage.is_empty() {
            continue;
        }
        let Some(canonical) = state::canonical_origin(&origin.origin) else {
            skipped.push(origin.origin.clone());
            continue;
        };
        let nav_url = format!("{canonical}/");
        let landing = match navigation::load(
            state,
            Load::Url {
                url: &nav_url,
                wait: Wait::Complete,
            },
        )
        .await
        {
            Ok(landing) if !landing.prompt => landing,
            _ => {
                skipped.push(origin.origin.clone());
                continue;
            }
        };

        let payload = serde_json::to_string(origin).map_err(|e| e.to_string())?;
        let restored = session(state)?
            .bidi
            .call_function_in_sandbox(
                &landing.context,
                SANDBOX,
                RESTORE_STORAGE_JS,
                vec![json!(canonical), json!(payload)],
            )
            .await
            .map_err(|e| format!("Failed to restore storage for {}: {e}", origin.origin))?;
        if restored != json!(true) {
            skipped.push(origin.origin.clone());
        }
    }

    Ok(skipped)
}

/// Loads a `state.rs` JSON file, dropping Chrome-only cookie fields, like Chrome's
/// `handle_state_load`. `--session-name` restore reuses this through `load_state_path`.
pub async fn state_load(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let path = cmd
        .get("path")
        .and_then(Value::as_str)
        .ok_or("Missing 'path' parameter")?;
    // Firefox dispatch reaches this handler instead of `handle_state_load`, so
    // the ownership refusal has to run here too (#2988).
    crate::native::actions::ensure_state_load_target_is_owned(state)?;
    crate::native::actions::ensure_state_replay_supported_by_active_domain_filter(
        state,
        "state load",
    )
    .await?;
    let skipped = load_state_path(state, path).await?;
    crate::native::actions::mark_explicit_storage_state_loaded(state, path);
    Ok(json!({ "loaded": true, "path": path, "skippedOrigins": skipped }))
}

#[cfg(test)]
mod tests;
