use serde_json::{json, Value};

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_success, get_data};
use super::super::evaluate_value;

#[tokio::test]
#[ignore]
async fn e2e_form_interaction() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = concat!(
        "data:text/html,<html><body>",
        "<input id='name' type='text' placeholder='Name'>",
        "<input id='email' type='email'>",
        "<select id='color'><option value='red'>Red</option><option value='blue'>Blue</option></select>",
        "<input id='agree' type='checkbox'>",
        "<textarea id='bio'></textarea>",
        "<button id='submit'>Submit</button>",
        "</body></html>"
    );

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Fill name
    let resp = execute_command(
        &json!({ "id": "10", "action": "fill", "selector": "#name", "value": "John Doe" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // Verify fill
    let resp = execute_command(
        &json!({ "id": "11", "action": "evaluate", "script": "document.getElementById('name').value" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], "John Doe");

    // Type email – the type action now correctly handles punctuation like '.'
    let resp = execute_command(
        &json!({ "id": "12", "action": "type", "selector": "#email", "text": "john@example.com" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "13", "action": "evaluate", "script": "document.getElementById('email').value" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], "john@example.com");

    // Select option
    let resp = execute_command(
        &json!({ "id": "14", "action": "select", "selector": "#color", "values": ["blue"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "15", "action": "evaluate", "script": "document.getElementById('color').value" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], "blue");

    // Check checkbox
    let resp = execute_command(
        &json!({ "id": "16", "action": "check", "selector": "#agree" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "17", "action": "ischecked", "selector": "#agree" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["checked"], true);

    // Uncheck
    let resp = execute_command(
        &json!({ "id": "18", "action": "uncheck", "selector": "#agree" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "19", "action": "ischecked", "selector": "#agree" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["checked"], false);

    // Snapshot should show form state
    let resp = execute_command(&json!({ "id": "20", "action": "snapshot" }), &mut state).await;
    assert_success(&resp);
    let snap = get_data(&resp)["snapshot"].as_str().unwrap();
    assert!(
        snap.contains("John Doe"),
        "Snapshot should show filled value"
    );
    assert!(snap.contains("textbox"), "Snapshot should show textbox");
    assert!(snap.contains("button"), "Snapshot should show button");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// Refusals are decided from the target alone, before acting, and never change
/// a field value; valid actions never fail because of the read-back.
#[tokio::test]
#[ignore]
async fn e2e_form_actions_refuse_before_acting() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = concat!(
        "data:text/html,<html><body><form id='frm'><div id='grp'><input id='prev' value='kept'></div></form>",
        "<input id='ro' value='READONLY' readonly><input id='dis' value='DISABLED' disabled>",
        "<input id='trigger' readonly><input id='real'>",
        "<input id='dro' type='date' readonly value='2024-01-01'>",
        "<input id='card'>",
        "<select id='s'><option value='one'>one</option><option value='two'>two</option></select>",
        "<select id='sdis' disabled><option value='one'>one</option></select>",
        "<input id='cb' type='checkbox'><input id='radio' type='radio' checked>",
        "<input id='dcb' type='checkbox' checked disabled>",
        "<div id='plain'>x</div><button id='btn' disabled>b</button><button id='ebtn'>b</button>",
        "<canvas id='cv' width='20' height='20'></canvas><a id='lnk' href='about:blank'>l</a>",
        "<input id='file' type='file'><input id='sub' type='submit'>",
        "<div id='rcb' role='checkbox' aria-checked='false' tabindex='0'>x</div>",
        "<div id='tgl' role='button' aria-pressed='false' tabindex='0'>x</div>",
        "<div id='mrole' role='switch checkbox' aria-checked='false' tabindex='0' onclick=\"this.setAttribute('aria-checked', 'true')\">x</div>",
        "<div id='adis' role='checkbox' aria-checked='false' aria-disabled='true' tabindex='0'>x</div>",
        "<input id='date' type='date'><input id='color' type='color'><input id='range' type='range' value='50'>",
        "<input id='rstep' type='range' min='0' max='100' step='10'>",
        "<input id='short' maxlength='5'><input id='pw' type='password' maxlength='5'>",
        "<input id='num' type='number' maxlength='3'><textarea id='area' maxlength='4'></textarea>",
        "<div id='editor' contenteditable>old text</div><div id='ec' tabindex='0'>ec</div>",
        "<label id='lab' for='labeled'>lab</label><input id='labeled'>",
        "<select id='amb'><option value='u1'>United States</option><option value='u2'>United States</option></select>",
        "<select id='dup'><option value=''>Pick</option><option value='US'>United States</option><option value='AR'>Argentina</option><option value='US'>United States</option></select>",
        "<select id='vl'><option value='a'>Alpha</option><option value='Alpha'>Other</option></select>",
        "<select id='cross'><option value='1'>0</option><option value='2'>1</option></select>",
        "<select id='swap'><option value='Alpha'>Beta</option><option value='Beta'>Alpha</option></select>",
        "<select id='lbl'><option label='Short' value='x'>Long hidden text</option><option label='Other' value='y'>Short</option></select>",
        "<select id='lbl2'><option label='Short' value='x'>Hidden</option><option value='w'>Hidden</option></select>",
        "<select id='idx'><option value='0'>1</option><option value='1'>2</option><option value='2'>3</option></select>",
        "<select id='hour'><option value='0'>12</option><option value='1'>1</option><option value='12'>12</option></select>",
        "<input id='a0'><input id='a300'><input id='mask'><input id='blocked' value='old'>",
        "<div id='sw' role='switch' aria-checked='false' tabindex='0'>x</div>",
        "<div id='slow' role='switch' aria-checked='false' tabindex='0'>x</div>",
        "<x-input id='xin'></x-input><x-check id='xcheck'></x-check><x-plain id='xplain'>x</x-plain><x-closed id='xc'></x-closed>",
        "<script>",
        "window.clicks = { sw: 0, slow: 0 };",
        "ec.editContext = new EditContext();",
        "function ctl(id, ms) { const el = document.getElementById(id); let state = '';",
        " el.addEventListener('input', () => { const v = el.value; el.value = state; setTimeout(() => { state = v; el.value = v; }, ms); }); }",
        "ctl('a0', 0); ctl('a300', 300);",
        "mask.addEventListener('input', () => { const d = mask.value.replace(/[^0-9]/g, ''); mask.value = '(' + d.slice(0, 3) + ') ' + d.slice(3); });",
        "card.addEventListener('input', () => { const d = card.value.replace(/[^0-9]/g, ''); card.value = d.replace(/(.{4})/g, '$1 ').trim(); });",
        "blocked.addEventListener('beforeinput', e => e.preventDefault());",
        "const flip = (el) => el.setAttribute('aria-checked', el.getAttribute('aria-checked') === 'true' ? 'false' : 'true');",
        "sw.addEventListener('click', () => { clicks.sw++; flip(sw); });",
        "slow.addEventListener('click', () => { clicks.slow++; setTimeout(() => flip(slow), 150); });",
        "trigger.addEventListener('focus', () => real.focus());",
        "customElements.define('x-input', class extends HTMLElement { constructor() { super();",
        " this.attachShadow({ mode: 'open', delegatesFocus: true }).innerHTML = '<input id=inner>'; } });",
        "customElements.define('x-plain', class extends HTMLElement {});",
        "customElements.define('x-closed', class extends HTMLElement { constructor() { super();",
        " const root = this.attachShadow({ mode: 'closed', delegatesFocus: true }); root.innerHTML = '<input>'; window.ci = root.querySelector('input'); } });",
        "customElements.define('x-check', class extends HTMLElement { constructor() { super();",
        " this.attachShadow({ mode: 'open' }).innerHTML = '<label><input type=checkbox> shadow</label>'; } });",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    async fn run(state: &mut DaemonState, action: &str, selector: &str, arg: &Value) -> Value {
        let key = match action {
            "fill" => "value",
            "type" | "type-clear" => "text",
            "select" | "multiselect" => "values",
            _ => "unused",
        };
        if action == "type-clear" {
            return execute_command(
                &json!({ "id": "x", "action": "type", "selector": selector, "text": arg, "clear": true }),
                state,
            )
            .await;
        }
        execute_command(
            &json!({ "id": "x", "action": action, "selector": selector, key: arg }),
            state,
        )
        .await
    }
    const FIELDS: &str = "JSON.stringify([...document.querySelectorAll('input,select,textarea,[contenteditable]')].map(e => [e.id, e.value, e.checked, e.isContentEditable ? e.innerText : null]).concat(Object.entries(clicks)))";

    let mut failures = Vec::new();

    // A refused action leaves every field value as it was, whatever had focus.
    for (action, selector, arg, code) in [
        ("fill", "#ro", json!("HACKED"), "read_only"),
        ("fill", "#dis", json!("HACKED"), "disabled"),
        ("fill", "#s", json!("two"), "not_editable"),
        ("fill", "#cb", json!("yes"), "not_editable"),
        ("fill", "#file", json!("x"), "not_editable"),
        ("fill", "#date", json!("01/15/2024"), "malformed_value"),
        ("fill", "#range", json!("150"), "malformed_value"),
        ("fill", "#color", json!("#c"), "malformed_value"),
        ("type", "#dis", json!("x"), "disabled"),
        ("type-clear", "#dis", json!("x"), "disabled"),
        ("type-clear", "#ro", json!("x"), "read_only"),
        ("type-clear", "#ro", json!("\n"), "read_only"),
        ("type-clear", "#trigger", json!("x"), "read_only"),
        ("fill", "#dro", json!("2025-02-02"), "read_only"),
        ("type", "#s", json!("x"), "not_editable"),
        ("type", "#cb", json!("x"), "not_editable"),
        ("type", "#color", json!("x"), "not_editable"),
        ("type", "#range", json!("x"), "not_editable"),
        ("type", "#date", json!("x"), "not_editable"),
        ("fill", "#plain", json!("x"), "not_editable"),
        ("type", "#cv", json!("x"), "not_editable"),
        ("fill", "#xplain", json!("x"), "not_editable"),
        ("type", "#xplain", json!("x"), "not_editable"),
        ("check", "#plain", json!(""), "not_checkable"),
        ("check", "#short", json!(""), "not_checkable"),
        ("check", "#btn", json!(""), "not_checkable"),
        ("check", "#tgl", json!(""), "not_checkable"),
        ("uncheck", "#dcb", json!(""), "disabled"),
        ("uncheck", "#radio", json!(""), "not_checkable"),
        ("select", "#amb", json!(["United States"]), "ambiguous"),
        ("select", "#vl", json!(["Alpha"]), "ambiguous"),
        ("select", "#cross", json!(["1"]), "ambiguous"),
        ("select", "#swap", json!(["Alpha"]), "ambiguous"),
        ("select", "#swap", json!(["Beta"]), "ambiguous"),
        ("select", "#idx", json!(["1"]), "ambiguous"),
        ("select", "#idx", json!(["2"]), "ambiguous"),
        ("select", "#hour", json!(["12"]), "ambiguous"),
        ("select", "#s", json!(["one", "two"]), "not_multiple"),
        ("select", "#sdis", json!(["one"]), "disabled"),
        ("select", "#s", json!(["nope"]), "option_not_found"),
        ("multiselect", "#s", json!(["one", "two"]), "not_multiple"),
        ("multiselect", "#s", json!(["nope"]), "option_not_found"),
    ] {
        evaluate_value(&mut state, "prev.focus()").await;
        let before = evaluate_value(&mut state, FIELDS).await;
        let resp = run(&mut state, action, selector, &arg).await;
        let after = evaluate_value(&mut state, FIELDS).await;
        if resp["success"] != false || resp["code"] != code || before != after {
            failures.push(format!(
                "refuse {action} {selector}: {resp}\n{before}\n{after}"
            ));
        }
    }

    // A valid action on a valid target never fails because of the read-back.
    for (action, selector, arg, script, expected) in [
        ("fill", "#a0", json!("hello"), "a0.value", None),
        ("fill", "#a300", json!("hello"), "'x'", None),
        (
            "fill",
            "#mask",
            json!("555123"),
            "mask.value",
            Some(json!("(555) 123")),
        ),
        (
            "fill",
            "#blocked",
            json!("new"),
            "blocked.value",
            Some(json!("")),
        ),
        (
            "fill",
            "#xin",
            json!("shadow"),
            "xin.shadowRoot.querySelector('input').value",
            Some(json!("shadow")),
        ),
        (
            "fill",
            "#xc",
            json!("closed"),
            "ci.value",
            Some(json!("closed")),
        ),
        ("fill", "#ec", json!("ctx"), "'x'", None),
        (
            "fill",
            "#editor",
            json!("new text"),
            "editor.innerText",
            Some(json!("new text")),
        ),
        (
            "fill",
            "#date",
            json!("2024-01-15"),
            "date.value",
            Some(json!("2024-01-15")),
        ),
        (
            "fill",
            "#color",
            json!("#FF0000"),
            "color.value",
            Some(json!("#ff0000")),
        ),
        (
            "fill",
            "#range",
            json!("80"),
            "range.value",
            Some(json!("80")),
        ),
        (
            "fill",
            "#short",
            json!("0123456789"),
            "short.value",
            Some(json!("01234")),
        ),
        (
            "fill",
            "#pw",
            json!("0123456789"),
            "pw.value",
            Some(json!("01234")),
        ),
        (
            "fill",
            "#area",
            json!("0123456789"),
            "area.value",
            Some(json!("0123")),
        ),
        (
            "fill",
            "#num",
            json!("12345"),
            "num.value",
            Some(json!("12345")),
        ),
        ("type", "#rcb", json!("\n"), "'x'", None),
        ("fill", "#lab", json!("via label"), "'x'", None),
        ("type", "#ebtn", json!("\t"), "'x'", None),
        (
            "type",
            "#trigger",
            json!("docs"),
            "real.value",
            Some(json!("docs")),
        ),
        ("type", "#ro", json!("x"), "'x'", None),
        ("type-clear", "#a0", json!("fresh"), "'x'", None),
        (
            "select",
            "#dup",
            json!(["United States"]),
            "dup.value",
            Some(json!("US")),
        ),
        (
            "select",
            "#vl",
            json!(["Other"]),
            "vl.value",
            Some(json!("Alpha")),
        ),
        (
            "select",
            "#cross",
            json!(["0"]),
            "cross.value",
            Some(json!("1")),
        ),
        (
            "select",
            "#idx",
            json!(["3"]),
            "idx.value",
            Some(json!("2")),
        ),
        ("check", "#sw", json!(""), "clicks.sw", None),
        ("check", "#slow", json!(""), "clicks.slow", Some(json!(1))),
        ("check", "#adis", json!(""), "'x'", None),
        (
            "check",
            "#mrole",
            json!(""),
            "mrole.getAttribute('aria-checked')",
            Some(json!("true")),
        ),
        (
            "check",
            "#xcheck",
            json!(""),
            "xcheck.shadowRoot.querySelector('input').checked",
            Some(json!(true)),
        ),
        ("check", "#cb", json!(""), "cb.checked", Some(json!(true))),
        ("check", "#dcb", json!(""), "dcb.checked", Some(json!(true))),
        (
            "uncheck",
            "#cb",
            json!(""),
            "cb.checked",
            Some(json!(false)),
        ),
    ] {
        let resp = run(&mut state, action, selector, &arg).await;
        let got = evaluate_value(&mut state, script).await;
        if resp["success"] != true || expected.as_ref().is_some_and(|w| *w != got) {
            failures.push(format!("accept {action} {selector}: {resp} -> {got}"));
        }
    }

    // `by` restricts matching to one attribute, so every option is reachable.
    for (selector, string, by, expected) in [
        ("#vl", "Alpha", "label", "a"),
        ("#vl", "Alpha", "value", "Alpha"),
        ("#cross", "1", "value", "1"),
        ("#cross", "1", "label", "2"),
        ("#swap", "Alpha", "label", "Beta"),
        ("#swap", "Alpha", "value", "Alpha"),
        ("#idx", "1", "value", "1"),
        ("#idx", "1", "label", "0"),
        ("#hour", "12", "value", "12"),
        ("#lbl", "Short", "label", "x"),
        ("#lbl", "Other", "label", "y"),
        ("#lbl2", "Hidden", "label", "w"),
        ("#lbl2", "Short", "label", "x"),
    ] {
        let resp = execute_command(
            &json!({ "id": "x", "action": "select", "selector": selector, "values": [string], "by": by }),
            &mut state,
        )
        .await;
        let got = evaluate_value(
            &mut state,
            &format!("document.querySelector('{selector}').value"),
        )
        .await;
        if resp["success"] != true || got != json!(expected) || resp["warning"].as_str().is_some() {
            failures.push(format!(
                "select {selector} {string} by {by}: {resp} -> {got}"
            ));
        }
    }
    // An option's label is what the browser shows; its hidden text is not a label.
    let resp = execute_command(
        &json!({ "id": "x", "action": "select", "selector": "#lbl", "values": ["Long hidden text"], "by": "label" }),
        &mut state,
    )
    .await;
    if resp["success"] != false || resp["code"] != "option_not_found" {
        failures.push(format!("hidden text matched as a label: {resp}"));
    }
    // The options of a native select are in data.options, never in the message.
    let listed = resp["data"]["options"].as_array().is_some_and(|o| {
        o.iter()
            .any(|o| o["label"] == "Short" && o["value"].is_string())
    });
    if !listed || resp["error"].as_str().unwrap_or_default().contains("Short") {
        failures.push(format!("native select options: {resp}"));
    }
    let resp = execute_command(
        &json!({ "id": "x", "action": "select", "selector": "#lbl", "values": ["Short"] }),
        &mut state,
    )
    .await;
    if resp["success"] != true {
        failures.push(format!("default match on an overridden label: {resp}"));
    }

    // Labels shared by different values stay ambiguous by label and say how to
    // reach each option; an unknown `by` is refused.
    for (by, code) in [("label", "ambiguous"), ("nonsense", "")] {
        let resp = execute_command(
            &json!({ "id": "x", "action": "select", "selector": "#hour", "values": ["12"], "by": by }),
            &mut state,
        )
        .await;
        let ok = resp["success"] == false
            && (code.is_empty() || resp["code"] == code)
            && (code.is_empty()
                || resp["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("--by value")));
        if !ok {
            failures.push(format!("select #hour 12 by {by}: {resp}"));
        }
    }

    // Truncation, a value the page has not applied, and a rewrite are visible
    // warnings.
    for (action, selector, arg) in [
        ("fill", "#short", json!("0123456789")),
        ("fill", "#a300", json!("later")),
        ("fill", "#rstep", json!("55")),
        ("fill", "#mask", json!("555123")),
    ] {
        let resp = run(&mut state, action, selector, &arg).await;
        if resp["success"] != true || resp["warning"].as_str().is_none() {
            failures.push(format!("expected a warning for {selector}: {resp}"));
        }
    }
    // Warnings and errors never echo a field value, submitted or observed.
    for (selector, secret) in [("#mask", "5551234567"), ("#card", "4111111111111111")] {
        let resp = run(&mut state, "fill", selector, &json!(secret)).await;
        let held = evaluate_value(
            &mut state,
            &format!("document.querySelector('{selector}').value"),
        )
        .await;
        let held = held.as_str().unwrap_or_default().to_string();
        let text = resp.to_string();
        if resp["warning"].as_str().is_none()
            || text.contains(secret)
            || (held.len() > 2 && text.contains(&held))
            || text.contains(&held.replace(' ', ""))
        {
            failures.push(format!(
                "{selector}: warning echoes a value or is missing: {resp}"
            ));
        }
    }
    for (selector, value) in [("#date", "07/04/2031"), ("#color", "not-a-colour")] {
        let resp = run(&mut state, "fill", selector, &json!(value)).await;
        if resp["success"] != false || resp.to_string().contains(value) {
            failures.push(format!("{selector}: error echoes the value: {resp}"));
        }
    }

    // A range value off the step is snapped as the browser does, and says so.
    let resp = run(&mut state, "fill", "#rstep", &json!("55")).await;
    let held = evaluate_value(&mut state, "rstep.value").await;
    let warning = resp["warning"].as_str().unwrap_or_default();
    if resp["success"] != true
        || !warning.contains("value snapped to the step")
        || !(held == json!("50") || held == json!("60"))
        || warning.contains("55")
        || warning.contains(held.as_str().unwrap_or("?"))
    {
        failures.push(format!("range off the step: {resp} -> {held}"));
    }
    let resp = run(&mut state, "fill", "#num", &json!("12345")).await;
    if resp["warning"].as_str().is_some() {
        failures.push(format!(
            "maxlength does not apply to a number input: {resp}"
        ));
    }

    // A page that breaks the inspection helpers must not turn a command that
    // works without the checks into an error.
    evaluate_value(
        &mut state,
        "Element.prototype.matches = function () { throw new Error('nope') }; 1",
    )
    .await;
    for (action, selector, arg) in [
        ("fill", "#a0", json!("x1")),
        ("type", "#a0", json!("x2")),
        ("check", "#radio", json!("")),
        ("uncheck", "#cb", json!("")),
    ] {
        let resp = run(&mut state, action, selector, &arg).await;
        if resp["success"] != true {
            failures.push(format!(
                "{action} {selector} with a broken inspector: {resp}"
            ));
        }
    }

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A focusable target whose focus handler forwards to the already-focused
/// field still types into that field; key-only text goes to the focused control
/// through any target; a target that cannot take focus is refused for text.
#[tokio::test]
#[ignore]
async fn e2e_form_actions_focus_guard_allows_focusable_targets() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = concat!(
        "data:text/html,<html><body><input id='real'>",
        "<div id='fwd' tabindex='0'>x</div><input id='hid' hidden><input id='dn' style='display:none'><div inert><input id='ine'></div><div id='plain'>x</div><div id='fake'>x</div><canvas id='cv' width='9' height='9'></canvas>",
        "<script>",
        "window.keys = [];",
        "real.addEventListener('keydown', e => keys.push(e.key));",
        "fwd.addEventListener('focus', () => real.focus());",
        "fake.focus = () => fake.dispatchEvent(new FocusEvent('focus'));",
        "real.focus();",
        "</script></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let mut failures = Vec::new();
    let resp = execute_command(
        &json!({ "id": "x", "action": "type", "selector": "#fwd", "text": "ok" }),
        &mut state,
    )
    .await;
    let got = evaluate_value(&mut state, "real.value").await;
    if resp["success"] != true || got != json!("ok") {
        failures.push(format!("type through a forwarding target: {resp} -> {got}"));
    }

    for selector in ["#plain", "#cv", "#hid", "#dn", "#ine", "#fake"] {
        let resp = execute_command(
            &json!({ "id": "x", "action": "type", "selector": selector, "text": "no" }),
            &mut state,
        )
        .await;
        let got = evaluate_value(&mut state, "real.value").await;
        if resp["success"] == true || resp["code"] != "not_editable" || got != json!("ok") {
            failures.push(format!("text through {selector}: {resp} -> {got}"));
        }
        let resp = execute_command(
            &json!({ "id": "x", "action": "type", "selector": selector, "text": "\n\t" }),
            &mut state,
        )
        .await;
        if resp["success"] != true {
            failures.push(format!("keys through {selector}: {resp}"));
        }
    }
    let keys = evaluate_value(&mut state, "keys.join(',')").await;
    if keys != json!("Enter,Tab,Enter,Tab,Enter,Tab,Enter,Tab,Enter,Tab,Enter,Tab") {
        failures.push(format!("keys reached the focused control: {keys}"));
    }

    let _ = execute_command(&json!({ "id": "z", "action": "close" }), &mut state).await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `fill` and `type --clear` replace the content of an editable region inside a
/// same-origin iframe, using the frame's own document and selection.
#[tokio::test]
#[ignore]
async fn e2e_form_actions_clear_editable_in_same_origin_iframe() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = concat!(
        "data:text/html,<html><body><iframe id='f' srcdoc=\"",
        "<div id='ce' contenteditable>old</div>",
        "<div id='ce2' contenteditable>old</div>\"></iframe></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "3", "action": "frame", "selector": "#f" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let mut failures = Vec::new();
    for (action, selector, id) in [("fill", "#ce", "ce"), ("type", "#ce2", "ce2")] {
        let cmd = if action == "fill" {
            json!({ "id": "x", "action": "fill", "selector": selector, "value": "new" })
        } else {
            json!({ "id": "x", "action": "type", "selector": selector, "text": "new", "clear": true })
        };
        let resp = execute_command(&cmd, &mut state).await;
        let got = evaluate_value(
            &mut state,
            &format!("document.getElementById('{id}').innerText"),
        )
        .await;
        if resp["success"] != true || got != json!("new") {
            failures.push(format!(
                "{action} {selector} in the iframe: {resp} -> {got}"
            ));
        }
    }
    let _ = execute_command(&json!({ "id": "z", "action": "close" }), &mut state).await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An input or textarea inside an editable ancestor is a text control: `fill`
/// and `type` use its value, the editor's own text is left alone, and the
/// read-back reports no false warning.
#[tokio::test]
#[ignore]
async fn e2e_form_actions_text_control_inside_editable_ancestor() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = concat!(
        "data:text/html,<html><body>",
        "<div id='ed' contenteditable>keep<input id='i' value='old'><textarea id='t'>old</textarea></div>",
        "<div id='ce' contenteditable>old</div></body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let mut failures = Vec::new();
    for (id, selector) in [("i", "#i"), ("t", "#t")] {
        for (label, cmd, expected) in [
            (
                "fill",
                json!({ "id": "x", "action": "fill", "selector": selector, "value": "new" }),
                "new",
            ),
            (
                "type --clear",
                json!({ "id": "x", "action": "type", "selector": selector, "text": "again", "clear": true }),
                "again",
            ),
            (
                "type",
                json!({ "id": "x", "action": "type", "selector": selector, "text": "+" }),
                "again+",
            ),
        ] {
            let resp = execute_command(&cmd, &mut state).await;
            let got = evaluate_value(&mut state, &format!("{id}.value")).await;
            if resp["success"] != true
                || got != json!(expected)
                || resp["warning"].as_str().is_some()
            {
                failures.push(format!("{label} {selector}: {resp} -> {got}"));
            }
        }
    }
    let survived = evaluate_value(
        &mut state,
        "JSON.stringify([!!document.getElementById('t'), !!document.getElementById('i'), [...ed.childNodes].filter(n => n.nodeType === 3).map(n => n.data).join('')])",
    )
    .await;
    if survived != json!("[true,true,\"keep\"]") {
        failures.push(format!("editor content changed: {survived}"));
    }
    let resp = execute_command(
        &json!({ "id": "x", "action": "fill", "selector": "#ce", "value": "new" }),
        &mut state,
    )
    .await;
    let got = evaluate_value(&mut state, "ce.innerText").await;
    if resp["success"] != true || got != json!("new") {
        failures.push(format!("fill #ce: {resp} -> {got}"));
    }
    let _ = execute_command(&json!({ "id": "z", "action": "close" }), &mut state).await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
