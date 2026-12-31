use std::collections::{HashMap, VecDeque};

use serde_json::Value;

use super::cdp::client::CdpClient;
use super::cdp::types::*;
use super::click_point::{
    place_label_in_dispatch_viewport, place_with_relation, ClickPoint, Relation,
};
use super::dom_walk::DOM_ACCESS_JS;

const BFCACHE_LRU_CAPACITY: usize = 6;

#[derive(Debug, Clone)]
pub struct RefEntry {
    pub backend_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub nth: Option<usize>,
    pub selector: Option<String>,
    pub frame_id: Option<String>,
    allow_role_fallback: bool,
    loader_id: Option<String>,
}

#[derive(Clone)]
struct DocumentRefs {
    loader: String,
    refs: HashMap<i64, String>,
}

#[derive(Clone)]
struct CachedDocument {
    main_frame_id: Option<String>,
    main_loader: String,
    map: HashMap<String, RefEntry>,
    documents: HashMap<Option<String>, DocumentRefs>,
}

#[derive(Clone, Default)]
struct PageHistory {
    main_frames: HashMap<String, String>,
    bfcache: HashMap<String, VecDeque<CachedDocument>>,
    active_page: Option<String>,
}

#[derive(Clone)]
pub struct RefMap {
    map: HashMap<String, RefEntry>,
    documents: HashMap<(String, Option<String>), DocumentRefs>,
    history: Box<PageHistory>,
    next_ref: usize,
}

impl RefMap {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            documents: HashMap::new(),
            history: Box::default(),
            next_ref: 1,
        }
    }

    pub fn add(
        &mut self,
        ref_id: String,
        backend_node_id: Option<i64>,
        role: &str,
        name: &str,
        nth: Option<usize>,
    ) {
        self.add_with_frame(ref_id, backend_node_id, role, name, nth, None);
    }

    pub fn add_with_frame(
        &mut self,
        ref_id: String,
        backend_node_id: Option<i64>,
        role: &str,
        name: &str,
        nth: Option<usize>,
        frame_id: Option<&str>,
    ) {
        self.map.insert(
            ref_id,
            RefEntry {
                backend_node_id,
                role: role.to_string(),
                name: name.to_string(),
                nth,
                selector: None,
                frame_id: frame_id.map(str::to_string),
                allow_role_fallback: true,
                loader_id: None,
            },
        );
    }

    /// Add a ref that must keep resolving to this exact backend node.
    pub fn add_exact_backend_node(&mut self, ref_id: String, backend_node_id: i64) {
        self.add_exact_backend_node_in_frame(ref_id, backend_node_id, None);
    }

    /// Add a ref that must keep resolving to this exact backend node in `frame_id`.
    pub fn add_exact_backend_node_in_frame(
        &mut self,
        ref_id: String,
        backend_node_id: i64,
        frame_id: Option<&str>,
    ) {
        self.map.insert(
            ref_id,
            RefEntry {
                backend_node_id: Some(backend_node_id),
                role: String::new(),
                name: String::new(),
                nth: None,
                selector: None,
                frame_id: frame_id.map(str::to_string),
                allow_role_fallback: false,
                loader_id: None,
            },
        );
    }

    /// Bind a ref to the document currently recorded for its page and frame.
    pub fn bind_recorded_document(
        &mut self,
        ref_id: &str,
        page_session: &str,
        frame: Option<&str>,
    ) {
        let loader = self
            .recorded_loader(page_session, frame)
            .map(str::to_string);
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.loader_id = loader;
        }
    }

    /// Bind a ref to a document observed when the ref was created.
    pub fn bind_document(&mut self, ref_id: &str, loader: &str) {
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.loader_id = Some(loader.to_string());
        }
    }

    pub fn get(&self, ref_id: &str) -> Option<&RefEntry> {
        self.map.get(ref_id)
    }

    pub fn resolve_entry(&self, page_session: &str, ref_id: &str) -> Result<&RefEntry, String> {
        if let Some(entry) = self.map.get(ref_id) {
            return Ok(entry);
        }
        if self
            .history
            .bfcache
            .get(page_session)
            .is_some_and(|cached| {
                cached
                    .iter()
                    .any(|document| document.map.contains_key(ref_id))
            })
        {
            return Err(stale_document_error(ref_id));
        }
        Err(format!("Unknown ref: {ref_id}"))
    }

    pub fn entries_sorted(&self) -> Vec<(String, RefEntry)> {
        let mut entries = self
            .map
            .iter()
            .map(|(ref_id, entry)| (ref_id.clone(), entry.clone()))
            .collect::<Vec<_>>();

        entries.sort_by_key(|(ref_id, _)| {
            ref_id
                .strip_prefix('e')
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(usize::MAX)
        });

        entries
    }

    pub fn ref_ids(&self) -> std::collections::HashSet<String> {
        self.map.keys().cloned().collect()
    }

    pub fn remove(&mut self, ref_id: &str) {
        self.map.remove(ref_id);
    }

    pub fn begin_snapshot(&mut self) {
        self.map.clear();
    }

    /// Start a replacement map while preserving durable identities and the ref counter.
    pub fn for_snapshot(&self) -> Self {
        Self {
            map: HashMap::new(),
            documents: self.documents.clone(),
            history: self.history.clone(),
            next_ref: self.next_ref,
        }
    }

    pub fn commit_snapshot(&mut self, mut staged: Self, page_session: &str) {
        if self.has_active_refs(page_session) {
            if let Some(old_loader) = self.recorded_loader(page_session, None) {
                if Some(old_loader) != staged.recorded_loader(page_session, None) {
                    self.archive_document_into(page_session, &mut staged.history.bfcache);
                }
            }
        }
        staged.history.active_page = Some(page_session.to_string());
        *self = staged;
    }

    /// Observe the loader behind a page and frame, discarding refs when it changes.
    pub fn observe_document(
        &mut self,
        page_session: &str,
        frame: Option<&str>,
        loader: Option<&str>,
    ) -> bool {
        if frame.is_none() {
            self.history.active_page = Some(page_session.to_string());
        }
        let key = (page_session.to_string(), frame.map(str::to_string));
        let Some(loader) = loader.filter(|id| !id.is_empty()) else {
            self.invalidate_frame(page_session, frame);
            return false;
        };
        let changed = self
            .documents
            .get(&key)
            .is_none_or(|document| document.loader != loader);
        if changed {
            if frame.is_none() {
                self.documents
                    .retain(|(entry_page, _), _| entry_page != page_session);
            }
            self.documents.insert(
                key,
                DocumentRefs {
                    loader: loader.to_string(),
                    refs: HashMap::new(),
                },
            );
        }
        true
    }

    fn invalidate_frame(&mut self, page_session: &str, frame: Option<&str>) {
        if frame.is_none() {
            self.documents
                .retain(|(entry_page, _), _| entry_page != page_session);
        } else {
            self.documents
                .remove(&(page_session.to_string(), frame.map(str::to_string)));
        }
    }

    fn recorded_loader(&self, page_session: &str, frame: Option<&str>) -> Option<&str> {
        self.documents
            .get(&(page_session.to_string(), frame.map(str::to_string)))
            .map(|document| document.loader.as_str())
    }

    pub fn set_main_frame(&mut self, page_session: &str, frame_id: &str) {
        if !frame_id.is_empty() {
            self.history
                .main_frames
                .insert(page_session.to_string(), frame_id.to_string());
        }
    }

    pub fn main_frame(&self, page_session: &str) -> Option<&str> {
        self.history
            .main_frames
            .get(page_session)
            .map(String::as_str)
    }

    pub fn durable_ref(
        &self,
        page_session: &str,
        frame: Option<&str>,
        backend_node_id: i64,
    ) -> Option<&str> {
        self.documents
            .get(&(page_session.to_string(), frame.map(str::to_string)))?
            .refs
            .get(&backend_node_id)
            .map(String::as_str)
    }

    pub fn remember_durable_ref(
        &mut self,
        page_session: &str,
        frame: Option<&str>,
        backend_node_id: i64,
        ref_id: &str,
    ) {
        if let Some(document) = self
            .documents
            .get_mut(&(page_session.to_string(), frame.map(str::to_string)))
        {
            document.refs.insert(backend_node_id, ref_id.to_string());
        }
    }

    /// Drops durable refs whose node id no longer resolves, keeping the ref counter.
    pub fn retain_durable_refs(
        &mut self,
        page_session: &str,
        frame: Option<&str>,
        keep: impl Fn(i64) -> bool,
    ) {
        if let Some(document) = self
            .documents
            .get_mut(&(page_session.to_string(), frame.map(str::to_string)))
        {
            document.refs.retain(|id, _| keep(*id));
        }
    }

    fn archive_document_into(
        &self,
        page_session: &str,
        bfcache: &mut HashMap<String, VecDeque<CachedDocument>>,
    ) {
        if !self.has_active_refs(page_session) {
            return;
        }
        let Some(main_loader) = self.recorded_loader(page_session, None) else {
            return;
        };
        let cached = CachedDocument {
            main_frame_id: self.history.main_frames.get(page_session).cloned(),
            main_loader: main_loader.to_string(),
            map: self.map.clone(),
            documents: self
                .documents
                .iter()
                .filter(|((page, _), _)| page == page_session)
                .map(|((_, frame), document)| (frame.clone(), document.clone()))
                .collect(),
        };
        let entries = bfcache.entry(page_session.to_string()).or_default();
        entries.retain(|entry| entry.main_loader != cached.main_loader);
        entries.push_back(cached);
        while entries.len() > BFCACHE_LRU_CAPACITY {
            entries.pop_front();
        }
    }

    fn archive_document(&mut self, page_session: &str) {
        let mut bfcache = std::mem::take(&mut self.history.bfcache);
        self.archive_document_into(page_session, &mut bfcache);
        self.history.bfcache = bfcache;
    }

    pub fn on_frame_navigated(
        &mut self,
        page_session: &str,
        frame_id: &str,
        loader_id: &str,
        is_bfcache_restore: bool,
    ) -> bool {
        if self.has_active_refs(page_session)
            && self.recorded_loader(page_session, None) == Some(loader_id)
        {
            if is_bfcache_restore {
                for entry in self.map.values_mut() {
                    entry.allow_role_fallback = false;
                }
            }
            self.set_main_frame(page_session, frame_id);
            return true;
        }
        self.archive_document(page_session);
        if self.history.active_page.as_deref() == Some(page_session) {
            self.map.clear();
            self.history.active_page = None;
        }
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        self.set_main_frame(page_session, frame_id);
        if self
            .history
            .active_page
            .as_deref()
            .is_some_and(|page| page != page_session)
        {
            return false;
        }
        if is_bfcache_restore {
            if let Some(entries) = self.history.bfcache.get_mut(page_session) {
                if let Some(index) = entries.iter().position(|cached| {
                    cached.main_loader == loader_id
                        && cached
                            .main_frame_id
                            .as_deref()
                            .is_none_or(|id| id == frame_id)
                }) {
                    let mut cached = entries.remove(index).unwrap();
                    for entry in cached.map.values_mut() {
                        entry.allow_role_fallback = false;
                    }
                    self.map = cached.map;
                    for (frame, document) in cached.documents {
                        self.documents
                            .insert((page_session.to_string(), frame), document);
                    }
                    self.history.active_page = Some(page_session.to_string());
                    return !self.map.is_empty();
                }
            }
        }
        false
    }

    pub fn on_page_leave(&mut self, page_session: &str) {
        self.archive_document(page_session);
        if self.history.active_page.is_none()
            || self.history.active_page.as_deref() == Some(page_session)
        {
            self.map.clear();
            self.history.active_page = None;
        }
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
    }

    pub fn on_page_closed(&mut self, page_session: &str) {
        self.history.bfcache.remove(page_session);
        self.history.main_frames.remove(page_session);
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        if self.history.active_page.is_none()
            || self.history.active_page.as_deref() == Some(page_session)
        {
            self.map.clear();
            self.history.active_page = None;
        }
    }

    /// Retire the document identities and frame history a page session owned.
    /// Unlike [`Self::on_page_closed`], the shared ref table is cleared only
    /// when that page owned it, so closing a background tab keeps the active
    /// tab's snapshot usable.
    pub fn forget_page(&mut self, page_session: &str) {
        self.history.bfcache.remove(page_session);
        self.history.main_frames.remove(page_session);
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        if self.history.active_page.as_deref() == Some(page_session) {
            self.map.clear();
            self.history.active_page = None;
        }
    }

    pub fn has_active_refs(&self, page_session: &str) -> bool {
        self.history.active_page.as_deref() == Some(page_session) && !self.map.is_empty()
    }

    pub fn is_active_document(&self, page_session: &str, loader_id: &str) -> bool {
        self.has_active_refs(page_session)
            && self.recorded_loader(page_session, None) == Some(loader_id)
    }

    pub fn invalidate_page(&mut self, page_session: &str) {
        if let Some(active_loader) = self.recorded_loader(page_session, None).map(str::to_string) {
            if let Some(entries) = self.history.bfcache.get_mut(page_session) {
                entries.retain(|entry| entry.main_loader != active_loader);
            }
        }
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        if self.history.active_page.is_none()
            || self.history.active_page.as_deref() == Some(page_session)
        {
            self.map.clear();
            self.history.active_page = None;
        }
    }

    /// Drop all document identities while preserving the monotonic ref counter.
    pub fn invalidate_all_documents(&mut self) {
        self.documents.clear();
        self.map.clear();
        self.history.bfcache.clear();
        self.history.main_frames.clear();
        self.history.active_page = None;
    }

    pub fn next_ref_num(&self) -> usize {
        self.next_ref
    }

    pub fn set_next_ref_num(&mut self, n: usize) {
        self.next_ref = n;
    }
}

pub fn parse_ref(input: &str) -> Option<String> {
    let trimmed = input.trim();

    if let Some(stripped) = trimmed.strip_prefix('@') {
        if stripped.starts_with('e') && stripped[1..].chars().all(|c| c.is_ascii_digit()) {
            return Some(stripped.to_string());
        }
    }

    if let Some(stripped) = trimmed.strip_prefix("ref=") {
        if stripped.starts_with('e') && stripped[1..].chars().all(|c| c.is_ascii_digit()) {
            return Some(stripped.to_string());
        }
    }

    if trimmed.starts_with('e')
        && trimmed.len() > 1
        && trimmed[1..].chars().all(|c| c.is_ascii_digit())
    {
        return Some(trimmed.to_string());
    }

    None
}

/// Mirror of DaemonState.active_frame_id, refreshed before every command
/// (commands are serialized by the daemon's state lock, so this cannot
/// race). It lets CSS-selector resolution honor `frame <sel>` without
/// threading a parameter through every interaction signature; snapshot refs
/// already carry their frame through the ref map.
static ACTIVE_FRAME: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

pub fn set_active_frame(frame_id: Option<&str>) {
    *ACTIVE_FRAME
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap() = frame_id.map(String::from);
}

fn active_frame() -> Option<String> {
    ACTIVE_FRAME.get().and_then(|m| m.lock().unwrap().clone())
}

/// Create an isolated execution world for `frame_id` on `session_id`.
/// Works for both same-origin and same-site cross-origin in-process frames
/// without relying on `contentDocument`.
pub(super) async fn create_frame_isolated_world(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
) -> Result<i64, String> {
    let result = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(serde_json::json!({
                "frameId": frame_id,
                "worldName": "agent-browser-frame",
                "grantUniveralAccess": false,
            })),
            Some(session_id),
        )
        .await?;
    result
        .get("executionContextId")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| format!("Could not create isolated world for frame {}", frame_id))
}

/// Find the CDP session that owns `frame_id` within the active tab's frame tree.
/// Rejects frames belonging to background tabs even if their OOPIF sessions are
/// retained in `iframe_sessions`.
pub(super) async fn find_frame_host_session(
    client: &CdpClient,
    top_session: &str,
    frame_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let active = super::a11y::active_frame_sessions(client, top_session, iframe_sessions).await?;
    active
        .get(frame_id)
        .cloned()
        .ok_or_else(|| format!("Frame {} not found in active tab", frame_id))
}

/// Find a selector inside a same-process iframe (same-origin or same-site
/// cross-origin) and return its click point in the host session's viewport,
/// verified with the receiver checks in `click_point`.
async fn resolve_center_in_same_process_frame(
    client: &CdpClient,
    host_session: &str,
    frame_id: &str,
    selector: &str,
    require_actionable: bool,
) -> Result<(f64, f64), String> {
    let object_id =
        resolve_object_in_same_process_frame(client, host_session, frame_id, selector).await?;

    let result = async {
        let describe: Value = client
            .send_command(
                "DOM.describeNode",
                Some(serde_json::json!({ "objectId": object_id, "depth": 0 })),
                Some(host_session),
            )
            .await?;
        let backend_node_id = describe
            .pointer("/node/backendNodeId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| format!("Element not found in the selected frame: {}", selector))?;

        let placed = placed_node_click_point(
            client,
            host_session,
            Some(frame_id),
            backend_node_id,
            &object_id,
            selector,
            require_actionable,
            Relation::Element,
        )
        .await?
        .ok_or_else(|| format!("Element not found in the selected frame: {}", selector))?;
        Ok((placed.point.x, placed.point.y))
    }
    .await;

    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(host_session),
        )
        .await;

    result
}

async fn extract_object_id_checking_exception(
    client: &CdpClient,
    session_id: &str,
    result: &Value,
) -> Result<Option<String>, String> {
    let object_id = result
        .pointer("/result/objectId")
        .and_then(|v| v.as_str())
        .map(String::from);
    if let Some(details) = result.get("exceptionDetails") {
        if let Some(oid) = object_id {
            let _ = client
                .send_command(
                    "Runtime.releaseObject",
                    Some(serde_json::json!({ "objectId": oid })),
                    Some(session_id),
                )
                .await;
        }
        let msg = details
            .pointer("/exception/description")
            .or_else(|| details.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or("selector lookup failed");
        return Err(format!("Evaluation error: {}", msg));
    }
    Ok(object_id)
}

/// Resolve a CSS/XPath selector to `(objectId, host_session)` in the active
/// frame (or top document when `active_frame_id` is `None`). Returns `Ok(None)`
/// only when the selector matches nothing; propagates CDP and evaluation errors.
pub(super) async fn query_selector_object_in_frame(
    client: &CdpClient,
    top_session: &str,
    active_frame_id: Option<&str>,
    selector: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Option<(String, String)>, String> {
    let js = build_find_element_js(selector);
    let (host_session, context_id) = match active_frame_id {
        Some(fid) => {
            let host = find_frame_host_session(client, top_session, fid, iframe_sessions).await?;
            if iframe_sessions.get(fid).map(String::as_str) == Some(host.as_str()) {
                (host, None)
            } else {
                let ctx = create_frame_isolated_world(client, &host, fid).await?;
                (host, Some(ctx))
            }
        }
        None => (top_session.to_string(), None),
    };
    let mut params = serde_json::json!({
        "expression": js,
        "returnByValue": false,
        "awaitPromise": false,
    });
    if let Some(ctx) = context_id {
        params["contextId"] = serde_json::json!(ctx);
    }
    let result = client
        .send_command("Runtime.evaluate", Some(params), Some(&host_session))
        .await?;
    Ok(
        extract_object_id_checking_exception(client, &host_session, &result)
            .await?
            .map(|oid| (oid, host_session)),
    )
}

/// Find a selector inside a same-process iframe (same-origin or same-site
/// cross-origin) and return its object handle in `host_session`.
async fn resolve_object_in_same_process_frame(
    client: &CdpClient,
    host_session: &str,
    frame_id: &str,
    selector: &str,
) -> Result<String, String> {
    let ctx_id = create_frame_isolated_world(client, host_session, frame_id).await?;
    let js = build_find_element_js(selector);
    let result = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": js,
                "contextId": ctx_id,
                "returnByValue": false,
                "awaitPromise": false,
            })),
            Some(host_session),
        )
        .await?;
    extract_object_id_checking_exception(client, host_session, &result)
        .await?
        .ok_or_else(|| format!("Element not found in the selected frame: {}", selector))
}

const STALE_DOCUMENT_MARKER: &str = "is from a document that is no longer loaded";

fn stale_document_error(ref_id: &str) -> String {
    format!("Ref @{ref_id} {STALE_DOCUMENT_MARKER} (the page navigated or the frame was removed). Take a new snapshot and use a fresh ref.")
}

/// Reported when an action ran but the document it acted on was replaced
/// before its effect could be read back.
pub const STATE_NOT_VERIFIED: &str = "page navigated after the action; state not verified";

/// Whether an error says the document a ref points into is gone: the stale-ref
/// guard, or the browser reporting a destroyed context.
pub(crate) fn document_gone(error: &str) -> bool {
    error.contains(STALE_DOCUMENT_MARKER)
        || error.contains("Cannot find context with specified id")
        || error.contains("Inspected target navigated or closed")
        || error.contains("Execution context was destroyed")
}

/// Fail a ref whose document has been replaced since it was issued: the page
/// navigated (a click, script or redirect), or the iframe it lives in did.
/// Same-document changes keep the loader, so their refs stay valid.
pub(super) async fn ensure_ref_document_current(
    client: &CdpClient,
    session_id: &str,
    ref_id: &str,
    entry: &RefEntry,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let frame = entry.frame_id.as_deref();
    let Some(issued_loader) = entry.loader_id.as_deref() else {
        return Ok(());
    };
    let stale = || stale_document_error(ref_id);
    let effective_session_id = match frame {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions)
            .await
            .map_err(|_| stale())?,
        None => session_id.to_string(),
    };
    let Ok(tree) = client
        .send_command_no_params("Page.getFrameTree", Some(effective_session_id.as_str()))
        .await
    else {
        return Ok(());
    };
    // A document was recorded, so one that can no longer be read (frame gone,
    // loader missing) is not the document the ref was issued in.
    match super::snapshot::frame_loader(&tree["frameTree"], frame) {
        Some(current) if current == issued_loader => Ok(()),
        _ => Err(stale()),
    }
}

/// Loader of the document currently shown in a frame.
pub(super) async fn current_document(
    client: &CdpClient,
    session_id: &str,
    frame: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Option<String> {
    let effective_session_id = match frame {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions)
            .await
            .ok()?,
        None => session_id.to_string(),
    };
    let tree = client
        .send_command_no_params("Page.getFrameTree", Some(effective_session_id.as_str()))
        .await
        .ok()?;
    let loader = super::snapshot::frame_loader(&tree["frameTree"], frame)?;
    Some(loader.to_string())
}

async fn resolve_ref_center(
    client: &CdpClient,
    session_id: &str,
    entry: &RefEntry,
    ref_id: &str,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    require_actionable: bool,
) -> Result<(f64, f64, String), String> {
    let effective_session_id = match entry.frame_id.as_deref() {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions).await?,
        None => session_id.to_string(),
    };
    let effective_session_id = effective_session_id.as_str();

    // Try cached backend_node_id first (fast path)
    if let Some(backend_node_id) = entry.backend_node_id {
        if let Some(object_id) =
            resolve_node_object_id(client, effective_session_id, backend_node_id).await
        {
            if let Some(placed) = placed_node_click_point(
                client,
                effective_session_id,
                entry.frame_id.as_deref(),
                backend_node_id,
                &object_id,
                selector_or_ref,
                require_actionable,
                Relation::Element,
            )
            .await?
            {
                return Ok((
                    placed.point.x,
                    placed.point.y,
                    effective_session_id.to_string(),
                ));
            }
        }
        // backend_node_id is stale; re-query the accessibility tree below
    }
    if !entry.allow_role_fallback {
        return Err(format!("Element ref {ref_id} is stale"));
    }

    // Fallback: re-query the accessibility tree to find a fresh node by role/name
    let fresh_id = find_node_id_by_role_name(
        client,
        session_id,
        &entry.role,
        &entry.name,
        entry.nth,
        entry.frame_id.as_deref(),
        iframe_sessions,
    )
    .await?;
    let object_id = resolve_node_object_id(client, effective_session_id, fresh_id)
        .await
        .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
    let placed = placed_node_click_point(
        client,
        effective_session_id,
        entry.frame_id.as_deref(),
        fresh_id,
        &object_id,
        selector_or_ref,
        require_actionable,
        Relation::Element,
    )
    .await?
    .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
    Ok((
        placed.point.x,
        placed.point.y,
        effective_session_id.to_string(),
    ))
}

pub async fn resolve_element_center(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    require_actionable: bool,
) -> Result<(f64, f64, String), String> {
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        let entry = ref_map.resolve_entry(session_id, &ref_id)?;
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        let point = resolve_ref_center(
            client,
            session_id,
            entry,
            &ref_id,
            selector_or_ref,
            iframe_sessions,
            require_actionable,
        )
        .await;
        // A document replaced during resolution explains a failure here and
        // would have been re-queried by the fallback on success.
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        return point;
    }

    // CSS selector: honor an active `frame <sel>` selection.
    if let Some(frame_id) = active_frame() {
        let host_session =
            find_frame_host_session(client, session_id, &frame_id, iframe_sessions).await?;
        // Cross-process iframe: its dedicated session's main frame IS the
        // iframe, so plain document-rooted resolution works there.
        if iframe_sessions.get(&frame_id).map(String::as_str) == Some(host_session.as_str()) {
            let (x, y) =
                resolve_by_selector(client, &host_session, selector_or_ref, require_actionable)
                    .await?;
            return Ok((x, y, host_session));
        }
        let (x, y) = resolve_center_in_same_process_frame(
            client,
            &host_session,
            &frame_id,
            selector_or_ref,
            require_actionable,
        )
        .await?;
        return Ok((x, y, host_session));
    }
    let (x, y) =
        resolve_by_selector(client, session_id, selector_or_ref, require_actionable).await?;
    Ok((x, y, session_id.to_string()))
}

/// Origin of a CDP session's viewport in the recorded page's CSS coordinates.
/// Input sent to an OOPIF is local to that session; cursor history is page-local.
/// Walk owner sessions for nested OOPIFs. Content quads include iframe borders
/// and scrolling in the owning viewport.
pub async fn session_viewport_offset(
    client: &CdpClient,
    page_session: &str,
    target_session: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(f64, f64), String> {
    let mut current = target_session.to_string();
    let mut offset = (0.0, 0.0);
    for _ in 0..=iframe_sessions.len() {
        if current == page_session {
            return Ok(offset);
        }
        let frame = iframe_sessions
            .iter()
            .find(|(_, session)| **session == current)
            .map(|(frame, _)| frame)
            .ok_or("Cannot locate recording cursor frame")?;
        let mut owner = None;
        for candidate in
            std::iter::once(page_session).chain(iframe_sessions.values().map(String::as_str))
        {
            if candidate == current {
                continue;
            }
            let Ok(node) = client
                .send_command(
                    "DOM.getFrameOwner",
                    Some(serde_json::json!({"frameId": frame})),
                    Some(candidate),
                )
                .await
            else {
                continue;
            };
            let Some(backend_id) = node["backendNodeId"].as_i64() else {
                continue;
            };
            let model = client
                .send_command(
                    "DOM.getBoxModel",
                    Some(serde_json::json!({"backendNodeId": backend_id})),
                    Some(candidate),
                )
                .await?;
            let quad = model
                .pointer("/model/content")
                .and_then(Value::as_array)
                .ok_or("Cannot locate recording cursor frame bounds")?;
            let x = quad
                .first()
                .and_then(Value::as_f64)
                .ok_or("Missing frame content x")?;
            let y = quad
                .get(1)
                .and_then(Value::as_f64)
                .ok_or("Missing frame content y")?;
            offset.0 += x;
            offset.1 += y;
            owner = Some(candidate.to_string());
            break;
        }
        current = owner.ok_or("Cannot locate recording cursor frame owner")?;
    }
    Err("Cyclic recording cursor frame ownership".to_string())
}

/// Resolve a backend node id to an object handle, or None when the node is
/// gone so the caller can fall back to the accessibility tree.
async fn resolve_node_object_id(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Option<String> {
    let resolved: DomResolveNodeResult = client
        .send_command_typed(
            "DOM.resolveNode",
            &DomResolveNodeParams {
                backend_node_id: Some(backend_node_id),
                node_id: None,
                object_group: Some("agent-browser".to_string()),
            },
            Some(session_id),
        )
        .await
        .ok()?;
    resolved.object.object_id
}

/// Press point for a resolved node: scroll it in, wait for the page to settle,
/// and report why the point cannot be pressed before input is dispatched.
async fn node_click_point(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    target: &str,
    require_actionable: bool,
) -> Result<Option<ClickPoint>, String> {
    let click_point = click_point_js();
    let actionability = actionability_js();
    let function = format!(
        r#"async function() {{
            {DOM_ACCESS_JS}
            if (!get(this, 'isConnected')) return {{ connected: false }};
            const doc = get(this, 'ownerDocument') || document;
            const clickPoint = {click_point};
            const point = await clickPoint(this, doc);
            const notActionable = {actionability};
            return {{ connected: true, x: point.x, y: point.y, reason: notActionable(this, point.inView) }};
        }}"#,
    );
    let result = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": function,
                "returnByValue": true,
                "awaitPromise": true,
            })),
            Some(session_id),
        )
        .await?;
    let value = result.get("result").and_then(|r| r.get("value"));
    if value
        .and_then(|v| v.get("connected"))
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return Ok(None);
    }
    if require_actionable {
        if let Some(reason) = value.and_then(|v| v.get("reason")).and_then(|v| v.as_str()) {
            return Err(not_actionable_error(target, reason));
        }
    }
    match (
        value.and_then(|v| v.get("x")).and_then(|v| v.as_f64()),
        value.and_then(|v| v.get("y")).and_then(|v| v.as_f64()),
    ) {
        (Some(x), Some(y)) => Ok(Some(ClickPoint { x, y })),
        _ => Err(format!("Element not found: {}", target)),
    }
}

/// A press point and whether the browser would deliver it to an associated
/// label rather than the element's own box.
pub(crate) struct PlacedClickPoint {
    pub point: ClickPoint,
    pub through_label: bool,
}

/// The press point for a resolved node, placed in `session_id`'s viewport.
/// `None` means the node is gone from the page. A native checkbox or radio is
/// held to the strict form relation (never a wrapper that only shares a label),
/// and a zero-area or clipped one is pressed through its associated label
/// instead; that point is validated against this same node.
#[allow(clippy::too_many_arguments)]
async fn placed_node_click_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    object_id: &str,
    target: &str,
    require_actionable: bool,
    relation: Relation,
) -> Result<Option<PlacedClickPoint>, String> {
    let relation = match relation {
        Relation::Element
            if require_actionable
                && is_native_check_control(client, session_id, object_id).await =>
        {
            Relation::FormControl
        }
        relation => relation,
    };
    let mut point =
        match node_click_point(client, session_id, object_id, target, require_actionable).await {
            Ok(Some(point)) => point,
            Ok(None) => return Ok(None),
            Err(error) if require_actionable => {
                return label_geometry_point(
                    client,
                    session_id,
                    frame_id,
                    backend_node_id,
                    object_id,
                    target,
                    error,
                )
                .await
                .map(|point| {
                    Some(PlacedClickPoint {
                        point,
                        through_label: true,
                    })
                });
            }
            Err(error) => return Err(error),
        };
    match place_with_relation(
        client,
        session_id,
        frame_id,
        backend_node_id,
        &mut point,
        target,
        relation,
    )
    .await
    {
        Ok(through_label) => Ok(Some(PlacedClickPoint {
            point,
            through_label,
        })),
        Err(error) if require_actionable => label_geometry_point(
            client,
            session_id,
            frame_id,
            backend_node_id,
            object_id,
            target,
            error,
        )
        .await
        .map(|point| {
            Some(PlacedClickPoint {
                point,
                through_label: true,
            })
        }),
        Err(error) => Err(error),
    }
}

/// Whether the resolved node is a native checkbox or radio, whose presses only
/// the strict form relation may accept.
async fn is_native_check_control(client: &CdpClient, session_id: &str, object_id: &str) -> bool {
    client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": NATIVE_CHECK_CONTROL_JS,
                "returnByValue": true,
                "awaitPromise": false,
            })),
            Some(session_id),
        )
        .await
        .ok()
        .and_then(|result| result.pointer("/result/value").and_then(Value::as_bool))
        .unwrap_or(false)
}

const NATIVE_CHECK_CONTROL_JS: &str = "function() { return Boolean(this && this.nodeType === 1 && this.localName === 'input' && (this.type === 'checkbox' || this.type === 'radio')); }";

/// A zero-area or clipped native checkbox or radio is pressed through its
/// associated label's geometry, and the browser must still deliver the press to
/// the control. `original` is the refusal this replaces when the element is not
/// such a control.
#[allow(clippy::too_many_arguments)]
async fn label_geometry_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    object_id: &str,
    target: &str,
    original: String,
) -> Result<ClickPoint, String> {
    match hidden_control_label_point(
        client,
        session_id,
        frame_id,
        backend_node_id,
        object_id,
        target,
    )
    .await
    {
        Ok(Some(point)) => Ok(point),
        Ok(None) => Err(original),
        Err(error) => Err(error),
    }
}

/// Press point on the associated label of a hidden native checkbox or radio, or
/// `None` when `object_id` is not one (or has no usable label). `backend_node_id`
/// is the control's own node, so the label can only ever supply geometry. The
/// label candidate is scrolled into view and the point is accepted only when the
/// browser would deliver the press to the control.
pub(crate) async fn hidden_control_label_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    object_id: &str,
    target: &str,
) -> Result<Option<ClickPoint>, String> {
    let label = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": HIDDEN_CONTROL_LABEL_JS,
                "returnByValue": false,
                "awaitPromise": true,
            })),
            Some(session_id),
        )
        .await?;
    let Some(label_object) = label
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return Ok(None);
    };
    let result = async {
        let label_node = object_backend_node(client, session_id, &label_object).await?;
        place_label_in_dispatch_viewport(
            client,
            session_id,
            frame_id,
            backend_node_id,
            label_node,
            target,
        )
        .await
        .map(Some)
    }
    .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": label_object })),
            Some(session_id),
        )
        .await;
    result
}

/// The backend node id of a resolved object handle.
pub(super) async fn object_backend_node(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Result<i64, String> {
    let described = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": object_id, "depth": 0 })),
            Some(session_id),
        )
        .await?;
    described
        .pointer("/node/backendNodeId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Element not found: the browser named no node".to_string())
}

/// Finds the label of a hidden native checkbox or radio: the first associated
/// `<label>` whose `control` is this input and that takes the pointer after
/// being scrolled into view the way a click scrolls (ancestor frames included,
/// then a double frame wait so the hit test reads current coordinates).
/// `sr-only` labels are skipped: their box is a 1px stub, so a press on it
/// would land on the wrapper instead of the control. A whole-box clip such as
/// `clip-path: inset(0)` still paints, so it does not disqualify a label.
/// `null` for anything else, so the caller keeps refusing.
const HIDDEN_CONTROL_LABEL_JS: &str = r#"async function() {
    const el = this;
    if (!el || el.nodeType !== 1 || el.localName !== 'input') return null;
    const type = (el.type || '').toLowerCase();
    if (type !== 'checkbox' && type !== 'radio') return null;
    if (el.disabled || (el.matches && el.matches(':disabled'))) return null;
    const rect = el.getBoundingClientRect();
    const zeroArea = rect.width === 0 || rect.height === 0;
    const style = getComputedStyle(el);
    const clippedBox = (boxStyle) =>
        (boxStyle.clip && boxStyle.clip !== 'auto' && boxStyle.clip !== 'none')
        || (boxStyle.clipPath && boxStyle.clipPath !== 'none');
    if (!zeroArea && !clippedBox(style)) return null;
    // Only a 1px stub is unpressedable: `clip-path: inset(0)` or a shaping
    // polygon still paints the whole box, so the label's own box decides.
    const stubBox = (box) => box.width <= 1 && box.height <= 1;
    const visible = (label) => {
        const box = label.getBoundingClientRect();
        if (!(box.width > 0 && box.height > 0) || stubBox(box)) return false;
        const labelStyle = getComputedStyle(label);
        return labelStyle.display !== 'none' && labelStyle.visibility !== 'hidden'
            && parseFloat(labelStyle.opacity) !== 0 && labelStyle.pointerEvents !== 'none';
    };
    const settle = async () => {
        await new Promise((resolve) => {
            requestAnimationFrame(() => requestAnimationFrame(resolve));
            setTimeout(resolve, 100);
        });
    };
    const scroll = (label) => {
        if (label.scrollIntoViewIfNeeded) label.scrollIntoViewIfNeeded(true);
        else if (label.scrollIntoView) label.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
        const doc = label.ownerDocument || document;
        let win = doc.defaultView || window;
        const frames = [];
        while (win && win.frameElement) {
            frames.push(win.frameElement);
            win = win.parent;
        }
        for (const frame of frames.reverse()) {
            if (frame.scrollIntoView) frame.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
        }
    };
    const labels = [];
    for (const label of (el.labels || [])) {
        if (!label || label.tagName !== 'LABEL' || label.control !== el) continue;
        labels.push(label);
    }
    for (const label of labels) {
        if (!visible(label)) continue;
        scroll(label);
        await settle();
        if (visible(label)) return label;
    }
    return null;
}"#;

async fn resolve_ref_object_id(
    client: &CdpClient,
    session_id: &str,
    entry: &RefEntry,
    ref_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(String, String), String> {
    let effective_session_id = match entry.frame_id.as_deref() {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions).await?,
        None => session_id.to_string(),
    };
    let effective_session_id = effective_session_id.as_str();

    // Try cached backend_node_id first (fast path)
    if let Some(backend_node_id) = entry.backend_node_id {
        let result: Result<DomResolveNodeResult, String> = client
            .send_command_typed(
                "DOM.resolveNode",
                &DomResolveNodeParams {
                    backend_node_id: Some(backend_node_id),
                    node_id: None,
                    object_group: Some("agent-browser".to_string()),
                },
                Some(effective_session_id),
            )
            .await;

        if let Ok(r) = result {
            if let Some(object_id) = r.object.object_id {
                if !is_detached(client, effective_session_id, &object_id).await {
                    return Ok((object_id, effective_session_id.to_string()));
                }
            }
        }
        // backend_node_id is stale; re-query the accessibility tree below
    }
    if !entry.allow_role_fallback {
        return Err(format!("Element ref {ref_id} is stale"));
    }

    // Fallback: re-query the accessibility tree to find a fresh node by role/name
    let fresh_id = find_node_id_by_role_name(
        client,
        session_id,
        &entry.role,
        &entry.name,
        entry.nth,
        entry.frame_id.as_deref(),
        iframe_sessions,
    )
    .await?;
    let result: DomResolveNodeResult = client
        .send_command_typed(
            "DOM.resolveNode",
            &DomResolveNodeParams {
                backend_node_id: Some(fresh_id),
                node_id: None,
                object_group: Some("agent-browser".to_string()),
            },
            Some(effective_session_id),
        )
        .await?;
    let object_id = result
        .object
        .object_id
        .ok_or_else(|| format!("No objectId for ref {}", ref_id))?;
    Ok((object_id, effective_session_id.to_string()))
}

pub async fn resolve_element_object_id(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(String, String), String> {
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        let entry = ref_map.resolve_entry(session_id, &ref_id)?;
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        let object =
            resolve_ref_object_id(client, session_id, entry, &ref_id, iframe_sessions).await;
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        return object;
    }

    // Selector fallback (CSS or XPath): honor an active `frame <sel>` selection.
    if let Some(frame_id) = active_frame() {
        let host_session =
            find_frame_host_session(client, session_id, &frame_id, iframe_sessions).await?;
        if iframe_sessions.get(&frame_id).map(String::as_str) == Some(host_session.as_str()) {
            let js = build_find_element_js(selector_or_ref);
            let result: EvaluateResult = client
                .send_command_typed(
                    "Runtime.evaluate",
                    &EvaluateParams {
                        expression: js,
                        return_by_value: Some(false),
                        await_promise: Some(false),
                    },
                    Some(host_session.as_str()),
                )
                .await?;
            let object_id = result
                .result
                .object_id
                .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
            return Ok((object_id, host_session));
        }
        let object_id =
            resolve_object_in_same_process_frame(client, &host_session, &frame_id, selector_or_ref)
                .await?;
        return Ok((object_id, host_session));
    }

    let js = build_find_element_js(selector_or_ref);
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(false),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;

    let object_id = result
        .result
        .object_id
        .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
    Ok((object_id, session_id.to_string()))
}

pub(crate) const IS_CONNECTED_JS: &str = "function() { return this.isConnected; }";

/// Reports whether a resolved node has been removed from its document, releasing it if so.
async fn is_detached(client: &CdpClient, session_id: &str, object_id: &str) -> bool {
    let result: Result<EvaluateResult, String> = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: IS_CONNECTED_JS.to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await;
    let detached = matches!(result, Ok(r) if r.result.value == Some(Value::Bool(false)));
    if detached {
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(serde_json::json!({ "objectId": object_id })),
                Some(session_id),
            )
            .await;
    }
    detached
}

/// Determine which CDP session and parameters to use for an AX tree query.
/// Cross-origin iframes have a dedicated session (no frameId needed);
/// same-origin iframes use the parent session with a frameId parameter.
pub(super) fn resolve_ax_session<'a>(
    frame_id: Option<&str>,
    session_id: &'a str,
    iframe_sessions: &'a HashMap<String, String>,
) -> (serde_json::Value, &'a str) {
    if let Some(frame_id) = frame_id {
        if let Some(iframe_sid) = iframe_sessions.get(frame_id) {
            (serde_json::json!({}), iframe_sid.as_str())
        } else {
            (serde_json::json!({ "frameId": frame_id }), session_id)
        }
    } else {
        (serde_json::json!({}), session_id)
    }
}

#[cfg(test)]
fn resolve_frame_session<'a>(
    frame_id: Option<&str>,
    session_id: &'a str,
    iframe_sessions: &'a HashMap<String, String>,
) -> &'a str {
    frame_id
        .and_then(|fid| iframe_sessions.get(fid))
        .map(|s| s.as_str())
        .unwrap_or(session_id)
}

/// Finds a stale ref's replacement by role and name, refusing any match that could be ambiguous.
async fn find_node_id_by_role_name(
    client: &CdpClient,
    session_id: &str,
    role: &str,
    name: &str,
    nth: Option<usize>,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<i64, String> {
    if nth.is_some() {
        return Err(format!(
            "Stale ref for role={} name={} cannot be recovered: the snapshot had several matching elements. Run snapshot again and use a fresh ref.",
            role, name
        ));
    }
    let host_session = match frame_id {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions).await?,
        None => session_id.to_string(),
    };
    let (ax_params, effective_session_id) =
        resolve_ax_session(frame_id, &host_session, iframe_sessions);
    let ax_tree: GetFullAXTreeResult = client
        .send_command_typed_raw(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await?;

    select_unique_node_id(&ax_tree.nodes, role, name)
}

/// Returns the backendDOMNodeId of the only non-ignored node matching role and name.
fn select_unique_node_id(nodes: &[AXNode], role: &str, name: &str) -> Result<i64, String> {
    let mut found: Option<&AXNode> = None;

    for node in nodes {
        if node.ignored.unwrap_or(false) {
            continue;
        }
        if normalize_ax_role(extract_ax_string(&node.role)) == role
            && extract_ax_string(&node.name) == name
        {
            if found.is_some() {
                return Err(format!(
                    "Stale ref for role={} name={} cannot be recovered: several elements now match. Run snapshot again and use a fresh ref.",
                    role, name
                ));
            }
            found = Some(node);
        }
    }

    match found {
        Some(node) => node.backend_d_o_m_node_id.ok_or_else(|| {
            format!(
                "AX node has no backendDOMNodeId for role={} name={}",
                role, name
            )
        }),
        None => Err(format!(
            "Could not locate element with role={} name={}",
            role, name
        )),
    }
}

/// Use the same iframe role for snapshot refs and stale-ref recovery.
pub(super) fn normalize_ax_role(role: String) -> String {
    if role == "IframePresentational" {
        "Iframe".to_string()
    } else {
        role
    }
}

pub(super) fn extract_ax_string(value: &Option<AXValue>) -> String {
    match value {
        Some(v) => match &v.value {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        },
        None => String::new(),
    }
}

/// The needle of a `text=` selector, or `None` when the selector is not one or
/// the needle is empty or only whitespace: those match nothing.
pub(crate) fn text_selector_needle(selector: &str) -> Option<&str> {
    let needle = selector.strip_prefix("text=")?;
    (!needle.trim().is_empty()).then_some(needle)
}

/// The raw needle of any `text=` selector, blank included. A caller that answers
/// "nothing matches" instead of falling through to CSS uses this to tell a blank
/// `text=` selector from a non-text one.
pub(crate) fn split_text_selector(selector: &str) -> Option<&str> {
    selector.strip_prefix("text=")
}

/// JS arrow function `(root) => Element[]` returning, in document order, the
/// leaf elements whose text contains `needle` literally (case-sensitive).
/// Elements whose text is not page content (`script`, `style`, `noscript`,
/// `template`) are skipped, matching on the lowercase local name so SVG ones are
/// skipped too. The needle is JSON-encoded, never spliced into the script as
/// source.
pub(crate) fn text_matcher_js(needle: &str) -> String {
    format!(
        r#"(root) => {{
{DOM_ACCESS_JS}
            const needle = {needle};
            const nonContent = {{ script: true, style: true, noscript: true, template: true }};
            const found = [];
            for (const el of call(root, 'querySelectorAll', '*')) {{
                if (get(el, 'children').length > 0) continue;
                if (nonContent[(get(el, 'localName') || '').toLowerCase()]) continue;
                if ((get(el, 'textContent') || '').includes(needle)) found.push(el);
            }}
            return found;
        }}"#,
        needle = serde_json::to_string(needle).unwrap_or_default(),
    )
}

/// The JS expression that finds a `text=` selector in `root`, or `None` when the
/// selector is not a `text=` one. A blank needle is `null`: it never falls
/// through to a CSS `querySelector` that would throw.
pub(crate) fn text_selector_lookup_js(root: &str, selector: &str) -> Option<String> {
    split_text_selector(selector)?;
    Some(match text_selector_needle(selector) {
        Some(needle) => format!("({})({root})[0] || null", text_matcher_js(needle)),
        None => "null".to_string(),
    })
}

/// The JS expression that counts a `text=` selector, or `None` when the selector
/// is not a `text=` one. A blank needle counts zero.
pub(crate) fn text_selector_count_js(selector: &str) -> Option<String> {
    split_text_selector(selector)?;
    Some(match text_selector_needle(selector) {
        Some(needle) => format!("({})(document).length", text_matcher_js(needle)),
        None => "0".to_string(),
    })
}

/// Build a JS expression that finds a DOM element by CSS selector, XPath or the
/// documented `text=` selector.
pub(crate) fn build_find_element_js(selector: &str) -> String {
    build_find_element_js_in("document", selector)
}

/// Same as build_find_element_js but rooted at an arbitrary Document
/// expression (e.g. an iframe's contentDocument).
fn build_find_element_js_in(root: &str, selector: &str) -> String {
    if let Some(lookup) = text_selector_lookup_js(root, selector) {
        return lookup;
    }
    let lookup = if let Some(xpath) = selector.strip_prefix("xpath=") {
        format!(
            "call({root}, 'evaluate', {xpath}, {root}, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue",
            xpath = serde_json::to_string(xpath).unwrap_or_default(),
        )
    } else {
        format!(
            "call({root}, 'querySelector', {selector})",
            selector = serde_json::to_string(selector).unwrap_or_default(),
        )
    };
    format!("(() => {{\n{DOM_ACCESS_JS}return {lookup}; }})()")
}

/// Build a JS expression that counts matching DOM elements by CSS selector,
/// XPath or the documented `text=` selector.
pub(crate) fn build_count_elements_js(selector: &str) -> String {
    if let Some(count) = text_selector_count_js(selector) {
        return count;
    }
    let count = if let Some(xpath) = selector.strip_prefix("xpath=") {
        format!(
            "call(document, 'evaluate', {}, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null).snapshotLength",
            serde_json::to_string(xpath).unwrap_or_default()
        )
    } else {
        format!(
            "call(document, 'querySelectorAll', {}).length",
            serde_json::to_string(selector).unwrap_or_default()
        )
    };
    format!("(() => {{\n{DOM_ACCESS_JS}return {count}; }})()")
}

/// JS function source for `blockerAt(doc, el, x, y)`: returns a short
/// description of the element that would actually receive a click at (x, y)
/// when that element is unrelated to `el`, or null when the click would land
/// on `el` (or something that activates it). Relations that count as "lands
/// on el": shadow-including ancestors/descendants in either direction, and
/// label/control association (custom checkboxes hide the input under a styled
/// sibling inside the same label).
/// Returns a CSS-like description of the element blocking `(x, y)` for `el`, or `null` if clear.
/// When `rejectInteractiveDescendant` is true, an interactive control strictly inside `el` also blocks.
const BLOCKER_BODY: &str = r#"
    // Descend from the given document through same-origin iframes so a point
    // over a frame resolves to the element inside it, in that frame's space.
    let d = doc, lx = x, ly = y;
    let hit = call(d, 'elementFromPoint', lx, ly);
    while (hit && (get(hit, 'tagName') === 'IFRAME' || get(hit, 'tagName') === 'FRAME') && get(hit, 'contentDocument') && hit !== el) {
        const r = call(hit, 'getBoundingClientRect');
        const ownerWin = get(get(hit, 'ownerDocument'), 'defaultView');
        const style = ownerWin ? ownerWin.getComputedStyle(hit) : null;
        const scaleX = get(hit, 'offsetWidth') > 0 ? r.width / get(hit, 'offsetWidth') : 1;
        const scaleY = get(hit, 'offsetHeight') > 0 ? r.height / get(hit, 'offsetHeight') : 1;
        const borderLeft = style ? (parseFloat(style.borderLeftWidth) || 0) : get(hit, 'clientLeft');
        const borderTop = style ? (parseFloat(style.borderTopWidth) || 0) : get(hit, 'clientTop');
        const padLeft = style ? (parseFloat(style.paddingLeft) || 0) : 0;
        const padTop = style ? (parseFloat(style.paddingTop) || 0) : 0;
        const padRight = style ? (parseFloat(style.paddingRight) || 0) : 0;
        const padBottom = style ? (parseFloat(style.paddingBottom) || 0) : 0;
        const contentLeft = r.x + (borderLeft + padLeft) * scaleX;
        const contentTop = r.y + (borderTop + padTop) * scaleY;
        const contentWidth = Math.max(0, get(hit, 'clientWidth') - padLeft - padRight);
        const contentHeight = Math.max(0, get(hit, 'clientHeight') - padTop - padBottom);
        const renderedWidth = contentWidth * scaleX;
        const renderedHeight = contentHeight * scaleY;
        if (
            renderedWidth <= 0 || renderedHeight <= 0 ||
            lx < contentLeft || lx >= contentLeft + renderedWidth ||
            ly < contentTop || ly >= contentTop + renderedHeight
        ) {
            break;
        }
        const childWin = get(get(hit, 'contentDocument'), 'defaultView');
        const vw = (childWin && childWin.innerWidth) || contentWidth;
        const vh = (childWin && childWin.innerHeight) || contentHeight;
        lx = (lx - contentLeft) * (vw / renderedWidth);
        ly = (ly - contentTop) * (vh / renderedHeight);
        d = get(hit, 'contentDocument');
        hit = call(d, 'elementFromPoint', lx, ly);
    }
    if (!hit || hit === el) return null;
    const interactiveSel = 'button, a[href], area[href], input, select, textarea, summary, details, iframe, embed, object, [role], [onclick], [tabindex]:not([tabindex="-1"]), [contenteditable=""], [contenteditable="true"]';
    const isInteractive = (n) => !!n && (call(n, 'matches', interactiveSel) || typeof get(n, 'onclick') === 'function');
    const up = (n) => get(n, 'parentNode') || get(n, 'host') || get(call(n, 'getRootNode'), 'host') || null;
    for (let n = hit; n; n = up(n)) {
        if (n === el) {
            if (rejectInteractiveDescendant) {
                let interactiveHit = null;
                for (let cur = hit; cur && cur !== el; cur = up(cur)) {
                    if (isInteractive(cur)) {
                        interactiveHit = cur;
                        break;
                    }
                }
                if (interactiveHit) {
                    hit = interactiveHit;
                    break;
                }
            }
            return null;
        }
    }
    for (let n = el; n; n = up(n)) { if (n === hit) return null; }
    const hitLabel = call(hit, 'closest', 'label');
    let hitInteractiveInsideLabel = false;
    if (hitLabel) {
        for (let cur = hit; cur && cur !== hitLabel; cur = up(cur)) {
            if (isInteractive(cur)) {
                hitInteractiveInsideLabel = true;
                break;
            }
        }
    }
    if (!hitInteractiveInsideLabel && hitLabel && (get(hitLabel, 'control') === el || call(hitLabel, 'contains', el))) return null;
    const elLabel = call(el, 'closest', 'label');
    if (!hitInteractiveInsideLabel && elLabel && call(elLabel, 'contains', hit)) return null;
    const hitId = get(hit, 'id');
    let desc = get(hit, 'tagName').toLowerCase();
    if (hitId) desc += '#' + hitId;
    else if (typeof get(hit, 'className') === 'string' && get(hit, 'className').trim())
        desc += '.' + get(hit, 'className').trim().split(/\s+/).slice(0, 2).join('.');
    if (!hitId) {
        const anchored = call(hit, 'closest', '[id]');
        if (anchored && anchored !== hit)
            desc += ' inside ' + get(anchored, 'tagName').toLowerCase() + '#' + get(anchored, 'id');
    }
    return desc;
"#;

/// Describes the element that covers the point for `el`, or null when the point is clear.
pub(crate) fn blocker_at_js() -> String {
    format!(
        "(doc, el, x, y, rejectInteractiveDescendant) => {{\n{}{}\n}}",
        DOM_ACCESS_JS, BLOCKER_BODY
    )
}

const CLICK_POINT_BODY: &str = r#"
    const measure = () => {
        const r = call(el, 'getBoundingClientRect');
        const lx = r.x + r.width / 2;
        const ly = r.y + r.height / 2;
        let x = lx;
        let y = ly;
        const own = get(doc, 'defaultView') || window;
        let reachable = lx >= 0 && ly >= 0 && lx < own.innerWidth && ly < own.innerHeight;
        const frames = [];
        let win = own;
        while (win && win.frameElement) {
            const fe = win.frameElement;
            const frameRect = fe.getBoundingClientRect();
            const ownerWin = fe.ownerDocument.defaultView || win.parent;
            const style = ownerWin.getComputedStyle(fe);
            const scaleX = fe.offsetWidth > 0 ? frameRect.width / fe.offsetWidth : 1;
            const scaleY = fe.offsetHeight > 0 ? frameRect.height / fe.offsetHeight : 1;
            const borderLeft = parseFloat(style.borderLeftWidth) || 0;
            const borderTop = parseFloat(style.borderTopWidth) || 0;
            const padLeft = parseFloat(style.paddingLeft) || 0;
            const padTop = parseFloat(style.paddingTop) || 0;
            const padRight = parseFloat(style.paddingRight) || 0;
            const padBottom = parseFloat(style.paddingBottom) || 0;
            const contentLeft = frameRect.x + (borderLeft + padLeft) * scaleX;
            const contentTop = frameRect.y + (borderTop + padTop) * scaleY;
            const contentWidth = Math.max(0, fe.clientWidth - padLeft - padRight);
            const contentHeight = Math.max(0, fe.clientHeight - padTop - padBottom);
            const renderedWidth = contentWidth * scaleX;
            const renderedHeight = contentHeight * scaleY;
            const vw = win.innerWidth;
            const vh = win.innerHeight;
            x = contentLeft + (vw > 0 ? x * (renderedWidth / vw) : 0);
            y = contentTop + (vh > 0 ? y * (renderedHeight / vh) : 0);
            const parentWin = win.parent;
            reachable = reachable
                && renderedWidth > 0 && renderedHeight > 0
                && x >= contentLeft && x < contentLeft + renderedWidth
                && y >= contentTop && y < contentTop + renderedHeight
                && x >= 0 && y >= 0
                && x < parentWin.innerWidth && y < parentWin.innerHeight;
            frames.push(fe);
            win = parentWin;
        }
        const view = win || own;
        reachable = reachable && x >= 0 && y >= 0 && x < view.innerWidth && y < view.innerHeight;
        return { x: x, y: y, lx: lx, ly: ly, frames: frames, view: view, inView: reachable, box: r.width > 0 || r.height > 0 };
    };
    const settle = async (m) => {
        for (let i = 0; i < 5; i++) {
            await new Promise((resolve) => {
                requestAnimationFrame(() => requestAnimationFrame(resolve));
                setTimeout(resolve, 100);
            });
            const next = measure();
            const moved = next.x !== m.x || next.y !== m.y;
            m = next;
            if (!moved) break;
        }
        return m;
    };
    const scrollInstant = (target, block) => {
        try {
            call(target, 'scrollIntoView', { block: block, inline: block, behavior: 'instant' });
        } catch (e) {
            call(target, 'scrollIntoView', { block: block, inline: block });
        }
    };
    let m = measure();
    if (m.box && m.inView && typeof get(el, 'scrollIntoView') === 'function') {
        scrollInstant(el, 'nearest');
        const next = measure();
        m = next.x !== m.x || next.y !== m.y ? await settle(next) : next;
    }
    for (let scrolls = 0; scrolls < 2 && m.box && !m.inView; scrolls++) {
        scrollInstant(el, 'center');
        m = measure();
        if (!m.inView) {
            for (const frame of [...m.frames].reverse()) scrollInstant(frame, 'center');
            m = measure();
        }
        m = await settle(m);
    }
    return { x: m.x, y: m.y, lx: m.lx, ly: m.ly, view: m.view, inView: m.inView };
"#;

fn click_point_js() -> String {
    [
        "(async (el, doc) => {\n",
        DOM_ACCESS_JS,
        CLICK_POINT_BODY,
        "\n})",
    ]
    .concat()
}

/// Returns why a click at (x, y) cannot reach `el`, or null when it can.
/// It fails open when the engine lacks an API it needs.
const ACTIONABILITY_BODY: &str = r#"
    try {
        const rect = call(el, 'getBoundingClientRect');
        const view = get(get(el, 'ownerDocument'), 'defaultView');
        if ((rect.width <= 0 && rect.height <= 0) || ['hidden', 'collapse'].includes(view.getComputedStyle(el).visibility)) return 'not visible';
        if (get(el, 'disabled') || call(el, 'matches', ':disabled')) return 'disabled';
        if (!inView) return 'outside the viewport';
    } catch (e) {}
    return null;
"#;

pub(crate) fn actionability_js() -> String {
    [
        "(el, inView) => {\n",
        DOM_ACCESS_JS,
        ACTIONABILITY_BODY,
        "\n}",
    ]
    .concat()
}

/// Measures a resolved node by handle: its click point, why it cannot be
/// pressed, and what covers it. It never re-runs a selector, so the node
/// measured is the node that was resolved.
fn measure_click_point_js() -> String {
    let blocker = blocker_at_js();
    let click_point = click_point_js();
    let actionability = actionability_js();
    format!(
        r#"async function() {{
            const el = this;
            const clickPoint = {click_point};
            const point = await clickPoint(el, document);
            const blockerAt = {blocker};
            const notActionable = {actionability};
            const topDoc = (point.view && point.view.document) || document;
            return {{ x: point.x, y: point.y, reason: notActionable(el, point.inView), blocker: blockerAt(document, el, point.lx, point.ly) || blockerAt(topDoc, el, point.x, point.y) }};
        }}"#
    )
}

async fn resolve_by_selector(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
    require_actionable: bool,
) -> Result<(f64, f64), String> {
    // Resolve the selector once. Measurement scrolls the page, so re-running it
    // afterwards could name a different node; this handle is measured and, for a
    // hidden control, is the only node its label press may reach.
    let found = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": build_find_element_js(selector),
                "returnByValue": false,
                "awaitPromise": false,
            })),
            Some(session_id),
        )
        .await?;
    if found.get("exceptionDetails").is_some() {
        return Err(format!("Element not found: {}", selector));
    }
    let Some(object_id) = found
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return Err(format!("Element not found: {}", selector));
    };

    let result = async {
        let backend_node_id = object_backend_node(client, session_id, &object_id)
            .await
            .map_err(|_| format!("Element not found: {}", selector))?;
        // A native checkbox or radio must be validated with the strict form
        // relation: the page-script blocker check accepts a wrapper that only
        // surrounds the control, which a clipped nonzero-size input would turn
        // into a click on the wrapper.
        if is_native_check_control(client, session_id, &object_id).await {
            let placed = placed_node_click_point(
                client,
                session_id,
                None,
                backend_node_id,
                &object_id,
                selector,
                require_actionable,
                Relation::FormControl,
            )
            .await?
            .ok_or_else(|| format!("Element not found: {}", selector))?;
            return Ok((placed.point.x, placed.point.y));
        }
        let measured = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(serde_json::json!({
                    "objectId": object_id,
                    "functionDeclaration": measure_click_point_js(),
                    "returnByValue": true,
                    "awaitPromise": true,
                })),
                Some(session_id),
            )
            .await?;
        let val = measured
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null);
        if require_actionable {
            if let Some(reason) = val.get("reason").and_then(|v| v.as_str()) {
                return Err(not_actionable_error(selector, reason));
            }
        }
        if let Some(blocker) = val.get("blocker").and_then(|v| v.as_str()) {
            return Err(intercepted_error(selector, blocker));
        }
        let x = val.get("x").and_then(|v| v.as_f64());
        let y = val.get("y").and_then(|v| v.as_f64());

        match (x, y) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => Err(format!("Element not found: {}", selector)),
        }
    }
    .await;

    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(session_id),
        )
        .await;
    result
}

pub(crate) fn intercepted_error(target: &str, blocker: &str) -> String {
    format!(
        "Element '{}' is covered by <{}> at its click point, so the input would land on that element instead. Dismiss or interact with the covering element first (it is often a dialog, banner, or sticky header).",
        target, blocker
    )
}

pub(crate) fn not_actionable_error(target: &str, reason: &str) -> String {
    format!(
        "Element '{}' is {}, so the click would not reach it",
        target, reason
    )
}

/// The JS function that reads the text a resolved element shows.
pub(crate) fn element_text_js() -> String {
    format!(
        "function() {{\n{DOM_ACCESS_JS}return get(this, 'innerText') || get(this, 'textContent') || '';\n}}"
    )
}

pub async fn get_element_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: element_text_js(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

pub(crate) const ELEMENT_VISIBLE_JS: &str = r#"function() {
                    const rect = this.getBoundingClientRect();
                    const style = window.getComputedStyle(this);
                    return rect.width > 0 && rect.height > 0 &&
                           style.visibility !== 'hidden' &&
                           style.display !== 'none' &&
                           parseFloat(style.opacity) > 0;
                }"#;

/// What a field says about itself, so a recording can tell a credential
/// from other input even when the field has no label.
pub async fn get_field_traits(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { \
                    const label = (this.labels && this.labels[0] && this.labels[0].innerText) || ''; \
                    const attr = (n) => this.getAttribute && this.getAttribute(n) || ''; \
                    return { \
                        type: this.type || '', \
                        autocomplete: attr('autocomplete'), \
                        hint: [attr('name'), this.id, attr('aria-label'), attr('placeholder'), label] \
                            .filter(Boolean).join(' ') \
                    }; }"
                    .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result.result.value.unwrap_or(Value::Null))
}

/// Whether `this` is enabled. Native `disabled` and `:disabled` are checked on
/// the element, plus an element-local `aria-disabled="true"` (ASCII
/// case-insensitive) for controls such as menu items that the page disables
/// only through ARIA.
pub(crate) const ELEMENT_ENABLED_JS: &str = "function() { const ariaDisabled = ((this.getAttribute && this.getAttribute('aria-disabled')) || '').trim(); return !this.disabled && !(this.matches && this.matches(':disabled')) && ariaDisabled.toLowerCase() !== 'true'; }";

/// Reads whether `this` is checked: a checkbox or radio, an element with a
/// checkbox-like role, a label's control, or a nested checkbox or radio.
pub(crate) const ELEMENT_CHECKED_JS: &str = r#"function() {
                    var el = this;
                    // Native checkbox/radio input
                    var tag = el.tagName && el.tagName.toUpperCase();
                    if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
                        return el.checked;
                    }
                    // ARIA role-based checked state
                    var ariaCheckedRoles = ['checkbox','radio','switch','menuitemcheckbox','menuitemradio','option','treeitem'];
                    var role = ((el.getAttribute && el.getAttribute('role')) || '').split(/\s+/).filter(function(r) { return ariaCheckedRoles.indexOf(r) !== -1; })[0];
                    if (role) {
                        if ((role === 'option' || role === 'treeitem') && !el.hasAttribute('aria-checked')) {
                            return el.getAttribute('aria-selected') === 'true';
                        }
                        return el.getAttribute('aria-checked') === 'true';
                    }
                    // Follow label association (Playwright follow-label retarget)
                    var label = el;
                    if (tag !== 'LABEL') {
                        label = el.closest && el.closest('label');
                    }
                    if (label && label.tagName && label.tagName.toUpperCase() === 'LABEL' && label.control) {
                        var ctrl = label.control;
                        if (ctrl.type === 'checkbox' || ctrl.type === 'radio') {
                            return ctrl.checked;
                        }
                    }
                    // Check for nested native input
                    var input = el.querySelector && el.querySelector('input[type="checkbox"], input[type="radio"]');
                    if (input) return input.checked;
                    return false;
                }"#;

pub(crate) fn target_frame_id(ref_map: &RefMap, selector_or_ref: &str) -> Option<String> {
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        ref_map.get(&ref_id).and_then(|e| e.frame_id.clone())
    } else {
        active_frame()
    }
}

/// Scrolls the element in, places its click point in `session_id`'s viewport
/// using browser geometry, and confirms the browser hit-test delivers the
/// press to the element (or its activating label/subtree).
pub(crate) async fn place_object_click_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    object_id: &str,
    target: &str,
) -> Result<(f64, f64, bool), String> {
    let backend_node_id = object_backend_node(client, session_id, object_id)
        .await
        .map_err(|_| format!("Element not found: {target}"))?;
    let placed = placed_node_click_point(
        client,
        session_id,
        frame_id,
        backend_node_id,
        object_id,
        target,
        true,
        Relation::FormControl,
    )
    .await?
    .ok_or_else(|| format!("Element not found: {target}"))?;
    Ok((placed.point.x, placed.point.y, placed.through_label))
}

pub(crate) const ELEMENT_INNER_TEXT_JS: &str = "function() { return this.innerText || ''; }";

pub(crate) const ELEMENT_INNER_HTML_JS: &str = "function() { return this.innerHTML || ''; }";

pub(crate) const ELEMENT_INPUT_VALUE_JS: &str =
    "function() { return typeof this.value === 'string' ? this.value : ''; }";

pub(crate) const ELEMENT_BOUNDING_BOX_JS: &str = r#"function() {
                    const r = this.getBoundingClientRect();
                    return { x: r.x, y: r.y, width: r.width, height: r.height };
                }"#;

pub(crate) const ELEMENT_STYLES_ALL_JS: &str = r#"function() {
                    const s = window.getComputedStyle(this);
                    const result = {};
                    for (let i = 0; i < s.length; i++) {
                        const p = s[i];
                        result[p] = s.getPropertyValue(p);
                    }
                    return result;
                }"#;

/// Builds a function that returns the computed values of the given CSS properties.
pub(crate) fn styles_js(properties: &[String]) -> String {
    let props_json = serde_json::to_string(properties).unwrap_or("[]".to_string());
    format!(
        r#"function() {{
                    const s = window.getComputedStyle(this);
                    const props = {};
                    const result = {{}};
                    for (const p of props) result[p] = s.getPropertyValue(p);
                    return result;
                }}"#,
        props_json
    )
}

#[cfg(test)]
mod tests;
