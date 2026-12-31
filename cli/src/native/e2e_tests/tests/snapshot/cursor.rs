use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data};
use super::snapshot_line_has_ref;

/// Verifies that `snapshot` detects elements with cursor:pointer / onclick / tabindex,
/// produces the correct v0.19.0-compatible output format, deduplicates against the ARIA
/// tree, and completes in bounded time (no sequential CDP round-trip explosion).
#[tokio::test]
#[ignore]
async fn e2e_snapshot_cursor_interactive() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Page with:
    //  - <button> and <a> (standard interactive – ARIA tree)
    //  - <div cursor:pointer onclick> (clickable – cursor section)
    //  - <div tabindex=0> (focusable – cursor section)
    //  - <span cursor:pointer> (clickable – cursor section)
    //  - <span cursor:pointer> child of <div cursor:pointer> (inherited – skip)
    let html = concat!(
        "<html><body>",
        "<a href='#'>Link</a>",
        "<button>Btn</button>",
        "<div style='cursor:pointer' onclick='x()'>ClickDiv</div>",
        "<div tabindex='0'>FocusDiv</div>",
        "<span style='cursor:pointer'>PointerSpan</span>",
        "<div style='cursor:pointer'><span>InheritChild</span></div>",
        "<div style='cursor:pointer' onclick='x()' id='circular'>CircularDiv</div>",
        "</body></html>",
    );

    let resp = execute_command(
        &json!({ "id": "2", "action": "setcontent", "html": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // A live element carrying circular application state is the shape React leaves on the DOM.
    // Evaluating the cursor scan by value used to fail the whole scan at this element.
    let resp = execute_command(
        &json!({
            "id": "2b",
            "action": "evaluate",
            "script": "(() => { const el = document.getElementById('circular'); el.__self = el; el.__fiber = { stateNode: el, return: el }; return true; })()"
        }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // snapshot -i: interactive tree
    let start = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    let elapsed = start.elapsed();
    assert_success(&resp);

    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();

    // v0.19.0 output format: role + hints
    assert!(
        snapshot.contains("clickable") && snapshot.contains("[cursor:pointer"),
        "Expected v0.19.0-format cursor output with hints:\n{}",
        snapshot,
    );

    // Role differentiation: tabindex-only → focusable
    assert!(
        snapshot.contains("focusable") && snapshot.contains("[tabindex]"),
        "Expected focusable role for tabindex-only element:\n{}",
        snapshot,
    );

    // The circular element must keep its cursor ref instead of dropping the whole scan.
    assert!(
        snapshot
            .lines()
            .any(|line| line.contains("CircularDiv") && line.contains("clickable")),
        "Expected the circular element to keep its cursor ref:\n{}",
        snapshot,
    );

    // Text dedup: "Link" and "Btn" are in the ARIA tree, so must NOT suffix
    // with cursor-interactive info. Verify line by line.
    for line in snapshot.lines() {
        assert!(
            !(line.contains("\"Link\"")
                && (line.contains("clickable")
                    || line.contains("focusable")
                    || line.contains("editable"))),
            "Standard <a> element should not have cursor-interactive info:\n{}",
            line
        );
        assert!(
            !(line.contains("\"Btn\"")
                && (line.contains("clickable")
                    || line.contains("focusable")
                    || line.contains("editable"))),
            "Standard <button> element should not have cursor-interactive info:\n{}",
            line
        );
    }

    // Must complete quickly (< 5s), not hit the 30s CDP timeout
    assert!(
        elapsed.as_secs() < 5,
        "snapshot took {:?}, expected < 5s (Issue #841 regression)",
        elapsed,
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Interactive snapshots hint ambiguously named or empty controls after the ref brackets.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_hints_ambiguous_controls() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r##"<!doctype html><title>Hints</title>
<a href="/cart"><img src="/img/cart.png"></a>
<ul><li>Blue mug
<button><svg width="16" height="16"><use href="#icon-trash"/></svg></button>
<button><i class="fa fa-heart"></i></button>
<button id="edit-btn"><img src="/img/pencil.png"></button>
</li></ul>
<input type="email" name="login-email" placeholder="Email">
<label>Email <input type="email" name="newsletter-email"></label>
<button>Save</button>
<ul><li>Invoice 1 <div onclick="void 0">Edit</div></li><li>Invoice 2 <div onclick="void 0">Edit</div></li></ul>
<div onclick="void 0">Archive</div>"##;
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

    for hint in [
        r#"hint="img:cart""#,
        r#"hint="icon:icon-trash; in:Blue mug""#,
        r#"hint="icon:fa-heart; in:Blue mug""#,
        r#"hint="img:pencil; id:edit-btn; in:Blue mug""#,
        r#"hint="name:login-email""#,
        r#"hint="name:newsletter-email""#,
        r#"hint="in:Invoice 1""#,
        r#"hint="in:Invoice 2""#,
    ] {
        assert!(
            snapshot.contains(hint),
            "Expected snapshot to contain {}:\n{}",
            hint,
            snapshot,
        );
    }

    for unique in ["button \"Save\"", "generic \"Archive\""] {
        let line = snapshot
            .lines()
            .find(|line| line.contains(unique))
            .expect("uniquely named control should be in the snapshot");
        assert!(
            !line.contains("hint="),
            "Uniquely named control should not get a hint:\n{}",
            snapshot,
        );
    }

    for line in snapshot.lines().filter(|line| line.contains("hint=")) {
        assert!(
            line.contains("] hint="),
            "Hint should follow the closed ref brackets:\n{}",
            snapshot,
        );
    }

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Verifies `snapshot` with many cursor-interactive elements completes in
/// bounded time. Direct regression test for Issue #841's root cause: N×2
/// sequential CDP round-trips per cursor-interactive element.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_cursor_many_elements() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // 100 cursor-interactive divs: old code = 200 sequential CDP calls,
    // at 200ms WSS latency = 40s timeout. New code must finish in seconds.
    let mut html = String::from("<html><body>");
    for i in 1..=100 {
        html.push_str(&format!(
            "<div style='cursor:pointer' onclick='x()'>Item {}</div>",
            i,
        ));
    }
    html.push_str("</body></html>");

    let resp = execute_command(
        &json!({ "id": "2", "action": "setcontent", "html": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let start = std::time::Instant::now();
    let resp = execute_command(
        &json!({ "id": "3", "action": "snapshot", "interactive": true }),
        &mut state,
    )
    .await;
    let elapsed = start.elapsed();
    assert_success(&resp);

    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();

    // All 100 items should appear
    assert!(
        snapshot.contains("Item 1") && snapshot.contains("Item 100"),
        "Expected all 100 cursor-interactive items in output",
    );

    // All should have v0.19.0-format hints
    assert!(
        snapshot.contains("[cursor:pointer, onclick]"),
        "Expected v0.19.0-format hints",
    );

    // Must complete quickly
    assert!(
        elapsed.as_secs() < 10,
        "snapshot with 100 cursor elements took {:?}, expected < 10s (Issue #841)",
        elapsed,
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Native tags the AX pass leaves unreferenced (summary, a control with a
/// non-interactive explicit role) and clickables inside open shadow roots get
/// refs, and the scan does not touch the DOM.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_cursor_scan_covers_native_and_shadow_elements() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = "data:text/html,<details><summary>Advanced</summary><p>Body</p></details>\
        <button type='button' role='menu' tabindex='0' style='cursor:pointer'>Menu button</button>\
        <a href='x' role='menu' tabindex='0' style='cursor:pointer'>Menu link</a>\
        <button type='button' style='cursor:pointer'>Plain button</button>\
        <details role='group' style='cursor:pointer'><summary>Grouped</summary></details>\
        <input type='color' aria-label='Pick colour'>\
        <my-el></my-el><script>\
        customElements.define('my-el', class extends HTMLElement { constructor() { \
        super(); this.attachShadow({ mode: 'open' }).innerHTML = \
        '<div onclick=\"void 0\" style=\"cursor:pointer\">Shadow clickable</div>'; } });\
        window.__mutations = 0;\
        new MutationObserver(function(r) { window.__mutations += r.length; })\
        .observe(document, { attributes: true, childList: true, subtree: true });</script>";
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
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

    for label in [
        "Advanced",
        "Menu button",
        "Menu link",
        "Plain button",
        "Shadow clickable",
        "Grouped",
        "Pick colour",
    ] {
        assert!(
            snapshot_line_has_ref(snapshot, label),
            "Expected {label:?} to get a ref:\n{snapshot}"
        );
    }
    // One ref per control: no extra refs for the details container or others.
    let ref_count = snapshot.lines().filter(|l| l.contains("ref=e")).count();
    assert_eq!(ref_count, 7, "unexpected ref count:\n{snapshot}");

    // Natively interactive elements are ref'd by the AX pass and carry no
    // cursor-interactive hints.
    let plain = snapshot
        .lines()
        .find(|l| l.contains("Plain button"))
        .unwrap();
    assert!(!plain.contains("clickable"), "{plain}");

    // Let queued mutation records flush, then check the scan left the DOM alone.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_evaluate(&mut state, "4", "window.__mutations", json!(0)).await;

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Children of a shadow root that only inherit cursor:pointer from their host,
/// and a clickable body, get no extra refs.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_cursor_scan_ignores_inherited_pointer_and_body() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = "data:text/html,<body onclick='void 0'>\
        <host-ptr style='cursor:pointer;display:block'></host-ptr>\
        <host-slot><span>Slotted text</span></host-slot>\
        <button>Real button</button><script>\
        customElements.define('host-ptr', class extends HTMLElement { constructor() { \
        super(); this.attachShadow({ mode: 'open' }).innerHTML = \
        '<div>Inherited pointer inner</div>'; } });\
        customElements.define('host-slot', class extends HTMLElement { constructor() { \
        super(); this.attachShadow({ mode: 'open' }).innerHTML = \
        '<div style=\"cursor:pointer\"><slot></slot></div>'; } });\
        </script></body>";
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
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
        !snapshot.contains("Inherited pointer inner"),
        "shadow child inheriting the host pointer got a ref:\n{snapshot}"
    );
    assert!(
        !snapshot.contains("Slotted text"),
        "slotted child inheriting the slot pointer got a ref:\n{snapshot}"
    );
    assert!(snapshot_line_has_ref(snapshot, "Real button"), "{snapshot}");
    let ref_count = snapshot.lines().filter(|l| l.contains("ref=e")).count();
    // The pointer host and the button; nothing from the host's shadow or slot.
    assert_eq!(ref_count, 2, "unexpected ref count:\n{snapshot}");
    // The body onclick must not turn the whole page into a clickable ref.
    let page_wide = snapshot
        .lines()
        .filter(|l| l.contains("onclick") && !l.contains("Real button"))
        .count();
    assert_eq!(page_wide, 0, "body got a ref:\n{snapshot}");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// A link without href gets a ref unless it wraps a visible control.
#[tokio::test]
#[ignore]
async fn e2e_snapshot_cursor_scan_wrapped_link_refs_follow_control_visibility() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "launch", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let anchor = "<a style='cursor:pointer;display:block'>";
    for (case, html, expected_refs) in [
        (
            "visible control and bare link",
            format!("{anchor}<button>Wrapped</button></a>{anchor}Bare anchor</a>"),
            &["Wrapped", "Bare anchor"] as &[_],
        ),
        (
            "hidden controls",
            format!(
                "{anchor}<span>Display none</span><input type='checkbox' style='display:none'></a>\
                 {anchor}<span>Visibility hidden</span><input type='checkbox' style='visibility:hidden'></a>\
                 {anchor}<span>Aria hidden</span><input type='checkbox' aria-hidden='true'></a>\
                 {anchor}<button>Visible control</button></a>"
            ),
            &["Display none", "Visibility hidden", "Aria hidden", "Visible control"],
        ),
        (
            "display:contents control",
            format!(
                "{anchor}<span>Wrapper</span><button style='display:contents'>Contents button</button></a>"
            ),
            &["Contents button"],
        ),
    ] {
        let resp = execute_command(
            &json!({ "id": "navigate", "action": "navigate", "url": format!("data:text/html,{html}") }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        let resp = execute_command(
            &json!({ "id": "snapshot", "action": "snapshot", "interactive": true }),
            &mut state,
        )
        .await;
        assert_success(&resp);
        let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
        let refs = snapshot.lines().filter(|line| line.contains("ref=e")).count();
        assert_eq!(refs, expected_refs.len(), "{case}:\n{snapshot}");
        for label in expected_refs {
            assert!(snapshot_line_has_ref(snapshot, label), "{case}: missing {label:?}:\n{snapshot}");
        }
    }

    let resp = execute_command(&json!({ "id": "close", "action": "close" }), &mut state).await;
    assert_success(&resp);
}
