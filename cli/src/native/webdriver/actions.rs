//! Core agent actions on a W3C WebDriver Classic session.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use base64::Engine;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};
use url::Url;

use super::appium::AppiumManager;
use super::backend::{
    is_stale, pointer_move, whole, ClassicPinState, ElementHandle, WebDriverSession,
};
use super::client::ELEMENT_KEY;
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::bidi::input;
use crate::native::browser::{format_tab_id, TabRef};
use crate::native::command_spec;
use crate::native::cookies::Cookie;
use crate::native::diff;
use crate::native::element::{self, parse_ref, RefMap};
use crate::native::forms;
use crate::native::interaction;
use crate::native::page::Page;
use crate::native::page_commands;
use crate::native::pointer::{ClickPlan, MouseButton};
use crate::native::screenshot::{self, screenshot_options};
use crate::native::state as saved_state;

const TAB_GONE: &str =
    "tab_gone: the pinned tab was closed; run tab_new or tab_switch to select another tab";

/// Runs one action against the WebDriver session in `state`.
pub async fn execute(action: &str, cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let skips_pin = matches!(
        action,
        "tab_list" | "tab_new" | "tab_switch" | "window_new" | "close"
    );
    let skips_frames = skips_pin || matches!(action, "tab_close" | "dialog");
    let pinned = state.pin_tab || state.settings.pin_tab();
    if let Some(wb) = state.webdriver.as_mut() {
        if !pinned {
            wb.set_pin_off();
        } else if !skips_pin {
            enforce_pin(wb).await?;
        }
        if !skips_frames {
            wb.ensure_active_frames().await?;
        }
    }
    if let Some(command) = command_spec::shared(action) {
        return page_commands::run(command, cmd, state).await;
    }
    match action {
        "navigate" => navigate(cmd, state).await,
        "content" => content(state).await,
        "evaluate" => evaluate(cmd, state).await,
        "snapshot" => snapshot(cmd, state).await,
        "screenshot" => screenshot(cmd, state).await,
        "click" => click(cmd, state, 1).await,
        "dblclick" => click(cmd, state, 2).await,
        "fill" => fill(cmd, state).await,
        "hover" => hover(cmd, state).await,
        "back" => history(state, -1).await,
        "forward" => history(state, 1).await,
        "reload" => reload(state).await,
        "cookies_get" => cookies_get(cmd, state).await,
        "cookies_set" => cookies_set(cmd, state).await,
        "cookies_clear" => cookies_clear(state).await,
        "type" => type_text(cmd, state).await,
        "press" => press(cmd, state).await,
        "keydown" => key_event(cmd, state, "keyDown").await,
        "keyup" => key_event(cmd, state, "keyUp").await,
        "keyboard" => keyboard(cmd, state).await,
        "inserttext" => insert_text(cmd, state).await,
        "select" => select(cmd, state, false).await,
        "multiselect" => select(cmd, state, true).await,
        "check" => set_checked(cmd, state, true).await,
        "uncheck" => set_checked(cmd, state, false).await,
        "scroll" => scroll(cmd, state).await,
        "mouse" => mouse(cmd, state).await,
        "mousemove" => mousemove(cmd, state).await,
        "mousedown" => mouse_button_event(cmd, state, true).await,
        "mouseup" => mouse_button_event(cmd, state, false).await,
        "wheel" => wheel(cmd, state).await,
        "drag" => drag(cmd, state).await,
        "tap" => tap(cmd, state).await,
        "swipe" => swipe(cmd, state).await,
        "upload" => upload(cmd, state).await,
        "tab_list" => tab_list(state).await,
        "tab_new" => tab_new(cmd, state).await,
        "tab_switch" => tab_switch(cmd, state).await,
        "tab_close" => tab_close(cmd, state).await,
        "window_new" => window_new(cmd, state).await,
        "bringtofront" => bring_to_front(state).await,
        "frame" => frame(cmd, state).await,
        "mainframe" => main_frame(state).await,
        "viewport" => viewport(cmd, state).await,
        "dialog" => dialog(cmd, state).await,
        "setcontent" => set_content(cmd, state).await,
        "addscript" => add_asset(cmd, state, "script").await,
        "addstyle" => add_asset(cmd, state, "style").await,
        "pdf" => pdf(cmd, state).await,
        "diff_snapshot" => diff_snapshot(cmd, state).await,
        "diff_url" => diff_url(cmd, state).await,
        "diff_screenshot" => diff_screenshot(cmd, state).await,
        "state_save" => state_save(cmd, state).await,
        "state_load" => state_load(cmd, state).await,
        _ => Err(format!(
            "`{}` is not supported on the WebDriver backend",
            action
        )),
    }
}

fn session(state: &DaemonState) -> Result<&WebDriverSession, String> {
    state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())
}

fn finish_after_restore<T>(
    result: Result<T, String>,
    restored: Result<(), String>,
) -> Result<T, String> {
    match (result, restored) {
        (result, Ok(())) => result,
        (Ok(_), Err(restore)) => Err(restore),
        (Err(error), Err(restore)) => Err(format!(
            "{error} (also failed to restore browser context: {restore})"
        )),
    }
}

fn selector(cmd: &Value) -> Result<&str, String> {
    cmd.get("selector")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing 'selector' parameter".to_string())
}

fn arg<'a>(cmd: &'a Value, key: &str) -> Result<&'a str, String> {
    cmd.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing '{key}' parameter"))
}

/// Wraps a `function() {}` source so it runs with the element as `this` and `arguments[0]`.
fn call_fn(source: &str, extra_args: usize) -> String {
    let mut script = format!("return ({source}).call(arguments[0]");
    for index in 1..=extra_args {
        script.push_str(&format!(", arguments[{index}]"));
    }
    script.push_str(");");
    script
}

/// Calls the `function() {}` source `function` with `target` as `this` and `args` as its arguments.
pub(crate) async fn call_on(
    wb: &mut WebDriverSession,
    refs: &RefMap,
    target: &str,
    function: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    let script = call_fn(function, args.len());
    wb.call_on_element(refs, target, &script, args).await
}

/// Evaluates `expression` in the top-level document, then returns to the caller's frame chain.
pub(crate) async fn eval_top(wb: &mut WebDriverSession, expression: &str) -> Result<Value, String> {
    if wb.active_frames.is_empty() {
        return wb.evaluate(expression).await;
    }
    WebDriverSession::enter(wb.client(), &[]).await?;
    let result = wb.evaluate(expression).await;
    finish_after_restore(result, wb.restore_active_frames().await)
}

fn pointer_source(kind: &str, actions: Vec<Value>) -> Value {
    json!([{
        "type": "pointer",
        "id": kind,
        "parameters": { "pointerType": kind },
        "actions": actions,
    }])
}

fn move_to(x: f64, y: f64) -> Result<Value, String> {
    pointer_move(x, y, json!("viewport"), 0)
}

fn mouse_button_number(button: &str) -> u8 {
    match button {
        "right" => 2,
        "middle" => 1,
        "back" => 3,
        "forward" => 4,
        _ => 0,
    }
}

async fn navigate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = arg(cmd, "url")?;

    state.ensure_navigation_allowed(url).await?;

    state.webmcp.clear_invocations();
    state.ref_map.invalidate_all_documents();
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    capture_current_document_bounded(wb).await;
    wb.navigate(url).await?;
    wb.clear_frames();
    let new_url = wb.get_url().await.unwrap_or_else(|_| url.to_string());
    let title = wb.get_title().await.unwrap_or_default();
    state.active_frame_id = None;
    Ok(json!({ "url": new_url, "title": title }))
}

async fn content(state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let html = wb.get_content().await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "html": html, "origin": url }))
}

async fn evaluate(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let script = arg(cmd, "script")?;
    let wb = session(state)?;
    let result = wb.evaluate(script).await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "result": result, "origin": url }))
}

async fn snapshot_tab_key(wb: &WebDriverSession) -> Result<String, String> {
    let sid = wb.session_key()?;
    let handle = active_handle(wb).await?;
    Ok(format!("{sid}:{handle}"))
}

async fn snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let options = chrome::snapshot_options(cmd);
    let previous_refs = state.ref_map.ref_ids();
    let mut staged = state.ref_map.for_snapshot();
    let (output, url, session_id) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let (output, url) = wb.snapshot(&options, &mut staged).await?;
        let session_id = snapshot_tab_key(wb).await?;
        (output, url, session_id)
    };
    state.ref_map = staged;
    chrome::snapshot_response(cmd, state, session_id, &options, previous_refs, output, url)
}

async fn screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let annotate = cmd
        .get("annotate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let if_changed = cmd
        .get("ifChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let threshold = cmd.get("threshold").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let signature = format!(
        "selector={:?};fullPage={};annotate={}",
        cmd.get("selector").and_then(|v| v.as_str()),
        cmd.get("fullPage")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        annotate
    );

    let mut options = screenshot_options(cmd)?;
    let format_warning = options.format_warning.take();

    if annotate {
        return Err(
            "Annotated screenshots are not yet implemented on the WebDriver backend".to_string(),
        );
    }
    if options.full_page {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }

    // Leave `path` unset when the caller named no file: `save_screenshot` then
    // resolves `--screenshot-dir`/`AGENT_BROWSER_SCREENSHOT_DIR` or the shared
    // default directory, instead of a POSIX-only temp path.
    let mut base64 = match options.selector.as_deref() {
        Some(selector) => {
            let wb = state
                .webdriver
                .as_mut()
                .ok_or_else(|| "Browser not launched".to_string())?;
            wb.element_screenshot(&state.ref_map, selector).await?
        }
        None => session(state)?.screenshot().await?,
    };
    if options.format == "jpeg" {
        base64 = screenshot::png_screenshot_base64_to_jpeg(&base64, options.quality)?;
    }

    let result = screenshot::ScreenshotResult {
        base64,
        annotations: Vec::new(),
    };
    let mut response = if if_changed {
        // Key the baseline per tab, like the other backends, so two tabs never
        // share one delta state.
        let session_id = snapshot_tab_key(session(state)?).await?;
        chrome::observe_screenshot(
            state,
            session_id,
            signature,
            &result.base64,
            threshold,
            &options,
        )?
    } else {
        json!({ "path": screenshot::save_screenshot(&result.base64, &options)? })
    };
    if !result.annotations.is_empty() {
        response["annotations"] = serde_json::to_value(&result.annotations)
            .map_err(|e| format!("Failed to serialize annotations: {}", e))?;
    }
    if let Some(warning) = format_warning {
        state.push_action_warning(&warning);
    }
    Ok(response)
}

async fn click(cmd: &Value, state: &mut DaemonState, default_count: u8) -> Result<Value, String> {
    let plan = ClickPlan::from_command(cmd, default_count)?;
    let sel = selector(cmd)?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    match plan {
        ClickPlan::Pointer(spec) if spec.button == MouseButton::Left && spec.modifiers.mask() == 0 => {
            wb.click_count(ref_map, sel, spec.count).await?;
            Ok(json!({ "clicked": sel }))
        }
        ClickPlan::Pointer(_) => Err(
            "The Safari and iOS backends only support a plain left click; --button and --modifiers need a Chrome session"
                .to_string(),
        ),
        ClickPlan::NewTab => Err(
            "The Safari and iOS backends cannot open a tab from a click; use `tab new <url>`"
                .to_string(),
        ),
    }
}

async fn fill(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let value = arg(cmd, "value")?;
    let ref_map = &state.ref_map;
    state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?
        .fill(ref_map, sel, value)
        .await?;
    Ok(json!({ "filled": sel }))
}

async fn hover(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let ref_map = &state.ref_map;
    state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?
        .hover(ref_map, sel)
        .await?;
    Ok(json!({ "hovered": sel }))
}

async fn history(state: &mut DaemonState, delta: i64) -> Result<Value, String> {
    let url = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        capture_current_document_bounded(wb).await;
        if delta < 0 {
            wb.back().await?;
        } else {
            wb.forward().await?;
        }
        sleep(Duration::from_millis(500)).await;
        let url = wb.get_url().await.unwrap_or_default();
        wb.clear_frames();
        url
    };
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    Ok(json!({ "url": url, "refsValid": false }))
}

async fn reload(state: &mut DaemonState) -> Result<Value, String> {
    let url = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        capture_current_document_bounded(wb).await;
        wb.reload().await?;
        sleep(Duration::from_millis(1000)).await;
        let url = wb.get_url().await.unwrap_or_default();
        wb.clear_frames();
        url
    };
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    Ok(json!({ "url": url }))
}

async fn type_text(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let text = arg(cmd, "text")?;
    let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let delay = cmd.get("delay").and_then(Value::as_u64);
    {
        let ref_map = &state.ref_map;
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.type_to(ref_map, sel, text, delay, clear).await?;
    }
    Ok(json!({ "typed": text }))
}

async fn press(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let key = arg(cmd, "key")?;
    session(state)?
        .run_actions(input::key_chord_actions(key))
        .await?;
    Ok(json!({ "pressed": key }))
}

async fn key_event(cmd: &Value, state: &DaemonState, event_type: &str) -> Result<Value, String> {
    let key = arg(cmd, "key")?;
    session(state)?
        .run_actions(input::key_event_actions(event_type, key))
        .await?;
    let key_name = if event_type == "keyUp" {
        "keyup"
    } else {
        "keydown"
    };
    Ok(json!({ key_name: key }))
}

async fn keyboard(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    match cmd.get("subaction").and_then(Value::as_str) {
        Some("type") => {
            let text = arg(cmd, "text")?;
            session(state)?
                .run_actions(input::key_text_actions(text))
                .await?;
            Ok(json!({ "typed": text }))
        }
        Some("insertText") => insert_text(cmd, state).await,
        _ => {
            let event_type = cmd
                .get("eventType")
                .and_then(Value::as_str)
                .unwrap_or("keyDown");
            let key = input::key_from_raw(&chrome::raw_key(cmd))?;
            session(state)?
                .run_actions(input::key_event_actions(event_type, &key))
                .await?;
            Ok(json!({ "dispatched": event_type }))
        }
    }
}

async fn insert_text(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let text = arg(cmd, "text")?;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let result = wb.insert_text(text).await?;
    if let Some(error) = result["error"].as_str() {
        return Err(error.to_string());
    }
    Ok(json!({ "inserted": true }))
}

/// Selects values in a native select, reporting the same failure kinds as the shared form code.
fn select_script() -> &'static str {
    r#"return (() => {
    const el = arguments[0];
    const vals = arguments[1] || [];
    const by = arguments[2];
    if (!(el && el.options)) return { ok: false, kind: 'not_select' };
    if (el.matches(':disabled')) return { ok: false, kind: 'select_disabled' };
    if (vals.length > 1 && !el.multiple) return { ok: false, kind: 'not_multiple' };
    const options = Array.from(el.options);
    const normalize = (value) => String(value ?? '')
        .replace(/[\u200B\u200C\u200D\u2060\uFEFF]/g, '')
        .replace(/\s+/g, ' ')
        .trim();
    const labelOf = (o) => (o.label || '').trim();
    const disabledOf = (o) => o.disabled || !!o.closest('optgroup[disabled]');
    const distinct = (found) => new Set(found.map((o) => o.value)).size;
    const resolve = (value) => {
        const byLabel = by === 'value' ? [] : options.filter((o) => value === labelOf(o));
        const byValue = by === 'label' ? [] : options.filter((o) => value === o.value);
        const all = byLabel.concat(byValue.filter((o) => !byLabel.includes(o)));
        if (all.length) return distinct(all) === 1 ? { found: all } : { found: all, ambiguous: true };
        if (by === 'value') return { found: [] };
        const wanted = normalize(value);
        const byNorm = options.filter((o) => normalize(o.label) === wanted);
        if (byNorm.length) return distinct(byNorm) === 1 ? { found: byNorm } : { found: byNorm, ambiguous: true };
        return { found: [] };
    };
    const wanted = new Set();
    for (const value of vals) {
        const r = resolve(value);
        if (r.found.length === 0) {
            return { ok: false, kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: normalize(o.label) })) };
        }
        if (r.ambiguous) {
            const seen = new Set();
            const candidates = r.found.filter((o) => !seen.has(o.value) && seen.add(o.value));
            return { ok: false, kind: 'ambiguous_select', n: candidates.length, value: vals.indexOf(value) };
        }
        for (const opt of r.found) wanted.add(opt);
    }
    if (wanted.size === 0) {
        return { ok: false, kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: normalize(o.label) })) };
    }
    for (const opt of wanted) {
        if (disabledOf(opt)) return { ok: false, kind: 'option_disabled' };
    }
    for (const opt of options) opt.selected = wanted.has(opt);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return { ok: true, matched: wanted.size, selected: Array.from(el.selectedOptions).map((o) => o.value) };
})();"#
}

async fn select(cmd: &Value, state: &mut DaemonState, multiple: bool) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let values = chrome::select_values(cmd);
    let by = chrome::select_by(cmd)?;
    let ref_map = &state.ref_map;
    let value = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?
        .call_on_element(
            ref_map,
            sel,
            select_script(),
            vec![json!(&values), json!(by)],
        )
        .await?;
    if let Some((code, message)) = forms::select_failure(&value, &values, by) {
        let message = match code {
            Some(code) => forms::form_error(code, message),
            None => message,
        };
        return chrome::select_response(
            state,
            Vec::new(),
            Err(forms::SelectError {
                message,
                options: forms::available_options(&value),
            }),
        );
    }
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("The select did not apply the requested values".to_string());
    }
    if multiple {
        Ok(json!({ "selected": value.get("selected").cloned().unwrap_or_else(|| json!([])) }))
    } else {
        Ok(json!({ "selected": values }))
    }
}

/// Returns the checked state of a checkable control, or null for any other element.
fn checked_control_script() -> String {
    let read = element::ELEMENT_CHECKED_JS;
    format!(
        r#"const el = arguments[0];
        if (!el.matches('input[type=checkbox], input[type=radio], [role=checkbox], [role=radio], [role=switch]')) return null;
        return ({read}).call(el);"#
    )
}

async fn set_checked(cmd: &Value, state: &mut DaemonState, want: bool) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handle = wb.element_handle(ref_map, sel).await?;
    let script = checked_control_script();
    let checked = wb
        .check_on_element(&handle, &script, vec![])
        .await?
        .as_bool()
        .ok_or_else(|| {
            forms::form_error(
                "not_checkable",
                format!("{sel} is not a checkbox, radio, or switch"),
            )
        })?;
    if checked != want {
        wb.click_handle(&handle, sel, 1).await?;
        if wb
            .check_on_element(&handle, &script, vec![])
            .await?
            .as_bool()
            != Some(want)
        {
            let (verb, state_name) = if want {
                ("check", "checked")
            } else {
                ("uncheck", "unchecked")
            };
            return Err(format!(
                "Could not {verb} {sel}: the element does not report a {state_name} state after clicking"
            ));
        }
    }
    let key = if want { "checked" } else { "unchecked" };
    Ok(json!({ key: sel }))
}

async fn scroll(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let (delta_x, delta_y) = interaction::scroll_delta(cmd);
    let smooth = state.settings.smooth_scrolling();
    let target = cmd
        .get("selector")
        .and_then(Value::as_str)
        .map(String::from);
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let outcome = if let Some(sel) = target.as_deref() {
        let handle = wb.element_handle(ref_map, sel).await?;
        let script = format!(
            "try {{ return ({}).apply(arguments[0], Array.prototype.slice.call(arguments, 1)); }} \
             catch (e) {{ return {{ scrolled: false, x: 0, y: 0 }}; }}",
            interaction::SCROLL_BY_JS
        );
        let value = wb
            .check_on_element(
                &handle,
                &script,
                vec![json!(delta_x), json!(delta_y), json!(smooth)],
            )
            .await?;
        interaction::ScrollOutcome::from_page_value(&value)
    } else {
        let script = format!(
            "try {{ return {}; }} catch (e) {{ return {{ scrolled: false, x: 0, y: 0 }}; }}",
            interaction::page_scroll_js(delta_x, delta_y, smooth)
        );
        let value = wb.client().execute_script(&script, vec![]).await?;
        interaction::ScrollOutcome::from_page_value(&value)
    };
    Ok(json!({
        "scrolled": outcome.scrolled,
        "x": outcome.x,
        "y": outcome.y,
    }))
}

async fn mouse(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let event_type = cmd
        .get("eventType")
        .and_then(Value::as_str)
        .unwrap_or("mouseMoved");
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("none");
    let (x, y) = (whole(x)? as f64, whole(y)? as f64);
    let mut steps = vec![move_to(x, y)?];
    match event_type {
        "mousePressed" => {
            steps.push(json!({ "type": "pointerDown", "button": mouse_button_number(button) }))
        }
        "mouseReleased" => {
            steps.push(json!({ "type": "pointerUp", "button": mouse_button_number(button) }))
        }
        _ => {}
    }
    session(state)?
        .run_actions(pointer_source("mouse", steps))
        .await?;
    state.mouse_state.x = x;
    state.mouse_state.y = y;
    Ok(json!({ "dispatched": event_type }))
}

async fn mousemove(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let (x, y) = (whole(x)? as f64, whole(y)? as f64);
    let options = chrome::PointerMoveOptions::from_cmd(cmd, state);
    let steps =
        chrome::plan_pointer_move((state.mouse_state.x, state.mouse_state.y), (x, y), &options);
    let actions = steps
        .into_iter()
        .map(|(x, y, duration)| pointer_move(x, y, json!("viewport"), duration))
        .collect::<Result<Vec<_>, String>>()?;
    session(state)?
        .run_actions(pointer_source("mouse", actions))
        .await?;
    state.mouse_state.x = x;
    state.mouse_state.y = y;
    Ok(json!({ "moved": true, "x": x, "y": y }))
}

async fn mouse_button_event(
    cmd: &Value,
    state: &mut DaemonState,
    pressed: bool,
) -> Result<Value, String> {
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("left");
    let (x, y) = (state.mouse_state.x, state.mouse_state.y);
    let action = if pressed {
        json!({ "type": "pointerDown", "button": mouse_button_number(button) })
    } else {
        json!({ "type": "pointerUp", "button": mouse_button_number(button) })
    };
    session(state)?
        .run_actions(pointer_source("mouse", vec![move_to(x, y)?, action]))
        .await?;
    let key = if pressed { "pressed" } else { "released" };
    Ok(json!({ key: true }))
}

async fn wheel(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    if session(state)?.is_ios_appium() {
        return Err(
            "`wheel` is not supported on iOS Appium sessions; use `scroll` or `swipe`".to_string(),
        );
    }
    let delta_x = cmd.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0);
    let delta_y = cmd.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0);
    let x = cmd
        .get("x")
        .and_then(Value::as_f64)
        .unwrap_or(state.mouse_state.x);
    let y = cmd
        .get("y")
        .and_then(Value::as_f64)
        .unwrap_or(state.mouse_state.y);
    let wheel_x = whole(x)?;
    let wheel_y = whole(y)?;
    let scroll_by_x = whole(delta_x)?;
    let scroll_by_y = whole(delta_y)?;
    let step = json!({
        "type": "scroll",
        "x": wheel_x,
        "y": wheel_y,
        "deltaX": scroll_by_x,
        "deltaY": scroll_by_y,
        "origin": "viewport",
    });
    let actions = json!([{ "type": "wheel", "id": "wheel", "actions": [step] }]);
    session(state)?.run_actions(actions).await?;
    Ok(json!({ "scrolled": true, "deltaX": delta_x, "deltaY": delta_y }))
}

/// The press, ten interpolated moves and the release that carry a drag between two top-level
/// points.
fn drag_steps(from: (f64, f64), to: (f64, f64)) -> Result<Vec<Value>, String> {
    let mut steps = vec![
        move_to(from.0, from.1)?,
        json!({ "type": "pointerDown", "button": 0 }),
    ];
    for index in 1..=10 {
        let share = f64::from(index) / 10.0;
        steps.push(move_to(
            from.0 + (to.0 - from.0) * share,
            from.1 + (to.1 - from.1) * share,
        )?);
    }
    steps.push(json!({ "type": "pointerUp", "button": 0 }));
    Ok(steps)
}

/// Measures both endpoints without scrolling after both have been brought into view.
async fn cross_frame_drag_points(
    wb: &WebDriverSession,
    source: &ElementHandle,
    target: &ElementHandle,
) -> Result<((f64, f64), (f64, f64)), String> {
    let source_scrolled = wb.top_level_point(source).await?;
    let target_scrolled = wb.top_level_point(target).await?;
    let source_now = wb.visible_top_level_point(source).await?;
    let target_now = wb.visible_top_level_point(target).await?;
    if source_now != source_scrolled || target_now != target_scrolled {
        return Err(
            "The drag source and target moved before a stable viewport could be verified"
                .to_string(),
        );
    }
    Ok((source_now, target_now))
}

async fn drag(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let source = arg(cmd, "source")?;
    let target = arg(cmd, "target")?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let source_handle = wb.element_handle(ref_map, source).await?;
    let target_handle = wb.element_handle(ref_map, target).await?;
    if source_handle.frames == target_handle.frames {
        let steps = vec![
            pointer_move(0.0, 0.0, json!({ ELEMENT_KEY: source_handle.id }), 0)?,
            json!({ "type": "pointerDown", "button": 0 }),
            pointer_move(0.0, 0.0, json!({ ELEMENT_KEY: target_handle.id }), 250)?,
            json!({ "type": "pointerUp", "button": 0 }),
        ];
        wb.run_actions_in(&source_handle.frames, pointer_source("mouse", steps))
            .await?;
    } else {
        let dragged = async {
            let (from, to) = cross_frame_drag_points(wb, &source_handle, &target_handle).await?;
            wb.run_actions(pointer_source("mouse", drag_steps(from, to)?))
                .await
        }
        .await;
        finish_after_restore(dragged, wb.restore_active_frames().await)?;
    }
    Ok(json!({ "dragged": true, "source": source, "target": target }))
}

async fn tap(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let coordinates = cmd.get("x").is_some() || cmd.get("y").is_some();
    let target = cmd
        .get("selector")
        .and_then(Value::as_str)
        .filter(|_| !coordinates);
    if let Some(sel) = target {
        let ref_map = &state.ref_map;
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let handle = wb.element_handle(ref_map, sel).await?;
        wb.check_on_element(
            &handle,
            "arguments[0].scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });",
            vec![],
        )
        .await?;
        if wb.is_ios_appium() {
            let tapped = async {
                WebDriverSession::enter(wb.client(), &handle.frames).await?;
                wb.client().click_element(&handle.id).await
            }
            .await;
            finish_after_restore(tapped, wb.restore_active_frames().await)?;
        } else {
            let steps = vec![
                pointer_move(0.0, 0.0, json!({ ELEMENT_KEY: handle.id }), 0)?,
                json!({ "type": "pointerDown", "button": 0 }),
                json!({ "type": "pointerUp", "button": 0 }),
            ];
            wb.run_actions_in(&handle.frames, pointer_source("touch", steps))
                .await?;
        }
        return Ok(json!({ "tapped": sel }));
    }
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(200.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(200.0);
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    AppiumManager::tap(wb.client(), x, y).await?;
    Ok(json!({ "tapped": true, "x": x, "y": y }))
}

async fn swipe(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let start_x = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);
    let duration = cmd.get("duration").and_then(Value::as_u64).unwrap_or(800);
    let wb = session(state)?;
    if let Some(direction) = cmd.get("direction").and_then(Value::as_str) {
        let distance = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
        let (dx, dy) = match direction {
            "down" => (0.0, distance),
            "left" => (-distance, 0.0),
            "right" => (distance, 0.0),
            _ => (0.0, -distance),
        };
        AppiumManager::swipe(
            wb.client(),
            start_x,
            start_y,
            start_x + dx,
            start_y + dy,
            duration,
        )
        .await?;
        return Ok(json!({ "swiped": direction }));
    }
    let end_x = cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0);
    let end_y = cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0);
    AppiumManager::swipe(wb.client(), start_x, start_y, end_x, end_y, duration).await?;
    Ok(json!({ "swiped": true, "from": [start_x, start_y], "to": [end_x, end_y] }))
}

async fn upload(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let files = chrome::upload_files(cmd);
    if chrome::upload_browser_is_remote(state) {
        return Err(
            "Uploads are not supported on a remote WebDriver endpoint: the browser reads file paths on its own host"
                .to_string(),
        );
    }
    if files.iter().any(|path| path.contains(['\n', '\r'])) {
        return Err("Upload path cannot contain newline characters".to_string());
    }
    let warning = chrome::check_upload_files(&files, false)?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handle = wb.element_handle(ref_map, sel).await?;
    if !wb.is_file_input(&handle).await? {
        return Err(format!("{sel} is not an <input type=\"file\"> element"));
    }
    wb.send_keys_to_handle(&handle, &files.join("\n")).await?;
    if let Some(warning) = warning {
        state.push_action_warning(&warning);
    }
    Ok(json!({ "uploaded": files.len(), "selector": sel }))
}

async fn active_handle(wb: &WebDriverSession) -> Result<String, String> {
    let response = wb.client().call(Method::GET, "/window", None).await?;
    response["value"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| "The driver did not return the current window handle".to_string())
}

/// Keeps the driver on the pinned window, latching it on first use and switching back after drift.
/// Fails with `tab_gone` once the pinned window is closed.
async fn enforce_pin(wb: &mut WebDriverSession) -> Result<(), String> {
    let pinned = match wb.pin_state() {
        ClassicPinState::Gone => return Err(TAB_GONE.to_string()),
        ClassicPinState::Off => {
            let active = active_handle(wb).await?;
            wb.bind_pin(active);
            return Ok(());
        }
        ClassicPinState::Bound(handle) => handle.clone(),
    };
    if active_handle(wb).await.ok().as_deref() == Some(pinned.as_str()) {
        return Ok(());
    }
    if !wb.client().get_window_handles().await?.contains(&pinned) {
        wb.mark_pinned_tab_gone();
        return Err(TAB_GONE.to_string());
    }
    wb.client().set_frames_dirty(true);
    wb.client()
        .call(Method::POST, "/window", Some(&json!({ "handle": pinned })))
        .await?;
    Ok(())
}

/// Maps a caller's tab reference to a position in the stable `(tabId, handle)` list. An id that
/// is not open is an error, so a closed tab never resolves to whichever tab took its place.
fn resolve_tab_index(tabs: &[(String, String)], input: &str) -> Result<usize, String> {
    if let Some(index) = tabs.iter().position(|(_, handle)| handle == input) {
        return Ok(index);
    }
    if let Some(index) = tabs.iter().position(|(id, _)| id == input) {
        return Ok(index);
    }
    if let Ok(TabRef::Id(id)) = TabRef::parse(input) {
        let stable = format_tab_id(id);
        if let Some(index) = tabs.iter().position(|(tab, _)| tab == &stable) {
            return Ok(index);
        }
    }
    Err(format!("No tab `{input}`; run `tab` to list open tabs"))
}

/// Lists open windows as the shared `{tabs: [...]}` shape. Only the active tab reports its URL
/// and title, because switching is the one way a WebDriver session can read another tab.
async fn tab_list(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handles = wb.client().get_window_handles().await?;
    let active = if wb.is_pinned_tab_gone() {
        String::new()
    } else {
        active_handle(wb).await.unwrap_or_default()
    };
    let tabs = wb.sync_tabs(&handles);
    let mut listed = Vec::with_capacity(tabs.len());
    for (tab_id, handle) in &tabs {
        let is_active = handle == &active;
        let (title, url) = if is_active {
            (
                json!(wb.get_title().await.unwrap_or_default()),
                json!(wb.get_url().await.unwrap_or_default()),
            )
        } else {
            (Value::Null, Value::Null)
        };
        listed.push(json!({
            "tabId": tab_id,
            "targetId": handle,
            "label": Value::Null,
            "title": title,
            "url": url,
            "type": "page",
            "active": is_active,
        }));
    }
    Ok(json!({ "tabs": listed }))
}

/// Latches the original window handle before a window-creating or switching command runs on a
/// newly pinned session so a timed-out switch cannot silently adopt the replacement window.
async fn bind_initial_pin_if_needed(wb: &mut WebDriverSession, pinned: bool) -> Result<(), String> {
    if pinned && matches!(wb.pin_state(), ClassicPinState::Off) {
        let original = active_handle(wb).await?;
        wb.bind_pin(original);
    }
    Ok(())
}

/// W3C WebDriver requires an open current browsing context before `POST /window/new`.
/// When the pinned tab was closed, transiently select a remaining handle so the driver can
/// spawn the replacement window while the `Gone` pin state stays armed until selection succeeds.
async fn select_handle_for_window_new(
    wb: &mut WebDriverSession,
    pinned: bool,
) -> Result<(), String> {
    bind_initial_pin_if_needed(wb, pinned).await?;
    if !wb.is_pinned_tab_gone() {
        return Ok(());
    }
    let handles = wb.client().get_window_handles().await?;
    if let Some(handle) = handles.first() {
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
    }
    Ok(())
}

async fn tab_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd.get("url").and_then(Value::as_str);
    if let Some(url) = url {
        state.ensure_navigation_allowed(url).await?;
    }
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, handle, total, current) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        if !pinned || enforce_pin(wb).await.is_ok() {
            capture_current_document_bounded(wb).await;
        }
        select_handle_for_window_new(wb, pinned).await?;
        let created = wb
            .client()
            .call(Method::POST, "/window/new", Some(&json!({ "type": "tab" })))
            .await?;
        let handle = created["value"]["handle"]
            .as_str()
            .ok_or_else(|| "The driver did not return a window handle".to_string())?
            .to_string();
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
        if pinned {
            wb.bind_pin(handle.clone());
        }
        if let Some(url) = url {
            wb.navigate(url).await?;
        }
        let handles = wb.client().get_window_handles().await?;
        let tabs = wb.sync_tabs(&handles);
        let total = tabs.len();
        let tab_id = tabs
            .iter()
            .find(|(_, existing)| existing == &handle)
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        let current = wb
            .get_url()
            .await
            .unwrap_or_else(|_| url.unwrap_or("about:blank").to_string());
        (tab_id, handle, total, current)
    };
    reset_active_tab(state);
    Ok(json!({
        "tabId": tab_id,
        "targetId": handle,
        "label": Value::Null,
        "url": current,
        "total": total,
    }))
}

async fn tab_switch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = arg(cmd, "tabId")?;
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, handle, url, title) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        bind_initial_pin_if_needed(wb, pinned).await?;
        let handles = wb.client().get_window_handles().await?;
        let tabs = wb.sync_tabs(&handles);
        let index = resolve_tab_index(&tabs, requested)?;
        let (tab_id, handle) = tabs[index].clone();
        if !pinned || enforce_pin(wb).await.is_ok() {
            capture_current_document_bounded(wb).await;
        }
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
        if pinned {
            wb.bind_pin(handle.clone());
        }
        let url = wb.get_url().await.unwrap_or_default();
        let title = wb.get_title().await.unwrap_or_default();
        (tab_id, handle, url, title)
    };
    reset_active_tab(state);
    Ok(json!({
        "tabId": tab_id,
        "targetId": handle,
        "label": Value::Null,
        "url": url,
        "title": title,
    }))
}

async fn tab_close(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, closed, tab_gone, closing_active, closed_snapshot_key) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let handles = wb.client().get_window_handles().await?;
        if handles.len() <= 1 {
            return Err("Cannot close the last tab".to_string());
        }
        let tabs = wb.sync_tabs(&handles);
        let active = active_handle(wb).await?;
        let index = match cmd.get("tabId").and_then(Value::as_str) {
            Some(requested) => resolve_tab_index(&tabs, requested)?,
            None => tabs
                .iter()
                .position(|(_, handle)| handle == &active)
                .ok_or_else(|| "No active tab".to_string())?,
        };
        let (tab_id, target) = tabs[index].clone();
        let closed_snapshot_key = wb.session_key().ok().map(|sid| format!("{sid}:{target}"));
        let closing_active = target == active;
        let mut tab_gone = false;
        if closing_active {
            wb.client().call(Method::DELETE, "/window", None).await?;
            if pinned {
                wb.mark_pinned_tab_gone();
                tab_gone = true;
            } else {
                let remaining = wb.client().get_window_handles().await?;
                if let Some(successor) = remaining.get(index).or_else(|| remaining.last()) {
                    wb.client()
                        .call(
                            Method::POST,
                            "/window",
                            Some(&json!({ "handle": successor })),
                        )
                        .await?;
                }
            }
        } else {
            wb.client()
                .call(Method::POST, "/window", Some(&json!({ "handle": target })))
                .await?;
            let deleted = wb.client().call(Method::DELETE, "/window", None).await;
            let restored = async {
                wb.client().set_frames_dirty(true);
                wb.client()
                    .call(Method::POST, "/window", Some(&json!({ "handle": active })))
                    .await?;
                if !wb.active_frames.is_empty() {
                    if let Err(err) = wb.restore_active_frames().await {
                        if deleted.is_err() {
                            return Err(err);
                        }
                    }
                }
                Ok(())
            }
            .await;
            if deleted.is_ok() {
                if let Some(key) = closed_snapshot_key.as_deref() {
                    state.forget_snapshot(key);
                }
            }
            finish_after_restore(deleted, restored)?;
        }
        (
            tab_id,
            target,
            tab_gone,
            closing_active,
            closed_snapshot_key,
        )
    };
    if closing_active {
        reset_active_tab(state);
    }
    if let Some(key) = closed_snapshot_key {
        state.forget_snapshot(&key);
    }
    Ok(json!({
        "tabId": tab_id,
        "targetId": closed,
        "label": Value::Null,
        "closed": true,
        "tabGone": tab_gone,
    }))
}

async fn window_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, total) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        if !pinned || enforce_pin(wb).await.is_ok() {
            capture_current_document_bounded(wb).await;
        }
        select_handle_for_window_new(wb, pinned).await?;
        let created = wb
            .client()
            .call(
                Method::POST,
                "/window/new",
                Some(&json!({ "type": "window" })),
            )
            .await?;
        let handle = created["value"]["handle"]
            .as_str()
            .ok_or_else(|| "The driver did not return a window handle".to_string())?
            .to_string();
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
        if pinned {
            wb.bind_pin(handle.clone());
        }
        state.ref_map.invalidate_all_documents();
        state.active_frame_id = None;
        wb.clear_frames();
        if let Some(viewport) = cmd.get("viewport") {
            let width = viewport
                .get("width")
                .and_then(Value::as_i64)
                .unwrap_or(1280);
            let height = viewport
                .get("height")
                .and_then(Value::as_i64)
                .unwrap_or(720);
            resize_client_area(wb, width, height).await?;
        }
        let handles = wb.client().get_window_handles().await?;
        let tabs = wb.sync_tabs(&handles);
        let total = tabs.len();
        let tab_id = tabs
            .iter()
            .find(|(_, existing)| existing == &handle)
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        (tab_id, total)
    };
    Ok(json!({ "tabId": tab_id, "total": total }))
}

/// Drops refs and the frame selection once the active tab changed.
fn reset_active_tab(state: &mut DaemonState) {
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    if let Some(wb) = state.webdriver.as_mut() {
        wb.clear_frames();
    }
}

async fn bring_to_front(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handle = active_handle(wb).await?;
    wb.client().set_frames_dirty(true);
    wb.client()
        .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
        .await?;
    wb.restore_active_frames().await?;
    Ok(json!({ "broughtToFront": true }))
}

fn frame_selector(name: Option<&str>, url: Option<&str>) -> Option<String> {
    let name =
        name.map(|name| format!("iframe[name={}], frame[name={}]", json!(name), json!(name)));
    let url = url.map(|url| format!("iframe[src*={}], frame[src*={}]", json!(url), json!(url)));
    match (name, url) {
        (Some(name), Some(url)) => Some(format!("{name}, {url}")),
        (name, url) => name.or(url),
    }
}

async fn frame(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd.get("selector").and_then(Value::as_str);
    let name = cmd.get("name").and_then(Value::as_str);
    let url = cmd.get("url").and_then(Value::as_str);
    if selector.is_none() && name.is_none() && url.is_none() {
        return Err("At least one of 'selector', 'name', or 'url' is required".to_string());
    }

    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    if !wb.active_frames.is_empty() {
        wb.restore_active_frames().await?;
    }
    let (frame_id, label, chain) = match (selector, frame_selector(name, url)) {
        (Some(sel), _) if parse_ref(sel).is_some() => {
            let handle = wb.element_handle(ref_map, sel).await?;
            let mut chain = handle.frames.clone();
            chain.push(handle.id.clone());
            (handle.id, sel.to_string(), chain)
        }
        (Some(sel), _) => {
            let id = wb.client().find_element("css selector", sel).await?;
            let mut chain = wb.active_frames.clone();
            chain.push(id.clone());
            (id, sel.to_string(), chain)
        }
        (None, Some(css)) => {
            let id = wb.client().find_element("css selector", &css).await?;
            let mut chain = wb.active_frames.clone();
            chain.push(id.clone());
            let label = name.or(url).unwrap_or(css.as_str()).to_string();
            (id, label, chain)
        }
        (None, None) => unreachable!("one of selector, name, or url is present"),
    };
    if let Err(err) = WebDriverSession::enter(wb.client(), &chain).await {
        if !wb.active_frames.is_empty() {
            let _ = wb.restore_active_frames().await;
        }
        return Err(err);
    }
    wb.active_frames = chain;
    state.active_frame_id = Some(frame_id);
    Ok(json!({ "frame": label }))
}

async fn main_frame(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    wb.client().switch_to_frame(None).await?;
    wb.clear_frames();
    state.active_frame_id = None;
    Ok(json!({ "frame": "main" }))
}

/// How long a resized window may take to report its new client area, and how often to ask.
const VIEWPORT_SETTLE: Duration = Duration::from_secs(1);
const VIEWPORT_POLL: Duration = Duration::from_millis(25);

/// Computes the outer dimension needed for a client area using the reported browser chrome.
fn outer_dimension(requested: i64, outer: &Value, inner: &Value) -> Result<i64, String> {
    let extra = match (outer.as_i64(), inner.as_i64()) {
        (Some(outer), Some(inner)) if outer > 0 && inner > 0 => outer - inner,
        _ => 0,
    };
    requested
        .checked_add(extra)
        .filter(|size| (1..=i64::from(i32::MAX)).contains(size))
        .ok_or_else(|| {
            "The requested viewport is outside the driver's valid window size range".to_string()
        })
}

/// Resizes the outer window and verifies the resulting top-level client area.
async fn resize_client_area(wb: &WebDriverSession, width: i64, height: i64) -> Result<(), String> {
    if width <= 0 || height <= 0 {
        return Err("Viewport width and height must be positive".to_string());
    }
    wb.client().switch_to_frame(None).await?;
    let size = wb.client().execute_script(
        "return [window.outerWidth, window.innerWidth, window.outerHeight, window.innerHeight];",
        vec![],
    ).await?;
    let width_with_chrome = outer_dimension(width, &size[0], &size[1])?;
    let height_with_chrome = outer_dimension(height, &size[2], &size[3])?;
    wb.client()
        .call(
            Method::POST,
            "/window/rect",
            Some(&json!({
                "width": width_with_chrome,
                "height": height_with_chrome,
            })),
        )
        .await?;

    let deadline = Instant::now() + VIEWPORT_SETTLE;
    let mut actual = None;
    while Instant::now() < deadline {
        let measurement = wb
            .client()
            .execute_script("return [window.innerWidth, window.innerHeight];", vec![]);
        let Ok(measured) = tokio::time::timeout_at(deadline, measurement).await else {
            break;
        };
        let measured = measured?;
        actual = measured[0].as_i64().zip(measured[1].as_i64());
        if actual == Some((width, height)) {
            return Ok(());
        }
        tokio::time::sleep_until((Instant::now() + VIEWPORT_POLL).min(deadline)).await;
    }
    let measured = actual
        .map(|(w, h)| format!("; measured {w}x{h}"))
        .unwrap_or_default();
    Err(format!(
        "The driver could not confirm the requested {width}x{height} viewport{measured}"
    ))
}

async fn viewport(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if cmd.get("mobile").and_then(Value::as_bool) == Some(true) {
        return Err("Mobile emulation is not supported over WebDriver Classic".to_string());
    }
    let scale = cmd
        .get("deviceScaleFactor")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    if (scale - 1.0).abs() > f64::EPSILON {
        return Err("deviceScaleFactor is not supported over WebDriver Classic".to_string());
    }
    let width = cmd.get("width").and_then(Value::as_i64).unwrap_or(1280);
    let height = cmd.get("height").and_then(Value::as_i64).unwrap_or(720);
    let wb = state.webdriver.as_mut().ok_or("Browser not launched")?;
    let applied = resize_client_area(wb, width, height).await;
    finish_after_restore(applied, wb.restore_active_frames().await)?;
    Ok(json!({
        "width": width,
        "height": height,
        "deviceScaleFactor": 1.0,
        "mobile": false,
    }))
}

async fn dialog(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let response = cmd.get("response").and_then(Value::as_str);
    let wb = session(state)?;

    if response == Some("status") {
        return Ok(
            match wb.client().call(Method::GET, "/alert/text", None).await {
                Ok(value) => json!({
                    "hasDialog": true,
                    "type": "alert",
                    "message": value["value"],
                }),
                Err(_) => json!({ "hasDialog": false }),
            },
        );
    }

    let accept = response
        .map(|response| response == "accept")
        .or_else(|| cmd.get("accept").and_then(Value::as_bool))
        .unwrap_or(true);
    if let Some(text) = cmd.get("promptText").and_then(Value::as_str) {
        wb.client()
            .call(Method::POST, "/alert/text", Some(&json!({ "text": text })))
            .await?;
    }
    let path = if accept {
        "/alert/accept"
    } else {
        "/alert/dismiss"
    };
    wb.client()
        .call(Method::POST, path, Some(&json!({})))
        .await?;
    Ok(json!({ "handled": true, "accepted": accept }))
}

/// Whether a cookie's domain covers `host`: host-only domains require an exact match,
/// while a leading-dot domain also matches subdomains (RFC 6265 §5.1.3).
fn domain_matches(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let domain = domain.to_ascii_lowercase();
    let bare = domain.strip_prefix('.').unwrap_or(&domain);
    if bare.is_empty() {
        return false;
    }
    host == bare || (domain.starts_with('.') && host.ends_with(&domain))
}

/// Whether a cookie's path is a prefix of the request path on a path boundary.
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if cookie_path.is_empty() || request_path == cookie_path {
        return true;
    }
    request_path
        .strip_prefix(cookie_path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || cookie_path.ends_with('/'))
}

/// Whether `url` is a potentially trustworthy loopback HTTP origin where browsers expose
/// `Secure` cookies (W3C Secure Contexts §3.2: `localhost`, `*.localhost`, `127.0.0.0/8`, `::1`).
fn is_potentially_trustworthy_http(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "ws") {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => {
            let lower = host.to_ascii_lowercase();
            let trimmed = lower.trim_end_matches('.');
            trimmed == "localhost" || trimmed.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether a cookie would be sent to `url`, which is what a `urls` filter asks for.
fn cookie_matches_url(cookie: &Value, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let domain = cookie["domain"].as_str().unwrap_or_default();
    if !domain.is_empty() && !domain_matches(host, domain) {
        return false;
    }
    if !path_matches(url.path(), cookie["path"].as_str().unwrap_or("/")) {
        return false;
    }
    if cookie["secure"].as_bool() == Some(true)
        && !matches!(url.scheme(), "https" | "wss")
        && !is_potentially_trustworthy_http(url)
    {
        return false;
    }
    true
}

/// The URLs a `cookies_get` filter asks for, or `None` when the caller gave no `urls` at all. A
/// present argument is validated as a whole, so a malformed list is refused rather than read as
/// no filter, and an empty list matches no cookies.
fn cookie_url_filter(cmd: &Value) -> Result<Option<Vec<Url>>, String> {
    let Some(value) = cmd.get("urls") else {
        return Ok(None);
    };
    let entries = value
        .as_array()
        .ok_or_else(|| "'urls' must be an array of URLs".to_string())?;
    let mut urls = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let raw = entry
            .as_str()
            .ok_or_else(|| format!("`urls[{index}]` is not a string"))?;
        let url = Url::parse(raw)
            .map_err(|error| format!("`urls[{index}]` is not a valid URL: {error}"))?;
        if url.host_str().is_none() {
            return Err(format!(
                "`urls[{index}]` has no host to match cookies against"
            ));
        }
        urls.push(url);
    }
    Ok(Some(urls))
}

fn cookie_struct_matches_url(cookie: &Cookie, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if !cookie.domain.is_empty() && !domain_matches(host, &cookie.domain) {
        return false;
    }
    let path = if cookie.path.is_empty() {
        "/"
    } else {
        cookie.path.as_str()
    };
    if !path_matches(url.path(), path) {
        return false;
    }
    if cookie.secure
        && !matches!(url.scheme(), "https" | "wss")
        && !is_potentially_trustworthy_http(url)
    {
        return false;
    }
    true
}

fn now_unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn encode_cookie_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The URL of the currently selected document (`window.location.href` inside an iframe,
/// or `GET /url` at top level), matching the document scope of W3C `/cookie` endpoints.
async fn active_document_url(wb: &WebDriverSession) -> Option<Url> {
    let raw = if wb.active_frames.is_empty() {
        wb.get_url().await.ok()?
    } else {
        wb.evaluate("'' + window.location.href")
            .await
            .ok()?
            .as_str()
            .map(String::from)?
    };
    Url::parse(&raw).ok()
}

/// Independently verifies the currently selected iframe's `http`/`https` origin using two
/// `[LegacyUnforgeable]` primitive string reads (immune to `Object.prototype.then` assimilation).
async fn verified_frame_origin(wb: &WebDriverSession, frame_url: Option<&Url>) -> Option<String> {
    let url = frame_url.filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let expected = url.origin().ascii_serialization();
    if expected == "null" {
        return None;
    }
    let raw_origin = wb.evaluate("'' + window.location.origin").await.ok()?;
    let reported = raw_origin.as_str()?;
    (reported == expected).then_some(expected)
}

/// Reads `ORIGIN_STORAGE_JS` and rejects any payload whose claimed `origin` does not match
/// `expected_origin`, preventing page-world thenable hooks from poisoning other origins.
async fn read_verified_origin_storage(
    wb: &WebDriverSession,
    expected_origin: &str,
) -> Result<Option<saved_state::OriginStorage>, String> {
    let storage = wb
        .evaluate(&format!("({})()", saved_state::ORIGIN_STORAGE_JS))
        .await?;
    Ok(saved_state::parse_origin_storage(&storage).filter(|o| o.origin == expected_origin))
}

async fn cookies_get(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let urls = cookie_url_filter(cmd)?;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let current_url = active_document_url(wb).await;
    let cookies = wb.get_cookies().await?;
    if let Some(list) = cookies.as_array() {
        let live: Vec<Cookie> = list.iter().map(cookie_from_w3c).collect();
        wb.reconcile_cookies(current_url.as_ref(), &live, cookie_struct_matches_url);
    }
    let filtered = match (urls, cookies.as_array()) {
        (Some(urls), Some(list)) => Value::Array(
            list.iter()
                .filter(|cookie| urls.iter().any(|url| cookie_matches_url(cookie, url)))
                .cloned()
                .collect(),
        ),
        _ => cookies,
    };
    Ok(json!({ "cookies": filtered }))
}

fn cookie_payload(cookie: &Value, current_url: Option<&Url>) -> Value {
    let mut payload = serde_json::Map::new();
    for key in [
        "name", "value", "domain", "path", "secure", "httpOnly", "sameSite",
    ] {
        if let Some(value) = cookie.get(key) {
            if !value.is_null() {
                payload.insert(key.to_string(), value.clone());
            }
        }
    }
    let expiry = cookie
        .get("expiry")
        .and_then(Value::as_f64)
        .or_else(|| cookie.get("expires").and_then(Value::as_f64))
        .filter(|e| e.is_finite());
    if let Some(expiry) = expiry {
        let clamped = expiry.clamp(0.0, 9_007_199_254_740_991.0) as u64;
        payload.insert("expiry".to_string(), json!(clamped));
    }
    let explicit_url = cookie
        .get("url")
        .and_then(Value::as_str)
        .and_then(|url| Url::parse(url).ok());
    if !payload.contains_key("domain") {
        if let Some(ref url) = explicit_url {
            let same_host = current_url
                .and_then(Url::host_str)
                .zip(url.host_str())
                .is_some_and(|(cur, target)| cur.eq_ignore_ascii_case(target));
            if !same_host {
                if let Some(host) = url.host_str() {
                    payload.insert("domain".to_string(), json!(host));
                }
            }
        }
    }
    if let Some(url) = explicit_url.or_else(|| current_url.cloned()) {
        if !payload.contains_key("path") {
            let default_path = url
                .path()
                .rsplit_once('/')
                .map(|(prefix, _)| prefix)
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or("/");
            payload.insert("path".to_string(), json!(default_path));
        }
    }
    Value::Object(payload)
}

fn observed_cookie_from_set(cookie: &Value, payload: &Value, current_url: Option<&Url>) -> Cookie {
    let mut stored = cookie_from_w3c(payload);
    let explicit_domain = cookie
        .get("domain")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty());
    if let Some(domain) = explicit_domain {
        let lower = domain.to_ascii_lowercase();
        let bare = lower.trim_start_matches('.');
        if !lower.starts_with('.') && bare.parse::<std::net::IpAddr>().is_err() && !bare.is_empty()
        {
            stored.domain = format!(".{bare}");
        } else {
            stored.domain = lower;
        }
    } else if stored.domain.is_empty() {
        let fallback_host = cookie
            .get("url")
            .and_then(Value::as_str)
            .and_then(|raw| Url::parse(raw).ok())
            .and_then(|u| u.host_str().map(String::from))
            .or_else(|| current_url.and_then(|u| u.host_str().map(String::from)));
        if let Some(host) = fallback_host {
            stored.domain = host;
        }
    }
    stored
}

fn cookie_identity_matches(a: &Cookie, b: &Cookie) -> bool {
    let path_a = if a.path.is_empty() {
        "/"
    } else {
        a.path.as_str()
    };
    let path_b = if b.path.is_empty() {
        "/"
    } else {
        b.path.as_str()
    };
    a.name == b.name && a.domain.eq_ignore_ascii_case(&b.domain) && path_a == path_b
}

/// Returns whether Appium's name-only `DELETE /cookie/{name}` can safely delete `target`
/// without hitting a dot-segment path (`"."`/`".."`) or an unrelated cookie sharing the same name.
fn appium_name_delete_targets_cookie(live_cookies: &[Cookie], target: &Cookie) -> bool {
    if target.name.is_empty() || target.name == "." || target.name == ".." {
        return false;
    }
    live_cookies
        .iter()
        .find(|c| c.name == target.name)
        .is_some_and(|first| cookie_identity_matches(first, target))
}

async fn cookies_set(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let current_url = active_document_url(wb).await;
    let cookies = match cmd.get("cookies").and_then(Value::as_array) {
        Some(cookies) => cookies.clone(),
        None => {
            let mut cookie = serde_json::Map::new();
            for key in [
                "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
                "url",
            ] {
                if let Some(value) = cmd.get(key) {
                    if !value.is_null() {
                        cookie.insert(key.to_string(), value.clone());
                    }
                }
            }
            vec![Value::Object(cookie)]
        }
    };
    let now = now_unix_secs();
    for cookie in &cookies {
        let payload = cookie_payload(cookie, current_url.as_ref());
        let explicit_expiry = cookie
            .get("expiry")
            .and_then(Value::as_f64)
            .or_else(|| cookie.get("expires").and_then(Value::as_f64))
            .filter(|e| e.is_finite());
        let deleting = explicit_expiry.is_some_and(|e| e <= now);
        wb.client()
            .call(Method::POST, "/cookie", Some(&json!({ "cookie": payload })))
            .await?;
        let recorded = observed_cookie_from_set(cookie, &payload, current_url.as_ref());
        if deleting
            && wb.is_ios_appium()
            && current_url
                .as_ref()
                .is_some_and(|url| cookie_struct_matches_url(&recorded, url))
        {
            if let Ok(raw) = wb.get_cookies().await {
                let live: Vec<Cookie> = raw
                    .as_array()
                    .map(|list| list.iter().map(cookie_from_w3c).collect())
                    .unwrap_or_default();
                let still_present = live.iter().any(|c| cookie_identity_matches(c, &recorded));
                if still_present {
                    if appium_name_delete_targets_cookie(&live, &recorded) {
                        let encoded = encode_cookie_name(&recorded.name);
                        wb.client()
                            .call(Method::DELETE, &format!("/cookie/{encoded}"), None)
                            .await?;
                    } else {
                        return Err(format!(
                            "Could not delete HttpOnly cookie '{}' on iOS Appium without affecting another cookie or the session",
                            recorded.name
                        ));
                    }
                }
            }
        }
        wb.record_set_cookie(recorded, deleting);
    }
    Ok(json!({ "set": true }))
}

async fn cookies_clear(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let current_url = active_document_url(wb).await;
    wb.client().call(Method::DELETE, "/cookie", None).await?;
    if let Some(ref url) = current_url {
        if let Some(host) = url.host_str() {
            let same_host_cookies: Vec<Cookie> = wb
                .observed_cookies
                .values()
                .filter(|cookie| !cookie.domain.is_empty() && domain_matches(host, &cookie.domain))
                .cloned()
                .collect();
            for cookie in &same_host_cookies {
                if !cookie_struct_matches_url(cookie, url) {
                    if wb.is_ios_appium() && cookie.http_only {
                        continue;
                    }
                    let mut expiry_payload = json!({
                        "name": cookie.name,
                        "value": "",
                        "path": if cookie.path.is_empty() { "/" } else { cookie.path.as_str() },
                        "secure": cookie.secure,
                        "httpOnly": cookie.http_only,
                        "expiry": 0,
                    });
                    if cookie.domain.starts_with('.') || !cookie.domain.eq_ignore_ascii_case(host) {
                        expiry_payload["domain"] = json!(cookie.domain);
                    }
                    if let Some(ref same_site) = cookie.same_site {
                        expiry_payload["sameSite"] = json!(same_site);
                    }
                    if wb
                        .client()
                        .call(
                            Method::POST,
                            "/cookie",
                            Some(&json!({ "cookie": expiry_payload })),
                        )
                        .await
                        .is_err()
                    {
                        continue;
                    }
                }
                wb.record_set_cookie(cookie.clone(), true);
            }
        }
    }
    if let Some(ref url) = current_url {
        wb.clear_observed_cookies(Some(url), cookie_struct_matches_url);
    }
    let now = now_unix_secs();
    wb.observed_cookies
        .retain(|_, cookie| cookie.session || cookie.expires <= 0.0 || cookie.expires > now);
    if !wb.observed_cookies.is_empty() {
        let mut domains: Vec<&str> = wb
            .observed_cookies
            .values()
            .map(|cookie| cookie.domain.as_str())
            .collect();
        domains.sort_unstable();
        domains.dedup();
        return Err(format!(
            "WebDriver Classic can only clear cookies for the active origin; cookies remain on {}",
            domains.join(", ")
        ));
    }
    Ok(json!({ "cleared": true }))
}

async fn set_content(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let html = arg(cmd, "html")?;
    session(state)?
        .client()
        .execute_script(
            "document.open(); document.write(arguments[0]); document.close();",
            vec![json!(html)],
        )
        .await?;
    sleep(Duration::from_millis(100)).await;
    Ok(json!({ "set": true }))
}

/// The script that adds an asset. A URL variant reports through the async callback once the
/// element loads or fails, so a caller never reports a broken asset as added.
fn asset_script(kind: &str, by_url: bool) -> &'static str {
    match (kind, by_url) {
        ("style", true) => {
            "const done = arguments[arguments.length - 1]; const href = arguments[0]; \
             const el = document.createElement('link'); el.rel = 'stylesheet'; \
             el.onload = function () { done({ ok: true }); }; \
             el.onerror = function () { done({ ok: false, error: 'the stylesheet did not load' }); }; \
             el.href = href; document.head.appendChild(el);"
        }
        ("style", false) => {
            "const el = document.createElement('style'); \
             el.textContent = arguments[0]; document.head.appendChild(el); return true;"
        }
        (_, true) => {
            "const done = arguments[arguments.length - 1]; const src = arguments[0]; \
             const el = document.createElement('script'); \
             el.onload = function () { done({ ok: true }); }; \
             el.onerror = function () { done({ ok: false, error: 'the script did not load' }); }; \
             el.src = src; document.head.appendChild(el);"
        }
        (_, false) => {
            "const el = document.createElement('script'); \
             el.textContent = arguments[0]; document.head.appendChild(el); return true;"
        }
    }
}

async fn add_asset(cmd: &Value, state: &DaemonState, kind: &str) -> Result<Value, String> {
    let content = cmd
        .get("content")
        .or_else(|| cmd.get("source"))
        .or_else(|| cmd.get("script"))
        .or_else(|| cmd.get("css"))
        .and_then(Value::as_str);
    let url = cmd.get("url").and_then(Value::as_str);
    if content.is_none() && url.is_none() {
        return Err("At least one of 'content' or 'url' is required".to_string());
    }
    let client = session(state)?.client();
    match url {
        Some(url) => {
            let result = client
                .execute_async_script(asset_script(kind, true), vec![json!(url)])
                .await?;
            if result.get("ok").and_then(Value::as_bool) != Some(true) {
                let reason = result
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("the asset did not load");
                return Err(format!("Failed to load {url}: {reason}"));
            }
        }
        None => {
            client
                .execute_script(
                    asset_script(kind, false),
                    vec![json!(content.unwrap_or_default())],
                )
                .await?;
        }
    }
    Ok(json!({ "added": true }))
}

async fn pdf(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let parameters = json!({
        "background": cmd.get("printBackground").and_then(Value::as_bool).unwrap_or(true),
        "orientation": if cmd.get("landscape").and_then(Value::as_bool).unwrap_or(false) {
            "landscape"
        } else {
            "portrait"
        },
    });
    let response = session(state)?
        .client()
        .call(Method::POST, "/print", Some(&parameters))
        .await?;
    let data = response["value"]
        .as_str()
        .ok_or_else(|| "No PDF data returned".to_string())?;
    let path = chrome::pdf_save_path(cmd);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("Failed to decode PDF: {error}"))?;
    std::fs::write(&path, &bytes).map_err(|error| format!("Failed to save PDF: {error}"))?;
    Ok(json!({ "path": path }))
}

/// Whether a WebDriver error says the element or its frame left the page.
pub(crate) fn element_is_gone(error: &str) -> bool {
    is_stale(error) || error.starts_with("Stale ref @")
}

async fn diff_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let session_id = snapshot_tab_key(session(state)?).await?;
    let scope = chrome::diff_snapshot_scope(cmd, state, &session_id)?;
    let options = scope.options();
    let mut staged = state.ref_map.for_snapshot();
    let output = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.snapshot(&options, &mut staged).await?.0
    };
    chrome::diff_snapshot_response(cmd, state, session_id, scope, output, staged)
}

async fn diff_url(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url1 = arg(cmd, "url1")?;
    let url2 = arg(cmd, "url2")?;
    let screenshot = cmd.get("screenshot").and_then(Value::as_bool) == Some(true);
    if screenshot && cmd.get("fullPage").and_then(Value::as_bool) == Some(true) {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }
    let load_state = cmd
        .get("waitUntil")
        .and_then(Value::as_str)
        .unwrap_or("load");
    let timeout_ms = state.timeout_ms(cmd);
    let mut snapshot_cmd = cmd.clone();
    if let Some(object) = snapshot_cmd.as_object_mut() {
        object.remove("delta");
        object.remove("baseline");
        object.remove("screenshot");
        object.remove("waitUntil");
    }

    let options = chrome::snapshot_options(&snapshot_cmd);
    let tab = snapshot_tab_key(session(state)?).await?;

    navigate(&json!({ "url": url1 }), state).await?;
    Page::of(state)?.wait_load(load_state, timeout_ms).await?;
    ensure_same_tab(state, &tab).await?;
    let first = take_staged_snapshot(state, &options).await?;
    let shot1 = if screenshot {
        let shot = capture_diff_screenshot(state, None).await?;
        ensure_same_tab(state, &tab).await?;
        Some(shot)
    } else {
        None
    };

    navigate(&json!({ "url": url2 }), state).await?;
    Page::of(state)?.wait_load(load_state, timeout_ms).await?;
    ensure_same_tab(state, &tab).await?;
    let second = take_staged_snapshot(state, &options).await?;
    let shot2 = if screenshot {
        let shot = capture_diff_screenshot(state, None).await?;
        ensure_same_tab(state, &tab).await?;
        Some(shot)
    } else {
        None
    };

    chrome::diff_url_response(url1, url2, &first, &second, shot1, shot2)
}

/// Fails when the active window handle changed during a navigation.
async fn ensure_same_tab(state: &DaemonState, expected: &str) -> Result<(), String> {
    if snapshot_tab_key(session(state)?).await? != expected {
        return Err("Active tab closed or changed during diff url".to_string());
    }
    Ok(())
}

/// Snapshots the current page into a fresh ref map, replacing the previous one.
async fn take_staged_snapshot(
    state: &mut DaemonState,
    options: &crate::native::snapshot::SnapshotOptions,
) -> Result<String, String> {
    let mut staged = state.ref_map.for_snapshot();
    let tree = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.snapshot(options, &mut staged).await?.0.tree
    };
    state.ref_map = staged;
    Ok(tree)
}

/// Captures the current page or `selector` element as PNG bytes.
async fn capture_diff_screenshot(
    state: &mut DaemonState,
    selector: Option<&str>,
) -> Result<Vec<u8>, String> {
    let DaemonState {
        webdriver, ref_map, ..
    } = state;
    let wb = webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let data = match selector {
        Some(selector) => wb.element_screenshot(ref_map, selector).await?,
        None => wb.screenshot().await?,
    };
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("Failed to decode screenshot: {error}"))
}

async fn diff_screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let baseline_path = arg(cmd, "baseline")?;
    let threshold = cmd.get("threshold").and_then(Value::as_f64).unwrap_or(0.1);
    if cmd.get("fullPage").and_then(Value::as_bool) == Some(true) {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }
    let selector = cmd.get("selector").and_then(Value::as_str);
    let current_bytes = capture_diff_screenshot(state, selector).await?;
    let baseline_bytes = std::fs::read(baseline_path)
        .map_err(|error| format!("Failed to read baseline: {error}"))?;
    let result = diff::diff_screenshot(&baseline_bytes, &current_bytes, threshold)?;
    let output_path = cmd.get("output").and_then(Value::as_str);
    if let (Some(path), Some(image)) = (output_path, result.diff_image.as_ref()) {
        std::fs::write(path, image)
            .map_err(|error| format!("Failed to write diff image: {error}"))?;
    }
    Ok(chrome::screenshot_diff_json(&result, output_path))
}

fn cookie_from_w3c(value: &Value) -> Cookie {
    Cookie {
        name: value["name"].as_str().unwrap_or_default().to_string(),
        value: value["value"].as_str().unwrap_or_default().to_string(),
        domain: value["domain"].as_str().unwrap_or_default().to_string(),
        path: value["path"].as_str().unwrap_or_default().to_string(),
        expires: value["expiry"].as_f64().unwrap_or(0.0),
        size: value["value"]
            .as_str()
            .map_or(0, |value| value.len() as i64),
        http_only: value["httpOnly"].as_bool().unwrap_or(false),
        secure: value["secure"].as_bool().unwrap_or(false),
        session: value.get("expiry").is_none(),
        same_site: value["sameSite"].as_str().map(String::from),
    }
}

fn state_cookie_payload(cookie: &Cookie) -> Value {
    let mut payload = json!({
        "name": cookie.name,
        "value": cookie.value,
        "domain": cookie.domain,
        "path": cookie.path,
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
    });
    if !cookie.session && cookie.expires > 0.0 && cookie.expires.is_finite() {
        payload["expiry"] = json!(cookie.expires.min(9_007_199_254_740_991.0) as u64);
    }
    if let Some(same_site) = &cookie.same_site {
        payload["sameSite"] = json!(same_site);
    }
    payload
}

/// Maximum time a pre-departure state snapshot may spend so a hung page cannot stall
/// navigation, reload, tab switching, or tab close.
const CAPTURE_BEFORE_DEPARTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Snapshots the currently loaded document's live cookies and `localStorage` before departing
/// (bounded to `CAPTURE_BEFORE_DEPARTURE_TIMEOUT`) so `state save` retains prior origins and
/// non-current paths without sending network requests or stalling recovery commands.
async fn capture_current_document_bounded(wb: &mut WebDriverSession) {
    let _ = tokio::time::timeout(CAPTURE_BEFORE_DEPARTURE_TIMEOUT, async {
        let had_frames = !wb.active_frames.is_empty();
        if had_frames {
            let frame_url = active_document_url(wb).await;
            if let Ok(raw_frame_cookies) = wb.get_cookies().await {
                if let Some(list) = raw_frame_cookies.as_array() {
                    let live: Vec<Cookie> = list.iter().map(cookie_from_w3c).collect();
                    wb.reconcile_cookies(frame_url.as_ref(), &live, cookie_struct_matches_url);
                }
            }
            if let Some(expected_frame_origin) = verified_frame_origin(wb, frame_url.as_ref()).await
            {
                if wb.observed_origins.contains_key(&expected_frame_origin) {
                    if let Ok(Some(origin)) =
                        read_verified_origin_storage(wb, &expected_frame_origin).await
                    {
                        wb.record_origin_local_storage(origin.origin, origin.local_storage);
                    }
                }
            }
            if wb.client().switch_to_frame(None).await.is_err() {
                return;
            }
        }
        let current_url = wb
            .get_url()
            .await
            .ok()
            .and_then(|raw| Url::parse(&raw).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"));
        let Some(ref url) = current_url else {
            return;
        };
        if let Ok(raw_cookies) = wb.get_cookies().await {
            if let Some(list) = raw_cookies.as_array() {
                let live: Vec<Cookie> = list.iter().map(cookie_from_w3c).collect();
                wb.reconcile_cookies(Some(url), &live, cookie_struct_matches_url);
            }
        }
        let expected_origin = url.origin().ascii_serialization();
        if let Ok(Some(origin)) = read_verified_origin_storage(wb, &expected_origin).await {
            wb.record_origin_local_storage(origin.origin, origin.local_storage);
        }
    })
    .await;
}

fn append_unique_cookies(
    target: &mut Vec<Cookie>,
    seen: &mut HashSet<(String, String, String)>,
    incoming: impl IntoIterator<Item = Cookie>,
) {
    for cookie in incoming {
        let key = (
            cookie.name.clone(),
            cookie.domain.to_ascii_lowercase(),
            cookie.path.clone(),
        );
        if seen.insert(key) {
            target.push(cookie);
        }
    }
}

async fn state_save(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let had_frames = !session(state)?.active_frames.is_empty();
    let mut cookies: Vec<Cookie> = Vec::new();
    let mut seen_cookies: HashSet<(String, String, String)> = HashSet::new();
    let mut origins: Vec<saved_state::OriginStorage> = Vec::new();
    let mut seen_origins: HashSet<String> = HashSet::new();

    {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        if had_frames {
            let frame_url = active_document_url(wb).await;
            if let Ok(raw_frame_cookies) = wb.get_cookies().await {
                let frame_cookies: Vec<Cookie> = raw_frame_cookies
                    .as_array()
                    .map(|list| list.iter().map(cookie_from_w3c).collect())
                    .unwrap_or_default();
                wb.reconcile_cookies(
                    frame_url.as_ref(),
                    &frame_cookies,
                    cookie_struct_matches_url,
                );
                append_unique_cookies(&mut cookies, &mut seen_cookies, frame_cookies);
            }
            if let Some(expected_frame_origin) = verified_frame_origin(wb, frame_url.as_ref()).await
            {
                if let Ok(Some(origin)) =
                    read_verified_origin_storage(wb, &expected_frame_origin).await
                {
                    if wb.observed_origins.contains_key(&expected_frame_origin) {
                        wb.record_origin_local_storage(
                            origin.origin.clone(),
                            origin.local_storage.clone(),
                        );
                    }
                    seen_origins.insert(origin.origin.clone());
                    if !origin.local_storage.is_empty() || !origin.session_storage.is_empty() {
                        origins.push(origin);
                    }
                }
            }
            wb.client().switch_to_frame(None).await?;
        }
        let active_url = wb.get_url().await.ok().and_then(|u| Url::parse(&u).ok());
        let raw_cookies = wb.get_cookies().await?;
        let live_cookies: Vec<Cookie> = raw_cookies
            .as_array()
            .map(|list| list.iter().map(cookie_from_w3c).collect())
            .unwrap_or_default();
        wb.reconcile_cookies(
            active_url.as_ref(),
            &live_cookies,
            cookie_struct_matches_url,
        );
        append_unique_cookies(&mut cookies, &mut seen_cookies, live_cookies);
        if let Some(expected_top_origin) = active_url
            .as_ref()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.origin().ascii_serialization())
            .filter(|o| o != "null")
        {
            if let Some(origin) = read_verified_origin_storage(wb, &expected_top_origin).await? {
                wb.record_origin_local_storage(origin.origin.clone(), origin.local_storage.clone());
                if seen_origins.insert(origin.origin.clone())
                    && (!origin.local_storage.is_empty() || !origin.session_storage.is_empty())
                {
                    origins.push(origin);
                }
            }
        }
    }

    let now = now_unix_secs();
    {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.observed_cookies
            .retain(|_, cookie| cookie.session || cookie.expires <= 0.0 || cookie.expires > now);
        let mut extra_cookies: Vec<Cookie> = wb.observed_cookies.values().cloned().collect();
        extra_cookies.sort_by(|a, b| {
            a.domain
                .cmp(&b.domain)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.name.cmp(&b.name))
        });
        append_unique_cookies(&mut cookies, &mut seen_cookies, extra_cookies);

        let mut extra_origins: Vec<(&String, &Vec<saved_state::StorageEntry>)> = wb
            .observed_origins
            .iter()
            .filter(|(origin, entries)| !seen_origins.contains(*origin) && !entries.is_empty())
            .collect();
        extra_origins.sort_by_key(|(a, _)| *a);
        for (origin, local_storage) in extra_origins {
            origins.push(saved_state::OriginStorage {
                origin: origin.clone(),
                local_storage: local_storage.clone(),
                session_storage: Vec::new(),
            });
        }
    }

    let restored = if had_frames {
        state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?
            .restore_active_frames()
            .await
    } else {
        Ok(())
    };

    let write_result = (|| -> Result<String, String> {
        let storage_state = saved_state::StorageState { cookies, origins };
        let json = serde_json::to_string_pretty(&storage_state)
            .map_err(|error| format!("Failed to serialize state: {error}"))?;

        let path = match cmd.get("path").and_then(Value::as_str) {
            Some(path) => path.to_string(),
            None => {
                let dir = saved_state::get_sessions_dir();
                let _ = saved_state::create_private_dir(&dir);
                let name = state.session_name.as_deref().unwrap_or("default");
                dir.join(format!(
                    "{}.json",
                    saved_state::state_base_name(name, &state.session_id)?
                ))
                .to_string_lossy()
                .to_string()
            }
        };
        saved_state::write_state_json(&path, &json)
    })();

    let saved = finish_after_restore(write_result, restored)?;
    Ok(json!({ "saved": true, "path": saved }))
}

/// Sets one saved cookie on the current page.
async fn write_cookie(wb: &WebDriverSession, cookie: &Cookie) -> Result<Value, String> {
    wb.client()
        .call(
            Method::POST,
            "/cookie",
            Some(&json!({ "cookie": state_cookie_payload(cookie) })),
        )
        .await
}

/// Writes an origin's saved storage, returning false when the page is on another origin.
async fn write_origin_storage(
    wb: &WebDriverSession,
    origin: &saved_state::OriginStorage,
) -> Result<bool, String> {
    let entries = |items: &[saved_state::StorageEntry]| {
        items
            .iter()
            .map(|entry| json!([entry.name, entry.value]))
            .collect::<Vec<_>>()
    };
    let wrote = wb
        .client()
        .execute_script(
            "if (window.location.origin !== arguments[0]) return false; \
             for (const [key, value] of arguments[1]) localStorage.setItem(key, value); \
             for (const [key, value] of arguments[2]) sessionStorage.setItem(key, value); \
             return true;",
            vec![
                json!(&origin.origin),
                json!(entries(&origin.local_storage)),
                json!(entries(&origin.session_storage)),
            ],
        )
        .await?;
    Ok(wrote.as_bool() == Some(true))
}

/// Whether a page on `landed` can carry state saved for `target`, allowing an http to https upgrade.
fn lands_on(target: &str, landed: &str) -> bool {
    match (Url::parse(target), Url::parse(landed)) {
        (Ok(target), Ok(landed)) => {
            target.host_str() == landed.host_str()
                && (target.scheme() == landed.scheme()
                    || (target.scheme() == "http" && landed.scheme() == "https"))
        }
        _ => false,
    }
}

/// Writes a saved state at the top-level frame, navigating once per origin the current page could
/// not accept, and reports the origins and cookies that were skipped.
async fn apply_saved_state(
    state: &DaemonState,
    storage_state: &saved_state::StorageState,
    navigated: &mut bool,
) -> Result<(Vec<String>, Vec<Value>), String> {
    let wb = session(state)?;
    wb.client().switch_to_frame(None).await?;

    let mut applied = 0usize;
    let mut skipped = Vec::new();
    let mut skipped_cookies = Vec::new();
    let mut groups: BTreeMap<String, (Vec<&Cookie>, Vec<&saved_state::OriginStorage>)> =
        BTreeMap::new();

    for cookie in &storage_state.cookies {
        let written = write_cookie(wb, cookie).await;
        match written {
            Ok(_) => applied += 1,
            Err(error) => {
                let host = cookie.domain.trim_start_matches('.');
                let https = cookie.secure
                    || storage_state.origins.iter().any(|origin| {
                        Url::parse(&origin.origin).is_ok_and(|url| {
                            url.scheme() == "https" && url.host_str() == Some(host)
                        })
                    });
                let origin = saved_state::canonical_origin(&format!(
                    "{}://{host}",
                    if https { "https" } else { "http" }
                ));
                match origin {
                    Some(origin) => groups.entry(origin).or_default().0.push(cookie),
                    None => skipped_cookies.push(json!({
                        "name": cookie.name,
                        "domain": cookie.domain,
                        "error": error,
                    })),
                }
            }
        }
    }

    let current_origin = wb
        .get_url()
        .await
        .ok()
        .and_then(|url| Url::parse(&url).ok())
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    for origin in &storage_state.origins {
        if origin.local_storage.is_empty() && origin.session_storage.is_empty() {
            continue;
        }
        if origin.origin != current_origin {
            match saved_state::canonical_origin(&origin.origin) {
                Some(canonical) => groups.entry(canonical).or_default().1.push(origin),
                None => skipped.push(origin.origin.clone()),
            }
            continue;
        }
        if write_origin_storage(wb, origin).await? {
            applied += 1;
        } else {
            skipped.push(origin.origin.clone());
        }
    }

    for (origin, (cookies, origins)) in groups {
        let url = format!("{origin}/");
        let reason = if let Err(error) = state.ensure_navigation_allowed(&url).await {
            Some(error)
        } else {
            match wb.navigate(&url).await {
                Err(error) => Some(error),
                Ok(()) => {
                    *navigated = true;
                    let landed = wb
                        .get_url()
                        .await
                        .ok()
                        .and_then(|url| Url::parse(&url).ok())
                        .map(|url| url.origin().ascii_serialization());
                    if landed
                        .as_deref()
                        .is_some_and(|landed| lands_on(&origin, landed))
                    {
                        None
                    } else {
                        Some(format!("the driver did not open {origin}"))
                    }
                }
            }
        };
        if let Some(reason) = reason {
            for cookie in cookies {
                skipped_cookies.push(json!({
                    "name": cookie.name,
                    "domain": cookie.domain,
                    "error": reason.clone(),
                }));
            }
            for origin in origins {
                skipped.push(origin.origin.clone());
            }
            continue;
        }
        for cookie in cookies {
            let written = write_cookie(wb, cookie).await;
            match written {
                Ok(_) => applied += 1,
                Err(error) => skipped_cookies.push(json!({
                    "name": cookie.name,
                    "domain": cookie.domain,
                    "error": error,
                })),
            }
        }
        for origin in origins {
            if write_origin_storage(wb, origin).await? {
                applied += 1;
            } else {
                skipped.push(origin.origin.clone());
            }
        }
    }

    let had_saved = !storage_state.cookies.is_empty()
        || storage_state
            .origins
            .iter()
            .any(|origin| !origin.local_storage.is_empty() || !origin.session_storage.is_empty());
    if had_saved && applied == 0 {
        return Err("No saved cookies or storage could be applied to this session".to_string());
    }
    Ok((skipped, skipped_cookies))
}

async fn state_load(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let path = arg(cmd, "path")?;
    let state_json = saved_state::read_state_json(path)?;
    let storage_state: saved_state::StorageState = serde_json::from_str(&state_json)
        .map_err(|error| format!("Invalid state file: {error}"))?;
    if let Some(wb) = state.webdriver.as_mut() {
        capture_current_document_bounded(wb).await;
    }
    let mut navigated = false;
    let applied = apply_saved_state(state, &storage_state, &mut navigated).await;
    let (skipped, skipped_cookies) = if navigated {
        if let Some(wb) = state.webdriver.as_mut() {
            wb.clear_frames();
        }
        state.ref_map.invalidate_all_documents();
        state.active_frame_id = None;
        applied?
    } else {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        finish_after_restore(applied, wb.restore_active_frames().await)?
    };
    if let Some(wb) = state.webdriver.as_mut() {
        let now = now_unix_secs();
        for origin in &storage_state.origins {
            if skipped.iter().any(|s| s == &origin.origin) || origin.local_storage.is_empty() {
                continue;
            }
            wb.merge_origin_local_storage(origin.origin.clone(), origin.local_storage.clone());
        }
        for cookie in &storage_state.cookies {
            let was_skipped = skipped_cookies.iter().any(|entry| {
                entry["name"].as_str() == Some(cookie.name.as_str())
                    && entry["domain"].as_str() == Some(cookie.domain.as_str())
            });
            if was_skipped {
                continue;
            }
            let expired = !cookie.session && cookie.expires > 0.0 && cookie.expires <= now;
            wb.record_set_cookie(cookie.clone(), expired);
        }
    }
    Ok(json!({
        "loaded": true,
        "path": path,
        "skippedOrigins": skipped,
        "skippedCookies": skipped_cookies,
    }))
}

#[cfg(test)]
mod tests;
