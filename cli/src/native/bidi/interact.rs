//! Firefox element pointer commands, raw input, scrolling and dialogs.

use serde_json::{json, Value};

use super::client::Script;
use super::daemon::session;
use super::frame_transform::{self, SETTLE_JS};
use super::input::{
    modifier_actions, modifier_names, mouse_button_mask, mouse_button_name, pointer_click,
    pointer_down, pointer_hover, pointer_mousemove, pointer_move_buttons, pointer_press,
    pointer_release, pointer_up, pointer_wheel, touch_event, touch_swipe_path, touch_tap, Origin,
};
use super::session::BidiSession;
use super::target::{resolve_target, Target};
use crate::native::actions::{
    next_mouse_buttons, raw_mouse, DaemonState, MouseState, PendingDialog, PointerMoveOptions,
};
use crate::native::dom_walk::DOM_ACCESS_JS;
use crate::native::element::{
    actionability_js, blocker_at_js, intercepted_error, not_actionable_error,
};
use crate::native::interaction::PendingRelease;
use crate::native::interaction::{page_scroll_js, ScrollOutcome, CLICK_HREF_JS, SCROLL_BY_JS};
use crate::native::pointer::{ClickPlan, Modifiers, MouseButton};

/// Reports BiDi's in-view center plus the shared actionability and blocker verdicts, after any
/// scroll it needs has settled, together with the viewport the point belongs to.
fn prepare_js(reject_interactive_descendant: bool) -> String {
    let strict = if reject_interactive_descendant {
        "true"
    } else {
        "false"
    };
    let blocker = blocker_at_js();
    let actionability = actionability_js();
    format!(
        r#"async function() {{
            {DOM_ACCESS_JS}
            {SETTLE_JS}
            const el = this;
            const inView = (r) => r && r.width > 0 && r.height > 0 &&
                r.bottom > 0 && r.right > 0 &&
                r.top < (window.innerHeight || document.documentElement.clientHeight) &&
                r.left < (window.innerWidth || document.documentElement.clientWidth);
            const measure = () => {{
                const connected = get(el, 'isConnected') && get(el, 'ownerDocument') === document;
                const rect = call(el, 'getClientRects')[0];
                if (!rect || rect.width <= 0 || rect.height <= 0) {{
                    return {{ x: 0, y: 0, width: 0, height: 0, visible: false, inView: false, connected: connected }};
                }}
                const left = Math.max(0, Math.min(rect.x, rect.x + rect.width));
                const right = Math.min(window.innerWidth, Math.max(rect.x, rect.x + rect.width));
                const top = Math.max(0, Math.min(rect.y, rect.y + rect.height));
                const bottom = Math.min(window.innerHeight, Math.max(rect.y, rect.y + rect.height));
                return {{ x: Math.floor((left + right) / 2), y: Math.floor((top + bottom) / 2), stableX: rect.x, stableY: rect.y, width: rect.width, height: rect.height, visible: true, inView: inView(rect), connected: connected }};
            }};
            let point = measure();
            if (point.visible && point.inView && typeof get(el, 'scrollIntoView') === 'function') {{
                call(el, 'scrollIntoView', {{ block: 'nearest', inline: 'nearest', behavior: 'instant' }});
                const next = measure();
                if (next.stableX !== point.stableX || next.stableY !== point.stableY) {{
                    const settled = await frameSettle(measure);
                    if (!settled.stable) {{
                        return {{ error: settled.value && settled.value.connected === false
                            ? 'the target is no longer in the page'
                            : 'the page kept moving while the target was scrolled into view' }};
                    }}
                    point = settled.value;
                }} else {{
                    point = next;
                }}
            }}
            for (let attempt = 0; attempt < 3 && point.visible && !point.inView; attempt++) {{
                call(el, 'scrollIntoView', {{ block: 'center', inline: 'center', behavior: 'instant' }});
                const settled = await frameSettle(measure);
                if (!settled.stable) {{
                    return {{ error: settled.value && settled.value.connected === false
                        ? 'the target is no longer in the page'
                        : 'the page kept moving while the target was scrolled into view' }};
                }}
                point = settled.value;
            }}
            if (point.connected === false) {{
                return {{ error: 'the target is no longer in the page' }};
            }}
            const viewport = {{ width: window.innerWidth, height: window.innerHeight }};
            if (!point.visible) {{
                return {{ x: 0, y: 0, reason: 'not visible', blocker: null, viewport: viewport }};
            }}
            const blockerAt = {blocker};
            const notActionable = {actionability};
            const blocker = blockerAt(document, el, point.x, point.y, {strict});
            const reachable = point.x >= 0 && point.y >= 0 && point.x < window.innerWidth && point.y < window.innerHeight;
            return {{ x: point.x, y: point.y, reason: notActionable(el, reachable), blocker: blocker, viewport: viewport }};
        }}"#
    )
}

#[derive(Clone, Copy)]
pub(super) enum PointerAction {
    Click,
    DoubleClick,
    Hover,
    Tap,
    Drag,
    Check,
    Raw,
}

impl PointerAction {
    fn requires_actionable(self) -> bool {
        matches!(self, Self::Click | Self::DoubleClick)
    }

    fn reports_dialog(self) -> bool {
        matches!(
            self,
            Self::Click | Self::DoubleClick | Self::Tap | Self::Drag
        )
    }
}

pub(super) struct ActionOutcome {
    pub dialog_opened: bool,
    pub value: Value,
}

struct PointerState<'a> {
    mouse: &'a mut MouseState,
    pending_release: &'a mut Option<PendingRelease>,
}

struct PointerPlan {
    context: String,
    position: (f64, f64),
    action: PointerAction,
    actions: Value,
    value: Value,
}

const PREPARE_ATTEMPTS: usize = 2;

/// The target's point in its own viewport, with the viewport size the page reported for it.
struct TargetPoint {
    position: (f64, f64),
    viewport: Option<(f64, f64)>,
}

/// Scrolls the target into view and applies the shared actionability and blocker checks. The
/// geometry is read in the isolated sandbox, so the page cannot choose the point the pointer
/// state records.
pub(super) async fn prepare(
    ff: &BidiSession,
    target: &Target,
    label: &str,
    action: PointerAction,
) -> Result<(f64, f64), String> {
    let mut attempt = 1;
    loop {
        let measured = measure_target(ff, target, action, label).await?;
        if target.context == ff.contexts.active_tab() {
            return Ok(measured.position);
        }
        if !map_through_frames(ff, &target.context, &measured, label).await? {
            return Ok(measured.position);
        }
        let rechecked = measure_target(ff, target, action, label).await?;
        if rechecked.position == measured.position {
            return Ok(rechecked.position);
        }
        if attempt == PREPARE_ATTEMPTS {
            return Err(format!(
                "Element '{label}' kept moving while its frame was scrolled into view, so the input would land on stale coordinates. Wait for the page to settle and try again."
            ));
        }
        attempt += 1;
    }
}

/// Reads the target's point in its own viewport, waiting for the page to settle after a scroll.
async fn measure_target(
    ff: &BidiSession,
    target: &Target,
    action: PointerAction,
    label: &str,
) -> Result<TargetPoint, String> {
    let result = ff
        .bidi
        .call_function_on_in_sandbox(
            &target.context,
            super::client::SANDBOX,
            &prepare_js(matches!(action, PointerAction::Check)),
            target.node_ref(),
        )
        .await?;
    if let Some(error) = result["error"].as_str() {
        return Err(format!(
            "Element '{label}' could not be prepared: {error}. Wait for the page to settle and try again."
        ));
    }
    if action.requires_actionable() {
        if let Some(reason) = result["reason"].as_str() {
            return Err(not_actionable_error(label, reason));
        }
    }
    if let Some(blocker) = result["blocker"].as_str() {
        return Err(intercepted_error(label, blocker));
    }
    let position = (
        result["x"].as_f64().unwrap_or(0.0),
        result["y"].as_f64().unwrap_or(0.0),
    );
    Ok(TargetPoint {
        position,
        viewport: reported_viewport(&result),
    })
}

/// Maps the target's point out through the frames holding it, checking each frame's own blocker at
/// the mapped point and waiting for the page to settle after a scroll. Reports whether any frame
/// had to scroll, so the caller can revalidate the target afterwards.
async fn map_through_frames(
    ff: &BidiSession,
    context: &str,
    measured: &TargetPoint,
    label: &str,
) -> Result<bool, String> {
    let tree = frame_transform::tree(ff).await?;
    let hops =
        frame_transform::path(&tree, context).ok_or("Firefox could not find the click context")?;
    let mut point = measured.position;
    let mut viewport = measured.viewport;
    if !point.0.is_finite() || !point.1.is_finite() {
        return Err("Firefox reported a click point it cannot describe".to_string());
    }
    let mut scrolled = false;
    for (parent, child) in hops.iter().rev() {
        let child_viewport = match viewport {
            Some(viewport) => viewport,
            None => frame_transform::viewport(ff, child).await?,
        };
        let frame = frame_transform::verified_frame(ff, parent, child).await?;
        let js = frame_transform::hop_js(point, child_viewport);
        let mapped = ff
            .bidi
            .call_function_on_in_sandbox(parent, super::client::SANDBOX, &js, frame)
            .await?;
        if let Some(error) = mapped["error"].as_str() {
            return Err(frame_transform::hop_error(label, error));
        }
        if let Some(blocker) = mapped["blocker"].as_str() {
            return Err(intercepted_error(label, blocker));
        }
        point = (
            mapped["x"]
                .as_f64()
                .ok_or("Firefox could not map the click point")?,
            mapped["y"]
                .as_f64()
                .ok_or("Firefox could not map the click point")?,
        );
        viewport = reported_viewport(&mapped);
        scrolled |= mapped["scrolled"].as_bool().unwrap_or(false);
    }
    Ok(scrolled)
}

/// The viewport a geometry reply reports, when it is usable for a mapping.
fn reported_viewport(value: &Value) -> Option<(f64, f64)> {
    let width = value["viewport"]["width"].as_f64()?;
    let height = value["viewport"]["height"].as_f64()?;
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0)
        .then_some((width, height))
}

pub(super) async fn perform_actions(
    ff: &BidiSession,
    context: &str,
    actions: Value,
) -> Result<bool, String> {
    let reply = ff
        .race_prompt(
            context,
            ff.bidi.send(
                "input.performActions",
                json!({"context": context, "actions": actions}),
            ),
        )
        .await?;
    Ok(reply.is_none())
}

/// Converts a point from a frame's viewport to the top-level viewport the pointer state is kept in,
/// so it has to run before the input that moves the pointer: a dialog that input opens would block
/// every later browser call. The path comes from the browser's context tree and each hop from a
/// verified frame handle, so nothing the page computes decides where the pointer is recorded.
async fn to_root_position(
    ff: &BidiSession,
    context: &str,
    position: (f64, f64),
) -> Result<(f64, f64), String> {
    if context == ff.contexts.active_tab() {
        return Ok(position);
    }
    let tree = frame_transform::tree(ff).await?;
    let hops =
        frame_transform::path(&tree, context).ok_or("Firefox could not find the mouse context")?;
    frame_transform::to_root(ff, &hops, position).await
}

/// The inverse of `to_root_position`: a point in the top-level viewport expressed in `context`.
async fn to_context_position(
    ff: &BidiSession,
    context: &str,
    position: (f64, f64),
) -> Result<(f64, f64), String> {
    if context == ff.contexts.active_tab() {
        return Ok(position);
    }
    let tree = frame_transform::tree(ff).await?;
    let hops =
        frame_transform::path(&tree, context).ok_or("Firefox could not find the mouse context")?;
    frame_transform::to_context(ff, &hops, position).await
}

async fn local_mouse_position(state: &DaemonState) -> Result<(f64, f64), String> {
    let ff = state.bidi.as_ref().ok_or("Browser not launched")?;
    to_context_position(
        ff,
        ff.contexts.active(),
        (state.mouse_state.x, state.mouse_state.y),
    )
    .await
}

fn commit_mouse_position(mouse_state: &mut MouseState, position: (f64, f64)) {
    (mouse_state.x, mouse_state.y) = position;
}

fn apply_mouse_action(mouse_state: &mut MouseState, action: &Value) {
    let mask = action["button"]
        .as_u64()
        .map(|button| mouse_button_mask(button as u8))
        .unwrap_or_default();
    match action["type"].as_str() {
        Some("pointerDown") => mouse_state.buttons |= mask,
        Some("pointerUp") => mouse_state.buttons &= !mask,
        _ => {}
    }
}

/// The tab that hosts `context`, cached while the context is still in the tree.
fn host_tab(ff: &BidiSession, context: &str) -> String {
    match ff.contexts.tab_of(context) {
        Some(tab) => tab.to_string(),
        None => ff.contexts.active_tab().to_string(),
    }
}

/// The hold a dialog interrupted: the point in the hold's own viewport, which is what a release in
/// that context takes, and the top-level point the pointer state already holds for a release in the
/// owning tab once that context is gone.
fn hold_release(
    context: &str,
    owner_tab: &str,
    position: (f64, f64),
    owner_position: (f64, f64),
    button: Option<MouseButton>,
    modifiers: Modifiers,
) -> PendingRelease {
    PendingRelease {
        session_id: context.to_string(),
        owner_tab: Some(owner_tab.to_string()),
        blocked: true,
        owner_position,
        x: position.0,
        y: position.1,
        button,
        click_count: 1,
        modifiers,
    }
}

/// Notes a button a dialog left held, so it is released once the dialog closes. Nothing is asked of
/// the browser here: a prompt is open, and the owning tab's point is the already committed one.
fn defer_release(
    mouse: &MouseState,
    pending_release: &mut Option<PendingRelease>,
    context: &str,
    owner_tab: &str,
    position: (f64, f64),
) {
    let held = (0..=4).find(|button| mouse.buttons & mouse_button_mask(*button) != 0);
    if let (None, Some(button)) = (pending_release.as_ref(), held) {
        let button = MouseButton::parse(mouse_button_name(button)).unwrap_or_default();
        *pending_release = Some(hold_release(
            context,
            owner_tab,
            position,
            (mouse.x, mouse.y),
            Some(button),
            Modifiers::default(),
        ));
    }
}

/// Notes the modifier keys a dialog left held, so they are released once it closes. Keys the same
/// hold already waits on are merged into it.
fn defer_modifier_release(
    state: &mut DaemonState,
    context: &str,
    owner_tab: &str,
    modifiers: Modifiers,
) {
    if modifiers.is_empty() {
        return;
    }
    if let Some(release) = state.pending_pointer_release.as_mut() {
        if release.session_id == context && release.owner_tab() == owner_tab && release.blocked {
            release.modifiers = release.modifiers.union(modifiers);
            return;
        }
    }
    let point = (state.mouse_state.x, state.mouse_state.y);
    state.pending_pointer_release = Some(hold_release(
        context, owner_tab, point, point, None, modifiers,
    ));
}

/// Moves the mouse along the planned path and records where it landed. Points on the way are
/// kept inside the viewport Firefox accepts points in; the destination is sent as asked.
async fn move_mouse(
    ff: &BidiSession,
    mouse_state: &mut MouseState,
    context: &str,
    to: (f64, f64),
    options: &PointerMoveOptions,
) -> Result<bool, String> {
    let from = to_context_position(ff, context, (mouse_state.x, mouse_state.y)).await?;
    let root = to_root_position(ff, context, to).await?;
    let mut path = pointer_mousemove(from, to, options);
    let edge = ff
        .bidi
        .call_function_in_sandbox(
            context,
            super::client::SANDBOX,
            "() => [innerWidth - 1, innerHeight - 1]",
            vec![],
        )
        .await?;
    if let (Some(right), Some(bottom)) = (edge[0].as_f64(), edge[1].as_f64()) {
        let steps = path[0]["actions"].as_array_mut().into_iter().flatten();
        for step in steps.rev().skip(1) {
            step["x"] = json!(step["x"].as_f64().unwrap_or(0.0).clamp(0.0, right.max(0.0)));
            step["y"] = json!(step["y"]
                .as_f64()
                .unwrap_or(0.0)
                .clamp(0.0, bottom.max(0.0)));
        }
    }
    let dialog_opened = perform_actions(ff, context, path).await?;
    commit_mouse_position(mouse_state, root);
    Ok(dialog_opened)
}

/// Performs a pointer batch. With motion, the shared path moves the pointer first and drops the
/// batch's own moves. Single-press gestures send one request per step so a dialog stops later
/// steps. Multi-press gestures (`dblclick`) share one request because Firefox resets its click
/// count between `input.performActions` calls; WebDriver BiDi cannot cancel an in-flight chain,
/// so with `--no-auto-dialog` any press queued after a dialog opens runs once the dialog closes.
async fn perform_pointer(
    ff: &BidiSession,
    state: PointerState<'_>,
    plan: PointerPlan,
    motion: Option<&PointerMoveOptions>,
) -> Result<ActionOutcome, String> {
    let PointerPlan {
        context,
        position,
        action,
        actions,
        mut value,
    } = plan;
    let owner_tab = host_tab(ff, &context);
    let mouse_source = actions
        .as_array()
        .and_then(|sources| sources.first())
        .filter(|source| {
            source["type"] == "pointer" && source["parameters"]["pointerType"] == "mouse"
        });
    let mut dialog_opened = match (motion, mouse_source) {
        (Some(options), Some(_)) => {
            move_mouse(ff, state.mouse, &context, position, options).await?
        }
        _ => false,
    };
    if let Some(source) = mouse_source {
        let steps = source["actions"].as_array().cloned().unwrap_or_default();
        let multi = steps.iter().filter(|s| s["type"] == "pointerDown").count() > 1;
        let pressing = |s: &Value| multi && s["type"] != "pointerMove";
        for batch in steps.chunk_by(|a, b| pressing(a) && pressing(b)) {
            if dialog_opened {
                break;
            }
            if motion.is_some() && batch[0]["type"] == "pointerMove" {
                continue;
            }
            let request = json!([{
                "type": "pointer",
                "id": source["id"],
                "parameters": source["parameters"],
                "actions": batch,
            }]);
            let point = batch
                .iter()
                .rev()
                .find(|a| a["type"] == "pointerMove")
                .map(|a| {
                    if a["origin"] == "viewport" {
                        match (a["x"].as_f64(), a["y"].as_f64()) {
                            (Some(x), Some(y)) => (x, y),
                            _ => position,
                        }
                    } else {
                        position
                    }
                });
            let root = match point {
                Some(point) => Some(to_root_position(ff, &context, point).await?),
                None => None,
            };
            dialog_opened = perform_actions(ff, &context, request).await?;
            if let Some(root) = root {
                commit_mouse_position(state.mouse, root);
            }
            for pointer_action in batch {
                apply_mouse_action(state.mouse, pointer_action);
                match pointer_action["type"].as_str() {
                    Some("pointerDown") if dialog_opened && state.pending_release.is_none() => {
                        if let Some(button) = pointer_action["button"].as_u64() {
                            let button = MouseButton::parse(mouse_button_name(button as u8))
                                .unwrap_or_default();
                            *state.pending_release = Some(hold_release(
                                &context,
                                &owner_tab,
                                position,
                                (state.mouse.x, state.mouse.y),
                                Some(button),
                                Modifiers::default(),
                            ));
                        }
                    }
                    _ => {}
                }
                if let Some(button) = state
                    .pending_release
                    .as_ref()
                    .and_then(|release| release.button)
                {
                    state.mouse.buttons |= button.mask();
                }
            }
        }
    } else {
        let root = if matches!(action, PointerAction::Tap) {
            None
        } else {
            Some(to_root_position(ff, &context, position).await?)
        };
        dialog_opened = perform_actions(ff, &context, actions).await?;
        if let Some(root) = root {
            commit_mouse_position(state.mouse, root);
        }
    }
    if dialog_opened {
        defer_release(
            state.mouse,
            state.pending_release,
            &context,
            &owner_tab,
            position,
        );
    }
    if dialog_opened && action.reports_dialog() {
        value["dialogOpened"] = json!(true);
    }
    Ok(ActionOutcome {
        dialog_opened,
        value,
    })
}

/// Runs one element pointer action: positions the pointer, then presses its buttons.
async fn act_pointer(
    state: &mut DaemonState,
    cmd: &Value,
    target: &Target,
    label: &str,
    action: PointerAction,
    actions: Value,
    value: Value,
) -> Result<ActionOutcome, String> {
    let options = PointerMoveOptions::from_cmd(cmd, state);
    let ff = state.bidi.as_ref().ok_or("Browser not launched")?;
    let position = prepare(ff, target, label, action).await?;
    perform_pointer(
        ff,
        PointerState {
            mouse: &mut state.mouse_state,
            pending_release: &mut state.pending_pointer_release,
        },
        PointerPlan {
            context: target.context.clone(),
            position,
            action,
            actions,
            value,
        },
        Some(&options),
    )
    .await
}

/// Performs one pointer step of a drag, reporting whether it opened a dialog.
async fn drag_step(
    ff: &BidiSession,
    mouse: &mut MouseState,
    pending_release: &mut Option<PendingRelease>,
    context: &str,
    position: (f64, f64),
    actions: Value,
) -> Result<bool, String> {
    perform_pointer(
        ff,
        PointerState {
            mouse,
            pending_release,
        },
        PointerPlan {
            context: context.to_string(),
            position,
            action: PointerAction::Drag,
            actions,
            value: json!({}),
        },
        None,
    )
    .await
    .map(|outcome| outcome.dialog_opened)
}

pub(super) async fn act_element(
    state: &mut DaemonState,
    target: &Target,
    label: &str,
    action: PointerAction,
    actions: Value,
    value: Value,
) -> Result<ActionOutcome, String> {
    act_pointer(state, &Value::Null, target, label, action, actions, value).await
}

async fn act_raw(
    state: &mut DaemonState,
    actions: Value,
    position: (f64, f64),
    value: Value,
) -> Result<ActionOutcome, String> {
    let (ff, mouse_state, pending_release) = (
        &state.bidi,
        &mut state.mouse_state,
        &mut state.pending_pointer_release,
    );
    let ff = ff.as_ref().ok_or("Browser not launched")?;
    let context = ff.contexts.active().to_string();
    perform_pointer(
        ff,
        PointerState {
            mouse: mouse_state,
            pending_release,
        },
        PointerPlan {
            context,
            position,
            action: PointerAction::Raw,
            actions,
            value,
        },
        None,
    )
    .await
}

/// Clicks a ref or selector with Chrome's click rules.
pub async fn click(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    click_with(cmd, state, 1, PointerAction::Click).await
}

/// Decodes the click the way Chrome does, then presses the requested button the requested number
/// of times while holding any requested modifier keys.
async fn click_with(
    cmd: &Value,
    state: &mut DaemonState,
    default_count: u8,
    action: PointerAction,
) -> Result<Value, String> {
    let plan = ClickPlan::from_command(cmd, default_count)?;
    let selector = cmd
        .get("selector")
        .and_then(Value::as_str)
        .ok_or("Missing 'selector' parameter")?;
    let ClickPlan::Pointer(spec) = plan else {
        return click_new_tab(selector, state).await;
    };
    let target = resolve_target(state, selector).await?;
    let top_context = {
        let ff = session(state)?;
        ff.contexts
            .tab_of(&target.context)
            .unwrap_or_else(|| ff.contexts.active_tab())
            .to_string()
    };
    let keys = spec.modifiers.key_names();
    let actions = pointer_click(
        &Origin::Element(target.shared_id.clone()),
        spec.button,
        u32::from(spec.count),
    );
    if hold_modifiers(state, &target.context, &keys, "keyDown").await? {
        defer_modifier_release(state, &target.context, &top_context, spec.modifiers);
        return Ok(json!({ "clicked": selector, "dialogOpened": true }));
    }
    let outcome = act_pointer(
        state,
        cmd,
        &target,
        selector,
        action,
        actions,
        json!({ "clicked": selector }),
    )
    .await;
    match outcome {
        Ok(outcome) if outcome.dialog_opened => {
            defer_modifier_release(state, &target.context, &top_context, spec.modifiers);
            Ok(outcome.value)
        }
        Ok(mut outcome) => {
            if release_modifiers(state, &target.context, &top_context, &keys).await?
                && action.reports_dialog()
            {
                outcome.value["dialogOpened"] = json!(true);
            }
            Ok(outcome.value)
        }
        Err(error) => {
            if dialog_holds_tab(state.pending_dialog.as_ref(), &top_context) {
                defer_modifier_release(state, &target.context, &top_context, spec.modifiers);
            } else {
                let _ = release_modifiers(state, &target.context, &top_context, &keys).await;
            }
            Err(error)
        }
    }
}

/// Presses or releases the modifier keys for one gesture so they stay held across it, reporting
/// whether a prompt took the command before it answered.
async fn hold_modifiers(
    state: &mut DaemonState,
    context: &str,
    keys: &[&str],
    event_type: &str,
) -> Result<bool, String> {
    if keys.is_empty() {
        return Ok(false);
    }
    let ff = state.bidi.as_ref().ok_or("Browser not launched")?;
    perform_actions(ff, context, modifier_actions(event_type, keys)).await
}

/// Releases held modifier keys, falling back to the owning top-level tab if the click removed its
/// containing iframe. Reports whether a prompt took the release before it answered.
async fn release_modifiers(
    state: &mut DaemonState,
    target_context: &str,
    top_context: &str,
    keys: &[&str],
) -> Result<bool, String> {
    if keys.is_empty() {
        return Ok(false);
    }
    let first = hold_modifiers(state, target_context, keys, "keyUp").await;
    if let Ok(preempted) = &first {
        return Ok(*preempted);
    }
    if top_context == target_context {
        return first;
    }
    hold_modifiers(state, top_context, keys, "keyUp").await
}

/// Opens the target link in a new tab, returning Chrome's `{clicked, newTab, url}` shape.
async fn click_new_tab(selector: &str, state: &mut DaemonState) -> Result<Value, String> {
    let target = resolve_target(state, selector).await?;
    let href = session(state)?
        .bidi
        .call_function(
            &target.context,
            CLICK_HREF_JS,
            Some(target.node_ref()),
            Vec::new(),
        )
        .await?;
    let Some(href) = href.as_str().map(str::to_string) else {
        return Err(format!(
            "Element '{selector}' does not have an href attribute. --new-tab only works on links."
        ));
    };
    super::tabs::tab_new(&json!({ "url": href }), state).await?;
    Ok(json!({ "clicked": selector, "newTab": true, "url": href }))
}

/// Double-clicks a ref or selector.
pub async fn dblclick(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    click_with(cmd, state, 2, PointerAction::DoubleClick).await
}

/// Moves the mouse over a ref or selector.
pub async fn hover(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(Value::as_str)
        .ok_or("Missing 'selector' parameter")?;
    let target = resolve_target(state, selector).await?;
    let actions = pointer_hover(&Origin::Element(target.shared_id.clone()));
    Ok(act_pointer(
        state,
        cmd,
        &target,
        selector,
        PointerAction::Hover,
        actions,
        json!({ "hovered": selector }),
    )
    .await?
    .value)
}

/// Taps a ref or selector with a touch pointer.
pub async fn tap(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(Value::as_str)
        .ok_or("Missing 'selector' parameter")?;
    let target = resolve_target(state, selector).await?;
    let actions = touch_tap(&Origin::Element(target.shared_id.clone()));
    Ok(act_element(
        state,
        &target,
        selector,
        PointerAction::Tap,
        actions,
        json!({ "tapped": selector }),
    )
    .await?
    .value)
}

/// Swipes by direction or between two viewport points. The fingers a previous `input_touch`
/// pressed stay held, so a later end still releases them instead of stranding them on the page.
pub async fn swipe(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let start_x = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);

    let (end_x, end_y, direction) = match cmd.get("direction").and_then(Value::as_str) {
        Some(direction) => {
            let distance = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
            let (dx, dy) = match direction {
                "down" => (0.0, distance),
                "left" => (-distance, 0.0),
                "right" => (distance, 0.0),
                _ => (0.0, -distance),
            };
            (start_x + dx, start_y + dy, Some(direction))
        }
        None => (
            cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0),
            cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0),
            None,
        ),
    };

    let actions = touch_swipe_path(
        &Origin::Viewport {
            x: start_x,
            y: start_y,
        },
        &Origin::Viewport { x: end_x, y: end_y },
        10,
    );
    let ff = session(state)?;
    perform_actions(ff, ff.contexts.active(), actions).await?;

    Ok(match direction {
        Some(direction) => json!({ "swiped": direction }),
        None => json!({
            "swiped": true,
            "from": [start_x, start_y],
            "to": [end_x, end_y],
        }),
    })
}

/// Drags between selectors or refs using DOM events for HTML5 sources and pointer input otherwise.
pub async fn drag(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let source = cmd
        .get("source")
        .and_then(Value::as_str)
        .ok_or("Missing 'source' parameter")?;
    let target_selector = cmd
        .get("target")
        .and_then(Value::as_str)
        .ok_or("Missing 'target' parameter")?;
    let source_target = resolve_target(state, source).await?;
    let target = resolve_target(state, target_selector).await?;
    if source_target.context != target.context {
        return Err("Dragging between different frames is not supported on BiDi".to_string());
    }

    let options = PointerMoveOptions::from_cmd(cmd, state);
    let (firefox, mouse_state, pending_release) = (
        &state.bidi,
        &mut state.mouse_state,
        &mut state.pending_pointer_release,
    );
    let ff = firefox.as_ref().ok_or("Browser not launched")?;
    let top_level = source_target.context == ff.contexts.active_tab();
    let context = source_target.context.clone();
    let (sx, sy) = prepare(ff, &source_target, source, PointerAction::Drag).await?;
    let html5 = ff
        .bidi
        .call_function(
            &source_target.context,
            "function() { return this.draggable === true; }",
            Some(source_target.node_ref()),
            vec![],
        )
        .await?;
    if html5 == true {
        let (tx, ty) = prepare(ff, &target, target_selector, PointerAction::Drag).await?;
        let root = to_root_position(ff, &source_target.context, (tx, ty)).await?;
        let completed = ff.race_prompt(
            &source_target.context,
            ff.bidi.call_function(
                &source_target.context,
                r#"function(target, points) {
                    const dataTransfer = new DataTransfer();
                    dataTransfer.effectAllowed = 'all';
                    const uri = this.localName === 'a' ? this.href
                        : this.localName === 'img' ? this.currentSrc || this.src : null;
                    if (uri) {
                        dataTransfer.setData('text/uri-list', uri);
                        dataTransfer.setData('text/plain', uri);
                        dataTransfer.setData('text/html', this.outerHTML);
                    }
                    const fire = (node, type, x, y) => node.dispatchEvent(new DragEvent(type, {
                        bubbles: true, cancelable: true, composed: true,
                        clientX: x, clientY: y, dataTransfer,
                    }));
                    const rect = this.getBoundingClientRect();
                    const sx = rect.x + rect.width / 2;
                    const sy = rect.y + rect.height / 2;
                    const [tx, ty] = points;
                    if (!fire(this, 'dragstart', sx, sy)) return;
                    const allowed = {
                        none: [], copy: ['copy'], link: ['link'], move: ['move'],
                        copyLink: ['copy', 'link'], copyMove: ['copy', 'move'],
                        linkMove: ['link', 'move'], all: ['copy', 'link', 'move'],
                        uninitialized: ['copy', 'link', 'move'],
                    }[dataTransfer.effectAllowed];
                    dataTransfer.dropEffect = allowed[0] || 'none';
                    fire(target, 'dragenter', tx, ty);
                    if (!fire(target, 'dragover', tx, ty) && allowed.includes(dataTransfer.dropEffect)) {
                        fire(target, 'drop', tx, ty);
                    } else {
                        dataTransfer.dropEffect = 'none';
                    }
                    fire(this, 'dragend', tx, ty);
                }"#,
                Some(source_target.node_ref()),
                vec![target.node_ref(), json!([tx, ty])],
            ),
        )
        .await?;
        if completed.is_none() {
            return Ok(json!({
                "dragged": false,
                "source": source,
                "target": target_selector,
                "dialogOpened": true,
            }));
        }
        commit_mouse_position(mouse_state, root);
        if top_level {
            mouse_state.buttons = 0;
        }
        return Ok(json!({ "dragged": true, "source": source, "target": target_selector }));
    }
    let mut release_at = (sx, sy);
    let mut dialog_opened = false;
    let result: Result<(), String> = async {
        dialog_opened = move_mouse(ff, mouse_state, &context, (sx, sy), &options).await?;
        if !dialog_opened {
            dialog_opened = drag_step(
                ff,
                mouse_state,
                pending_release,
                &context,
                (sx, sy),
                pointer_press("left"),
            )
            .await?;
        }
        if !dialog_opened {
            let point = prepare(ff, &target, target_selector, PointerAction::Drag).await?;
            release_at = point;
            dialog_opened = move_mouse(ff, mouse_state, &context, point, &options).await?;
            if !dialog_opened {
                dialog_opened = drag_step(
                    ff,
                    mouse_state,
                    pending_release,
                    &context,
                    point,
                    pointer_release("left"),
                )
                .await?;
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let _ = drag_step(
            ff,
            mouse_state,
            pending_release,
            &context,
            release_at,
            pointer_release("left"),
        )
        .await;
        return Err(error);
    }
    if dialog_opened {
        defer_release(
            mouse_state,
            pending_release,
            &context,
            &host_tab(ff, &context),
            release_at,
        );
        return Ok(json!({
            "dragged": false,
            "source": source,
            "target": target_selector,
            "dialogOpened": true,
        }));
    }
    Ok(json!({ "dragged": true, "source": source, "target": target_selector }))
}

/// The selector could not be resolved. A clean message replaces the page's own
/// exception text, which is not a useful daemon error. Every other error (a
/// closed connection, a timeout, a stale or unknown ref) is the browser's answer
/// and reaches the agent unchanged.
fn scroll_target_error(selector: &str, error: String) -> String {
    let ours = ["Unknown ref", "Stale ref for", "Element not found"];
    if ours.iter().any(|prefix| error.starts_with(prefix)) {
        return error;
    }
    if !error.starts_with("Could not resolve selector") {
        return error;
    }
    if selector.starts_with('@') {
        format!("Unknown or stale ref: {selector}. Run snapshot again and use a fresh ref.")
    } else {
        format!("Element not found: {selector}")
    }
}

/// Scrolls an element, or the page when no selector is given.
pub async fn scroll(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let (dx, dy) = crate::native::interaction::scroll_delta(cmd);
    let smooth = state.settings.smooth_scrolling();

    let outcome = if let Some(selector) = cmd.get("selector").and_then(Value::as_str) {
        let target = resolve_target(state, selector)
            .await
            .map_err(|error| scroll_target_error(selector, error))?;
        let reply = session(state)?
            .bidi
            .run_function(
                &target.context,
                SCROLL_BY_JS,
                target.node_ref(),
                vec![json!(dx), json!(dy), json!(smooth)],
            )
            .await
            .map_err(|error| error.to_string())?;
        match reply {
            Script::Returned(value) => ScrollOutcome::from_page_value(&value),
            // A page that throws is a scroll that did not move, not an error.
            Script::Threw(_) => ScrollOutcome::default(),
        }
    } else {
        let value = session(state)?
            .eval_lenient(&page_scroll_js(dx, dy, smooth))
            .await?;
        ScrollOutcome::from_page_value(&value)
    };
    Ok(json!({
        "scrolled": outcome.scrolled,
        "x": outcome.x,
        "y": outcome.y,
    }))
}

fn validate_raw_mouse(cmd: &Value) -> Result<(), String> {
    if cmd.get("clickCount").is_some() {
        return Err("Raw clickCount is not supported on BiDi".to_string());
    }
    Ok(())
}

/// Raw mouse dispatch: move, press, release or wheel at viewport coordinates.
pub async fn mouse(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    validate_raw_mouse(cmd)?;
    let event_type = cmd
        .get("eventType")
        .and_then(Value::as_str)
        .unwrap_or("mouseMoved");
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("none");
    let origin = Origin::Viewport { x, y };
    let actions = match event_type {
        "mousePressed" => pointer_down(&origin, button),
        "mouseReleased" => pointer_up(&origin, button),
        "mouseWheel" => pointer_wheel(&origin, 0.0, 0.0),
        _ => pointer_hover(&origin),
    };

    Ok(
        act_raw(state, actions, (x, y), json!({ "dispatched": event_type }))
            .await?
            .value,
    )
}

/// Moves to viewport coordinates using the requested timing, steps and input mode.
pub async fn mousemove(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let options = PointerMoveOptions::from_cmd(cmd, state);
    let ff = state.bidi.as_ref().ok_or("Browser not launched")?;
    let context = ff.contexts.active().to_string();
    move_mouse(ff, &mut state.mouse_state, &context, (x, y), &options).await?;
    Ok(json!({ "moved": true, "x": x, "y": y }))
}

/// Presses a mouse button at the last known position.
pub async fn mousedown(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("left");
    let position = local_mouse_position(state).await?;
    let origin = Origin::Viewport {
        x: position.0,
        y: position.1,
    };
    Ok(act_raw(
        state,
        pointer_down(&origin, button),
        position,
        json!({ "pressed": true }),
    )
    .await?
    .value)
}

/// Releases a mouse button at the last known position.
pub async fn mouseup(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("left");
    let position = local_mouse_position(state).await?;
    let origin = Origin::Viewport {
        x: position.0,
        y: position.1,
    };
    Ok(act_raw(
        state,
        pointer_up(&origin, button),
        position,
        json!({ "released": true }),
    )
    .await?
    .value)
}

async fn raw_position(cmd: &Value, state: &DaemonState) -> Result<(f64, f64), String> {
    let x = cmd.get("x").and_then(Value::as_f64);
    let y = cmd.get("y").and_then(Value::as_f64);
    match (x, y) {
        (Some(x), Some(y)) => Ok((x, y)),
        _ => {
            let position = local_mouse_position(state).await?;
            Ok((x.unwrap_or(position.0), y.unwrap_or(position.1)))
        }
    }
}

/// Scrolls at explicit coordinates or the last accepted pointer position.
pub async fn wheel(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let (x, y) = raw_position(cmd, state).await?;
    let delta_x = cmd.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0);
    let delta_y = cmd.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0);
    let actions = pointer_wheel(&Origin::Viewport { x, y }, delta_x, delta_y);

    Ok(act_raw(
        state,
        actions,
        (x, y),
        json!({ "scrolled": true, "deltaX": delta_x, "deltaY": delta_y }),
    )
    .await?
    .value)
}

/// Low-level mouse input, defaulting coordinates to the last known position.
pub async fn input_mouse(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    validate_raw_mouse(cmd)?;
    let raw = raw_mouse(cmd);
    let (x, y) = raw_position(cmd, state).await?;
    let origin = Origin::Viewport { x, y };
    let held = state.mouse_state.buttons;
    let actions = match raw.event_type {
        "mouseWheel" => pointer_wheel(
            &origin,
            raw.delta_x.unwrap_or(0.0),
            raw.delta_y.unwrap_or(0.0),
        ),
        event_type => pointer_move_buttons(
            &origin,
            held,
            next_mouse_buttons(held, event_type, raw.button, raw.buttons),
        ),
    };
    let value = json!({ "dispatched": raw.event_type });
    let mask = raw.modifiers.unwrap_or(0) & 15;
    let mods = Modifiers::from_mask(i64::from(mask)).unwrap_or_default();
    if mods.is_empty() {
        return Ok(act_raw(state, actions, (x, y), value).await?.value);
    }

    let context = session(state)?.contexts.active().to_string();
    let top_context = host_tab(session(state)?, &context);
    let keys = modifier_names(mask);
    if hold_modifiers(state, &context, &keys, "keyDown").await? {
        defer_modifier_release(state, &context, &top_context, mods);
        return Ok(value);
    }
    let outcome = act_raw(state, actions, (x, y), value).await;
    match outcome {
        Ok(outcome) if outcome.dialog_opened => {
            defer_modifier_release(state, &context, &top_context, mods);
            Ok(outcome.value)
        }
        Ok(outcome) => {
            release_modifiers(state, &context, &top_context, &keys).await?;
            Ok(outcome.value)
        }
        Err(error) => {
            if dialog_holds_tab(state.pending_dialog.as_ref(), &top_context) {
                defer_modifier_release(state, &context, &top_context, mods);
            } else {
                let _ = release_modifiers(state, &context, &top_context, &keys).await;
            }
            Err(error)
        }
    }
}

/// Low-level touch input over the supplied points, releasing the previous ones on end. Points are
/// held per top-level context, and recorded only once the batch ran without a prompt taking over.
pub async fn input_touch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let event_type = cmd
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("touchStart");
    let points: Vec<(f64, f64)> = cmd
        .get("touchPoints")
        .and_then(Value::as_array)
        .map(|points| {
            points
                .iter()
                .filter_map(|p| Some((p.get("x")?.as_f64()?, p.get("y")?.as_f64()?)))
                .collect()
        })
        .unwrap_or_default();

    let ff = session(state)?;
    let context = ff.contexts.active().to_string();
    let tab = ff.contexts.active_tab().to_string();
    let held = ff.touches.get(&tab).copied().unwrap_or(0);
    let actions = touch_event(event_type, held, &points);
    if actions
        .as_array()
        .is_some_and(|sources| !sources.is_empty())
        && !perform_actions(ff, &context, actions).await?
    {
        if matches!(event_type, "touchEnd" | "touchCancel") {
            ff.touches.remove(&tab);
        } else {
            ff.touches.insert(tab, points.len());
        }
    }
    Ok(json!({ "dispatched": event_type }))
}

/// Reports, accepts or dismisses the pending JavaScript dialog.
pub async fn dialog(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let response = cmd.get("response").and_then(Value::as_str);

    if response == Some("status") {
        return Ok(dialog_status(state.pending_dialog.as_ref()));
    }

    let accept = response
        .map(|r| r == "accept")
        .or_else(|| cmd.get("accept").and_then(Value::as_bool))
        .unwrap_or(true);
    let prompt_text = cmd.get("promptText").and_then(Value::as_str);
    let known = state
        .pending_dialog
        .as_ref()
        .and_then(|d| d.session_id.clone());
    let context = known
        .clone()
        .or_else(|| {
            state
                .bidi
                .as_ref()
                .map(|ff| ff.contexts.active().to_string())
        })
        .ok_or("Browser not launched")?;

    let mut params = json!({ "context": context.clone(), "accept": accept });
    if let Some(text) = prompt_text {
        params["userText"] = json!(text);
    }
    let result = session(state)?
        .bidi
        .send_raw("browsingContext.handleUserPrompt", params)
        .await;
    if result.is_ok() || result.as_ref().err().is_some_and(prompt_gone) {
        state.pending_dialog = None;
        let (firefox, hold, buttons) = (
            &state.bidi,
            &mut state.pending_pointer_release,
            &mut state.mouse_state.buttons,
        );
        if let Some(ff) = firefox.as_ref() {
            if let Some(release) = hold.as_mut() {
                if closed_prompt_owns_hold(&ff.contexts, release, &context, known.as_deref()) {
                    release.blocked = false;
                }
            }
            release_pending(ff, None, hold, buttons).await;
        }
    }
    result.map_err(|error| error.to_string())?;

    Ok(json!({ "handled": true, "accepted": accept }))
}

/// Releases the button a dialog left held: in the hold's own context while that exists, in its tab
/// otherwise. A release the browser refuses because that context is gone is retried in the tab, a
/// hold whose tab left the tree is dropped, and any other error leaves the hold for a later attempt.
pub(crate) async fn release_pending(
    ff: &BidiSession,
    dialog: Option<&PendingDialog>,
    hold: &mut Option<PendingRelease>,
    buttons: &mut i32,
) {
    let Some(release) = hold.as_ref() else {
        return;
    };
    let Some(owning) = release_owner(ff, release) else {
        retire_release(hold, buttons);
        return;
    };
    if release.blocked || dialog_holds_tab(dialog, owning) {
        return;
    }
    let frame = (release.session_id != owning && ff.contexts.tab_of(&release.session_id).is_some())
        .then(|| release.session_id.clone());
    let context = frame.as_deref().unwrap_or(owning);
    let position = if frame.is_some() {
        (release.x, release.y)
    } else {
        release.owner_position
    };
    let released = send_release(ff, context, position, release).await;
    if released.is_ok() {
        retire_release(hold, buttons);
        return;
    }
    if !released.as_ref().err().is_some_and(context_gone) {
        return;
    }
    if frame.is_none() {
        retire_release(hold, buttons);
        return;
    }
    let retried = send_release(ff, owning, release.owner_position, release).await;
    if retried.is_ok() || retried.as_ref().err().is_some_and(context_gone) {
        retire_release(hold, buttons);
    }
}

fn release_owner<'a>(ff: &'a BidiSession, release: &'a PendingRelease) -> Option<&'a str> {
    ff.contexts
        .tab_of(release.owner_tab())
        .or_else(|| ff.contexts.tab_of(&release.session_id))
}

/// Whether maintenance can retry the release without waiting for a prompt to close.
pub(crate) fn pending_release_ready(
    ff: &BidiSession,
    dialog: Option<&PendingDialog>,
    release: &PendingRelease,
) -> bool {
    release_owner(ff, release).is_none_or(|tab| !release.blocked && !dialog_holds_tab(dialog, tab))
}

/// Sends the release for `release` at `position` in `context` and returns the browser's verdict.
async fn send_release(
    ff: &BidiSession,
    context: &str,
    position: (f64, f64),
    release: &PendingRelease,
) -> Result<(), super::client::BidiError> {
    let origin = Origin::Viewport {
        x: position.0,
        y: position.1,
    };
    let mut actions: Vec<Value> = Vec::new();
    if let Some(button) = release.button {
        if let Some(sources) = pointer_up(&origin, button.name()).as_array() {
            actions.extend(sources.iter().cloned());
        }
    }
    let keys = release.modifiers.key_names();
    if !keys.is_empty() {
        let mut key_source = modifier_actions("keyUp", &keys);
        if release.button.is_some() {
            if let Some(steps) = key_source[0]["actions"].as_array_mut() {
                for _ in 0..2 {
                    steps.insert(0, json!({ "type": "pause", "duration": 0 }));
                }
            }
        }
        if let Some(sources) = key_source.as_array() {
            actions.extend(sources.iter().cloned());
        }
    }
    if actions.is_empty() {
        return Ok(());
    }
    ff.bidi
        .send_raw(
            "input.performActions",
            json!({ "context": context, "actions": actions }),
        )
        .await
        .map(|_| ())
}

/// Drops a hold and clears the single bit it kept pressed.
fn retire_release(hold: &mut Option<PendingRelease>, buttons: &mut i32) {
    if let Some(release) = hold.take() {
        release.clear_pressed(buttons);
    }
}

/// True when a BiDi error means the prompt, context or tab a command targeted is already gone.
fn prompt_gone(error: &super::client::BidiError) -> bool {
    error.code.as_deref() == Some("no such alert") || context_gone(error)
}

fn context_gone(error: &super::client::BidiError) -> bool {
    matches!(
        error.code.as_deref(),
        Some("no such frame" | "no such context" | "no such window")
    )
}

/// True when the recorded prompt still blocks `tab`, whose page then accepts no input.
fn dialog_holds_tab(dialog: Option<&PendingDialog>, tab: &str) -> bool {
    dialog.is_some_and(|dialog| {
        dialog
            .owner_context
            .as_deref()
            .or(dialog.session_id.as_deref())
            .unwrap_or_default()
            == tab
    })
}

/// True when `prompt` names the dialog this hold waits on: it is in the hold's own tab, and it is
/// the hold's own context, a context the hold's context sits in or around, or - when either of them
/// is the tab itself - a prompt in that tab. A prompt in a sibling frame of the same tab, or in
/// another tab, is a different dialog and never takes this release.
fn dialog_owns_hold(
    contexts: &super::contexts::Contexts,
    hold: &PendingRelease,
    prompt: &str,
) -> bool {
    let Some(tab) = contexts.tab_of(&hold.session_id) else {
        return false;
    };
    if tab != hold.owner_tab() {
        return false;
    }
    if hold.session_id == prompt
        || contexts.is_child_of(prompt, &hold.session_id)
        || contexts.is_child_of(&hold.session_id, prompt)
    {
        return true;
    }
    let tab_context = contexts.tab_of(prompt) == Some(prompt)
        || contexts.tab_of(&hold.session_id) == Some(hold.session_id.as_str());
    tab_context && contexts.tab_of(prompt) == Some(tab)
}

/// True when the prompt that closed in `context` is the one this hold waits on: the dialog the
/// daemon tracks, and only when that dialog is this hold's own; with nothing tracked, this hold's
/// own context closing.
pub(crate) fn closed_prompt_owns_hold(
    contexts: &super::contexts::Contexts,
    hold: &PendingRelease,
    context: &str,
    tracked: Option<&str>,
) -> bool {
    match tracked {
        Some(tracked) => context == tracked && dialog_owns_hold(contexts, hold, tracked),
        None => context == hold.session_id,
    }
}

fn dialog_status(dialog: Option<&PendingDialog>) -> Value {
    match dialog {
        Some(dialog) => {
            let mut obj = json!({
                "hasDialog": true,
                "type": dialog.dialog_type,
                "message": dialog.message,
            });
            if let Some(ref prompt) = dialog.default_prompt {
                obj["defaultPrompt"] = json!(prompt);
            }
            obj
        }
        None => json!({ "hasDialog": false }),
    }
}

#[cfg(test)]
mod tests;
