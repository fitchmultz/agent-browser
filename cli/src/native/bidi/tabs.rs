use std::collections::HashSet;
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{json, Value};

use super::client::{remote_to_json, BidiClient};
use super::contexts::Contexts;
use super::daemon::{reset_page, session};
use super::emulation;
use super::navigation::{self, Load, Wait};
use super::session::BidiSession;
use crate::native::actions::DaemonState;
use crate::native::browser::{format_tab_id, is_valid_label, TabRef};

const TREE_TIMEOUT: Duration = Duration::from_secs(1);

/// Opens a tab and makes it active. Must return what Chrome's `handle_tab_new` returns,
/// honouring `url` and `label`.
pub async fn tab_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd.get("url").and_then(Value::as_str);
    let label = cmd.get("label").and_then(Value::as_str);
    if let Some(label) = label {
        validate_tab_label(session(state)?, label)?;
    }
    if let Some(url) = url {
        state.ensure_navigation_allowed(url).await?;
    }

    let ff = session(state)?;
    let user_context = ff
        .contexts
        .user_context(ff.contexts.active())
        .map(str::to_string);
    let (context, tab_id) = create_tab(ff, "tab", user_context.as_deref()).await?;
    activate(state, &context).await?;
    if let Some(label) = label {
        session(state)?.contexts.set_label(&context, label);
    }

    let landing = match url {
        Some(url) => {
            navigation::load(
                state,
                Load::Url {
                    url,
                    wait: Wait::Complete,
                },
            )
            .await?
        }
        None => navigation::Landing {
            context: context.clone(),
            url: "about:blank".to_string(),
            prompt: false,
        },
    };
    let total = tab_count(session(state)?).await?;

    let mut result = json!({
        "tabId": format_tab_id(tab_id),
        "targetId": context,
        "label": label,
        "url": landing.url,
        "total": total,
    });
    if landing.prompt {
        result["dialogOpened"] = json!(true);
    }
    Ok(result)
}

/// Creates a tab or window in `user_context` and records it, returning its context and tab id.
async fn create_tab(
    ff: &mut BidiSession,
    kind: &str,
    user_context: Option<&str>,
) -> Result<(String, u32), String> {
    let mut info = json!({"type": kind});
    if let Some(user_context) = user_context {
        info["userContext"] = json!(user_context);
    }
    let created = ff.bidi.send("browsingContext.create", info.clone()).await?;
    info["context"] = created["context"].clone();
    ff.contexts.record(&info);
    let context = info["context"].as_str().unwrap_or_default();
    let tab = ff
        .contexts
        .tab(context)
        .ok_or("Firefox did not return a context id for the new tab")?;
    Ok((context.to_string(), tab.id))
}

/// Fails when `label` is malformed, uses tab-id syntax, or another tab already holds it.
fn validate_tab_label(ff: &BidiSession, label: &str) -> Result<(), String> {
    if !is_valid_label(label) {
        return Err(format!(
            "Invalid tab label `{label}`; labels must start with a letter and contain only \
             letters, digits, `-`, and `_`"
        ));
    }
    if !matches!(TabRef::parse(label), Ok(TabRef::Label(_))) {
        return Err(format!(
            "Tab label `{label}` uses syntax reserved for tab IDs"
        ));
    }
    if ff
        .contexts
        .tabs()
        .any(|(_, tab)| tab.label.as_deref() == Some(label))
    {
        return Err(format!(
            "Label `{label}` is already used by another tab; labels must be unique within a \
             session"
        ));
    }
    Ok(())
}

/// Makes `context` the active tab, drops the page state that belonged to the old one, and replays
/// the stored emulation, so every switch reaches it through this one path.
async fn activate(state: &mut DaemonState, context: &str) -> Result<(), String> {
    let ff = session(state)?;
    ff.bidi
        .send("browsingContext.activate", json!({"context": context}))
        .await?;
    ff.contexts.activate(context);
    reset_page(state);
    emulation::apply_to_context(session(state)?, context).await
}

/// The title of `context`, or null when the tab cannot answer before the deadline.
async fn tab_title(bidi: &BidiClient, context: &str) -> Value {
    bidi.send_timeout(
        "script.callFunction",
        json!({
            "functionDeclaration": "() => document.title",
            "target": {"context": context},
            "arguments": [],
            "awaitPromise": true,
            "resultOwnership": "root",
        }),
        Duration::from_millis(250),
    )
    .await
    .map(|result| remote_to_json(&result["result"]))
    .unwrap_or(Value::Null)
}

/// Lists top-level tabs as `{tabs: [{tabId, targetId, label, title, url, type, active}]}`.
pub async fn tab_list(state: &mut DaemonState) -> Result<Value, String> {
    let mut reset_page_needed = false;
    let tabs = {
        let (firefox, dialog) = (&mut state.bidi, &mut state.pending_dialog);
        let ff = firefox.as_mut().ok_or("Browser not launched")?;
        let tree = ff
            .bidi
            .send_timeout(
                "browsingContext.getTree",
                json!({"maxDepth": 0}),
                TREE_TIMEOUT,
            )
            .await?;
        if let Some(live) = tree["contexts"].as_array() {
            for info in live {
                ff.contexts.record(info);
            }
            let live_ids: HashSet<&str> = live
                .iter()
                .filter_map(|info| info["context"].as_str())
                .collect();
            let missing: Vec<String> = ff
                .contexts
                .tabs()
                .filter(|&(context, _)| !live_ids.contains(context))
                .map(|(context, _)| context.to_string())
                .collect();
            if !missing.is_empty() {
                let mut active_changed = false;
                for context in missing {
                    if ff.forget_context(&context, dialog) {
                        active_changed = true;
                    }
                }
                if active_changed {
                    reset_page_needed = true;
                }
            }
        }
        let contexts = tree["contexts"].as_array().cloned().unwrap_or_default();
        let titles =
            join_all(contexts.iter().map(|context| {
                tab_title(&ff.bidi, context["context"].as_str().unwrap_or_default())
            }))
            .await;
        let active = ff.contexts.active_tab();
        build_tab_list(&contexts, &titles, &ff.contexts, active)
    };
    if reset_page_needed {
        reset_page(state);
    }
    Ok(json!({ "tabs": tabs }))
}

/// Builds the dashboard tab list from Firefox, or `None` when it does not answer in time.
pub(crate) async fn stream_tabs(
    bidi: &BidiClient,
    index: &Contexts,
    active: &str,
) -> Option<Vec<Value>> {
    let tree = bidi
        .send_timeout(
            "browsingContext.getTree",
            json!({"maxDepth": 0}),
            TREE_TIMEOUT,
        )
        .await
        .ok()?;
    let contexts = tree["contexts"].as_array()?.clone();
    let titles = join_all(
        contexts
            .iter()
            .map(|context| tab_title(bidi, context["context"].as_str().unwrap_or_default())),
    )
    .await;
    let titles: Vec<Value> = titles
        .iter()
        .map(|title| Value::String(title.as_str().unwrap_or_default().to_string()))
        .collect();
    Some(build_tab_list(&contexts, &titles, index, active))
}

/// Maps a BiDi tree and titles to the shared CLI and stream tab shape.
fn build_tab_list(
    contexts: &[Value],
    titles: &[Value],
    index: &Contexts,
    active: &str,
) -> Vec<Value> {
    contexts
        .iter()
        .zip(titles)
        .filter_map(|(c, title)| {
            let context = c["context"].as_str().unwrap_or_default();
            let tab = index.tab(context)?;
            Some(json!({
                "tabId": format_tab_id(tab.id),
                "targetId": context,
                "label": tab.label,
                "title": title,
                "url": c["url"],
                "type": "page",
                "active": context == active,
            }))
        })
        .collect()
}

/// Switches the active tab by `t<N>` id, label, or context UUID. Must return what Chrome's
/// `handle_tab_switch` returns and drop refs and frame scope along with the switch.
pub async fn tab_switch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = cmd
        .get("tabId")
        .and_then(Value::as_str)
        .ok_or("Missing 'tabId' parameter (expected `t<N>`, a label, or a tab context id)")?;
    let tabs = tab_list(state).await?;
    let list = tabs["tabs"].as_array().cloned().unwrap_or_default();
    let context = resolve_tab_ref(&list, requested)?;
    let tab = list
        .iter()
        .find(|t| t["targetId"].as_str() == Some(context.as_str()))
        .cloned()
        .unwrap_or(Value::Null);

    activate(state, &context).await?;

    Ok(json!({
        "tabId": tab["tabId"],
        "targetId": tab["targetId"],
        "label": tab["label"],
        "url": tab["url"],
        "title": tab["title"],
    }))
}

/// Closes a tab (the active one without `tabId`). Must return what Chrome's `handle_tab_close`
/// returns and refuse to close the last tab.
pub async fn tab_close(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = cmd.get("tabId").and_then(Value::as_str);
    let tabs = tab_list(state).await?;
    let list = tabs["tabs"].as_array().cloned().unwrap_or_default();
    if list.len() <= 1 {
        return Err("Cannot close the last tab".to_string());
    }
    let context = match requested {
        Some(input) => resolve_tab_ref(&list, input)?,
        None => session(state)?.contexts.active_tab().to_string(),
    };
    let index = list
        .iter()
        .position(|t| t["targetId"].as_str() == Some(context.as_str()))
        .ok_or_else(|| {
            format!("No tab with context id `{context}`; run `agent-browser tab` to list open tabs")
        })?;
    let closed = list[index].clone();
    let successor = successor_tab(&list, index);

    session(state)?
        .bidi
        .send("browsingContext.close", json!({"context": context}))
        .await?;
    let was_active = {
        let ff = state.bidi.as_mut().ok_or("Browser not launched")?;
        ff.forget_context(&context, &mut state.pending_dialog)
    };
    session(state)?.release_unused_user_contexts().await;
    let pinned_gone = session(state)?.contexts.pinned_gone().is_some();
    if was_active && !pinned_gone {
        match successor {
            Some(successor) => {
                let _ = activate(state, &successor).await;
            }
            None => reset_page(state),
        }
    } else if was_active {
        reset_page(state);
    }

    Ok(json!({
        "tabId": closed["tabId"],
        "targetId": closed["targetId"],
        "label": closed["label"],
        "closed": true,
    }))
}

/// Opens a new window. Must return what Chrome's `handle_window_new` returns.
pub async fn window_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let user_context = session(state)?
        .bidi
        .send("browser.createUserContext", json!({}))
        .await?
        .get("userContext")
        .and_then(Value::as_str)
        .ok_or("Firefox did not return a user context for the new window")?
        .to_string();
    let ff = session(state)?;
    ff.contexts.own_user_context(&user_context);
    let created = create_tab(ff, "window", Some(&user_context)).await;
    if created.is_err() {
        ff.release_unused_user_contexts().await;
    }
    let (context, tab_id) = created?;
    activate(state, &context).await?;
    if let Some(viewport) = cmd.get("viewport") {
        super::emulation::set_context_viewport(viewport, state, &context).await?;
    }
    let total = tab_count(session(state)?).await?;

    Ok(json!({
        "tabId": format_tab_id(tab_id),
        "total": total,
    }))
}

/// Number of top-level browsing contexts (tabs and windows).
pub(crate) async fn tab_count(ff: &BidiSession) -> Result<usize, String> {
    let tree = ff
        .bidi
        .send("browsingContext.getTree", json!({"maxDepth": 0}))
        .await?;
    tree["contexts"]
        .as_array()
        .map(Vec::len)
        .ok_or_else(|| "Firefox did not return browsing contexts".to_string())
}

/// A context id has the shape of a UUID, which `TabRef`'s hex target-id heuristic does not accept.
fn looks_like_context_id(s: &str) -> bool {
    s.len() >= 32 && s.contains('-') && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn tab_context(tab: &Value) -> Result<String, String> {
    tab["targetId"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "Firefox reported a tab without a context id".to_string())
}

/// Resolves a `t<N>` stable id, a label, or a BiDi context id against `tab_list` output.
/// Labels win over context ids, matching Chrome's label-first handling of hex-shaped strings.
fn resolve_tab_ref(tabs: &[Value], input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err(
            "Empty tab reference; expected `t<N>`, a label, or a tab context id".to_string(),
        );
    }
    if let Ok(TabRef::Label(label)) = TabRef::parse(input) {
        if let Some(tab) = tabs
            .iter()
            .find(|t| t["label"].as_str() == Some(label.as_str()))
        {
            return tab_context(tab);
        }
    }
    let exact = tabs.iter().find(|t| {
        t["tabId"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(input))
            || t["targetId"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(input))
    });
    if let Some(tab) = exact {
        return tab_context(tab);
    }
    if looks_like_context_id(input) {
        return Err(format!(
            "No tab with context id `{input}`; run `agent-browser tab` to list open tabs"
        ));
    }
    match TabRef::parse(input)? {
        TabRef::Id(id) => match tabs.iter().find(|t| {
            t["tabId"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&format_tab_id(id)))
        }) {
            Some(tab) => tab_context(tab),
            None => Err(format!(
                "Tab t{id} not found; run `agent-browser tab` to list open tabs"
            )),
        },
        TabRef::Label(label) => Err(format!(
            "No tab with label `{label}`; run `agent-browser tab` to list open tabs"
        )),
        TabRef::Target(id) => Err(format!(
            "No tab with id `{id}`; run `agent-browser tab` to list open tabs"
        )),
    }
}

/// The tab that becomes active after closing `closed_index`: the next tab to the right,
/// or the last remaining tab when the closed one was last, as Chrome does.
fn successor_tab(tabs: &[Value], closed_index: usize) -> Option<String> {
    let next = if closed_index + 1 < tabs.len() {
        closed_index + 1
    } else {
        closed_index.checked_sub(1)?
    };
    tabs.get(next)?["targetId"].as_str().map(str::to_string)
}

#[cfg(test)]
mod tests;
