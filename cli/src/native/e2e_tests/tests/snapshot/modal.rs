use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data};
use super::snapshot_line_has_ref;

/// A visible `aria-modal` dialog is the whole snapshot: the page behind it is unreachable, the
/// way it is for a screen reader, while a selector keeps its explicit scope.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_omits_the_page_behind_an_aria_modal_dialog() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<!doctype html>
        <main><input type="range" aria-label="Maximum price" min="0" max="100"><button>Open filters</button></main>
        <div id="filters" role="dialog" aria-modal="true" aria-label="Filters"
             style="position:fixed;inset:40px;background:#fff">
          <input type="range" aria-label="Maximum price" min="0" max="100"><button>Apply filters</button>
        </div>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let interactive = execute_command(
        &json!({ "id": "3", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    let full = execute_command(&json!({ "id": "4", "action": "snapshot" }), &mut state).await;
    let scoped = execute_command(
        &json!({ "id": "5", "action": "snapshot", "interactive": true, "selector": "main" }),
        &mut state,
    )
    .await;
    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);

    for response in [&interactive, &full, &scoped] {
        assert_success(response);
    }

    let snapshot = get_data(&interactive)["snapshot"].as_str().unwrap();
    assert_eq!(
        snapshot.matches("slider \"Maximum price\"").count(),
        1,
        "only the dialog slider is reachable: {snapshot}"
    );
    assert!(
        snapshot_line_has_ref(snapshot, "Apply filters"),
        "{snapshot}"
    );
    assert!(!snapshot.contains("Open filters"), "{snapshot}");
    let refs = get_data(&interactive)["refs"].as_object().unwrap();
    assert!(
        refs.values().all(|entry| entry["name"] != "Open filters"),
        "no ref may point at the page behind the dialog: {refs:?}"
    );

    let snapshot = get_data(&full)["snapshot"].as_str().unwrap();
    assert!(snapshot.contains("dialog \"Filters\""), "{snapshot}");
    assert!(
        snapshot_line_has_ref(snapshot, "Apply filters"),
        "{snapshot}"
    );
    assert!(!snapshot.contains("Open filters"), "{snapshot}");

    let snapshot = get_data(&scoped)["snapshot"].as_str().unwrap();
    assert!(
        snapshot_line_has_ref(snapshot, "Open filters"),
        "{snapshot}"
    );
    assert!(!snapshot.contains("Apply filters"), "{snapshot}");
}

/// A dialog that is closed, hidden, or has no box never hides the page.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_keeps_the_page_for_dialogs_that_are_not_on_screen() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<!doctype html>
        <main><button>Open filters</button></main>
        <div id="filters" role="dialog" aria-modal="true" aria-label="Filters" style="display:none">
          <button>Apply filters</button>
        </div>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let closed = execute_command(
        &json!({ "id": "3", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_evaluate(
        &mut state,
        "4",
        "document.querySelector('#filters').style.display = ''; true",
        json!(true),
    )
    .await;
    let shown = execute_command(
        &json!({ "id": "5", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_evaluate(
        &mut state,
        "6",
        "(() => { const dialog = document.querySelector('#filters'); dialog.style.width = '0'; \
         dialog.style.height = '0'; dialog.style.overflow = 'hidden'; return true; })()",
        json!(true),
    )
    .await;
    let zero_size = execute_command(
        &json!({ "id": "7", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_evaluate(
        &mut state,
        "8",
        "(() => { const dialog = document.querySelector('#filters'); dialog.removeAttribute('style'); \
         dialog.setAttribute('aria-hidden', 'true'); return true; })()",
        json!(true),
    )
    .await;
    let aria_hidden = execute_command(
        &json!({ "id": "9", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_evaluate(
        &mut state,
        "10",
        "(() => { const dialog = document.querySelector('#filters'); \
         dialog.removeAttribute('aria-hidden'); dialog.style.visibility = 'hidden'; return true; })()",
        json!(true),
    )
    .await;
    let invisible = execute_command(
        &json!({ "id": "11", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);

    for response in [&closed, &shown, &zero_size, &aria_hidden, &invisible] {
        assert_success(response);
    }

    let snapshot = get_data(&closed)["snapshot"].as_str().unwrap();
    assert!(
        snapshot_line_has_ref(snapshot, "Open filters"),
        "{snapshot}"
    );
    assert!(!snapshot.contains("Apply filters"), "{snapshot}");

    let snapshot = get_data(&shown)["snapshot"].as_str().unwrap();
    assert!(
        snapshot_line_has_ref(snapshot, "Apply filters"),
        "{snapshot}"
    );
    assert!(!snapshot.contains("Open filters"), "{snapshot}");

    let snapshot = get_data(&zero_size)["snapshot"].as_str().unwrap();
    assert!(
        snapshot_line_has_ref(snapshot, "Open filters"),
        "a dialog with no box must not hide the page: {snapshot}"
    );
    for response in [&aria_hidden, &invisible] {
        let snapshot = get_data(response)["snapshot"].as_str().unwrap();
        assert!(
            snapshot_line_has_ref(snapshot, "Open filters"),
            "a dialog hidden with aria-hidden or visibility must not hide the page: {snapshot}"
        );
        assert!(!snapshot.contains("Apply filters"), "{snapshot}");
    }
}

/// The dialog opened on top of another one is the one that scopes the snapshot.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_scopes_to_the_dialog_opened_on_top() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<!doctype html>
        <main><button>Background</button></main>
        <div role="dialog" aria-modal="true" aria-label="Filters" style="position:fixed;inset:20px">
          <button>Apply filters</button>
          <div role="dialog" aria-modal="true" aria-label="Confirm" style="position:fixed;inset:60px">
            <button>Confirm apply</button>
          </div>
        </div>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    assert!(
        snapshot_line_has_ref(snapshot, "Confirm apply"),
        "{snapshot}"
    );
    assert!(!snapshot.contains("Apply filters"), "{snapshot}");
    assert!(!snapshot.contains("Background"), "{snapshot}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Interactive snapshot text, for the modal dialog scope tests below.
async fn modal_scope_snapshot(state: &mut DaemonState, id: &str) -> String {
    let resp = execute_command(
        &json!({ "id": id, "action": "snapshot", "interactive": true }),
        state,
    )
    .await;
    assert_success(&resp);
    get_data(&resp)["snapshot"].as_str().unwrap().to_string()
}

/// Navigates to `html` through a data URL so the fixture needs no server.
async fn modal_scope_navigate(state: &mut DaemonState, id: &str, html: &str) {
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": id, "action": "navigate", "url": url }),
        state,
    )
    .await;
    assert_success(&resp);
}

/// A dialog that cannot be seen never hides the page behind it, whether the page makes it
/// transparent, an ancestor transparent, paints it off-canvas, or clips it away.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_keeps_the_page_for_modal_dialogs_that_are_not_on_screen() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    let html = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div id="veil">
          <div id="filters" role="dialog" aria-modal="true" aria-label="Filters"
               style="position:fixed;top:20px;left:20px;width:320px;height:600px;background:#fff">
            <button>Apply filters</button>
          </div>
        </div>"#;
    modal_scope_navigate(&mut state, "2", html).await;

    // The same dialog with one style changed must flip the page between hidden and visible.
    let panel = "position:fixed;top:20px;left:20px;width:320px;height:600px;background:#fff";
    let drawer = "position:fixed;top:20px;left:0;width:320px;height:600px;background:#fff";
    for (index, (style, visible)) in [
        (panel.to_string(), false),
        (format!("{panel};opacity:0"), true),
        (format!("{panel};left:-10000px"), true),
        (format!("{drawer};transform:translateX(-100%)"), true),
        (format!("{panel};clip-path:inset(50%)"), true),
        (format!("{panel};clip:rect(0px,1px,1px,0px)"), true),
    ]
    .iter()
    .enumerate()
    {
        let script = format!(
            "document.getElementById('filters').style.cssText = {}; true",
            serde_json::to_string(style).unwrap()
        );
        assert_evaluate(&mut state, &format!("style-{index}"), &script, json!(true)).await;
        let snapshot = modal_scope_snapshot(&mut state, &format!("style-snap-{index}")).await;
        assert_eq!(
            snapshot.contains("Page background"),
            *visible,
            "with style `{style}` the page {} be visible: {snapshot}",
            if *visible { "must" } else { "must not" }
        );
    }

    // A transparent wrapper composites its whole subtree away, dialog included.
    assert_evaluate(
        &mut state,
        "veil",
        "document.getElementById('filters').style.cssText = \
         'position:fixed;top:20px;left:20px;width:320px;height:600px;background:#fff'; \
         document.getElementById('veil').style.opacity = '0'; true",
        json!(true),
    )
    .await;
    let snapshot = modal_scope_snapshot(&mut state, "veil-snap").await;
    assert!(
        snapshot.contains("Page background"),
        "an opacity: 0 ancestor must not hide the page: {snapshot}"
    );

    // An opaque dialog that merely contains a transparent one still scopes, and to the outer.
    let nested = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div id="outer" role="dialog" aria-modal="true" aria-label="Outer"
             style="position:fixed;inset:20px;background:#fff">
          <button>Outer action</button>
          <div id="inner" role="dialog" aria-modal="true" aria-label="Inner"
               style="position:fixed;inset:60px;background:#fff;opacity:0">
            <button>Inner action</button>
          </div>
        </div>"#;
    modal_scope_navigate(&mut state, "nested", nested).await;
    let snapshot = modal_scope_snapshot(&mut state, "nested-snap").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Outer action"),
        "the opaque outer dialog must stay in scope: {snapshot}"
    );
    assert!(
        !snapshot.contains("Page background"),
        "the opaque outer dialog must hide the page: {snapshot}"
    );

    // A native <dialog> without `open` paints nothing, even when a stylesheet forces a box.
    let closed = r#"<!doctype html>
        <main><button>Page background</button></main>
        <dialog id="closed" aria-modal="true" aria-label="Closed" style="display:block">
          <button>Closed apply</button>
        </dialog>"#;
    modal_scope_navigate(&mut state, "closed", closed).await;
    let snapshot = modal_scope_snapshot(&mut state, "closed-snap").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Page background"),
        "a closed <dialog> must not hide the page: {snapshot}"
    );

    // The same element asked to be modal does hide the page.
    assert_evaluate(
        &mut state,
        "open",
        "document.getElementById('closed').showModal(); true",
        json!(true),
    )
    .await;
    let snapshot = modal_scope_snapshot(&mut state, "open-snap").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Closed apply"),
        "a <dialog> opened with showModal must scope the snapshot: {snapshot}"
    );
    assert!(
        !snapshot.contains("Page background"),
        "a <dialog> opened with showModal must hide the page: {snapshot}"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// A clip on an ancestor takes the dialog off screen with every other pixel it clips, while a
/// dialog that still paints inside a clipped wrapper keeps hiding the page.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_keeps_the_page_for_a_dialog_clipped_by_an_ancestor() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    // The wrapper is clipped to nothing, so the dialog inside it paints no pixel although its
    // own box is on screen and carries no clip style.
    let clipped_wrapper = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div id="veil" style="position:fixed;inset:20px;background:#fff;clip-path:inset(50%)">
          <div role="dialog" aria-modal="true" aria-label="Filters" style="position:absolute;inset:0">
            <button>Apply filters</button>
          </div>
        </div>"#;
    modal_scope_navigate(&mut state, "2", clipped_wrapper).await;
    let snapshot = modal_scope_snapshot(&mut state, "3").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Page background"),
        "a dialog inside a clipped wrapper must not hide the page: {snapshot}"
    );

    // Lifting only that clip puts the same dialog back on screen, so the ancestor clip decided it.
    assert_evaluate(
        &mut state,
        "3b",
        "document.getElementById('veil').style.clipPath = 'none'; true",
        json!(true),
    )
    .await;
    let snapshot = modal_scope_snapshot(&mut state, "3c").await;
    assert!(
        !snapshot.contains("Page background"),
        "without the ancestor clip the dialog must hide the page: {snapshot}"
    );

    // A wrapper with no box clips the absolutely positioned dialog it contains, whatever box the
    // dialog itself has.
    let zero_wrapper = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div style="position:absolute;top:0;left:0;width:0;height:0;overflow:hidden">
          <div role="dialog" aria-modal="true" aria-label="Filters"
               style="position:absolute;top:40px;left:40px;width:320px;height:400px;background:#fff">
            <button>Apply filters</button>
          </div>
        </div>"#;
    modal_scope_navigate(&mut state, "4", zero_wrapper).await;
    let snapshot = modal_scope_snapshot(&mut state, "5").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Page background"),
        "a dialog clipped by a zero-sized overflow wrapper must not hide the page: {snapshot}"
    );

    // The same wrapper once it is big enough leaves the dialog visible, so the page stays hidden.
    let roomy_wrapper = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div style="position:absolute;top:0;left:0;width:600px;height:600px;overflow:hidden">
          <div role="dialog" aria-modal="true" aria-label="Filters"
               style="position:absolute;top:40px;left:40px;width:320px;height:400px;background:#fff">
            <button>Apply filters</button>
          </div>
        </div>"#;
    modal_scope_navigate(&mut state, "6", roomy_wrapper).await;
    let snapshot = modal_scope_snapshot(&mut state, "7").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Apply filters"),
        "a dialog its wrapper only clips at the edges still scopes the snapshot: {snapshot}"
    );
    assert!(!snapshot.contains("Page background"), "{snapshot}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// A clipped modal dialog inside a shadow root is recognized through its own tree's hit test,
/// where document.elementsFromPoint stops at the shadow host.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_scopes_to_a_clipped_dialog_inside_a_shadow_root() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    let html = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div id="host"></div>
        <script>
          document.getElementById('host').attachShadow({ mode: 'open' }).innerHTML =
            '<div role="dialog" aria-modal="true" aria-label="Shadow filters" ' +
            'style="position:fixed;inset:20px;background:#fff;clip-path:inset(0 round 8px)">' +
            '<button>Shadow apply</button></div>';
        </script>"#;
    modal_scope_navigate(&mut state, "2", html).await;
    let snapshot = modal_scope_snapshot(&mut state, "3").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Shadow apply"),
        "a clipped dialog inside a shadow root must scope the snapshot: {snapshot}"
    );
    assert!(
        !snapshot.contains("Page background"),
        "a clipped dialog inside a shadow root must hide the page: {snapshot}"
    );

    // The same dialog clipped to nothing inside its shadow root leaves the page alone.
    assert_evaluate(
        &mut state,
        "4",
        "(() => { const dialog = document.getElementById('host').shadowRoot.querySelector('[role=dialog]'); \
         dialog.style.clipPath = 'inset(50%)'; return true; })()",
        json!(true),
    )
    .await;
    let snapshot = modal_scope_snapshot(&mut state, "5").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Page background"),
        "a dialog clipped to nothing inside a shadow root must not hide the page: {snapshot}"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Stacked modal dialogs scope to the one the browser paints last, not to the deepest one and
/// not to the last one in DOM order.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_scopes_to_the_dialog_painted_on_top() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    // A confirm dialog portaled to <body> with z-index 20 sits above a filters dialog nested
    // three wrappers deep with z-index 10.
    let html = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div><div><div>
          <div id="filters" role="dialog" aria-modal="true" aria-label="Filters"
               style="position:fixed;inset:20px;background:#fff;z-index:10">
            <button>Apply filters</button>
          </div>
        </div></div></div>
        <div id="confirm" role="dialog" aria-modal="true" aria-label="Confirm"
             style="position:fixed;inset:60px;background:#fff;z-index:20">
          <button>Confirm apply</button>
        </div>"#;
    modal_scope_navigate(&mut state, "2", html).await;
    let snapshot = modal_scope_snapshot(&mut state, "3").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "Confirm apply"),
        "the higher z-index confirm dialog must front the stack: {snapshot}"
    );
    assert!(
        !snapshot.contains("Apply filters") && !snapshot.contains("Page background"),
        "only the topmost dialog may render: {snapshot}"
    );

    // The first dialog in DOM order has z-index 10, the one after it z-index 1.
    let reversed = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div id="first" role="dialog" aria-modal="true" aria-label="First"
             style="position:fixed;inset:20px;background:#fff;z-index:10">
          <button>First action</button>
        </div>
        <div id="second" role="dialog" aria-modal="true" aria-label="Second"
             style="position:fixed;inset:40px;background:#fff;z-index:1">
          <button>Second action</button>
        </div>"#;
    modal_scope_navigate(&mut state, "4", reversed).await;
    let snapshot = modal_scope_snapshot(&mut state, "5").await;
    assert!(
        snapshot_line_has_ref(&snapshot, "First action"),
        "the higher z-index dialog wins even when it comes first in the DOM: {snapshot}"
    );
    assert!(
        !snapshot.contains("Second action"),
        "the lower z-index dialog must not scope: {snapshot}"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// An explicit `-s` scope survives an open modal dialog inside an expanded iframe: the frame
/// keeps `options.selector` while its own backend ids are resolved per document, so the
/// selector itself has to keep modal scoping out of the frame.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_selector_keeps_an_iframe_whole_under_an_open_modal_dialog() {
    let mut state = DaemonState::new();
    assert_success(
        &execute_command(
            &json!({ "id": "1", "action": "launch", "headless": true }),
            &mut state,
        )
        .await,
    );

    let html = r#"<!doctype html>
        <main><button>Page background</button></main>
        <div id="child"><iframe srcdoc='<main><button>Frame background</button></main><div role="dialog" aria-modal="true" aria-label="Frame filters" style="position:fixed;inset:20px;background:#fff"><button>Frame apply</button></div>'></iframe></div>"#;
    modal_scope_navigate(&mut state, "2", html).await;

    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "selector": "#child" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    assert!(
        snapshot_line_has_ref(snapshot, "Frame background"),
        "the selected iframe keeps its whole document under an open modal dialog: {snapshot}"
    );
    assert!(
        snapshot_line_has_ref(snapshot, "Frame apply"),
        "the dialog inside the selected iframe still renders: {snapshot}"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
