use serde_json::json;

use crate::native::actions::DaemonState;
use crate::native::bidi::target::{resolve_target, Target};

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_ref, firefox_test_environment, firefox_title, firefox_value_of, launch_firefox,
    required_firefox_binary,
};

/// `frame` reaches a child frame by name and by url, and reports Chrome's not-found error.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_by_name_and_url() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let frame_url = format!("{}/frame.html", fixture.other);
    firefox_eval(
        &mut state,
        &format!(
            "new Promise(resolve => {{ document.body.innerHTML = '<iframe name=alpha srcdoc=\"<p>alpha text</p>\"></iframe><iframe name=beta src=\"{frame_url}\"></iframe>'; const frames = Array.from(document.querySelectorAll('iframe')); let left = frames.length; for (const frame of frames) frame.addEventListener('load', () => {{ if (--left === 0) resolve(true); }}); }})"
        ),
    )
    .await;

    let resp = firefox_command(
        &mut state,
        json!({ "id": "by-name", "action": "frame", "name": "alpha" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["frame"], json!("alpha"));
    assert_eq!(
        firefox_eval(&mut state, "document.body.textContent").await,
        json!("alpha text")
    );

    assert_success(
        &firefox_command(&mut state, json!({ "id": "main", "action": "mainframe" })).await,
    );
    let resp = firefox_command(
        &mut state,
        json!({ "id": "by-url", "action": "frame", "url": frame_url }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["frame"], json!(frame_url));
    assert_eq!(
        firefox_eval(&mut state, "document.querySelector('button').textContent").await,
        json!("Frame button")
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "missing", "action": "frame", "name": "gamma" }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(resp["error"], json!("Frame not found"));
    firefox_close(&mut state).await;
}

/// `frame` reads the frame window in the BiDi sandbox and trusts only a frame the browser reports,
/// so a page that shadows `contentWindow` cannot forge a browsing context.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_snapshot_refs_ignore_a_page_forged_content_window() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        r#"new Promise((resolve) => {
            document.body.innerHTML = '<button onclick="document.title = \'parent-clicked\'">Parent control</button><iframe id=f></iframe>';
            const frame = document.querySelector('#f');
            frame.addEventListener('load', () => resolve(true));
            frame.srcdoc = '<button onclick="parent.document.title = \'frame-clicked\'">Frame control</button>';
            Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', { configurable: true, get: () => window });
            Object.defineProperty(frame, 'contentWindow', { configurable: true, get: () => window });
        })"#,
    )
    .await;

    let control = firefox_ref(&mut state, "Frame control").await;
    assert_success(&firefox_act(&mut state, "click", &control, json!({})).await);
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
    assert_eq!(firefox_title(&mut state).await, "frame-clicked");
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_snapshot_ignores_a_background_tab_that_forges_the_marker() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<button>Forged control</button>';
        window.Boolean = () => true;
        true"#,
    )
    .await;
    let resp = firefox_command(
        &mut state,
        json!({ "id": "new", "action": "tab_new", "url": "data:text/html,<button>Real control</button>" }),
    )
    .await;
    assert_success(&resp);

    let resp = firefox_command(&mut state, json!({ "id": "snap", "action": "snapshot" })).await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap().to_string();
    assert!(snapshot.contains("Real control"), "{snapshot}");
    assert!(!snapshot.contains("Forged control"), "{snapshot}");
    firefox_close(&mut state).await;
}

/// A ref taken before the page replaced its document does not carry over to a control with the
/// same role and name in the new document.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_ref_does_not_survive_a_page_driven_document_change() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let ask = firefox_ref(&mut state, "Ask").await;

    firefox_eval(
        &mut state,
        "window.__before = true; setTimeout(() => location.reload(), 0); true",
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while firefox_eval(
        &mut state,
        "window.__before === true && document.readyState",
    )
    .await
        != json!(false)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the page never reloaded"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    firefox_eval(
        &mut state,
        "new Promise(r => document.readyState === 'complete' ? r(true) : addEventListener('load', () => r(true)))",
    )
    .await;

    let resp = firefox_act(&mut state, "click", &ask, json!({})).await;
    assert_eq!(resp["success"], json!(false), "{resp}");
    assert!(
        resp["error"]
            .as_str()
            .unwrap()
            .contains("Run snapshot again"),
        "{resp}"
    );
    assert!(
        state.pending_dialog.is_none(),
        "the stale ref must not click"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_ignores_a_page_forged_content_window() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        r#"new Promise((resolve) => {
            document.body.innerHTML = '<iframe id=f srcdoc="<p id=marker>inside</p>"></iframe>';
            Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', { configurable: true, get: () => window });
            const frame = document.querySelector('#f');
            Object.defineProperty(frame, 'contentWindow', { configurable: true, get: () => window });
            frame.addEventListener('load', () => resolve(true));
        })"#,
    )
    .await;

    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        firefox_act(&mut state, "frame", "#f", json!({})),
    )
    .await
    .expect("frame must not hang on a forged contentWindow");
    assert_success(&resp);
    let after = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        firefox_command(&mut state, json!({ "id": "after", "action": "url" })),
    )
    .await
    .expect("commands after frame must not hang");
    assert_success(&after);
    assert_eq!(
        firefox_eval(
            &mut state,
            "document.querySelector('#marker')?.textContent || ''"
        )
        .await,
        json!("inside"),
        "{resp}"
    );
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_snapshot_tracks_active_window() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "document.body.innerHTML='<button>First window</button>'; true",
    )
    .await;
    assert_success(
        &firefox_command(&mut state, json!({"id":"window", "action":"window_new"})).await,
    );
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "document.body.innerHTML='<button>Second window</button>'; true",
    )
    .await;
    for (tab, text) in [
        ("t1", "First window"),
        ("t2", "Second window"),
        ("t1", "First window"),
    ] {
        assert_success(
            &firefox_command(
                &mut state,
                json!({"id":"switch", "action":"tab_switch", "tabId":tab}),
            )
            .await,
        );
        let reference = firefox_ref(&mut state, text).await;
        assert_success(&firefox_act(&mut state, "click", &reference, json!({})).await);
    }
    firefox_close(&mut state).await;
}

/// Refs inside a cross-origin iframe and an open shadow root are clickable.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_iframe_and_shadow_root_refs() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "document.getElementById('host').removeAttribute('id'); 0",
    )
    .await;

    let shadow = firefox_ref(&mut state, "Shadow button").await;
    assert_success(&firefox_act(&mut state, "click", &shadow, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "shadow-clicked");

    firefox_eval(&mut state, r#"document.body.insertAdjacentHTML('beforeend', '<div id="withid"></div><div class="noid"></div><my-card></my-card>'); window.clicked = []; for (const [host, name] of [['#withid', 'A'], ['.noid', 'B'], ['my-card', 'C']]) { const button = document.createElement('button'); button.textContent = name + ' btn'; button.onclick = () => clicked.push(name); document.querySelector(host).attachShadow({ mode: 'open' }).append(button); } true"#).await;
    for name in ["A btn", "B btn", "C btn"] {
        let button = firefox_ref(&mut state, name).await;
        assert_success(&firefox_act(&mut state, "click", &button, json!({})).await);
    }
    assert_eq!(
        firefox_eval(&mut state, "clicked").await,
        json!(["A", "B", "C"])
    );

    firefox_eval(&mut state, r#"const frame = document.querySelector('iframe[title="Other origin"]'); frame.style.cssText = 'position:fixed;left:150px;top:100px;width:300px;height:250px;border:0'; document.title = 'not-clicked'; const cover = document.createElement('div'); cover.id = 'cover'; cover.style.cssText = 'position:fixed;left:150px;top:100px;width:300px;height:250px;background:red'; document.body.append(cover); true"#).await;
    let frame = firefox_ref(&mut state, "Frame button").await;
    let resp = firefox_act(&mut state, "click", &frame, json!({})).await;
    assert!(
        resp["error"]
            .as_str()
            .unwrap_or("")
            .contains("covered by <div#cover>"),
        "{resp}"
    );
    assert_eq!(firefox_title(&mut state).await, "not-clicked");
    firefox_eval(
        &mut state,
        "document.getElementById('cover').remove(); true",
    )
    .await;
    assert_success(&firefox_act(&mut state, "click", &frame, json!({})).await);
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
    assert_eq!(firefox_title(&mut state).await, "frame-clicked");

    let input = firefox_ref(&mut state, "Frame input").await;
    assert_success(&firefox_act(&mut state, "focus", &input, json!({})).await);
    firefox_eval(&mut state, "Object.defineProperty(document, 'activeElement', { configurable: true, get: () => document.body }); true").await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "insert", "action": "inserttext", "text": "focused" }),
        )
        .await,
    );
    let target = resolve_target(&mut state, &input).await.unwrap();
    assert_eq!(firefox_value_of(&mut state, &target).await, "focused");

    assert_success(&firefox_act(&mut state, "frame", "iframe", json!({})).await);
    let target_url = format!("{}/frame.html", fixture.other);
    let navigated = firefox_command(
        &mut state,
        json!({ "id": "navigate", "action": "navigate", "url": target_url }),
    )
    .await;
    assert_success(&navigated);
    assert_eq!(get_data(&navigated)["url"], target_url);
    let session = state.bidi.as_ref().unwrap();
    assert_eq!(session.contexts.active(), session.contexts.active_tab());
    assert_eq!(firefox_title(&mut state).await, "Frame");
    firefox_close(&mut state).await;
}

/// A selector shared by light and shadow trees still gives the shadow control a usable ref.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_shadow_ref_survives_a_shared_selector() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        r#"(() => {
  const markup = name => `<section class="mirror"><button id="shared">${name}</button></section>`;
  document.body.innerHTML = markup('Light button');
  const host = document.createElement('div');
  document.body.append(host);
  const shadow = host.attachShadow({ mode: 'open' });
  shadow.innerHTML = markup('Shadow button');
  document.querySelector('button').onclick = () => document.title = 'light-clicked';
  shadow.querySelector('button').onclick = () => document.title = 'shadow-clicked';
  return true;
})()"#,
    )
    .await;

    let light = firefox_ref(&mut state, "Light button").await;
    let shadow = firefox_ref(&mut state, "Shadow button").await;
    assert_ne!(light, shadow);
    assert_success(&firefox_act(&mut state, "click", &shadow, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "shadow-clicked");
    firefox_close(&mut state).await;
}

async fn firefox_text_of(state: &mut DaemonState, target: &Target) -> String {
    let ff = state.bidi.as_ref().unwrap();
    let this = json!({ "sharedId": target.shared_id });
    let text = ff
        .bidi
        .call_function(
            &target.context,
            "function() { return this.textContent; }",
            Some(this),
            vec![],
        )
        .await
        .unwrap();
    text.as_str().unwrap().to_string()
}

/// Refs, CSS and XPath resolve across shadow roots and frames; stale and recovery rules hold.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_resolve_target() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let first = firefox_ref(&mut state, "First").await;
    let second = firefox_ref(&mut state, "Second").await;
    let go = firefox_ref(&mut state, "Go").await;
    let shadow = firefox_ref(&mut state, "Shadow button").await;
    let frame = firefox_ref(&mut state, "Frame button").await;
    let top = state.bidi.as_ref().unwrap().contexts.active().to_string();

    for (selector, text) in [(&first, "First"), (&shadow, "Shadow button")] {
        let target = resolve_target(&mut state, selector).await.unwrap();
        assert_eq!(target.context, top);
        assert_eq!(firefox_text_of(&mut state, &target).await, text);
    }
    let framed = resolve_target(&mut state, &frame).await.unwrap();
    assert_ne!(
        framed.context, top,
        "cross-origin frame nodes live in their own context"
    );
    assert_eq!(firefox_text_of(&mut state, &framed).await, "Frame button");
    let by_ref = resolve_target(&mut state, &go).await.unwrap();
    assert_eq!(resolve_target(&mut state, "#go").await.unwrap(), by_ref);
    assert_eq!(
        resolve_target(&mut state, "xpath=//button[@id='go']")
            .await
            .unwrap(),
        by_ref
    );
    let missing = resolve_target(&mut state, "#nope").await.unwrap_err();
    assert_eq!(missing, "Element not found: #nope");

    firefox_eval(
        &mut state,
        "document.getElementById('list').prepend(document.createElement('button')); 0",
    )
    .await;
    assert_eq!(firefox_ref(&mut state, "First").await, first);
    assert_eq!(firefox_ref(&mut state, "Second").await, second);

    firefox_eval(
        &mut state,
        "document.getElementById('list').children[1].remove(); 0",
    )
    .await;
    let stale = resolve_target(&mut state, &first).await.unwrap_err();
    assert!(stale.contains("the ref is stale"), "{stale}");

    firefox_eval(
        &mut state,
        "const b = document.createElement('button'); b.textContent = 'First'; document.getElementById('list').append(b); 0",
    )
    .await;
    let recovered = resolve_target(&mut state, &first).await.unwrap();
    assert_eq!(firefox_text_of(&mut state, &recovered).await, "First");
    assert_eq!(resolve_target(&mut state, &first).await.unwrap(), recovered);

    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<p id=twins><button>Twin</button><button>Twin</button></p>'); 0",
    )
    .await;
    let twin = firefox_ref(&mut state, "Twin").await;
    firefox_eval(
        &mut state,
        "document.getElementById('twins').innerHTML = '<button>Twin</button>'; 0",
    )
    .await;
    let refused = resolve_target(&mut state, &twin).await.unwrap_err();
    assert!(
        refused.contains("the snapshot had several matching elements"),
        "{refused}"
    );

    firefox_eval(
        &mut state,
        &format!("location.assign('{}/frame.html'); 0", fixture.other),
    )
    .await;
    tokio::time::sleep(tokio::time::Duration::from_millis(800)).await;
    let gone = resolve_target(&mut state, &go).await.unwrap_err();
    assert!(
        gone.contains("the page changed since the snapshot"),
        "{gone}"
    );

    firefox_close(&mut state).await;
}
