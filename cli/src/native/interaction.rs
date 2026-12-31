use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast;

use super::cdp::client::CdpClient;
use super::cdp::types::*;
use super::element::{
    document_gone, hidden_control_label_point, place_object_click_point, resolve_element_center,
    resolve_element_object_id, session_viewport_offset, target_frame_id, RefMap,
};
use super::forms::{CallError, FormControl};
use super::pointer::{ClickSpec, Modifiers, MouseButton};

/// Outcome of a click. `dialog_opened` is true if a JavaScript dialog opened
/// mid-sequence (the page is then blocked until `dialog accept`/`dismiss`).
/// `pending_release` is set only when the dialog opened after mousePressed but
/// before mouseReleased: the button is logically held until the caller
/// dispatches the release (done once the dialog is resolved), otherwise the
/// next click would register as a drag or double-click.
#[derive(Default)]
pub struct ClickResult {
    /// Final pointer position in the top-level page viewport, including dialogs.
    pub position: (f64, f64),
    pub dialog_opened: bool,
    pub pending_release: Option<PendingRelease>,
    pub x: f64,
    pub y: f64,
    pub button_pressed: bool,
}

pub struct PendingRelease {
    pub session_id: String,
    pub owner_tab: Option<String>,
    pub blocked: bool,
    pub owner_position: (f64, f64),
    pub x: f64,
    pub y: f64,
    pub button: Option<MouseButton>,
    pub click_count: u8,
    pub modifiers: Modifiers,
}

impl PendingRelease {
    /// The tab that owns this hold: the cached tab, or the context itself when none was cached.
    pub fn owner_tab(&self) -> &str {
        self.owner_tab.as_deref().unwrap_or(&self.session_id)
    }

    /// True when this hold's owning tab is among the contexts that left the tree.
    pub fn tab_removed(&self, removed: &HashSet<String>) -> bool {
        removed.contains(self.owner_tab())
    }

    /// True when the context this hold was recorded for left the tree while its tab stayed.
    pub fn context_removed(&self, removed: &HashSet<String>) -> bool {
        removed.contains(&self.session_id)
    }

    /// Clears the bit this hold kept pressed.
    pub fn clear_pressed(&self, buttons: &mut i32) {
        if let Some(button) = self.button {
            *buttons &= !button.mask();
        }
    }
}

pub async fn click(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    spec: ClickSpec,
    iframe_sessions: &HashMap<String, String>,
) -> Result<ClickResult, String> {
    click_element(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        spec,
        iframe_sessions,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn click_element(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    spec: ClickSpec,
    iframe_sessions: &HashMap<String, String>,
    require_actionable: bool,
) -> Result<ClickResult, String> {
    let (x, y, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        require_actionable,
    )
    .await?;
    // A click-triggered dialog can fire on the frame's own session (OOPIF) or
    // on the top-level page session; both count as "ours". A dialog on any
    // other session belongs to a background tab and must not abort this click.
    let offset =
        session_viewport_offset(client, session_id, &effective_session_id, iframe_sessions).await?;
    let mut result = dispatch_click(
        client,
        &effective_session_id,
        &[effective_session_id.as_str(), session_id],
        x,
        y,
        spec,
    )
    .await?;
    // Compute before dispatch: a click may navigate or open a blocking dialog.
    result.position = (x + offset.0, y + offset.1);
    (result.x, result.y) = result.position;
    Ok(result)
}

pub async fn hover(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(f64, f64), String> {
    let (x, y, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        false,
    )
    .await?;
    let offset =
        session_viewport_offset(client, session_id, &effective_session_id, iframe_sessions).await?;
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchMouseEvent",
            &DispatchMouseEventParams {
                event_type: "mouseMoved".to_string(),
                x,
                y,
                button: None,
                buttons: None,
                click_count: None,
                delta_x: None,
                delta_y: None,
                modifiers: None,
            },
            Some(&effective_session_id),
        )
        .await?;
    Ok((x + offset.0, y + offset.1))
}

pub(crate) const FOCUS_JS: &str = "function() { this.focus(); }";

/// Resolves `this`'s href against the document base, or null for a non-link.
pub(crate) const CLICK_HREF_JS: &str = "function() { var h = this.getAttribute('href'); if (!h) return null; try { return new URL(h, document.baseURI).toString(); } catch(e) { return null; } }";

/// The element a form action works on in Chrome, reached over CDP.
pub(crate) struct CdpControl<'a> {
    client: &'a CdpClient,
    page_session: &'a str,
    ref_map: &'a RefMap,
    iframe_sessions: &'a HashMap<String, String>,
    target: &'a str,
    frame_id: Option<String>,
    session: String,
    object_id: String,
    through_label: bool,
}

impl<'a> CdpControl<'a> {
    /// Resolves the element `target` names in the page `page_session` shows.
    pub(crate) async fn resolve(
        client: &'a CdpClient,
        page_session: &'a str,
        ref_map: &'a RefMap,
        target: &'a str,
        iframe_sessions: &'a HashMap<String, String>,
    ) -> Result<Self, String> {
        let (object_id, session) =
            resolve_element_object_id(client, page_session, ref_map, target, iframe_sessions)
                .await?;
        let frame_id = target_frame_id(ref_map, target);
        Ok(Self {
            client,
            page_session,
            ref_map,
            iframe_sessions,
            target,
            frame_id,
            session,
            object_id,
            through_label: false,
        })
    }

    async fn call_function(
        &self,
        js: &str,
        args: Vec<Value>,
        by_value: bool,
    ) -> Result<EvaluateResult, CallError> {
        let result: EvaluateResult = self
            .client
            .send_command_typed(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: js.to_string(),
                    object_id: Some(self.object_id.clone()),
                    arguments: (!args.is_empty()).then(|| {
                        args.into_iter()
                            .map(|value| CallArgument {
                                value: Some(value),
                                object_id: None,
                            })
                            .collect()
                    }),
                    return_by_value: Some(by_value),
                    await_promise: Some(true),
                },
                Some(&self.session),
            )
            .await
            .map_err(cdp_error)?;
        if result.exception_details.is_some() {
            return Err(CallError::Threw);
        }
        Ok(result)
    }
}

/// Sorts a CDP failure: a document or element that is gone is not a failure
/// of an action that already happened.
fn cdp_error(error: String) -> CallError {
    let lower = error.to_lowercase();
    if document_gone(&error)
        || [
            "element not found",
            "cannot find object",
            "target navigated",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        CallError::Gone
    } else {
        CallError::Failed(error)
    }
}

impl FormControl for CdpControl<'_> {
    fn target(&self) -> &str {
        self.target
    }

    async fn call(&mut self, js: &str, args: Vec<Value>) -> Result<Value, CallError> {
        let result = self.call_function(js, args, true).await?;
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    async fn bind(&mut self, js: &str) -> Result<(), CallError> {
        let result = self.call_function(js, Vec::new(), false).await?;
        if let Some(object_id) = result.result.object_id {
            self.object_id = object_id;
        }
        Ok(())
    }

    async fn rebind(&mut self) -> Result<(), CallError> {
        let (object_id, session) = resolve_element_object_id(
            self.client,
            self.page_session,
            self.ref_map,
            self.target,
            self.iframe_sessions,
        )
        .await
        .map_err(cdp_error)?;
        (self.object_id, self.session) = (object_id, session);
        self.frame_id = target_frame_id(self.ref_map, self.target);
        Ok(())
    }

    async fn insert_text(&mut self, text: &str) -> Result<(), CallError> {
        // Keyboard input is dispatched at page level.
        self.client
            .send_command_typed::<_, Value>(
                "Input.insertText",
                &InsertTextParams {
                    text: text.to_string(),
                },
                Some(self.page_session),
            )
            .await
            .map_err(cdp_error)?;
        Ok(())
    }

    async fn type_text(&mut self, text: &str, delay_ms: Option<u64>) -> Result<(), CallError> {
        type_text_into_active_context(self.client, self.page_session, text, delay_ms)
            .await
            .map_err(cdp_error)
    }

    async fn click(&mut self) -> Result<(f64, f64), CallError> {
        let (x, y, through_label) = place_object_click_point(
            self.client,
            &self.session,
            self.frame_id.as_deref(),
            &self.object_id,
            self.target,
        )
        .await
        .map_err(cdp_error)?;
        self.through_label = through_label;
        let offset = session_viewport_offset(
            self.client,
            self.page_session,
            &self.session,
            self.iframe_sessions,
        )
        .await
        .map_err(cdp_error)?;
        dispatch_click(
            self.client,
            &self.session,
            &[self.session.as_str(), self.page_session],
            x,
            y,
            ClickSpec::default(),
        )
        .await
        .map_err(cdp_error)?;
        Ok((x + offset.0, y + offset.1))
    }

    fn pressed_through_label(&self) -> bool {
        self.through_label
    }

    async fn click_hidden_label(&mut self) -> Result<Option<(f64, f64)>, CallError> {
        let Some(backend_node_id) =
            super::element::object_backend_node(self.client, &self.session, &self.object_id)
                .await
                .ok()
        else {
            return Ok(None);
        };
        let Some(point) = hidden_control_label_point(
            self.client,
            &self.session,
            self.frame_id.as_deref(),
            backend_node_id,
            &self.object_id,
            self.target,
        )
        .await
        .map_err(cdp_error)?
        else {
            return Ok(None);
        };
        self.through_label = true;
        let offset = session_viewport_offset(
            self.client,
            self.page_session,
            &self.session,
            self.iframe_sessions,
        )
        .await
        .map_err(cdp_error)?;
        dispatch_click(
            self.client,
            &self.session,
            &[self.session.as_str(), self.page_session],
            point.x,
            point.y,
            ClickSpec::default(),
        )
        .await
        .map_err(cdp_error)?;
        Ok(Some((point.x + offset.0, point.y + offset.1)))
    }
}

/// JS that reports whether the focused element takes text typed into it.
/// `Input.insertText` only writes into a text control or editable host, so a
/// `<canvas>`, a button, or the body has to be typed at with key events.
/// `document.activeElement` reports the host of a focused shadow tree, so the
/// walk follows each open shadow root down to the element that holds the focus.
const FOCUS_TAKES_TEXT_JS: &str = "(function () { \
    var el = document.activeElement; \
    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement; \
    if (!el) return false; \
    if (el.isContentEditable) return true; \
    var tag = el.tagName; \
    if (tag === 'IFRAME' || tag === 'FRAME') return true; \
    if (tag === 'TEXTAREA') return !el.readOnly && !el.disabled; \
    if (tag !== 'INPUT') return false; \
    if (el.readOnly || el.disabled) return false; \
    var kind = (el.type || 'text').toLowerCase(); \
    return ['button', 'checkbox', 'color', 'file', 'hidden', 'image', 'radio', 'range', 'reset', 'submit'].indexOf(kind) === -1; \
})()";

/// Whether inserted text would land in the page's focus. A page that cannot be
/// asked keeps the insert path, which is what worked before the check.
async fn focus_takes_text(client: &CdpClient, session_id: &str) -> bool {
    let evaluated = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": FOCUS_TAKES_TEXT_JS,
                "returnByValue": true,
                "silent": true,
            })),
            Some(session_id),
        )
        .await;
    match evaluated {
        Ok(response) => response
            .get("result")
            .and_then(|result| result.get("value"))
            .and_then(Value::as_bool)
            .unwrap_or(true),
        Err(_) => true,
    }
}

/// The keyDown and keyUp a typed character sends, for a focus that does not
/// take inserted text: keyDown carries the character so the page sees
/// `keypress` and the text it would have received from a keyboard.
fn typed_char_key_events(ch: char) -> (DispatchKeyEventParams, DispatchKeyEventParams) {
    let (key, code, key_code) = char_to_key_info(ch);
    // `key_text` only recognizes a one-byte key name, so a character outside
    // ASCII has to carry itself as the text.
    let text = key_text(&key).or_else(|| (!ch.is_control()).then(|| ch.to_string()));
    let down = DispatchKeyEventParams {
        event_type: "keyDown".to_string(),
        key: Some(key.clone()),
        code: Some(code.clone()),
        text: text.clone(),
        unmodified_text: text,
        windows_virtual_key_code: Some(key_code),
        modifiers: None,
        location: None,
        commands: None,
    };
    let up = DispatchKeyEventParams {
        event_type: "keyUp".to_string(),
        key: Some(key),
        code: Some(code),
        text: None,
        unmodified_text: None,
        windows_virtual_key_code: Some(key_code),
        modifiers: None,
        location: None,
        commands: None,
    };
    (down, up)
}

async fn type_char_as_key_event(
    client: &CdpClient,
    session_id: &str,
    ch: char,
) -> Result<(), String> {
    let (down, up) = typed_char_key_events(ch);
    client
        .send_command_typed::<_, Value>("Input.dispatchKeyEvent", &down, Some(session_id))
        .await?;
    client
        .send_command_typed::<_, Value>("Input.dispatchKeyEvent", &up, Some(session_id))
        .await?;
    Ok(())
}

pub async fn type_text_into_active_context(
    client: &CdpClient,
    session_id: &str,
    text: &str,
    delay_ms: Option<u64>,
) -> Result<(), String> {
    let delay = delay_ms.unwrap_or(0);
    let mut takes_text = None;

    for ch in text.chars() {
        // Tab and Enter can move focus. Probe once per run of printable text,
        // after any preceding control keys have reached the page.
        if matches!(ch, '\n' | '\r' | '\t') {
            takes_text = None;
        } else if takes_text.is_none() {
            takes_text = Some(focus_takes_text(client, session_id).await);
        }
        if takes_text == Some(true) {
            // VS Code/Electron webviews reject repeated dispatchKeyEvent calls
            // carrying printable `text`. Insert printable characters directly
            // and reserve key events for controls like Enter and Tab.
            client
                .send_command_typed::<_, Value>(
                    "Input.insertText",
                    &InsertTextParams {
                        text: ch.to_string(),
                    },
                    Some(session_id),
                )
                .await?;
        } else {
            // Control keys and non-editable targets need key events.
            type_char_as_key_event(client, session_id, ch).await?;
        }

        if delay > 0 {
            tokio::time::sleep(tokio::time::Duration::from_millis(delay)).await;
        }
    }

    Ok(())
}

/// What a press needs to know about the browser it drives.
#[derive(Clone, Copy, Default)]
pub struct PressOptions {
    /// The target Chromium runs on macOS, where Cmd+A selects all.
    pub target_macos: bool,
    /// `alert` and `beforeunload` dialogs dismiss themselves.
    pub auto_dialog: bool,
}

/// A press that stopped on a JavaScript dialog instead of finishing.
#[derive(Default)]
pub struct PressOutcome {
    pub dialog_opened: bool,
    /// Releases the page is still owed; sent once the dialog closes.
    pub pending_releases: Option<PendingKeyReleases>,
}

/// Key releases a dialog left unsent, in the order they must be sent.
pub struct PendingKeyReleases {
    /// Page session the press was sent to.
    pub session_id: String,
    /// Target the session belonged to, when the caller knows it.
    pub target_id: Option<String>,
    /// Session of the dialog that stopped the press.
    pub dialog_session: Option<String>,
    /// Releases still unsent, in dispatch order (the key first).
    pub releases: Vec<DispatchKeyEventParams>,
}

/// How an attempt to send deferred releases ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRecovery {
    /// Every owed release went out.
    Done,
    /// A dialog on this session interrupted recovery; the rest is still owed.
    Interrupted(Option<String>),
    /// A release never got an ack and no dialog opened. It is not retried, and
    /// the releases behind it still go out instead of waiting on a dialog that
    /// already closed.
    TimedOut,
}

/// Longest one deferred release waits for its ack before recovery gives up for now.
pub(crate) const KEY_RECOVERY_DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);

impl PendingKeyReleases {
    /// Builds the debt from a press's still-owed releases, which arrive newest
    /// first. No releases means there is nothing to owe.
    fn new(
        session_id: &str,
        target_id: Option<String>,
        dialog_session: Option<String>,
        mut owed: Vec<DispatchKeyEventParams>,
    ) -> Option<Self> {
        owed.reverse();
        (!owed.is_empty()).then(|| Self {
            session_id: session_id.to_string(),
            target_id,
            dialog_session,
            releases: owed,
        })
    }

    /// Sends the owed releases in order. Each release leaves the debt as soon as
    /// it is written to the wire, so a second dialog or a timeout never sends the
    /// same keyUp twice; only releases that never left stay owed. A timeout with
    /// no dialog is not a reason to stop: the releases behind it still go out, so
    /// a modifier is never stranded on a dialog that already closed.
    pub async fn flush(&mut self, client: &CdpClient, auto_dialog: bool) -> KeyRecovery {
        let mut events = client.subscribe();
        let mut timed_out = false;
        while let Some(params) = self.releases.first().cloned() {
            let raced = tokio::time::timeout(
                KEY_RECOVERY_DEADLINE,
                dispatch_key_or_dialog(client, &mut events, &self.session_id, &params, auto_dialog),
            )
            .await;
            match raced {
                Ok(KeyDispatch::Acked) => {
                    self.releases.remove(0);
                }
                // It reached the wire before the dialog opened, so it is not
                // owed again; the dialog takes over the rest.
                Ok(KeyDispatch::Interrupted(dialog)) => {
                    self.releases.remove(0);
                    return KeyRecovery::Interrupted(dialog.session);
                }
                // A blocked page left it unsent: keep it for the next close.
                Ok(KeyDispatch::Skipped(dialog)) => {
                    return KeyRecovery::Interrupted(dialog.session);
                }
                Ok(KeyDispatch::Failed(_)) => {
                    self.releases.clear();
                    return KeyRecovery::Done;
                }
                // The write may have landed without an ack, so it is never
                // retried. No dialog opened, so nothing else will release the
                // keys behind it: send them now instead of parking them on a
                // dialog that will never emit another close.
                Err(_) => {
                    self.releases.remove(0);
                    timed_out = true;
                }
            }
        }
        if timed_out {
            KeyRecovery::TimedOut
        } else {
            KeyRecovery::Done
        }
    }

    /// Whether the dialog that closed is the one this debt waits on.
    pub fn dialog_matches(&self, dialog_session: Option<&str>) -> bool {
        self.dialog_session.as_deref() == dialog_session
    }

    /// Whether this debt belongs to the page session the dialog was dismissed in.
    pub fn owner_matches(&self, session_id: &str) -> bool {
        self.session_id == session_id
    }
}

/// One key event a press sends, plus the keyUp it owes once sent.
struct PressStep {
    params: DispatchKeyEventParams,
    /// Set on keyDowns: the keyUp this press must still send for it.
    release: Option<DispatchKeyEventParams>,
}

/// Records what a finished press step leaves owed. A keyDown adds its release
/// once it reached the wire, and a keyUp clears one as soon as it is written, so
/// a dialog that interrupts it never leaves it owed a second time.
fn track_release(owed: &mut Vec<DispatchKeyEventParams>, step: &PressStep, sent: bool) {
    match (&step.release, sent) {
        (Some(release), true) => owed.push(release.clone()),
        (None, true) => {
            owed.pop();
        }
        // Nothing reached the wire, so the debt does not change.
        (_, false) => {}
    }
}

/// The events a chord press sends, in order: chord modifiers down, the key down
/// and up, then the chord modifiers up in reverse. Modifiers already held from
/// `keyboard down` never appear, so they are never released here.
fn press_steps(
    key: &str,
    chord_modifiers: i32,
    held_modifiers: i32,
    options: PressOptions,
) -> Vec<PressStep> {
    let chord_only = chord_modifiers & !held_modifiers;
    let modifier_keys = modifier_key_names(chord_only);
    let mut active = held_modifiers;
    let mut steps = Vec::with_capacity(modifier_keys.len() * 2 + 2);
    for modifier in &modifier_keys {
        let before = active;
        active |= key_modifier_bit(modifier).expect("modifier names have a CDP bit");
        steps.push(PressStep {
            params: single_key_event_params(modifier, "keyDown", nonzero_modifiers(active)),
            release: Some(single_key_event_params(
                modifier,
                "keyUp",
                nonzero_modifiers(before),
            )),
        });
    }
    let own_bit = key_modifier_bit(key).unwrap_or(0);
    let up_modifiers = nonzero_modifiers(active & !(own_bit & !held_modifiers));
    let mut down = single_key_event_params(key, "keyDown", nonzero_modifiers(active | own_bit));
    if options.target_macos {
        down.commands = meta_select_all_commands(
            down.key.as_deref().unwrap_or_default(),
            "keyDown",
            held_modifiers | chord_modifiers,
            options.target_macos,
        );
    }
    steps.push(PressStep {
        release: Some(single_key_event_params(key, "keyUp", up_modifiers)),
        params: down,
    });
    steps.push(PressStep {
        params: single_key_event_params(key, "keyUp", up_modifiers),
        release: None,
    });
    for modifier in modifier_keys.iter().rev() {
        active &= !key_modifier_bit(modifier).expect("modifier names have a CDP bit");
        steps.push(PressStep {
            params: single_key_event_params(modifier, "keyUp", nonzero_modifiers(active)),
            release: None,
        });
    }
    steps
}

/// Dispatch keyDown/keyUp for `key` with chord modifiers (emitting keyDown/keyUp
/// for chord modifiers not already held) combined with `held_modifiers`, racing
/// every event against a dialog that would block the renderer.
pub async fn press_key_with_chord_and_held(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    chord_modifiers: i32,
    held_modifiers: i32,
    target_id: Option<String>,
    options: PressOptions,
) -> Result<PressOutcome, String> {
    let steps = press_steps(key, chord_modifiers, held_modifiers, options);
    // One subscription for the whole press so no phase can miss a dialog.
    let mut events = client.subscribe();
    // Releases this press still owes, newest first. Only keys whose keyDown was
    // actually sent land here, and an acknowledged keyUp leaves at once, so a
    // dialog never queues a release for a key that never went down.
    let mut owed: Vec<DispatchKeyEventParams> = Vec::new();

    for step in &steps {
        let dispatched = dispatch_key_or_dialog(
            client,
            &mut events,
            session_id,
            &step.params,
            options.auto_dialog,
        )
        .await;
        match dispatched {
            KeyDispatch::Acked => track_release(&mut owed, step, true),
            KeyDispatch::Interrupted(dialog) => {
                // The event that opened the dialog reached the page, so a
                // keyUp among them is already sent and the rest stays owed.
                track_release(&mut owed, step, true);
                return Ok(PressOutcome {
                    dialog_opened: true,
                    pending_releases: PendingKeyReleases::new(
                        session_id,
                        target_id,
                        dialog.session,
                        owed,
                    ),
                });
            }
            KeyDispatch::Skipped(dialog) => {
                // The page was already blocked, so nothing went out: a keyDown
                // owes no release, and a keyUp that never left stays owed.
                track_release(&mut owed, step, false);
                return Ok(PressOutcome {
                    dialog_opened: true,
                    pending_releases: PendingKeyReleases::new(
                        session_id,
                        target_id,
                        dialog.session,
                        owed,
                    ),
                });
            }
            KeyDispatch::Failed(error) => {
                // The send started, so the key may be down; the bounded flush
                // releases it and never retries a keyUp that already went out.
                track_release(&mut owed, step, true);
                if let Some(mut pending) =
                    PendingKeyReleases::new(session_id, target_id, None, owed)
                {
                    pending.flush(client, options.auto_dialog).await;
                }
                return Err(error);
            }
        }
    }

    Ok(PressOutcome::default())
}

/// Press `key` without releasing it and return the updated held modifier mask.
pub async fn key_down(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    held_modifiers: i32,
) -> Result<i32, String> {
    let next_modifiers = held_modifiers | key_modifier_bit(key).unwrap_or(0);
    dispatch_single_key_event(
        client,
        session_id,
        key,
        "keyDown",
        nonzero_modifiers(next_modifiers),
    )
    .await?;
    Ok(next_modifiers)
}

/// Release `key` and return the updated held modifier mask.
pub async fn key_up(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    held_modifiers: i32,
) -> Result<i32, String> {
    let next_modifiers = held_modifiers & !key_modifier_bit(key).unwrap_or(0);
    dispatch_single_key_event(
        client,
        session_id,
        key,
        "keyUp",
        nonzero_modifiers(next_modifiers),
    )
    .await?;
    Ok(next_modifiers)
}

/// The dialog that interrupted an input event.
struct DialogHit {
    /// The CDP session the dialog belongs to; `None` when the event carried none.
    session: Option<String>,
}

/// Whether a dialog that just opened needs the agent, following the daemon's
/// auto-dialog policy: `alert` and `beforeunload` dismiss themselves.
pub(crate) fn dialog_needs_attention(dialog_type: &str, auto_dialog: bool) -> bool {
    !(auto_dialog && matches!(dialog_type, "beforeunload" | "alert"))
}

/// Whether a browser user agent names macOS. A remote Linux Chromium must not
/// get macOS editing commands just because the CLI runs on a Mac.
pub(crate) fn user_agent_is_macos(user_agent: &str) -> bool {
    user_agent.contains("Macintosh") || user_agent.contains("Mac OS X")
}

/// The editing command Chrome needs for Cmd+A on macOS: the platform maps Cmd+A
/// to `selectAll`, which CDP only runs when the keyDown carries it. Only a
/// Meta-only chord on the `a` key qualifies, and only on a macOS target.
fn meta_select_all_commands(
    key: &str,
    event_type: &str,
    effective_modifiers: i32,
    target_macos: bool,
) -> Option<Vec<String>> {
    let meta_only = event_type == "keyDown"
        && target_macos
        && effective_modifiers & 4 != 0
        && effective_modifiers & (1 | 2 | 8) == 0
        && matches!(key, "a" | "A");
    meta_only.then(|| vec!["selectAll".to_string()])
}

/// Whether a press is a Meta-only chord on the `a` key, the one press whose
/// behavior depends on the target running macOS. Callers use it to probe the
/// platform only when that answer can matter.
pub fn is_meta_only_select_all(key: &str, chord_modifiers: i32, held_modifiers: i32) -> bool {
    let effective = held_modifiers | chord_modifiers;
    if effective & 4 == 0 || effective & (1 | 2 | 8) != 0 {
        return false;
    }
    matches!(
        modified_key_info(key, Some(effective)).0.as_str(),
        "a" | "A"
    )
}

/// Whether a dialog event belongs to the input just dispatched to `session_id`
/// and needs the agent.
pub(crate) fn owned_dialog_needs_agent(
    event: &CdpEvent,
    session_id: &str,
    auto_dialog: bool,
) -> bool {
    session_matches(Some(session_id), event.session_id.as_deref())
        && dialog_needs_attention(
            event
                .params
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or(""),
            auto_dialog,
        )
}

/// What happened to one key event on its way to the page.
enum KeyDispatch {
    /// The browser acknowledged the event.
    Acked,
    /// A dialog was already queued, so the event never reached the wire.
    Skipped(DialogHit),
    /// The event went out, then a dialog opened before its ack.
    Interrupted(DialogHit),
    /// Sending the event failed.
    Failed(String),
}

/// A dialog already queued on this session, which would park the next event
/// until the agent resolves it.
fn queued_owned_dialog(
    events: &mut broadcast::Receiver<CdpEvent>,
    session_id: &str,
    auto_dialog: bool,
) -> Option<DialogHit> {
    use tokio::sync::broadcast::error::TryRecvError;

    loop {
        match events.try_recv() {
            Ok(event)
                if event.method == "Page.javascriptDialogOpening"
                    && owned_dialog_needs_agent(&event, session_id, auto_dialog) =>
            {
                return Some(DialogHit {
                    session: event.session_id,
                });
            }
            Ok(_) => {}
            Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => return None,
        }
    }
}

/// Dispatches one key event and waits for the browser to ack it, but reports the
/// dialog if one opens first. A synchronous `confirm`/`prompt` in the handler
/// blocks the renderer, so the ack cannot arrive until the dialog is resolved;
/// without the race the command hangs until the client read timeout. A dialog
/// already queued skips the send entirely, so nothing is parked on the wire.
async fn dispatch_key_or_dialog(
    client: &CdpClient,
    events: &mut broadcast::Receiver<CdpEvent>,
    session_id: &str,
    params: &DispatchKeyEventParams,
    auto_dialog: bool,
) -> KeyDispatch {
    use tokio::sync::broadcast::error::RecvError;

    if let Some(dialog) = queued_owned_dialog(events, session_id, auto_dialog) {
        return KeyDispatch::Skipped(dialog);
    }

    let send =
        client.send_command_typed::<_, Value>("Input.dispatchKeyEvent", params, Some(session_id));
    tokio::pin!(send);
    loop {
        tokio::select! {
            res = &mut send => {
                return match res {
                    Ok(_) => KeyDispatch::Acked,
                    Err(error) => KeyDispatch::Failed(error),
                };
            }
            event = events.recv() => {
                match event {
                    Ok(e) if e.method == "Page.javascriptDialogOpening" => {
                        // `session_matches` is the daemon's direct-page rule: a
                        // session-less event only belongs to a direct-page
                        // session, never to a background tab.
                        if owned_dialog_needs_agent(&e, session_id, auto_dialog) {
                            return KeyDispatch::Interrupted(DialogHit { session: e.session_id });
                        }
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => {
                        return match (&mut send).await {
                            Ok(_) => KeyDispatch::Acked,
                            Err(error) => KeyDispatch::Failed(error),
                        };
                    }
                }
            }
        }
    }
}

async fn dispatch_key_params(
    client: &CdpClient,
    session_id: &str,
    params: &DispatchKeyEventParams,
) -> Result<(), String> {
    client
        .send_command_typed::<_, Value>("Input.dispatchKeyEvent", params, Some(session_id))
        .await?;
    Ok(())
}

async fn dispatch_single_key_event(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    event_type: &str,
    modifiers: Option<i32>,
) -> Result<(), String> {
    dispatch_key_params(
        client,
        session_id,
        &single_key_event_params(key, event_type, modifiers),
    )
    .await
}

/// Resolves pixel `(dx, dy)` deltas from a `scroll` command payload.
pub(crate) fn scroll_delta(cmd: &Value) -> (f64, f64) {
    let (mut dx, mut dy) = (
        cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0),
        cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0),
    );
    if let Some(direction) = cmd.get("direction").and_then(Value::as_str) {
        let amount = cmd.get("amount").and_then(Value::as_f64).unwrap_or(300.0);
        match direction {
            "up" => dy = -amount,
            "down" => dy = amount,
            "left" => dx = -amount,
            "right" => dx = amount,
            _ => {}
        }
    }
    (dx, dy)
}

/// What a scroll attempt moved, measured on the node it scrolled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
pub struct ScrollOutcome {
    pub scrolled: bool,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
}

impl ScrollOutcome {
    /// Reads what the page returned; anything else is a scroll that did not move.
    pub fn from_page_value(value: &Value) -> Self {
        serde_json::from_value(value.clone()).unwrap_or_default()
    }
}

/// Scrolls the target, then its composed ancestors, then its document's window,
/// stopping at the first one that actually moves. The target is always tried,
/// even when it hides its overflow; ancestors must scroll on a requested axis,
/// so a diagonal scroll reaches a panel that scrolls one way. Deltas are
/// measured, so RTL and negative scroll offsets need no guessing, and
/// `document.scrollingElement` is skipped so the walk ends at `window.scrollTo`
/// while a genuinely scrollable `body` still scrolls as an element.
pub(crate) const SCROLL_BY_JS: &str = r#"function(dx, dy, smooth) {
    const el = this;
    const doc = el.ownerDocument;
    const win = doc && doc.defaultView;
    const eps = 0.5;
    const position = (node) => node === win
        ? { x: win.scrollX, y: win.scrollY }
        : { x: node.scrollLeft, y: node.scrollTop };
    const scrollable = (value) => value === 'auto' || value === 'scroll' || value === 'overlay';
    // A box that hides its overflow still scrolls when told to, so an
    // overflow: hidden wrapper would stop the walk before the real scroller.
    // A diagonal scroll still belongs to a panel that scrolls on one axis.
    const canScroll = (node) => {
        if (node === win) return true;
        const style = win ? win.getComputedStyle(node) : null;
        if (!style) return true;
        return (dx !== 0 && scrollable(style.overflowX))
            || (dy !== 0 && scrollable(style.overflowY));
    };
    const smoothPendingDelta = (node, before) => {
        if (!smooth || !win) return null;
        const target = node === win ? (doc ? doc.scrollingElement || doc.documentElement : null) : node;
        if (!target) return null;
        const style = win.getComputedStyle(target);
        if (!style || style.scrollBehavior !== 'smooth') return null;
        const clientW = node === win ? win.innerWidth : target.clientWidth;
        const clientH = node === win ? win.innerHeight : target.clientHeight;
        const maxX = Math.max(0, (target.scrollWidth || 0) - (clientW || 0));
        const maxY = Math.max(0, (target.scrollHeight || 0) - (clientH || 0));
        const rtl = style.direction === 'rtl';
        const minX = rtl ? -maxX : 0;
        const hiX = rtl ? 0 : maxX;
        const estX = Math.min(hiX, Math.max(minX, before.x + dx)) - before.x;
        const estY = Math.min(maxY, Math.max(0, before.y + dy)) - before.y;
        return (Math.abs(estX) > eps || Math.abs(estY) > eps) ? { x: estX, y: estY } : null;
    };
    const attempt = (node) => {
        const before = position(node);
        const options = smooth
            ? { left: before.x + dx, top: before.y + dy }
            : { left: before.x + dx, top: before.y + dy, behavior: 'instant' };
        if (node === win) { win.scrollTo(options); } else { node.scrollTo(options); }
        const after = position(node);
        const mx = after.x - before.x;
        const my = after.y - before.y;
        const moved = (dx !== 0 || dy !== 0) && (Math.abs(mx) > eps || Math.abs(my) > eps);
        if (moved) return { x: mx, y: my };
        return smoothPendingDelta(node, before);
    };
    const rootScroller = doc ? doc.scrollingElement : null;
    // The target is always tried first, even when it hides its overflow, so a
    // clipped carousel or panel still scrolls; ancestors above it use canScroll.
    const step = (node) => node === rootScroller || (node !== el && !canScroll(node))
        ? null
        : attempt(node);
    for (let node = el; node && node.nodeType === 1; ) {
        const delta = step(node);
        if (delta) return { scrolled: true, x: delta.x, y: delta.y };
        const root = node.getRootNode ? node.getRootNode() : null;
        node = node.assignedSlot || node.parentElement || (root && root.host) || null;
    }
    if (win) {
        const delta = attempt(win);
        if (delta) return { scrolled: true, x: delta.x, y: delta.y };
    }
    return { scrolled: false, x: 0, y: 0 };
}"#;

/// The same measured attempt on the page's own scroller, for `scroll` without a
/// selector.
pub(crate) fn page_scroll_js(delta_x: f64, delta_y: f64, smooth: bool) -> String {
    let behavior = if smooth { "" } else { ", behavior: 'instant'" };
    let smooth_js = if smooth { "true" } else { "false" };
    format!(
        r#"(() => {{
            const dx = {delta_x}, dy = {delta_y}, smooth = {smooth_js};
            const x0 = window.scrollX, y0 = window.scrollY;
            window.scrollTo({{ left: x0 + dx, top: y0 + dy{behavior} }});
            let mx = window.scrollX - x0;
            let my = window.scrollY - y0;
            let moved = (dx !== 0 || dy !== 0) && (Math.abs(mx) > 0.5 || Math.abs(my) > 0.5);
            if (!moved && smooth) {{
                const el = document.scrollingElement || document.documentElement;
                const style = el ? window.getComputedStyle(el) : null;
                if (el && style && style.scrollBehavior === 'smooth') {{
                    const maxX = Math.max(0, (el.scrollWidth || 0) - window.innerWidth);
                    const maxY = Math.max(0, (el.scrollHeight || 0) - window.innerHeight);
                    const rtl = style.direction === 'rtl';
                    const minX = rtl ? -maxX : 0;
                    const hiX = rtl ? 0 : maxX;
                    mx = Math.min(hiX, Math.max(minX, x0 + dx)) - x0;
                    my = Math.min(maxY, Math.max(0, y0 + dy)) - y0;
                    moved = Math.abs(mx) > 0.5 || Math.abs(my) > 0.5;
                }}
            }}
            return {{ scrolled: moved, x: mx, y: my }};
        }})()"#
    )
}

/// A scroll that threw or returned something unexpected is reported as one that
/// did not move; the page's exception text never becomes a daemon error.
fn scroll_outcome(response: &EvaluateResult) -> ScrollOutcome {
    if response.exception_details.is_some() {
        return ScrollOutcome::default();
    }
    response
        .result
        .value
        .as_ref()
        .map(ScrollOutcome::from_page_value)
        .unwrap_or_default()
}

fn single_key_event_params(
    key: &str,
    event_type: &str,
    modifiers: Option<i32>,
) -> DispatchKeyEventParams {
    single_key_event_params_with_commands(key, event_type, modifiers, None)
}

fn single_key_event_params_with_commands(
    key: &str,
    event_type: &str,
    modifiers: Option<i32>,
    commands: Option<Vec<String>>,
) -> DispatchKeyEventParams {
    let (key_name, code, key_code, text, unmodified_text) = modified_key_info(key, modifiers);
    let is_down = event_type == "keyDown";
    let modifiers = if is_down {
        with_own_modifier_bit(&key_name, modifiers)
    } else {
        modifiers
    };
    DispatchKeyEventParams {
        event_type: event_type.to_string(),
        location: key_location(&code),
        key: Some(key_name),
        code: Some(code),
        text: if is_down { text } else { None },
        unmodified_text: if is_down { unmodified_text } else { None },
        windows_virtual_key_code: Some(key_code),
        modifiers,
        // Editing commands only ride a keyDown; a keyUp never carries them.
        commands: if is_down { commands } else { None },
    }
}

fn nonzero_modifiers(modifiers: i32) -> Option<i32> {
    (modifiers != 0).then_some(modifiers)
}

fn modifier_key_names(modifiers: i32) -> Vec<&'static str> {
    [(2, "Control"), (1, "Alt"), (8, "Shift"), (4, "Meta")]
        .into_iter()
        .filter_map(|(bit, key)| (modifiers & bit != 0).then_some(key))
        .collect()
}

pub async fn scroll(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    iframe_sessions: &HashMap<String, String>,
    selector_or_ref: Option<&str>,
    delta: (f64, f64),
    smooth: bool,
) -> Result<ScrollOutcome, String> {
    let sel = selector_or_ref.unwrap_or(":root");
    let (object_id, effective_session_id) =
        resolve_element_object_id(client, session_id, ref_map, sel, iframe_sessions).await?;
    let response: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: SCROLL_BY_JS.to_string(),
                object_id: Some(object_id),
                arguments: Some(vec![
                    CallArgument {
                        value: Some(serde_json::json!(delta.0)),
                        object_id: None,
                    },
                    CallArgument {
                        value: Some(serde_json::json!(delta.1)),
                        object_id: None,
                    },
                    CallArgument {
                        value: Some(serde_json::json!(smooth)),
                        object_id: None,
                    },
                ]),
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;
    Ok(scroll_outcome(&response))
}

pub(crate) const CLEAR_VALUE_JS: &str = r#"function() {
                    this.focus();
                    this.value = '';
                    this.dispatchEvent(new Event('input', { bubbles: true }));
                    this.dispatchEvent(new Event('change', { bubbles: true }));
                }"#;

pub(crate) const SELECT_ALL_JS: &str = r#"function() {
                    this.focus();
                    if (typeof this.select === 'function') {
                        this.select();
                    } else {
                        const range = document.createRange();
                        range.selectNodeContents(this);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    }
                }"#;

pub(crate) const SCROLL_INTO_VIEW_JS: &str = "function(smooth) { const o = smooth ? { block: 'center', inline: 'center' } : { block: 'center', inline: 'center', behavior: 'instant' }; try { this.scrollIntoView(o); } catch (e) { this.scrollIntoView({ block: 'center', inline: 'center' }); } }";

/// The page JS that dispatches `event_type` with `event_init` on `this`.
pub(crate) fn dispatch_event_js(event_type: &str, event_init: Option<&Value>) -> String {
    let init_json = event_init
        .map(|v| serde_json::to_string(v).unwrap_or("{}".to_string()))
        .unwrap_or_else(|| "{ bubbles: true }".to_string());
    format!(
        "function() {{ this.dispatchEvent(new Event({}, {})); }}",
        serde_json::to_string(event_type).unwrap_or_default(),
        init_json
    )
}

pub(crate) const HIGHLIGHT_JS: &str = r#"function() {
                    this.style.outline = '2px solid red';
                    this.style.outlineOffset = '2px';
                    const el = this;
                    setTimeout(() => {
                        el.style.outline = '';
                        el.style.outlineOffset = '';
                    }, 3000);
                }"#;

pub async fn tap_touch(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (x, y, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        false,
    )
    .await?;

    client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(serde_json::json!({
                "type": "touchStart",
                "touchPoints": [{ "x": x, "y": y }],
            })),
            Some(&effective_session_id),
        )
        .await?;

    client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(serde_json::json!({
                "type": "touchEnd",
                "touchPoints": [],
            })),
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

/// Dispatches one mouse event and waits for the browser to ack it, but
/// returns Ok(true) if a JavaScript dialog opens first. A synchronous dialog
/// (confirm/prompt/alert in the event handler) blocks the renderer's main
/// thread, so the input ack cannot arrive until the dialog is resolved;
/// without this the command hangs until the client read timeout and the agent
/// never sees the pending-dialog warning.
async fn dispatch_mouse_or_dialog(
    client: &CdpClient,
    session_id: &str,
    accept_sessions: &[&str],
    params: &DispatchMouseEventParams,
) -> Result<bool, String> {
    use tokio::sync::broadcast::error::RecvError;

    // Subscribe before sending so the dialog event cannot slip past us.
    let mut events = client.subscribe();
    let send =
        client.send_command_typed::<_, Value>("Input.dispatchMouseEvent", params, Some(session_id));
    tokio::pin!(send);
    loop {
        tokio::select! {
            res = &mut send => {
                res?;
                return Ok(false);
            }
            event = events.recv() => {
                match event {
                    Ok(e) if e.method == "Page.javascriptDialogOpening" => {
                        // Only a dialog on this click's frame/page session
                        // aborts it; a background-tab dialog must not. A
                        // session-less event has no flat session and is
                        // treated as the top-level page (i.e. ours).
                        let ours = match e.session_id.as_deref() {
                            Some(sid) => accept_sessions.contains(&sid),
                            None => true,
                        };
                        if ours {
                            return Ok(true);
                        }
                        continue;
                    }
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => {
                        (&mut send).await?;
                        return Ok(false);
                    }
                }
            }
        }
    }
}

/// One step of a click: the pointer moves to the target, then each click presses and releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickPhase {
    Move,
    Press(u8),
    Release(u8),
}

impl ClickPhase {
    /// The phase that follows this one, or None when the last click is released.
    fn next(self, spec: &ClickSpec) -> Option<Self> {
        match self {
            Self::Move => Some(Self::Press(1)),
            Self::Press(n) => Some(Self::Release(n)),
            Self::Release(n) if n < spec.count => Some(Self::Press(n + 1)),
            Self::Release(_) => None,
        }
    }

    /// The CDP mouse event this phase dispatches.
    fn event(self, spec: &ClickSpec, x: f64, y: f64) -> DispatchMouseEventParams {
        let modifiers = spec.modifiers.cdp();
        match self {
            Self::Move => DispatchMouseEventParams {
                event_type: "mouseMoved".to_string(),
                x,
                y,
                button: None,
                buttons: None,
                click_count: None,
                delta_x: None,
                delta_y: None,
                modifiers,
            },
            Self::Press(n) => DispatchMouseEventParams {
                event_type: "mousePressed".to_string(),
                x,
                y,
                button: Some(spec.button.name().to_string()),
                buttons: Some(spec.button.mask()),
                click_count: Some(i32::from(n)),
                delta_x: None,
                delta_y: None,
                modifiers,
            },
            Self::Release(n) => DispatchMouseEventParams {
                event_type: "mouseReleased".to_string(),
                x,
                y,
                button: Some(spec.button.name().to_string()),
                buttons: Some(0),
                click_count: Some(i32::from(n)),
                delta_x: None,
                delta_y: None,
                modifiers,
            },
        }
    }
}

async fn dispatch_click(
    client: &CdpClient,
    session_id: &str,
    accept_sessions: &[&str],
    x: f64,
    y: f64,
    spec: ClickSpec,
) -> Result<ClickResult, String> {
    let mut phase = Some(ClickPhase::Move);
    let mut button_pressed = false;
    while let Some(current) = phase {
        if matches!(current, ClickPhase::Press(_)) {
            button_pressed = true;
        }
        if dispatch_mouse_or_dialog(
            client,
            session_id,
            accept_sessions,
            &current.event(&spec, x, y),
        )
        .await?
        {
            return Ok(ClickResult {
                position: (x, y),
                dialog_opened: true,
                pending_release: match current {
                    ClickPhase::Press(n) => Some(PendingRelease {
                        session_id: session_id.to_string(),
                        owner_tab: None,
                        blocked: true,
                        owner_position: (x, y),
                        x,
                        y,
                        button: Some(spec.button),
                        click_count: n,
                        modifiers: spec.modifiers,
                    }),
                    _ => None,
                },
                x,
                y,
                button_pressed,
            });
        }
        phase = current.next(&spec);
    }
    Ok(ClickResult {
        position: (x, y),
        dialog_opened: false,
        pending_release: None,
        x,
        y,
        button_pressed: true,
    })
}

/// Best-effort mouseReleased to clear a button left logically down when a
/// dialog opened mid-click. Called after the dialog is resolved.
pub async fn dispatch_pending_release(
    client: &CdpClient,
    release: &PendingRelease,
) -> Result<(), String> {
    let Some(button) = release.button else {
        return Ok(());
    };
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchMouseEvent",
            &DispatchMouseEventParams {
                event_type: "mouseReleased".to_string(),
                x: release.x,
                y: release.y,
                button: Some(button.name().to_string()),
                buttons: Some(0),
                click_count: Some(i32::from(release.click_count)),
                delta_x: None,
                delta_y: None,
                modifiers: release.modifiers.cdp(),
            },
            Some(&release.session_id),
        )
        .await?;
    Ok(())
}

pub(crate) fn char_to_key_info(ch: char) -> (String, String, i32) {
    match ch {
        '\n' | '\r' => ("Enter".to_string(), "Enter".to_string(), 13),
        '\t' => ("Tab".to_string(), "Tab".to_string(), 9),
        ' ' => (" ".to_string(), "Space".to_string(), 32),
        _ => {
            let key = ch.to_string();
            if ch.is_ascii_alphabetic() {
                // For letters the Windows VK code equals the uppercase ASCII value.
                let upper = ch.to_ascii_uppercase();
                let code = format!("Key{}", upper);
                let key_code = upper as i32;
                (key, code, key_code)
            } else if ch.is_ascii_digit() {
                let code = format!("Digit{}", ch);
                let key_code = ch as i32;
                (key, code, key_code)
            } else {
                let (code, key_code) = punctuation_key_info(ch);
                (key, code.to_string(), key_code)
            }
        }
    }
}

/// Return the DOM `KeyboardEvent.code` value and Windows virtual-key code for
/// a punctuation / symbol character assuming a US keyboard layout.
///
/// The Windows virtual-key codes (VK_OEM_*) differ from ASCII values for
/// punctuation.  Using the raw ASCII code would misidentify characters – e.g.
/// '.' (ASCII 46) collides with VK_DELETE (0x2E = 46), causing the period to
/// be swallowed.
fn punctuation_key_info(ch: char) -> (&'static str, i32) {
    match ch {
        // VK_OEM_1 (0xBA = 186) — ";:" key on US layout
        ';' | ':' => ("Semicolon", 186),
        // VK_OEM_PLUS (0xBB = 187) — "=+" key
        '=' | '+' => ("Equal", 187),
        // VK_OEM_COMMA (0xBC = 188) — ",<" key
        ',' | '<' => ("Comma", 188),
        // VK_OEM_MINUS (0xBD = 189) — "-_" key
        '-' | '_' => ("Minus", 189),
        // VK_OEM_PERIOD (0xBE = 190) — ".>" key
        '.' | '>' => ("Period", 190),
        // VK_OEM_2 (0xBF = 191) — "/?" key
        '/' | '?' => ("Slash", 191),
        // VK_OEM_3 (0xC0 = 192) — "`~" key
        '`' | '~' => ("Backquote", 192),
        // VK_OEM_4 (0xDB = 219) — "[{" key
        '[' | '{' => ("BracketLeft", 219),
        // VK_OEM_5 (0xDC = 220) — "\\|" key
        '\\' | '|' => ("Backslash", 220),
        // VK_OEM_6 (0xDD = 221) — "]}" key
        ']' | '}' => ("BracketRight", 221),
        // VK_OEM_7 (0xDE = 222) — "'\""" key
        '\'' | '"' => ("Quote", 222),
        _ => ("", 0),
    }
}

/// Return the `text` value that CDP `Input.dispatchKeyEvent` needs on the
/// `keyDown` event so that Chrome performs the default action for the key.
/// For example Enter needs `"\r"` to actually submit a form, and Tab needs
/// `"\t"` to move focus.  Non-printable / navigation keys return `None`.
pub(crate) fn key_text(key_name: &str) -> Option<String> {
    match key_name {
        "Enter" => Some("\r".to_string()),
        "Tab" => Some("\t".to_string()),
        " " => Some(" ".to_string()),
        _ => {
            // Single printable characters carry themselves as text.
            if key_name.len() == 1 {
                Some(key_name.to_string())
            } else {
                None
            }
        }
    }
}

pub(crate) fn modified_key_info(
    key: &str,
    modifiers: Option<i32>,
) -> (String, String, i32, Option<String>, Option<String>) {
    let (unmodified_key, code, key_code) = named_key_info(key);
    let mask = modifiers.unwrap_or(0);
    let key_name = if mask & 8 != 0 {
        shifted_char(&unmodified_key)
            .map(|ch| ch.to_string())
            .unwrap_or_else(|| unmodified_key.clone())
    } else {
        unmodified_key.clone()
    };
    let (text, unmodified_text) = if mask & (1 | 2 | 4) != 0 {
        (None, None)
    } else {
        (key_text(&key_name), key_text(&unmodified_key))
    };
    (key_name, code, key_code, text, unmodified_text)
}

pub(crate) fn parse_key_chord(input: &str) -> (String, Option<i32>) {
    let parts: Vec<&str> = input.split('+').collect();
    if parts.len() < 2 {
        return (input.to_string(), None);
    }

    let mut modifiers = 0i32;
    let mut key_parts: Vec<&str> = Vec::new();

    for part in &parts {
        if let Some(bit) = key_modifier_bit(part) {
            modifiers |= bit;
        } else {
            key_parts.push(part);
        }
    }

    if modifiers == 0 {
        return (input.to_string(), None);
    }

    let actual_key = if key_parts.is_empty() {
        input.to_string()
    } else {
        key_parts.join("+")
    };

    (actual_key, Some(modifiers))
}

pub(crate) fn is_non_printable_control_key(key_name: &str) -> bool {
    matches!(
        key_name,
        "Enter"
            | "Tab"
            | "Escape"
            | "Backspace"
            | "Delete"
            | "ArrowUp"
            | "ArrowDown"
            | "ArrowLeft"
            | "ArrowRight"
            | "Home"
            | "End"
            | "PageUp"
            | "PageDown"
    )
}

pub(crate) fn shifted_char(key_name: &str) -> Option<char> {
    let mut chars = key_name.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ch.is_ascii_lowercase() {
        return Some(ch.to_ascii_uppercase());
    }
    const PAIRS: &[(char, char)] = &[
        ('1', '!'),
        ('2', '@'),
        ('3', '#'),
        ('4', '$'),
        ('5', '%'),
        ('6', '^'),
        ('7', '&'),
        ('8', '*'),
        ('9', '('),
        ('0', ')'),
        ('`', '~'),
        ('-', '_'),
        ('=', '+'),
        ('[', '{'),
        (']', '}'),
        ('\\', '|'),
        (';', ':'),
        ('\'', '"'),
        (',', '<'),
        ('.', '>'),
        ('/', '?'),
    ];
    PAIRS
        .iter()
        .find(|(plain, _)| *plain == ch)
        .map(|(_, shifted)| *shifted)
}

pub(crate) fn named_key_info(key: &str) -> (String, String, i32) {
    match key.to_lowercase().as_str() {
        "enter" | "return" => ("Enter".to_string(), "Enter".to_string(), 13),
        "tab" => ("Tab".to_string(), "Tab".to_string(), 9),
        "escape" | "esc" => ("Escape".to_string(), "Escape".to_string(), 27),
        "backspace" => ("Backspace".to_string(), "Backspace".to_string(), 8),
        "delete" => ("Delete".to_string(), "Delete".to_string(), 46),
        "arrowup" | "up" => ("ArrowUp".to_string(), "ArrowUp".to_string(), 38),
        "arrowdown" | "down" => ("ArrowDown".to_string(), "ArrowDown".to_string(), 40),
        "arrowleft" | "left" => ("ArrowLeft".to_string(), "ArrowLeft".to_string(), 37),
        "arrowright" | "right" => ("ArrowRight".to_string(), "ArrowRight".to_string(), 39),
        "home" => ("Home".to_string(), "Home".to_string(), 36),
        "end" => ("End".to_string(), "End".to_string(), 35),
        "pageup" => ("PageUp".to_string(), "PageUp".to_string(), 33),
        "pagedown" => ("PageDown".to_string(), "PageDown".to_string(), 34),
        "space" | " " => (" ".to_string(), "Space".to_string(), 32),
        "shift" | "shiftleft" => ("Shift".to_string(), "ShiftLeft".to_string(), 16),
        "shiftright" => ("Shift".to_string(), "ShiftRight".to_string(), 16),
        "control" | "ctrl" | "controlleft" => {
            ("Control".to_string(), "ControlLeft".to_string(), 17)
        }
        "controlright" => ("Control".to_string(), "ControlRight".to_string(), 17),
        "alt" | "altleft" => ("Alt".to_string(), "AltLeft".to_string(), 18),
        "altright" => ("Alt".to_string(), "AltRight".to_string(), 18),
        "meta" | "cmd" | "command" | "metaleft" => ("Meta".to_string(), "MetaLeft".to_string(), 91),
        "metaright" => ("Meta".to_string(), "MetaRight".to_string(), 92),
        lower => {
            let code_char = lower
                .strip_prefix("key")
                .filter(|rest| rest.len() == 1 && rest.as_bytes()[0].is_ascii_lowercase())
                .or_else(|| {
                    lower
                        .strip_prefix("digit")
                        .filter(|rest| rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit())
                });
            if let Some(rest) = code_char {
                char_to_key_info(rest.chars().next().unwrap())
            } else if key.len() == 1 {
                let ch = key.chars().next().unwrap();
                char_to_key_info(ch)
            } else {
                (key.to_string(), key.to_string(), 0)
            }
        }
    }
}

fn key_location(code: &str) -> Option<i32> {
    match code {
        "ShiftLeft" | "ControlLeft" | "AltLeft" | "MetaLeft" => Some(1),
        "ShiftRight" | "ControlRight" | "AltRight" | "MetaRight" => Some(2),
        _ => None,
    }
}

pub(crate) fn key_modifier_bit(key: &str) -> Option<i32> {
    match key.to_ascii_lowercase().as_str() {
        "alt" | "altleft" | "altright" => Some(1),
        "control" | "ctrl" | "controlleft" | "controlright" => Some(2),
        "meta" | "cmd" | "command" | "metaleft" | "metaright" => Some(4),
        "shift" | "shiftleft" | "shiftright" => Some(8),
        _ => None,
    }
}

fn with_own_modifier_bit(key_name: &str, modifiers: Option<i32>) -> Option<i32> {
    let Some(bit) = key_modifier_bit(key_name) else {
        return modifiers;
    };
    Some(modifiers.unwrap_or(0) | bit)
}

#[cfg(test)]
mod tests;
