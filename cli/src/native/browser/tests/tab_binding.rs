use super::*;

#[test]
fn tab_references_parse_ids_and_labels() {
    for (input, expected) in [
        ("t42", TabRef::Id(42)),
        ("T7", TabRef::Id(7)),
        ("Docs", TabRef::Label("Docs".into())),
        ("app-2", TabRef::Label("app-2".into())),
        ("my_tab", TabRef::Label("my_tab".into())),
        ("deadbeef", TabRef::Label("deadbeef".into())),
    ] {
        assert_eq!(TabRef::parse(input), Ok(expected), "{input}");
    }
}

#[test]
fn tab_references_reject_ambiguous_ids_and_invalid_labels() {
    for (input, expected) in [
        ("2", "positional integers are not accepted"),
        ("t0", "start at t1"),
    ] {
        let error = TabRef::parse(input).unwrap_err();
        assert!(error.contains(expected), "{input}: {error}");
        if input == "2" {
            assert!(error.contains("t2"), "{error}");
        }
    }

    for input in ["", "   ", "2docs", "-docs", "docs!", "docs space", "1234"] {
        assert!(TabRef::parse(input).is_err(), "{input}");
    }
}

#[test]
fn test_should_track_popup_target_with_empty_url() {
    let target = TargetInfo {
        target_id: "popup-1".to_string(),
        target_type: "page".to_string(),
        title: String::new(),
        url: String::new(),
        attached: None,
        browser_context_id: None,
        opener_id: None,
    };

    assert!(should_track_target(&target));
}

#[test]
fn test_should_not_track_internal_chrome_target() {
    let target = TargetInfo {
        target_id: "chrome-tab".to_string(),
        target_type: "page".to_string(),
        title: "New Tab".to_string(),
        url: "chrome://newtab/".to_string(),
        attached: None,
        browser_context_id: None,
        opener_id: None,
    };

    assert!(!should_track_target(&target));
}

#[test]
fn test_update_page_target_info_in_pages_updates_existing_page() {
    let mut pages = vec![PageInfo {
        tab_id: 1,
        label: None,
        target_id: "popup-1".to_string(),
        session_id: "session-1".to_string(),
        url: String::new(),
        title: String::new(),
        target_type: "page".to_string(),
    }];
    let target = TargetInfo {
        target_id: "popup-1".to_string(),
        target_type: "page".to_string(),
        title: "Popup".to_string(),
        url: "https://example.com/popup".to_string(),
        attached: None,
        browser_context_id: None,
        opener_id: None,
    };

    assert!(update_page_target_info_in_pages(&mut pages, &target));
    assert_eq!(pages[0].url, "https://example.com/popup");
    assert_eq!(pages[0].title, "Popup");
}

#[test]
fn active_tab_selection_after_removal() {
    for (active, removed, remaining, expected) in
        [(2, 0, 3, 1), (1, 2, 3, 1), (3, 3, 3, 2), (0, 0, 0, 0)]
    {
        assert_eq!(
            active_page_index_after_removal(active, removed, remaining),
            expected,
            "active={active}, removed={removed}, remaining={remaining}"
        );
    }
}

#[test]
fn test_is_internal_chrome_target() {
    assert!(is_internal_chrome_target("chrome://newtab/"));
    assert!(is_internal_chrome_target(
        "chrome://omnibox-popup.top-chrome/"
    ));
    assert!(is_internal_chrome_target(
        "chrome-extension://abc123/popup.html"
    ));
    assert!(is_internal_chrome_target(
        "devtools://devtools/bundled/inspector.html"
    ));
    assert!(!is_internal_chrome_target("https://example.com"));
    assert!(!is_internal_chrome_target("http://localhost:3000"));
    assert!(!is_internal_chrome_target("about:blank"));
}

fn page(tab_id: u32, target_id: &str, url: &str) -> PageInfo {
    PageInfo {
        tab_id,
        label: None,
        target_id: target_id.to_string(),
        session_id: format!("session-{}", tab_id),
        url: url.to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    }
}

const TARGET_A: &str = "AAAA0000BBBB1111CCCC2222DDDD3333";
const TARGET_B: &str = "4F0A1111BBBB2222CCCC3333DDDD4444";

#[tokio::test]
async fn test_restore_target_binding_selects_bound_target() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_B, "https://other.example"),
        page(2, TARGET_A, "https://mine.example"),
    ])
    .await;

    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_A));
    assert!(!mgr.bound_target_is_gone());
}

#[tokio::test]
async fn test_restore_target_binding_missing_with_pin_enters_tab_gone() {
    let mut mgr = test_manager(vec![page(1, TARGET_B, "https://other.example")]).await;
    mgr.set_pin_tab(true);

    assert!(!mgr.restore_target_binding(TARGET_A, "https://mine.example/checkout"));
    assert!(mgr.bound_target_is_gone());

    let err = mgr.active_session_id().unwrap_err();
    assert!(
        err.starts_with(TAB_GONE_PREFIX),
        "unexpected error: {}",
        err
    );
    assert!(err.contains(TARGET_A));
    assert!(err.contains("https://mine.example/checkout"));
    assert!(err.contains("tab new"));

    // active_target_id is guarded the same way
    assert!(mgr
        .active_target_id()
        .unwrap_err()
        .starts_with(TAB_GONE_PREFIX));
    // No tab is reported active while the binding is unresolved.
    assert!(mgr.tab_list().iter().all(|t| t["active"] == false));
}

#[tokio::test]
async fn test_restore_target_binding_omits_opaque_url_from_tab_gone() {
    let mut mgr = test_manager(vec![page(1, TARGET_B, "https://other.example")]).await;
    mgr.set_pin_tab(true);

    assert!(!mgr.restore_target_binding(TARGET_A, "data:text/html,restore-secret"));

    let err = mgr.active_session_id().unwrap_err();
    assert!(err.contains(TARGET_A));
    assert!(!err.contains("restore-secret"));
    assert!(!err.contains("last url"));
}

#[tokio::test]
async fn test_restore_target_binding_missing_without_pin_keeps_legacy_selection() {
    let mut mgr = test_manager(vec![page(1, TARGET_B, "https://other.example")]).await;

    assert!(!mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    assert!(!mgr.bound_target_is_gone());
    // Legacy behavior: first target stays selected and commands work.
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_B);
}

#[tokio::test]
async fn test_external_removal_of_bound_tab_with_pin_enters_tab_gone() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_A, "https://mine.example"),
        page(2, TARGET_B, "https://other.example"),
    ])
    .await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    mgr.remove_page_by_target_id(TARGET_A);

    assert!(mgr.bound_target_is_gone());
    let err = mgr.active_session_id().unwrap_err();
    assert!(err.starts_with(TAB_GONE_PREFIX));
    // Recovery data is intact: the other tab is still listed.
    assert_eq!(mgr.tab_list().len(), 1);
}

#[tokio::test]
async fn test_external_removal_omits_opaque_url_from_tab_gone() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_A, "data:text/html,live-secret"),
        page(2, TARGET_B, "https://other.example"),
    ])
    .await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "data:text/html,live-secret"));

    mgr.remove_page_by_target_id(TARGET_A);

    let err = mgr.active_session_id().unwrap_err();
    assert!(err.contains(TARGET_A));
    assert!(!err.contains("live-secret"));
    assert!(!err.contains("last url"));
}

#[tokio::test]
async fn test_external_removal_of_bound_tab_without_pin_falls_back() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_A, "https://mine.example"),
        page(2, TARGET_B, "https://other.example"),
    ])
    .await;
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    mgr.remove_page_by_target_id(TARGET_A);

    assert!(!mgr.bound_target_is_gone());
    assert_eq!(mgr.bound_target_id(), None);
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_B);
}

#[tokio::test]
async fn test_removal_of_other_tab_does_not_affect_binding() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_B, "https://other.example"),
        page(2, TARGET_A, "https://mine.example"),
    ])
    .await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    mgr.remove_page_by_target_id(TARGET_B);

    assert!(!mgr.bound_target_is_gone());
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_A));
}

#[tokio::test]
async fn test_tab_close_current_in_tab_gone_state_errors() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_A, "https://mine.example"),
        page(2, TARGET_B, "https://other.example"),
    ])
    .await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    mgr.remove_page_by_target_id(TARGET_A);

    // "Close the current tab" must not close the fallback neighbor.
    let err = mgr.tab_close(None, None).await.unwrap_err();
    assert!(err.starts_with(TAB_GONE_PREFIX));
    assert_eq!(mgr.tab_list().len(), 1);
}

#[tokio::test]
async fn test_binding_snapshot_reflects_active_page_and_gone_state() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_A, "https://mine.example"),
        page(2, TARGET_B, "https://other.example"),
    ])
    .await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    assert_eq!(
        mgr.binding_snapshot(),
        Some((TARGET_A.to_string(), "https://mine.example".to_string()))
    );

    mgr.remove_page_by_target_id(TARGET_A);
    // A stale binding must not be overwritten by the fallback tab.
    assert_eq!(mgr.binding_snapshot(), None);
}

#[tokio::test]
async fn test_add_page_without_activation_does_not_steal_active_slot_or_binding() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    mgr.add_page_without_activation(page(2, TARGET_B, "https://other.example"));

    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_A));
    assert_eq!(mgr.tab_list().len(), 2);
}

/// Calls the REAL production function `BrowserManager::register_discovered_page`
/// that both `apply_drained_events` drain handlers in cli/src/native/actions.rs
/// call (the `Target.attachedToTarget` handler ~line 945 and the
/// `Target.targetCreated` handler ~line 1082) — not a duplicated copy. This
/// is the single decision point for finding #3: a foreign target discovered
/// via a CDP event drain, while untracked, must never steal the active tab
/// or overwrite the pin binding. If `register_discovered_page`'s internal
/// call is reverted from `add_page_without_activation` to `add_page`, this
/// test fails, and BOTH actions.rs call sites are broken simultaneously
/// since there is no other path to diverge through.
/// A pinned session whose sole tab closed (page list empty, tab_gone) must
/// not have `ensure_page` silently create+bind a blank tab, which would
/// clear tab_gone. Force-red: drop the pin_tab+gone guard in ensure_page
/// and this either creates a tab (page_count 1) or hangs on the create.
#[tokio::test]
async fn test_ensure_page_skips_creation_for_gone_pinned_session() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    mgr.remove_page_by_target_id(TARGET_A);
    assert!(mgr.bound_target_is_gone());
    assert_eq!(mgr.page_count(), 0);

    mgr.ensure_page().await.unwrap();

    assert_eq!(
        mgr.page_count(),
        0,
        "must not auto-create a tab while a pin is in the tab_gone state"
    );
    assert!(
        mgr.bound_target_is_gone(),
        "ensure_page must not clear tab_gone"
    );
}

/// A legacy (non-pin) session follows an event-discovered tab; no-steal is
/// scoped to pinned sessions. Force-red: register without activation and
/// the active tab stays on TARGET_A.
#[tokio::test]
async fn test_register_discovered_page_activates_for_non_pin_session() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    // No set_pin_tab(true): legacy session, active on its only tab.
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);

    let newly_added = mgr.register_discovered_page(
        TARGET_B,
        "session-b",
        "https://popup.example".to_string(),
        String::new(),
        "page".to_string(),
        Some(TARGET_A),
        true,
    );

    assert_eq!(newly_added, None, "a followed tab is not a background tab");
    assert_eq!(
        mgr.active_target_id().unwrap(),
        TARGET_B,
        "a non-pin session must follow a tab its active tab opened"
    );
}

#[tokio::test]
async fn test_register_discovered_page_stays_put_unless_the_active_tab_opened_it() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://a.example")]).await;
    for (target, opener, follow_opener) in [
        ("page-opened", Some(TARGET_A), false),
        ("other-opener", Some("ELSEWHERE"), true),
        ("no-opener", None, true),
    ] {
        let background = mgr.register_discovered_page(
            target,
            target,
            "https://popup.example".to_string(),
            String::new(),
            "page".to_string(),
            opener,
            follow_opener,
        );
        assert!(
            background.is_some(),
            "{target} must be reported as a background tab"
        );
        assert_eq!(mgr.active_target_id().unwrap(), TARGET_A, "{target}");
    }
}

#[tokio::test]
async fn test_register_discovered_page_untracked_target_does_not_steal_pinned_tab() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    assert!(
        !mgr.has_target(TARGET_B),
        "target must be untracked to exercise the vulnerable branch"
    );
    let newly_added = mgr.register_discovered_page(
        TARGET_B,
        "session-b",
        "https://foreign.example".to_string(),
        String::new(),
        "page".to_string(),
        None,
        false,
    );

    assert!(
        newly_added.is_some(),
        "an untracked target must be registered"
    );
    assert_eq!(
        mgr.active_target_id().unwrap(),
        TARGET_A,
        "the pinned session's active tab must not be stolen by the foreign auto-attached tab"
    );
    assert_eq!(
        mgr.bound_target_id(),
        Some(TARGET_A),
        "the pin binding must not be overwritten by the foreign auto-attached tab"
    );
    assert_eq!(
        mgr.tab_list().len(),
        2,
        "the foreign tab must still be registered so it shows in `tab list`"
    );
}

/// Enabling pin binds the active tab immediately (attach-to-existing leaves
/// `bound_target_id` unset). Force-red: make `set_pin_tab` only flip the
/// flag and `bound_target_id` stays `None`.
#[tokio::test]
async fn test_enabling_pin_binds_active_tab_immediately() {
    let mut mgr = test_manager(vec![
        page(1, TARGET_A, "https://a.example"),
        page(2, TARGET_B, "https://b.example"),
    ])
    .await;
    assert_eq!(
        mgr.bound_target_id(),
        None,
        "no binding exists before pin is enabled (attach-to-existing path)"
    );

    mgr.set_pin_tab(true);

    assert_eq!(
        mgr.bound_target_id(),
        Some(TARGET_A),
        "enabling pin must bind the active tab (index 0) right away"
    );
    assert_eq!(
        mgr.binding_snapshot(),
        Some((TARGET_A.to_string(), "https://a.example".to_string())),
        "the live binding must be persistable immediately, not only after restart"
    );
}

/// Once a pinned session is in the `tab_gone` state, a discovered
/// (non-activated) tab must not clear it and re-bind the session.
/// Force-red: drop the `pin_tab && bound_target_gone` guard in
/// `add_page_with_activation` and `active_target_id` becomes `Ok` here.
#[tokio::test]
async fn test_discovered_tab_does_not_recover_gone_pinned_session() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    // The bound tab is closed externally: the session's only tracked page
    // is removed, draining the list to empty and entering tab_gone.
    mgr.remove_page_by_target_id(TARGET_A);
    assert!(
        mgr.bound_target_is_gone(),
        "closing the bound tab must enter tab_gone"
    );
    assert_eq!(
        mgr.page_count(),
        0,
        "the session tracks no pages after the close"
    );

    // A foreign tab appears and is discovered via a CDP event drain while
    // the session is gone.
    let newly_added = mgr.register_discovered_page(
        TARGET_B,
        "session-b",
        "https://foreign.example".to_string(),
        String::new(),
        "page".to_string(),
        None,
        false,
    );
    assert!(
        newly_added.is_some(),
        "the foreign tab is still registered so it shows in `tab list`"
    );

    assert!(
        mgr.bound_target_is_gone(),
        "a discovered tab must not clear the tab_gone state"
    );
    assert!(
        mgr.active_target_id().is_err(),
        "page commands must still fail with tab_gone, not act on the foreign tab"
    );
    assert_eq!(
        mgr.bound_target_id(),
        None,
        "the session must not silently re-bind to a tab it never opened"
    );
}

/// The already-tracked branch: `register_discovered_page` must refresh
/// metadata in place rather than pushing a duplicate page or touching
/// activation/binding at all.
#[tokio::test]
async fn test_register_discovered_page_tracked_target_updates_metadata_only() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    let newly_added = mgr.register_discovered_page(
        TARGET_A,
        "session-a",
        "https://mine.example/updated".to_string(),
        "Updated Title".to_string(),
        "page".to_string(),
        None,
        false,
    );

    assert!(
        newly_added.is_none(),
        "an already-tracked target must not be re-added"
    );
    assert_eq!(
        mgr.tab_list().len(),
        1,
        "no duplicate page should be created"
    );
    assert_eq!(
        mgr.bound_target_id(),
        Some(TARGET_A),
        "binding must be unaffected by a metadata-only update"
    );
}

/// Minimal CDP server that answers every command and records
/// `(method, sessionId)` for the assertions below.
async fn recording_cdp_server(
    evaluate_value: &'static str,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>,
    tokio::task::JoinHandle<()>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&methods);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let method = command["method"].as_str().unwrap_or_default().to_string();
            let session_id = command["sessionId"].as_str().map(str::to_string);
            recorded.lock().unwrap().push((method.clone(), session_id));
            let result = match method.as_str() {
                "Target.createTarget" => json!({ "targetId": "T-NEW" }),
                "Target.attachToTarget" => json!({ "sessionId": "S-OBSERVED-ATTACH" }),
                "Runtime.evaluate" => json!({
                    "result": { "type": "string", "value": evaluate_value }
                }),
                _ => json!({}),
            };
            let reply = json!({ "id": command["id"], "result": result });
            ws.send(Message::Text(reply.to_string())).await.unwrap();
        }
    });
    (url, methods, server)
}

/// A target another live session pinned is registered so it shows in `tab
/// list`, but it never becomes active and never touches the binding.
/// Force-red: register it through `add_page` and the pinned tab is stolen.
#[tokio::test]
async fn test_register_observed_page_is_visible_and_inert() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));

    let newly_added = mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        "Peer".to_string(),
        "page".to_string(),
    );

    assert!(newly_added, "an untracked observed target must be added");
    let tabs = mgr.tab_list();
    assert_eq!(tabs.len(), 2, "the observed tab must show in `tab list`");
    let observed = tabs
        .iter()
        .find(|tab| tab["targetId"] == TARGET_B)
        .expect("observed tab must be listed");
    assert_eq!(observed["active"], false);
    assert_eq!(observed["url"], "https://peer.example");
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_A));

    let observed_page = mgr
        .pages_list()
        .into_iter()
        .find(|p| p.target_id == TARGET_B)
        .unwrap();
    assert!(
        observed_page.session_id.is_empty(),
        "an observed page carries no CDP session"
    );
    assert!(mgr.is_observed_page(&observed_page));
    assert!(
        !mgr.tracked_target_ids().contains(TARGET_B),
        "observed pages must stay out of the save_state scope"
    );
    assert!(
        !mgr.controlled_pages()
            .iter()
            .any(|p| p.target_id == TARGET_B),
        "observed pages have no CDP session to control"
    );
    assert_eq!(mgr.controlled_pages().len(), 1);
}

/// Re-seeing an observed target refreshes its metadata in place instead of
/// pushing a duplicate or giving it a session.
#[tokio::test]
async fn test_register_observed_page_refreshes_metadata_only() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    let newly_added = mgr.register_observed_page(
        TARGET_B,
        "https://peer.example/next".to_string(),
        "Next".to_string(),
        "page".to_string(),
    );

    assert!(!newly_added, "an observed target must not be re-added");
    assert_eq!(mgr.tab_list().len(), 2, "no duplicate page should appear");
    let observed_page = mgr
        .pages_list()
        .into_iter()
        .find(|p| p.target_id == TARGET_B)
        .unwrap();
    assert_eq!(observed_page.url, "https://peer.example/next");
    assert_eq!(observed_page.title, "Next");
    assert!(observed_page.session_id.is_empty());
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_A));
}

/// While the bound tab is gone, a peer-pinned tab must stay observed: it
/// must not clear `tab_gone` or re-bind the session.
#[tokio::test]
async fn test_observed_page_does_not_clear_tab_gone() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    mgr.remove_page_by_target_id(TARGET_A);
    assert!(mgr.bound_target_is_gone());

    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    assert!(
        mgr.bound_target_is_gone(),
        "an observed page must not clear tab_gone"
    );
    assert!(mgr.active_target_id().is_err());
    assert_eq!(mgr.bound_target_id(), None);
    assert_eq!(mgr.tab_list().len(), 1);
}

/// Once the pin holder releases the tab, an explicit switch attaches to it
/// lazily and takes control instead of failing on an empty session.
#[tokio::test]
async fn test_tab_switch_attaches_observed_page_lazily() {
    let (url, methods, server) = recording_cdp_server("https://peer.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(
        client,
        url.clone(),
        vec![page(1, TARGET_A, "https://mine.example")],
    );
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    let switched = mgr.tab_switch(1, None).await.unwrap();

    assert_eq!(switched["targetId"], TARGET_B);
    assert_eq!(mgr.pages_list()[1].session_id, "S-OBSERVED-ATTACH");
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_B);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_B));
    let recorded = methods.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|(method, session)| method == "Target.attachToTarget" && session.is_none()),
        "the switch must attach to the observed target: {recorded:?}"
    );
    server.abort();
}

/// An observed tab closes through the browser-level `Target.closeTarget`,
/// which needs no session on this connection. The `tab close` handler
/// refuses a live peer pin first; this test covers the primitive itself.
#[tokio::test]
async fn test_tab_close_closes_observed_page_by_target() {
    let (url, methods, server) = recording_cdp_server("https://mine.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(
        client,
        url.clone(),
        vec![page(1, TARGET_A, "https://mine.example")],
    );
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    let closed = mgr.tab_close(Some(1), None).await.unwrap();

    assert_eq!(closed["targetId"], TARGET_B);
    assert_eq!(closed["closed"], true);
    assert_eq!(mgr.tab_list().len(), 1);
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A);
    let recorded = methods.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|(method, session)| method == "Target.closeTarget" && session.is_none()),
        "close must be a browser-level command: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "closing an observed page must not attach to it: {recorded:?}"
    );
    server.abort();
}

/// Closing the active tab next to an observed peer tab must never promote
/// that peer tab: no attach, no probe, and the session is left without an
/// active page afterwards.
#[tokio::test]
async fn test_tab_close_does_not_promote_an_observed_peer() {
    let (url, methods, server) = recording_cdp_server("https://mine.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(
        client,
        url.clone(),
        vec![page(1, TARGET_A, "https://mine.example")],
    );
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    let closed = mgr.tab_close(None, None).await.unwrap();

    assert_eq!(closed["targetId"], TARGET_A);
    assert_eq!(closed["closed"], true);
    assert_eq!(mgr.tab_list().len(), 1);
    assert!(
        mgr.tab_list().iter().all(|tab| tab["active"] == false),
        "the peer tab must not become the active tab: {:?}",
        mgr.tab_list()
    );
    assert_eq!(mgr.active_session_id().unwrap_err(), "No active page");
    assert_eq!(mgr.active_target_id().unwrap_err(), "No active page");
    assert!(
        mgr.tracked_target_ids().is_empty(),
        "the peer tab must stay out of the save_state scope"
    );
    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "closing the active tab must not attach to the peer tab: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Runtime.evaluate"),
        "no probe may reach the peer tab: {recorded:?}"
    );
    server.abort();
}

/// An externally destroyed active tab with a live observed neighbor is the
/// same: the neighbor is not promoted and no command reaches it.
#[tokio::test]
async fn test_removed_active_page_does_not_promote_an_observed_peer() {
    let (url, methods, server) = recording_cdp_server("https://mine.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(
        client,
        url.clone(),
        vec![page(1, TARGET_A, "https://mine.example")],
    );
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    assert!(mgr.remove_page_by_target_id(TARGET_A));

    assert_eq!(mgr.pages_list().len(), 1);
    assert_eq!(mgr.active_session_id().unwrap_err(), "No active page");
    assert_eq!(mgr.active_target_id().unwrap_err(), "No active page");
    assert!(mgr.tracked_target_ids().is_empty());
    assert_eq!(mgr.binding_snapshot(), None);
    let recorded = methods.lock().unwrap().clone();
    assert!(
        recorded.is_empty(),
        "destroying the active tab must send no command: {recorded:?}"
    );
    server.abort();
}

/// A manager that only observes peer-pinned tabs has no controlled page, so
/// it recovers with a fresh blank tab instead of adopting one.
#[tokio::test]
async fn test_observed_only_manager_recovers_a_blank_controlled_tab() {
    let (url, _methods, server) = recording_cdp_server("https://peer.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(client, url.clone(), Vec::new());
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));
    assert!(!mgr.has_controlled_page());
    assert_eq!(mgr.active_target_id().unwrap_err(), "No active page");
    assert_eq!(mgr.tab_list()[0]["active"], false);

    mgr.ensure_page().await.unwrap();

    assert!(mgr.has_controlled_page());
    assert_eq!(mgr.active_target_id().unwrap(), "T-NEW");
    assert_eq!(mgr.active_session_id().unwrap(), "S-OBSERVED-ATTACH");
    assert_eq!(mgr.tab_list().len(), 2);
    assert_eq!(mgr.tab_list()[1]["targetId"], "T-NEW");
    assert_eq!(mgr.tab_list()[1]["active"], true);
    server.abort();
}

/// The pinned `tab_gone` recovery block still wins: an observed-only list
/// must not get a blank tab created behind it.
#[tokio::test]
async fn test_observed_only_pinned_tab_gone_does_not_create_a_page() {
    let (url, methods, server) = recording_cdp_server("https://mine.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(
        client,
        url.clone(),
        vec![page(1, TARGET_A, "https://mine.example")],
    );
    mgr.set_pin_tab(true);
    assert!(mgr.restore_target_binding(TARGET_A, "https://mine.example"));
    mgr.remove_page_by_target_id(TARGET_A);
    assert!(mgr.bound_target_is_gone());
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    mgr.ensure_page().await.unwrap();

    assert_eq!(mgr.pages_list().len(), 1, "no page may be created");
    assert!(mgr.bound_target_is_gone());
    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.createTarget"),
        "tab_gone must stay blocked: {recorded:?}"
    );
    server.abort();
}

/// Wedge recovery only probes a controlled active page. An observed active
/// slot must not turn an empty session id into a browser-level evaluate.
#[tokio::test]
async fn test_wedge_recovery_never_probes_an_observed_active_page() {
    let (url, methods, server) = recording_cdp_server("https://peer.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(client, url.clone(), Vec::new());
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    assert!(mgr.handle_command_timeout(None, true).await.is_none());
    mgr.wedge_suspect = Some(TARGET_B.to_string());
    mgr.clear_wedge_suspect_if_responsive().await;

    let recorded = methods.lock().unwrap().clone();
    assert!(
        recorded.is_empty(),
        "an observed page must never be probed: {recorded:?}"
    );
    server.abort();
}

/// A late attachment drained for an already-observed row is retained, so a
/// later switch reuses it instead of attaching a second time.
#[tokio::test]
async fn test_late_attachment_of_an_observed_row_is_retained() {
    let (url, methods, server) = recording_cdp_server("https://peer.example/").await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut mgr = test_manager_from(
        client,
        url.clone(),
        vec![page(1, TARGET_A, "https://mine.example")],
    );
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));

    let added = mgr.register_discovered_page(
        TARGET_B,
        "S-LATE",
        "https://peer.example/late".to_string(),
        String::new(),
        "page".to_string(),
        None,
        false,
    );

    assert!(added.is_none(), "the row already exists");
    assert_eq!(mgr.observed_control_session_for(TARGET_B), Some("S-LATE"));
    assert!(
        mgr.pages_list()[1].session_id.is_empty(),
        "the row stays observed"
    );
    assert_eq!(mgr.active_target_id().unwrap(), TARGET_A, "no steal");
    assert_eq!(mgr.bound_target_id(), None);

    let switched = mgr.tab_switch(1, None).await.unwrap();

    assert_eq!(switched["targetId"], TARGET_B);
    assert_eq!(mgr.pages_list()[1].session_id, "S-LATE");
    let recorded = methods.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|(method, _)| method == "Target.attachToTarget"),
        "the retained attachment must be reused: {recorded:?}"
    );
    server.abort();
}

/// A pinned manager whose only row is observed selects the first controlled
/// page, while `tab_gone` still blocks implicit adoption.
#[tokio::test]
async fn test_pinned_manager_selects_the_first_controlled_page_after_observed_rows() {
    let mut mgr = test_manager(Vec::new()).await;
    mgr.set_pin_tab(true);
    assert!(mgr.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));
    assert!(!mgr.has_controlled_page());
    assert_eq!(mgr.active_target_id().unwrap_err(), "No active page");

    assert_eq!(
        mgr.register_discovered_page(
            TARGET_A,
            "session-a",
            "https://mine.example".to_string(),
            String::new(),
            "page".to_string(),
            None,
            false,
        ),
        None,
        "the first controlled page becomes active instead of background"
    );

    assert_eq!(
        mgr.active_target_id().unwrap(),
        TARGET_A,
        "the first controlled page must take the active slot"
    );
    assert_eq!(mgr.bound_target_id(), Some(TARGET_A));

    let mut gone = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    gone.set_pin_tab(true);
    assert!(gone.restore_target_binding(TARGET_A, "https://mine.example"));
    gone.remove_page_by_target_id(TARGET_A);
    assert!(gone.bound_target_is_gone());
    assert!(gone.register_observed_page(
        TARGET_B,
        "https://peer.example".to_string(),
        String::new(),
        "page".to_string(),
    ));
    assert!(
        gone.register_discovered_page(
            TARGET_A,
            "session-new",
            "https://mine.example".to_string(),
            String::new(),
            "page".to_string(),
            None,
            false,
        )
        .is_some(),
        "tab_gone leaves the discovered page in the background"
    );

    assert!(
        gone.bound_target_is_gone(),
        "tab_gone must still block adoption"
    );
    assert!(gone.active_target_id().is_err());
    assert_eq!(gone.bound_target_id(), None);
}

/// The nearest controlled fallback is measured on both sides of the slot,
/// and ties break toward the right.
#[tokio::test]
async fn test_nearest_controlled_index_measures_both_sides() {
    let mut mgr = test_manager(Vec::new()).await;
    for (tab_id, target_id, observed) in [
        (1, "T-LEFT", false),
        (2, "T-PEER-1", true),
        (3, "T-PEER-2", true),
        (4, "T-RIGHT", false),
    ] {
        let mut entry = page(tab_id, target_id, "https://example.com/");
        if observed {
            entry.session_id.clear();
        }
        mgr.pages.push(entry);
    }

    assert_eq!(
        mgr.nearest_controlled_index(2),
        Some(3),
        "the closer right page must win over the farther left one"
    );
    assert_eq!(
        mgr.nearest_controlled_index(1),
        Some(0),
        "the closer left page must win over the farther right one"
    );

    let mut tie = test_manager(Vec::new()).await;
    tie.pages.push(page(1, "T-LEFT", "https://example.com/"));
    let mut peer = page(2, "T-PEER", "https://peer.example/");
    peer.session_id.clear();
    tie.pages.push(peer);
    tie.pages.push(page(3, "T-RIGHT", "https://example.com/"));

    assert_eq!(
        tie.nearest_controlled_index(1),
        Some(2),
        "equidistant controlled pages break toward the right"
    );
}

#[tokio::test]
async fn test_add_page_activates_and_binds() {
    let mut mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    mgr.add_page(page(2, TARGET_B, "https://new.example"));

    assert_eq!(mgr.active_target_id().unwrap(), TARGET_B);
    assert_eq!(mgr.bound_target_id(), Some(TARGET_B));
}

#[tokio::test]
async fn test_resolve_tab_ref_by_target_id() {
    let mgr = test_manager(vec![
        page(1, TARGET_A, "https://mine.example"),
        page(2, TARGET_B, "https://other.example"),
    ])
    .await;

    // Digit-leading target ids parse as TabRef::Target.
    let tab_ref = TabRef::parse(TARGET_B).unwrap();
    assert_eq!(tab_ref, TabRef::Target(TARGET_B.to_string()));
    assert_eq!(mgr.resolve_tab_ref(&tab_ref).unwrap(), 2);

    // Letter-leading target ids parse as labels and fall back to a
    // target-id match.
    let tab_ref = TabRef::parse(TARGET_A).unwrap();
    assert_eq!(mgr.resolve_tab_ref(&tab_ref).unwrap(), 1);

    // Case-insensitive.
    let lower = TARGET_B.to_lowercase();
    assert_eq!(
        mgr.resolve_tab_ref(&TabRef::parse(&lower).unwrap())
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn test_resolve_tab_ref_unknown_target_id_errors() {
    let mgr = test_manager(vec![page(1, TARGET_A, "https://mine.example")]).await;
    let err = mgr
        .resolve_tab_ref(&TabRef::Target("0123456789ABCDEF".to_string()))
        .unwrap_err();
    assert!(err.contains("target id"));
}

#[tokio::test]
async fn test_tab_list_includes_target_id() {
    let mgr = test_manager(vec![page(42, TARGET_A, "https://mine.example")]).await;
    let tabs = mgr.tab_list();
    assert_eq!(tabs[0]["tabId"], "t42");
    assert_eq!(tabs[0]["targetId"], TARGET_A);
}
