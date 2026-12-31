use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_snapshot, firefox_test_environment, launch_firefox, required_firefox_binary,
};

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_snapshot_refs_cursor_interactive() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<div onclick="window.__clicked = true">Clickable div</div>'
          + '<span style="cursor:pointer">Pointer span</span>'
          + '<div tabindex="0">Focusable div</div>'
          + '<label style="cursor:pointer">Sample card<input type="radio" style="display:none"></label>'; 0"#,
    )
    .await;

    let resp = firefox_command(
        &mut state,
        json!({ "id": "snap", "action": "snapshot", "interactive": true }),
    )
    .await;
    assert_success(&resp);
    let tree = get_data(&resp)["snapshot"].as_str().unwrap().to_string();
    let ref_for = |text: &str| {
        let line = tree
            .lines()
            .find(|line| line.contains(&format!("{text:?}")))
            .unwrap_or_else(|| panic!("no snapshot line for {text}: {tree}"));
        let id: String = line
            .split("ref=")
            .nth(1)
            .unwrap_or_else(|| panic!("{text} has no ref: {tree}"))
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        assert!(!id.is_empty(), "{text} has no ref: {tree}");
        format!("@{id}")
    };
    let clickable = ref_for("Clickable div");
    ref_for("Pointer span");
    ref_for("Focusable div");
    ref_for("Sample card");

    assert_success(&firefox_act(&mut state, "click", &clickable, json!({})).await);
    assert_eq!(
        firefox_eval(&mut state, "window.__clicked === true").await,
        true
    );
    firefox_close(&mut state).await;
}

/// A BiDi snapshot scopes to an open modal dialog: an author `aria-modal` dialog, a native
/// `showModal()` dialog, the top of a reversed z-index stack including one whose paint order comes
/// from an ancestor stacking context, and the most recently shown of two disjoint native dialogs.
/// A selector opts out, and a form with a control named `parentElement` cannot trap the visibility
/// walk.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_snapshot_scopes_modal_dialogs() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<main><button>Page background</button></main>'
          + '<div role="dialog" aria-modal="true" aria-label="Filters" style="position:fixed;inset:20px;background:#fff"><button>Apply filters</button></div>'; 0"#,
    )
    .await;
    let tree = firefox_snapshot(&mut state, "aria", json!({})).await;
    assert!(tree.contains("Apply filters"), "{tree}");
    assert!(!tree.contains("Page background"), "{tree}");
    let tree = firefox_snapshot(&mut state, "opt", json!({ "selector": "main" })).await;
    assert!(tree.contains("Page background"), "{tree}");
    assert!(!tree.contains("Apply filters"), "{tree}");

    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<main><button>Page background</button></main>'
          + '<div role="dialog" aria-modal="true" aria-label="First" style="position:fixed;inset:20px;background:#fff;z-index:10"><button>First action</button></div>'
          + '<div role="dialog" aria-modal="true" aria-label="Second" style="position:fixed;inset:40px;background:#fff;z-index:1"><button>Second action</button></div>'; 0"#,
    )
    .await;
    let tree = firefox_snapshot(&mut state, "stack", json!({})).await;
    assert!(tree.contains("First action"), "{tree}");
    assert!(!tree.contains("Second action"), "{tree}");
    assert!(!tree.contains("Page background"), "{tree}");

    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<main><button>Page background</button></main>'
          + '<div style="position:fixed;inset:0;z-index:100"><div role="dialog" aria-modal="true" aria-label="High context" style="position:fixed;inset:20px;background:#fff;z-index:1"><button>High context action</button></div></div>'
          + '<div style="position:fixed;inset:0;z-index:1"><div role="dialog" aria-modal="true" aria-label="Low context" style="position:fixed;inset:40px;background:#fff;z-index:99"><button>Low context action</button></div></div>'; 0"#,
    )
    .await;
    let tree = firefox_snapshot(&mut state, "context", json!({})).await;
    assert!(tree.contains("High context action"), "{tree}");
    assert!(!tree.contains("Low context action"), "{tree}");
    assert!(!tree.contains("Page background"), "{tree}");

    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<main><button>Page background</button></main>'
          + '<dialog id="first" aria-label="First" style="position:fixed;margin:0;inset:20px auto auto 20px;width:200px;height:120px"><button>First action</button></dialog>'
          + '<dialog id="second" aria-label="Second" style="position:fixed;margin:0;inset:20px 20px auto auto;width:200px;height:120px"><button>Second action</button></dialog>';
          document.getElementById('second').showModal(); document.getElementById('first').showModal(); 0"#,
    )
    .await;
    let tree = firefox_snapshot(&mut state, "disjoint", json!({})).await;
    assert!(tree.contains("First action"), "{tree}");
    assert!(!tree.contains("Second action"), "{tree}");

    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<main><button>Page background</button></main><dialog id="native" aria-label="Native"><button>Native action</button></dialog>';
          document.getElementById('native').showModal(); 0"#,
    )
    .await;
    let tree = firefox_snapshot(&mut state, "native", json!({})).await;
    assert!(tree.contains("Native action"), "{tree}");
    assert!(!tree.contains("Page background"), "{tree}");

    firefox_eval(
        &mut state,
        r#"document.body.innerHTML = '<main><button>Page background</button></main>'
          + '<form><input name="parentElement"><div role="dialog" aria-modal="true" aria-label="Form filters" style="position:fixed;inset:20px;background:#fff"><button>Form apply</button></div></form>'; 0"#,
    )
    .await;
    let tree = firefox_snapshot(&mut state, "parent", json!({})).await;
    assert!(tree.contains("Form apply"), "{tree}");
    assert!(!tree.contains("Page background"), "{tree}");

    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_role_selector_semantics() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let html = concat!(
        "<html><body>",
        "<button>Save changes</button><button>Save</button>",
        "<img alt='Brand' width='20' height='20' src='data:image/gif;base64,R0lGODlhAQABAAD/ACwAAAAAAQABAAACADs=' onclick='window.imageClicks++'>",
        "<span role='mark none'>Wrong</span><span role='none mark'>Right</span>",
        "<div id='not-select'>Not a select</div>",
        "<script>window.imageClicks = 0</script>",
        "</body></html>"
    );
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    firefox_open(&mut state, &url).await;

    for (id, name, exact, expected) in [
        ("substring", "save", false, "Save changes"),
        ("exact", "Save", true, "Save"),
    ] {
        let resp = firefox_command(
            &mut state,
            json!({
                "id": id, "action": "getbyrole", "role": "button", "name": name,
                "exact": exact, "subaction": "text"
            }),
        )
        .await;
        assert_success(&resp);
        assert_eq!(get_data(&resp)["text"], expected);
    }

    for role in ["image", "img"] {
        let resp = firefox_command(
            &mut state,
            json!({
                "id": role, "action": "getbyrole", "role": role, "name": "Brand",
                "exact": true, "subaction": "click"
            }),
        )
        .await;
        assert_success(&resp);
    }
    assert_eq!(
        firefox_eval(&mut state, "window.imageClicks").await,
        json!(2)
    );

    let resp = firefox_command(
        &mut state,
        json!({ "id": "presentational", "action": "getbyrole", "role": "none", "subaction": "text" }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["text"], "Right");

    let resp = firefox_command(
        &mut state,
        json!({ "id": "select", "action": "select", "selector": "#not-select", "values": ["x"] }),
    )
    .await;
    let error = resp["error"].as_str().unwrap_or("");
    assert_eq!(resp["success"], false, "{resp}");
    assert!(error.contains("not a <select>"), "{error}");

    let resp = firefox_command(
        &mut state,
        json!({ "id": "xpath", "action": "getattribute", "selector": "xpath=[", "attribute": "id" }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    let error = resp["error"].as_str().unwrap_or("");
    assert!(error.contains("xpath=["), "{error}");
    assert!(!error.contains("XPath error"), "{error}");

    firefox_close(&mut state).await;
}
