use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

use crate::native::actions::{execute_command, DaemonState};

use super::super::super::{assert_evaluate, assert_success, get_data, select_values};
use super::super::evaluate_value;

// Regression for #1105: `select` on a custom ARIA combobox (div-based, options
// hidden until opened) must open it and click the matching option, and must
// error (not silently succeed) on a value that does not exist.
#[tokio::test]
#[ignore]
async fn e2e_select_aria_combobox() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<div role="combobox" id="cb" tabindex="0" aria-expanded="false" aria-controls="lb">Choose</div>
<ul role="listbox" id="lb" style="display:none">
<li role="option" data-value="apple">Apple</li>
<li role="option" data-value="banana">Banana</li>
</ul>
<output id="result">none</output>
<select id="native"><option value="">--</option><option value="x">Xylophone</option><option value="y">Yak</option></select>
<script>
var cb=document.getElementById('cb'),lb=document.getElementById('lb'),r=document.getElementById('result');
function setOpen(open){lb.style.display=open?'block':'none';cb.setAttribute('aria-expanded',String(open));}
cb.addEventListener('click',function(){setOpen(lb.style.display==='none');});
lb.querySelectorAll('[role=option]').forEach(function(o){o.addEventListener('click',function(){cb.textContent=o.textContent;r.textContent=o.getAttribute('data-value');setOpen(false);});});
</script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let eval = |id: &'static str, script: &'static str| json!({ "id": id, "action": "evaluate", "script": script });

    let resp = execute_command(
        &json!({ "id": "3", "action": "select", "selector": "#cb", "values": ["Apple"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &eval("4", "document.getElementById('result').textContent"),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "apple");

    // Already-open combobox must not be toggled shut before matching.
    let resp = execute_command(&eval("5", "document.getElementById('cb').click(); document.getElementById('cb').getAttribute('aria-expanded')"), &mut state).await;
    assert_eq!(get_data(&resp)["result"], "true");
    let resp = execute_command(
        &json!({ "id": "6", "action": "select", "selector": "#cb", "values": ["Banana"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &eval("7", "document.getElementById('result').textContent"),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "banana");

    // Unknown option errors; the available options are in data.options, not
    // in the message.
    let resp = execute_command(
        &json!({ "id": "8", "action": "select", "selector": "#cb", "values": ["Dragonfruit"] }),
        &mut state,
    )
    .await;
    assert_eq!(resp.get("success").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(resp["code"], "option_not_found");
    assert!(
        !resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Banana"),
        "page text stays out of the message: {resp}"
    );
    let options = resp["data"]["options"].as_array().expect("data.options");
    let labels: Vec<_> = options.iter().filter_map(|o| o["label"].as_str()).collect();
    assert!(
        labels.contains(&"Banana") && labels.contains(&"Apple"),
        "data.options should list the options: {resp}"
    );

    // Native <select> path is unchanged.
    let resp = execute_command(
        &json!({ "id": "9", "action": "select", "selector": "#native", "values": ["Yak"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &eval("10", "document.getElementById('native').value"),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "y");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

// A combobox whose popup mounts a tick after aria-controls is set must wait for
// that popup, not pick up options from another listbox that is already visible.
#[tokio::test]
#[ignore]
async fn e2e_select_aria_combobox_async_popup() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<ul role="listbox" id="sidebar">
<li role="option" data-value="apple">Apple</li>
<li role="option" data-value="pro">Pro</li>
</ul>
<div role="combobox" id="cb" tabindex="0" aria-expanded="false">Choose</div>
<div id="host"></div>
<output id="result">none</output>
<output id="sidebar-clicks">0</output>
<script>
var cb=document.getElementById('cb'),host=document.getElementById('host'),r=document.getElementById('result'),sc=document.getElementById('sidebar-clicks');
document.querySelectorAll('#sidebar [role=option]').forEach(function(o){o.addEventListener('click',function(){sc.textContent=String(Number(sc.textContent)+1);});});
function close(){host.innerHTML='';cb.setAttribute('aria-expanded','false');}
function open(){
  cb.setAttribute('aria-controls','popup');
  setTimeout(function(){
    host.innerHTML='<ul role="listbox" id="popup"><li role="option" data-value="apple">Apple</li><li role="option" data-value="banana">Banana</li></ul>';
    host.querySelectorAll('[role=option]').forEach(function(o){o.addEventListener('click',function(){r.textContent=o.getAttribute('data-value');close();});});
    cb.setAttribute('aria-expanded','true');
  },0);
}
cb.addEventListener('click',function(){if(cb.getAttribute('aria-expanded')==='true'){close();}else{open();}});
</script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let eval = |id: &'static str, script: &'static str| json!({ "id": id, "action": "evaluate", "script": script });

    let resp = execute_command(
        &json!({ "id": "3", "action": "select", "selector": "#cb", "values": ["Apple"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &eval("4", "document.getElementById('result').textContent"),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "apple");
    let resp = execute_command(
        &eval("5", "document.getElementById('sidebar-clicks').textContent"),
        &mut state,
    )
    .await;
    assert_eq!(
        get_data(&resp)["result"],
        "0",
        "the widget's option must be clicked, not the sidebar's"
    );

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

// An option whose accessible name comes from aria-labelledby must match that
// name, even when its text content also carries an indicator and a description.
#[tokio::test]
#[ignore]
async fn e2e_select_aria_combobox_labelled_option() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<div role="combobox" id="cb" tabindex="0" aria-expanded="true" aria-controls="popup">Choose</div>
<ul role="listbox" id="popup">
<li role="option" data-value="apple">Apple</li>
<li role="option" data-value="car" aria-labelledby="car-label"><span aria-hidden="true">new</span><span id="car-label">Car</span><span class="hint"> compact, +$500</span></li>
</ul>
<output id="result">none</output>
<script>
var r=document.getElementById('result');
document.querySelectorAll('#popup [role=option]').forEach(function(o){o.addEventListener('click',function(){r.textContent=o.getAttribute('data-value');});});
</script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "select", "selector": "#cb", "values": ["Car"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "4", "action": "evaluate", "script": "document.getElementById('result').textContent" }),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "car");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

// A matched option that is aria-disabled must fail the command instead of
// clicking a dead target and reporting success.
#[tokio::test]
#[ignore]
async fn e2e_select_aria_combobox_disabled_option() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<div role="combobox" id="cb" tabindex="0" aria-expanded="true" aria-controls="popup">Choose</div>
<ul role="listbox" id="popup">
<li role="option" data-value="basic">Basic</li>
<li role="option" data-value="pro" aria-disabled="true">Pro</li>
</ul>
<output id="result">none</output>
<script>
var r=document.getElementById('result');
document.querySelectorAll('#popup [role=option]').forEach(function(o){o.addEventListener('click',function(){if(o.getAttribute('aria-disabled')==='true')return;r.textContent=o.getAttribute('data-value');});});
</script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "3", "action": "select", "selector": "#cb", "values": ["Pro"] }),
        &mut state,
    )
    .await;
    assert_eq!(resp["success"], false, "disabled option must fail: {resp}");
    let error = resp["error"].as_str().unwrap_or_default().to_string();
    assert!(
        error.contains("disabled"),
        "error should name the disabled option: {error}"
    );
    let resp = execute_command(
        &json!({ "id": "4", "action": "evaluate", "script": "document.getElementById('result').textContent" }),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "none");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

// Selecting an option that is already selected in a multi-select listbox is a
// no-op; the click toggles, so without the guard the option would be cleared.
#[tokio::test]
#[ignore]
async fn e2e_select_aria_listbox_multiselect() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let html = r#"<ul role="listbox" id="multi" aria-multiselectable="true">
<li role="option" data-value="apple" aria-selected="true">Apple</li>
<li role="option" data-value="banana" aria-selected="false">Banana</li>
</ul>
<output id="state"></output>
<script>
var s=document.getElementById('state'),options=document.querySelectorAll('#multi [role=option]');
function render(){s.textContent=Array.prototype.map.call(options,function(o){return o.getAttribute('data-value')+'='+o.getAttribute('aria-selected');}).join(',');}
options.forEach(function(o){o.addEventListener('click',function(){o.setAttribute('aria-selected',o.getAttribute('aria-selected')==='true'?'false':'true');render();});});
render();
</script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": url }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let eval = |id: &'static str, script: &'static str| json!({ "id": id, "action": "evaluate", "script": script });

    let resp = execute_command(
        &json!({ "id": "3", "action": "select", "selector": "#multi", "values": ["Apple"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &eval("4", "document.getElementById('state').textContent"),
        &mut state,
    )
    .await;
    assert_eq!(
        get_data(&resp)["result"],
        "apple=true,banana=false",
        "an already selected option must stay selected"
    );

    // Selecting a different option still toggles it on.
    let resp = execute_command(
        &json!({ "id": "5", "action": "select", "selector": "#multi", "values": ["Banana"] }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &eval("6", "document.getElementById('state').textContent"),
        &mut state,
    )
    .await;
    assert_eq!(get_data(&resp)["result"], "apple=true,banana=true");

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

#[tokio::test]
#[ignore]
async fn e2e_select_option_label_override_names() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<html><body></body></html>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let script = r#"(() => {
        const select = document.createElement('select');
        select.id = 'label-overrides';
        for (const [value, label, text] of [
            ['initial', 'Initial', 'Initial'],
            ['target', 'Capital\u00A0Federal', 'Target source'],
            ['decoy', 'Other Province', 'Capital\u00A0\u00A0Federal'],
            ['hidden', 'Visible Province', 'Hidden\u00A0Only'],
            ['plain', null, 'Plain\u00A0Text']
        ]) {
            const option = document.createElement('option');
            option.value = value;
            if (label !== null) option.label = label;
            option.textContent = text;
            select.appendChild(option);
        }
        select.value = 'initial';
        select.dataset.changes = '0';
        select.addEventListener('change', () => select.dataset.changes++);
        document.body.appendChild(select);
        const multi = select.cloneNode(true);
        multi.id = 'label-overrides-multi';
        multi.multiple = true;
        multi.value = 'initial';
        multi.addEventListener('change', () => multi.dataset.changes++);
        document.body.appendChild(multi);
    })()"#;
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": script }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let snapshot = execute_command(&json!({ "id": "4", "action": "snapshot" }), &mut state).await;
    let mut results = Vec::new();
    for (selector, values, expected_values, changes, success) in [
        (
            "#label-overrides",
            vec!["Capital Federal"],
            vec!["target"],
            "1",
            true,
        ),
        (
            "#label-overrides",
            vec!["Hidden Only"],
            vec!["target"],
            "1",
            false,
        ),
        ("#label-overrides", vec!["decoy"], vec!["decoy"], "2", true),
        (
            "#label-overrides",
            vec!["Capital\u{00A0}Federal"],
            vec!["target"],
            "3",
            true,
        ),
        // An option's hidden text is not its label once a label override is set.
        (
            "#label-overrides",
            vec!["Hidden\u{00A0}Only"],
            vec!["target"],
            "3",
            false,
        ),
        (
            "#label-overrides",
            vec!["Plain Text"],
            vec!["plain"],
            "4",
            true,
        ),
        (
            "#label-overrides-multi",
            vec!["target", "Hidden Only"],
            vec!["initial"],
            "0",
            false,
        ),
    ] {
        let selection = select_values(&mut state, "select", selector, &values).await;
        let script = format!(
            "(() => {{ const select = document.querySelector('{}'); return {{ values: [...select.selectedOptions].map(option => option.value), changes: select.dataset.changes }}; }})()",
            selector
        );
        let actual = execute_command(
            &json!({ "id": "state", "action": "evaluate", "script": script }),
            &mut state,
        )
        .await;
        results.push((selection, actual, expected_values, changes, success));
    }
    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
    assert_success(&snapshot);
    let snapshot = get_data(&snapshot)["snapshot"].as_str().unwrap();
    assert!(snapshot.contains("option \"Capital Federal\""));
    assert!(snapshot.contains("option \"Other Province\""));
    assert!(!snapshot.contains("option \"Hidden Only\""));
    for (selection, actual, expected_values, changes, success) in results {
        assert_eq!(selection["success"], success, "{selection}");
        if !success {
            assert!(selection["error"]
                .as_str()
                .unwrap()
                .contains("No option matched"));
        }
        assert_success(&actual);
        assert_eq!(
            get_data(&actual)["result"],
            json!({ "values": expected_values, "changes": changes })
        );
    }
}

#[tokio::test]
#[ignore]
async fn e2e_select_option_normalized_names() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": "data:text/html,<html><body></body></html>" }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let script = r#"(() => {
        const add = (select, value, label, selected = false) => {
            const option = document.createElement('option');
            option.value = value;
            option.textContent = label;
            option.selected = selected;
            select.appendChild(option);
        };
        const province = document.createElement('select');
        province.id = 'province';
        add(province, '', 'Provincia');
        add(province, 'B', 'Buenos\u00A0Aires', true);
        add(province, 'C', 'Capital\u00A0Federal');
        add(province, 'Z', 'Zero\u200BWidth');
        province.dataset.changes = '0';
        province.addEventListener('change', () => province.dataset.changes++);
        document.body.appendChild(province);

        const collision = document.createElement('select');
        collision.id = 'collision';
        add(collision, 'ascii', 'Alpha Beta', true);
        add(collision, 'nbsp', 'Alpha\u00A0Beta');
        document.body.appendChild(collision);

        const cases = document.createElement('select');
        cases.id = 'cases';
        add(cases, 'US', 'Upper');
        add(cases, 'us', 'Lower');
        document.body.appendChild(cases);

        const multi = document.createElement('select');
        multi.id = 'multi';
        multi.multiple = true;
        add(multi, 'a', 'One\u00A0A');
        add(multi, 'b', 'Two B');
        document.body.appendChild(multi);
    })()"#;
    let resp = execute_command(
        &json!({ "id": "3", "action": "evaluate", "script": script }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let resp = execute_command(&json!({ "id": "4", "action": "snapshot" }), &mut state).await;
    assert_success(&resp);
    let snapshot = get_data(&resp)["snapshot"].as_str().unwrap();
    assert!(snapshot.contains("option \"Capital Federal\""));
    assert!(!snapshot.contains("CapitalFederal"));
    assert!(snapshot.contains("option \"ZeroWidth\""));

    let resp = select_values(&mut state, "5", "#province", &["Capital Federal"]).await;
    assert_success(&resp);
    assert_evaluate(
        &mut state,
        "6",
        "({ value: province.value, changes: province.dataset.changes })",
        json!({ "value": "C", "changes": "1" }),
    )
    .await;

    let resp = select_values(&mut state, "7", "#province", &["missing"]).await;
    assert_eq!(resp["success"], false);
    assert_evaluate(
        &mut state,
        "8",
        "({ value: province.value, changes: province.dataset.changes })",
        json!({ "value": "C", "changes": "1" }),
    )
    .await;

    let resp = select_values(&mut state, "9", "#collision", &["Alpha Beta"]).await;
    assert_success(&resp);
    assert_evaluate(&mut state, "10", "collision.value", json!("ascii")).await;

    let resp = select_values(&mut state, "11", "#collision", &["Alpha  Beta"]).await;
    assert_eq!(resp["success"], false);
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("Multiple options matched"));
    assert_evaluate(&mut state, "12", "collision.value", json!("ascii")).await;

    let resp = select_values(&mut state, "13", "#cases", &["us"]).await;
    assert_success(&resp);
    assert_evaluate(&mut state, "14", "cases.value", json!("us")).await;

    let resp = select_values(&mut state, "15", "#multi", &["One A", "b"]).await;
    assert_success(&resp);
    assert_evaluate(
        &mut state,
        "16",
        "[...multi.selectedOptions].map(option => option.value)",
        json!(["a", "b"]),
    )
    .await;

    let resp = select_values(&mut state, "17", "#multi", &["a", "missing"]).await;
    assert_eq!(resp["success"], false);
    assert_evaluate(
        &mut state,
        "18",
        "[...multi.selectedOptions].map(option => option.value)",
        json!(["a", "b"]),
    )
    .await;

    let resp = select_values(&mut state, "19", "#province", &["ZeroWidth"]).await;
    assert_success(&resp);
    assert_evaluate(&mut state, "20", "province.value", json!("Z")).await;

    let resp = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
    assert_success(&resp);
}

/// A multiselect locator miss must surface the anchored "No element found"
/// guidance, not a raw "Evaluation error: ...". Guards the handler wiring end to
/// end: a unit test of the mapping alone stays green if the handler stops routing
/// misses through it. Force-red: drop the sentinel miss handling in
/// handle_multiselect and this assertion fails on the raw evaluate error.
#[tokio::test]
#[ignore]
async fn e2e_multiselect_miss_surfaces_anchored_error() {
    let mut state = DaemonState::new();

    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    // about:blank has no #picker, so the selector misses.
    let resp = execute_command(
        &json!({ "id": "2", "action": "multiselect", "selector": "#picker", "values": ["a"] }),
        &mut state,
    )
    .await;
    assert_eq!(
        resp.get("success").and_then(|v| v.as_bool()),
        Some(false),
        "multiselect on a missing selector should error: {}",
        serde_json::to_string_pretty(&resp).unwrap_or_default()
    );
    let err = resp.get("error").and_then(|v| v.as_str()).unwrap_or("");
    // Assert the full anchored shape, not just the guidance suffix: the miss must
    // carry "No element found", retain the "#picker" selector detail, and end with
    // the locator-miss guidance. A generic suffix-only check would pass even if the
    // detail were dropped or a different classifier produced the guidance.
    assert!(
        err.starts_with("No element found") && err.contains("#picker"),
        "miss should keep the anchored shape and selector detail, got: {err}"
    );
    assert!(
        err.contains("Verify the selector, role, or name is correct"),
        "miss should surface the anchored locator-miss guidance, got: {err}"
    );

    let _ = execute_command(&json!({ "id": "99", "action": "close" }), &mut state).await;
}

/// An empty value list matches nothing, so the selection stays as it was.
#[tokio::test]
#[ignore]
async fn e2e_select_with_no_values_changes_nothing() {
    let mut state = DaemonState::new();
    let resp = execute_command(
        &json!({ "id": "1", "action": "launch", "headless": true }),
        &mut state,
    )
    .await;
    assert_success(&resp);
    let html = concat!(
        "data:text/html,<html><body>",
        "<select id='s'><option value='a'>A</option><option value='b' selected>B</option></select>",
        "<div id='lb' role='listbox'><div role='option' aria-selected='true'>One</div><div role='option'>Two</div></div>",
        "</body></html>"
    );
    let resp = execute_command(
        &json!({ "id": "2", "action": "navigate", "url": html }),
        &mut state,
    )
    .await;
    assert_success(&resp);

    let mut failures = Vec::new();
    for selector in ["#s", "#lb"] {
        let resp = execute_command(
            &json!({ "id": "x", "action": "select", "selector": selector, "values": [] }),
            &mut state,
        )
        .await;
        if resp["success"] == true {
            failures.push(format!("{selector}: empty values succeeded: {resp}"));
        }
    }
    let native = evaluate_value(&mut state, "document.getElementById('s').value").await;
    if native != json!("b") {
        failures.push(format!("native selection changed: {native}"));
    }
    let listbox = evaluate_value(
        &mut state,
        "document.querySelector('#lb [aria-selected=\"true\"]')?.textContent ?? null",
    )
    .await;
    if listbox != json!("One") {
        failures.push(format!("listbox selection changed: {listbox}"));
    }

    let _ = execute_command(&json!({ "id": "z", "action": "close" }), &mut state).await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
