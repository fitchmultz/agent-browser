use serde_json::json;

use crate::native::actions::DaemonState;
use crate::native::bidi::target::resolve_target;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_processes_using, firefox_ref, firefox_test_environment, firefox_title,
    firefox_value_of, launch_firefox, required_firefox_binary,
};

/// Fill replaces controlled values and reaches password inputs by ref, fill/type reach contenteditables and cross-origin frames, and inserttext and raw char succeed without editing when beforeinput is canceled, like Chrome Typing at a frame field stays in that frame while the embedding page holds focus in its own field. Typing ends as a success when Enter navigates away.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_form_entry() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}forms.html", fixture.url)).await;

    for (label, action, args) in [
        ("Issues", "fill", json!({ "value": "is:issue firefox" })),
        ("Editor", "fill", json!({ "value": "filled editor" })),
        ("Literal", "fill", json!({ "value": "one\ttwo\nthree" })),
        ("Password", "fill", json!({ "value": "hunter2" })),
        ("Email", "fill", json!({ "value": "user@example.test" })),
        ("Number", "fill", json!({ "value": "42" })),
        ("Frame fill", "fill", json!({ "value": "cross frame fill" })),
        ("Frame type", "type", json!({ "text": "cross frame type" })),
    ] {
        let target = firefox_ref(&mut state, label).await;
        assert_success(&firefox_act(&mut state, action, &target, args).await);
    }
    let guarded = firefox_ref(&mut state, "Guarded").await;
    assert_success(&firefox_act(&mut state, "click", &guarded, json!({})).await);
    let inserted = firefox_command(
        &mut state,
        json!({ "id": "insert", "action": "inserttext", "text": "BLOCKED" }),
    )
    .await;
    assert_success(&inserted);
    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<input id=key-cancelled>'); document.querySelector('#key-cancelled').addEventListener('keydown', event => event.preventDefault()); true",
    )
    .await;
    assert_success(
        &firefox_act(
            &mut state,
            "type",
            "#key-cancelled",
            json!({ "text": "literal" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(&mut state, "document.querySelector('#key-cancelled').value").await,
        "literal"
    );
    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<input id=checkbox type=checkbox value=sentinel>'); document.querySelector('#checkbox').focus(); true",
    )
    .await;
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "checkbox-insert", "action": "inserttext", "text": "changed" }),
        )
        .await,
    );
    assert_eq!(
        firefox_eval(
            &mut state,
            "JSON.stringify([checkbox.checked, checkbox.value])"
        )
        .await,
        "[false,\"sentinel\"]"
    );
    let raw_char = firefox_command(
        &mut state,
        json!({ "id": "char", "action": "input_keyboard", "type": "char", "text": "!" }),
    )
    .await;
    assert_success(&raw_char);

    firefox_eval(
        &mut state,
        "const input = document.querySelector('#shadow-host').shadowRoot.querySelector('input'); input.focus(); input.setSelectionRange(3, 3); 0",
    )
    .await;
    let raw_char = firefox_command(
        &mut state,
        json!({ "id": "shadow-char", "action": "input_keyboard", "type": "char", "text": "!" }),
    )
    .await;
    assert_success(&raw_char);
    for (id, field, text) in [
        ("email-char", "email", ".org"),
        ("number-char", "number", "3"),
    ] {
        firefox_eval(&mut state, &format!("{field}.focus()")).await;
        assert_success(
            &firefox_command(
                &mut state,
                json!({ "id": id, "action": "input_keyboard", "type": "char", "text": text }),
            )
            .await,
        );
    }

    firefox_eval(&mut state, "document.getElementById('notes').focus()").await;
    let inserted = firefox_command(
        &mut state,
        json!({ "id": "insert-notes", "action": "inserttext", "text": "a\tb" }),
    )
    .await;
    assert_success(&inserted);
    assert_eq!(
        firefox_eval(&mut state, "document.getElementById('notes').value").await,
        "a\tb"
    );

    let nested_input = "document.getElementById('nest-host').shadowRoot.querySelector('div').shadowRoot.querySelector('input')";
    firefox_eval(&mut state, &format!("{nested_input}.focus()")).await;
    let inserted = firefox_command(
        &mut state,
        json!({ "id": "insert-nested", "action": "inserttext", "text": "shadow" }),
    )
    .await;
    assert_success(&inserted);
    assert_eq!(
        firefox_eval(&mut state, &format!("{nested_input}.value")).await,
        "shadow"
    );

    assert_eq!(
        firefox_eval(
            &mut state,
            "JSON.stringify([issues.value, editor.textContent, literal.value, password.value, guarded.value, email.value, number.value, document.querySelector('#shadow-host').shadowRoot.querySelector('input').value])"
        )
        .await,
        "[\"is:issue firefox\",\"filled editor\",\"one\\ttwo\\nthree\",\"hunter2\",\"\",\"user@example.test.org\",\"423\",\"nes!ted\"]"
    );
    for (label, expected) in [
        ("Frame fill", "cross frame fill"),
        ("Frame type", "cross frame type"),
    ] {
        let target = firefox_ref(&mut state, label).await;
        let target = resolve_target(&mut state, &target).await.unwrap();
        assert_eq!(firefox_value_of(&mut state, &target).await, expected);
    }
    firefox_eval(&mut state, "literal.value = ''; literal.focus()").await;
    let inserted = firefox_command(
        &mut state,
        json!({ "id": "literal-insert", "action": "inserttext", "text": "a\tb" }),
    )
    .await;
    assert_success(&inserted);
    assert_eq!(firefox_eval(&mut state, "literal.value").await, "a\tb");

    let frame_type = firefox_ref(&mut state, "Frame type").await;
    let typed = json!({ "text": " kept" });
    assert_success(&firefox_act(&mut state, "type", &frame_type, typed).await);
    assert_eq!(firefox_eval(&mut state, "literal.value").await, "a\tb");
    let target = resolve_target(&mut state, &frame_type).await.unwrap();
    assert_eq!(
        firefox_value_of(&mut state, &target).await,
        "cross frame type kept"
    );

    firefox_eval(
        &mut state,
        "document.body.insertAdjacentHTML('beforeend', '<form action=landed><input id=nav></form>'); 0",
    )
    .await;
    let typed = json!({ "text": "go\nmore", "delay": 50 });
    assert_success(&firefox_act(&mut state, "type", "#nav", typed).await);
    let url = firefox_command(&mut state, json!({ "id": "url", "action": "url" })).await;
    assert!(get_data(&url)["url"].as_str().unwrap().contains("/landed"));
    firefox_close(&mut state).await;
}

/// Fill, click by ref, and the title reflects the action.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_core_flow() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let name = firefox_ref(&mut state, "Name").await;
    assert_success(&firefox_act(&mut state, "fill", &name, json!({ "value": "Ada" })).await);
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "mouse-before-touch", "action": "input_mouse", "type": "mouseMoved", "x": 20, "y": 20 }),
        )
        .await,
    );
    assert_success(&firefox_act(&mut state, "tap", &name, json!({})).await);
    assert_success(
        &firefox_command(
            &mut state,
            json!({ "id": "mouse-after-touch", "action": "input_mouse", "type": "mouseMoved", "x": 30, "y": 30 }),
        )
        .await,
    );
    let go = firefox_ref(&mut state, "Go").await;
    assert_success(&firefox_act(&mut state, "click", &go, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "Hello Ada");

    let second = firefox_ref(&mut state, "Second").await;
    firefox_eval(
        &mut state,
        "document.getElementById('list').prepend(document.createElement('div')); 0",
    )
    .await;
    assert_success(&firefox_act(&mut state, "click", &second, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "clicked-second");

    let covered = "data:text/html,<body style='margin:0'><button onclick=\"document.title='hit'\" style='position:absolute;top:-100px;left:50px;width:200px;height:400px'>Target</button><div style='position:fixed;top:140px;left:50px;width:200px;height:20px'></div>";
    firefox_open(&mut state, covered).await;
    let target = firefox_ref(&mut state, "Target").await;
    let refused = firefox_act(&mut state, "click", &target, json!({})).await;
    assert!(
        refused["error"].as_str().unwrap().contains("is covered by"),
        "{refused}"
    );
    assert_ne!(firefox_title(&mut state).await, "hit");

    firefox_close(&mut state).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    assert!(!firefox_processes_using(tmp.path()));
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_hidden_checkbox_and_disabled_hover() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}forms.html", fixture.url)).await;
    firefox_eval(&mut state, "document.body.insertAdjacentHTML('afterbegin', `<input id=\"hidden-check\" type=\"checkbox\" style=\"display:none\"><button id=\"disabled-hover\" disabled>Disabled</button>`); window.__hovered = false; document.querySelector('#disabled-hover').addEventListener('pointerover', () => window.__hovered = true)").await;
    for (action, checked) in [("check", true), ("uncheck", false)] {
        assert_success(&firefox_act(&mut state, action, "#hidden-check", json!({})).await);
        assert_eq!(
            firefox_eval(
                &mut state,
                "document.querySelector('#hidden-check').checked"
            )
            .await,
            checked
        );
    }
    assert_success(&firefox_act(&mut state, "hover", "#disabled-hover", json!({})).await);
    assert_eq!(firefox_eval(&mut state, "window.__hovered").await, true);
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_check_rejects_buttons_under_click_policy() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &format!("{}forms.html", fixture.url)).await;
    firefox_eval(
        &mut state,
        r##"
        document.body.innerHTML = `
            <button id="delete">Delete</button>
            <label id="label-with-btn" style="display:inline-flex;align-items:center;width:240px;height:40px;position:relative">
                <input id="label-cb" type="checkbox">
                <button id="center-btn" style="position:absolute;left:80px;top:0;width:80px;height:40px">CenterBtn</button>
            </label>
            <label id="label-with-link" style="display:inline-flex;align-items:center;width:240px;height:40px;position:relative">
                <input id="link-cb" type="checkbox">
                <a id="center-link" href="#evil" style="position:absolute;left:80px;top:0;width:80px;height:40px">CenterLink</a>
            </label>
            <label id="label-covered-cb" style="display:inline-block;position:relative;width:120px;height:40px">
                <input id="covered-cb" type="checkbox" style="position:absolute;left:0;top:0;width:24px;height:24px">
                <button id="cover-btn" style="position:absolute;left:0;top:0;width:40px;height:40px;z-index:10">Cover</button>
            </label>
            <label id="label-hidden-cb" style="display:inline-block;position:relative;width:200px;height:40px">
                <input id="hidden-lbl-cb" type="checkbox" style="display:none">
                <button id="hidden-center-btn" style="position:absolute;left:60px;top:0;width:80px;height:40px">HiddenCenter</button>
            </label>
            <div id="aria-with-btn" role="checkbox" aria-checked="false" style="position:relative;width:200px;height:40px">
                <button id="aria-center-btn" style="position:absolute;left:60px;top:0;width:80px;height:40px">AriaCenter</button>
            </div>
            <button id="aria-switch" role="switch" aria-checked="false"><span>Switch</span></button>
            <div id="mat"><input id="mat-input" type="checkbox"><span>Mat</span></div>
        `;
        window.__clicks = [];
        for (const id of ['delete', 'center-btn', 'center-link', 'cover-btn', 'hidden-center-btn', 'aria-center-btn']) {
            document.querySelector('#' + id).addEventListener('click', (e) => {
                e.preventDefault();
                window.__clicks.push(id);
            });
        }
        document.querySelector('#aria-switch').addEventListener('click', (e) => {
            const el = e.currentTarget;
            el.setAttribute('aria-checked', String(el.getAttribute('aria-checked') !== 'true'));
        });
        "##,
    )
    .await;

    for (round, policy_json) in [
        r#"{"default":"deny","allow":["check","uncheck"],"deny":["click"]}"#,
        r#"{"default":"deny","allow":["check","uncheck"],"confirm":["click"]}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let policy_path = tmp.path().join(format!("policy-{round}.json"));
        std::fs::write(&policy_path, policy_json).unwrap();
        state.policy =
            Some(crate::native::policy::ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());

        for selector in ["#delete", "#center-btn", "#center-link"] {
            let resp = firefox_act(&mut state, "check", selector, json!({})).await;
            assert_eq!(resp["success"], false, "{selector}: {resp}");
            assert_eq!(resp["code"], "not_checkable", "{selector}: {resp}");
        }

        for (selector, blocker) in [
            ("#label-covered-cb", "button#cover-btn"),
            ("#aria-with-btn", "button#aria-center-btn"),
        ] {
            let resp = firefox_act(&mut state, "check", selector, json!({})).await;
            assert_eq!(resp["success"], false, "{selector}: {resp}");
            assert!(
                resp["error"].as_str().unwrap_or("").contains(blocker),
                "{selector}: {resp}"
            );
        }

        let action = if round == 0 { "check" } else { "uncheck" };
        for selector in [
            "#label-with-btn",
            "#label-with-link",
            "#label-hidden-cb",
            "#aria-switch",
            "#mat",
        ] {
            assert_success(&firefox_act(&mut state, action, selector, json!({})).await);
        }
    }

    state.policy = None;
    assert_eq!(firefox_eval(&mut state, "window.__clicks").await, json!([]));
    for id in ["#label-cb", "#link-cb", "#hidden-lbl-cb", "#mat-input"] {
        assert_eq!(
            firefox_eval(
                &mut state,
                &format!("document.querySelector('{id}').checked")
            )
            .await,
            json!(false)
        );
    }
    assert_eq!(
        firefox_eval(
            &mut state,
            "document.querySelector('#aria-switch').getAttribute('aria-checked')"
        )
        .await,
        json!("false")
    );
    firefox_close(&mut state).await;
}

/// Closed shadow controls resolve to the shadow node despite light namesakes, elements with
/// `id="text"` keep working refs, and `upload` reports `file_not_found` and `not_file_input`.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_closed_shadow_id_text_and_upload_preconditions() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(
        &mut state,
        "data:text/html,\
        <div id=host><span class=btn>Light</span></div>\
        <button id=text onclick=\"document.title='id-text-clicked'\">Press text</button>\
        <input type=file id=file-input>\
        <div id=not-input></div>\
        <input type=text id=text-input>\
        <script>\
          const s = document.getElementById('host').attachShadow({ mode: 'closed' });\
          s.innerHTML = '<button class=btn onclick=\"document.title=\\'closed-clicked\\'\">Closed button</button><div class=cursor-target style=\"cursor:pointer\" onclick=\"document.title=\\'cursor-clicked\\'\">Closed cursor</div>';\
        </script>",
    )
    .await;

    let closed_ref = firefox_ref(&mut state, "Closed button").await;
    let text_resp = firefox_act(&mut state, "gettext", &closed_ref, json!({})).await;
    assert_success(&text_resp);
    assert_eq!(get_data(&text_resp)["text"], "Closed button");
    assert_success(&firefox_act(&mut state, "click", &closed_ref, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "closed-clicked");

    let snap = firefox_command(
        &mut state,
        json!({ "id": "snap-cursor", "action": "snapshot", "cursor": true }),
    )
    .await;
    assert_success(&snap);
    assert!(
        get_data(&snap)["snapshot"]
            .as_str()
            .unwrap_or("")
            .contains("Closed cursor"),
        "cursor-interactive element in closed shadow root should appear in snapshot: {snap}"
    );

    let id_text_ref = firefox_ref(&mut state, "Press text").await;
    let id_text = firefox_act(&mut state, "gettext", &id_text_ref, json!({})).await;
    assert_success(&id_text);
    assert_eq!(get_data(&id_text)["text"], "Press text");
    assert_success(&firefox_act(&mut state, "click", &id_text_ref, json!({})).await);
    assert_eq!(firefox_title(&mut state).await, "id-text-clicked");

    let missing = tmp.path().join("missing-upload.txt");
    let resp = firefox_command(
        &mut state,
        json!({ "id": "u1", "action": "upload", "selector": "#file-input", "files": [missing.to_string_lossy()] }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(resp["code"], "file_not_found", "{resp}");

    let real = tmp.path().join("sample.txt");
    std::fs::write(&real, "hello").unwrap();
    for (selector, expected) in [
        ("#not-input", "<div>"),
        ("#text-input", "<input type=text>"),
    ] {
        let resp = firefox_command(
            &mut state,
            json!({ "id": "u2", "action": "upload", "selector": selector, "files": [real.to_string_lossy()] }),
        )
        .await;
        assert_eq!(resp["success"], false, "{resp}");
        assert_eq!(resp["code"], "not_file_input", "{resp}");
        assert!(
            resp["error"].as_str().unwrap_or("").contains(expected),
            "{resp}"
        );
    }

    let ok = firefox_command(
        &mut state,
        json!({ "id": "u3", "action": "upload", "selector": "#file-input", "files": [real.to_string_lossy()] }),
    )
    .await;
    assert_success(&ok);
    assert_eq!(get_data(&ok)["uploaded"], 1);
    assert_eq!(
        firefox_eval(
            &mut state,
            "document.getElementById('file-input').files[0].name"
        )
        .await,
        "sample.txt"
    );

    firefox_close(&mut state).await;
}
