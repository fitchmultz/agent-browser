use super::*;

fn run_node_json(script: &str) -> Value {
    let output = std::process::Command::new("node")
        .arg("-e")
        .arg(script)
        .output()
        .expect("node must be available to run the JS test harness");
    assert!(
        output.status.success(),
        "node exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("node harness prints valid JSON")
}

/// A character typed where the focus takes no inserted text has to reach
/// the page as key events: the keyDown carries the character so the page
/// sees `keypress` and the text, and the keyUp carries no text.
#[test]
fn typed_char_key_events_carry_the_character_once() {
    for (ch, key, code, vk) in [
        ('a', "a", "KeyA", 65),
        ('7', "7", "Digit7", 55),
        (' ', " ", "Space", 32),
        ('.', ".", "Period", 190),
        // Outside ASCII the key name is multi-byte, so the character has to
        // carry itself as the text.
        ('é', "é", "", 0),
        ('中', "中", "", 0),
    ] {
        let (down, up) = typed_char_key_events(ch);
        assert_eq!(down.event_type, "keyDown");
        assert_eq!(down.key.as_deref(), Some(key));
        assert_eq!(down.code.as_deref(), Some(code));
        assert_eq!(down.text.as_deref(), Some(key));
        assert_eq!(down.unmodified_text.as_deref(), Some(key));
        assert_eq!(down.windows_virtual_key_code, Some(vk));
        assert_eq!(up.event_type, "keyUp");
        assert_eq!(up.key.as_deref(), Some(key));
        assert_eq!(up.code.as_deref(), Some(code));
        assert_eq!(up.text, None);
        assert_eq!(up.unmodified_text, None);
        assert_eq!(up.windows_virtual_key_code, Some(vk));
    }
}

/// A focus inside an open shadow root reports its host on
/// `document.activeElement`, so the probe has to walk down to the element
/// that holds the focus; otherwise a text input there looks non-editable
/// and typing sends it key events instead of text.
#[test]
fn focus_probe_walks_into_shadow_roots() {
    const HARNESS: &str = r#"
const probe = (activeElement) => {
  globalThis.document = { activeElement };
  return __FOCUS_TAKES_TEXT_JS__;
};
console.log(JSON.stringify({
  shadowInput: probe({ shadowRoot: { activeElement: { shadowRoot: { activeElement: { tagName: 'INPUT', type: 'text' } } } } }),
  shadowCanvas: probe({ shadowRoot: { activeElement: { tagName: 'CANVAS' } } }),
  defaultInput: probe({ tagName: 'INPUT' }),
  checkboxInput: probe({ tagName: 'INPUT', type: 'checkbox' }),
  readonlyInput: probe({ tagName: 'INPUT', type: 'text', readOnly: true }),
  textarea: probe({ tagName: 'TEXTAREA' }),
  disabledTextarea: probe({ tagName: 'TEXTAREA', disabled: true }),
  contentEditable: probe({ tagName: 'DIV', isContentEditable: true }),
  iframe: probe({ tagName: 'IFRAME' }),
  none: probe(null),
}));
"#;
    assert_eq!(
        run_node_json(&HARNESS.replace("__FOCUS_TAKES_TEXT_JS__", FOCUS_TAKES_TEXT_JS)),
        serde_json::json!({
            "shadowInput": true, "shadowCanvas": false, "defaultInput": true,
            "checkboxInput": false, "readonlyInput": false, "textarea": true,
            "disabledTextarea": false, "contentEditable": true, "iframe": true, "none": false,
        })
    );
}

/// Verify that `char_to_key_info` returns the correct (key, code,
/// windowsVirtualKeyCode) triple for every character in Playwright's
/// USKeyboardLayout.  The expected values below are taken verbatim from
/// playwright-core/lib/server/usKeyboardLayout.js so that any drift from
/// Playwright's behaviour is caught immediately.
#[test]
fn test_char_to_key_info_matches_playwright_layout() {
    // (character, expected_code, expected_vk_code)
    let cases: &[(char, &str, i32)] = &[
        // Letters – VK code must equal the uppercase ASCII value.
        ('a', "KeyA", 65),
        ('z', "KeyZ", 90),
        ('A', "KeyA", 65),
        // Digits
        ('0', "Digit0", 48),
        ('9', "Digit9", 57),
        // Punctuation – these are the values from Playwright's layout.
        // The bug that prompted this test sent '.' as VK 46 (= VK_DELETE).
        ('.', "Period", 190),
        (',', "Comma", 188),
        ('/', "Slash", 191),
        (';', "Semicolon", 186),
        ('\'', "Quote", 222),
        ('[', "BracketLeft", 219),
        (']', "BracketRight", 221),
        ('\\', "Backslash", 220),
        ('`', "Backquote", 192),
        ('-', "Minus", 189),
        ('=', "Equal", 187),
        // Shifted variants produced by the same physical keys.
        ('>', "Period", 190),
        ('<', "Comma", 188),
        ('?', "Slash", 191),
        (':', "Semicolon", 186),
        ('"', "Quote", 222),
        ('{', "BracketLeft", 219),
        ('}', "BracketRight", 221),
        ('|', "Backslash", 220),
        ('~', "Backquote", 192),
        ('_', "Minus", 189),
        ('+', "Equal", 187),
        // Whitespace / control
        (' ', "Space", 32),
        ('\n', "Enter", 13),
        ('\t', "Tab", 9),
    ];

    for &(ch, expected_code, expected_vk) in cases {
        let (key, code, vk) = char_to_key_info(ch);
        assert_eq!(
            code, expected_code,
            "char {:?}: expected code {:?}, got {:?}",
            ch, expected_code, code
        );
        assert_eq!(
            vk, expected_vk,
            "char {:?}: expected VK {}, got {} (ASCII would be {})",
            ch, expected_vk, vk, ch as i32
        );
        // key should be the character itself (except control chars).
        if !ch.is_control() {
            assert_eq!(key, ch.to_string(), "char {:?}: key mismatch", ch);
        }
    }
}

/// Characters outside the US keyboard layout should return (key, "", 0)
/// so that `type_text` falls back to `Input.insertText`.
#[test]
fn test_unmapped_chars_return_zero_keycode() {
    for ch in ['@', '(', '€', '你'] {
        let (key, code, vk) = char_to_key_info(ch);
        assert_eq!(
            code, "",
            "char {:?}: unmapped char should have empty code, got {:?}",
            ch, code
        );
        assert_eq!(
            vk, 0,
            "char {:?}: unmapped char should have VK 0, got {}",
            ch, vk
        );
        assert_eq!(key, ch.to_string());
    }
}

#[test]
fn click_phase_walks_move_press_release_for_each_click() {
    let spec = ClickSpec {
        button: MouseButton::Right,
        count: 2,
        modifiers: Modifiers::parse_list("ctrl+shift").unwrap(),
    };
    let mut phases = Vec::new();
    let mut phase = Some(ClickPhase::Move);
    while let Some(current) = phase {
        phases.push(current);
        phase = current.next(&spec);
    }
    assert_eq!(
        phases,
        [
            ClickPhase::Move,
            ClickPhase::Press(1),
            ClickPhase::Release(1),
            ClickPhase::Press(2),
            ClickPhase::Release(2),
        ]
    );

    let press = ClickPhase::Press(2).event(&spec, 10.0, 20.0);
    assert_eq!(press.event_type, "mousePressed");
    assert_eq!(press.button.as_deref(), Some("right"));
    assert_eq!(press.buttons, Some(2));
    assert_eq!(press.click_count, Some(2));
    assert_eq!(press.modifiers, Some(10));
}

#[test]
fn test_key_text_returns_correct_text_for_special_keys() {
    assert_eq!(key_text("Enter"), Some("\r".to_string()));
    assert_eq!(key_text("Tab"), Some("\t".to_string()));
    assert_eq!(key_text(" "), Some(" ".to_string()));
    // Single printable characters carry themselves.
    assert_eq!(key_text("a"), Some("a".to_string()));
    assert_eq!(key_text("Z"), Some("Z".to_string()));
    // Non-printable named keys return None.
    assert_eq!(key_text("Escape"), None);
    assert_eq!(key_text("ArrowUp"), None);
    assert_eq!(key_text("Backspace"), None);
    assert_eq!(key_text("Delete"), None);
}

#[test]
fn cdp_failures_of_a_gone_document_or_element_end_verification() {
    for error in [
        "CDP error (Runtime.callFunctionOn): Cannot find context with specified id",
        "Element not found: #cb",
        "Ref @e1 is from a document that is no longer loaded (x)",
    ] {
        assert!(
            matches!(cdp_error(error.to_string()), CallError::Gone),
            "{error}"
        );
    }
    assert!(matches!(
        cdp_error("Could not inspect the element".to_string()),
        CallError::Failed(_)
    ));
}

#[test]
fn test_named_key_info_modifiers_and_code_names() {
    let cases: &[(&str, &str, &str, i32, Option<i32>)] = &[
        ("Shift", "Shift", "ShiftLeft", 16, Some(1)),
        ("ShiftRight", "Shift", "ShiftRight", 16, Some(2)),
        ("Control", "Control", "ControlLeft", 17, Some(1)),
        ("ctrl", "Control", "ControlLeft", 17, Some(1)),
        ("ControlRight", "Control", "ControlRight", 17, Some(2)),
        ("Alt", "Alt", "AltLeft", 18, Some(1)),
        ("AltRight", "Alt", "AltRight", 18, Some(2)),
        ("Meta", "Meta", "MetaLeft", 91, Some(1)),
        ("Cmd", "Meta", "MetaLeft", 91, Some(1)),
        ("MetaRight", "Meta", "MetaRight", 92, Some(2)),
        ("KeyW", "w", "KeyW", 87, None),
        ("keya", "a", "KeyA", 65, None),
        ("Digit7", "7", "Digit7", 55, None),
        ("Key", "Key", "Key", 0, None),
        ("KeyAB", "KeyAB", "KeyAB", 0, None),
        ("Digit10", "Digit10", "Digit10", 0, None),
        ("w", "w", "KeyW", 87, None),
        ("ArrowUp", "ArrowUp", "ArrowUp", 38, None),
    ];
    for &(input, key, code, vk, location) in cases {
        assert_eq!(
            (named_key_info(input), key_location(code)),
            ((key.to_string(), code.to_string(), vk), location),
            "input {input:?}"
        );
    }
}

#[test]
fn test_modified_key_info_applies_shift_and_suppresses_command_text() {
    let check =
        |key: &str, modifiers: Option<i32>, want: (&str, &str, i32, Option<&str>, Option<&str>)| {
            let (want_key, want_code, want_vk, want_text, want_unmod) = want;
            assert_eq!(
                modified_key_info(key, modifiers),
                (
                    want_key.to_string(),
                    want_code.to_string(),
                    want_vk,
                    want_text.map(String::from),
                    want_unmod.map(String::from),
                ),
                "press {key} with modifiers {modifiers:?}"
            );
        };
    check("l", None, ("l", "KeyL", 76, Some("l"), Some("l")));
    check("l", Some(8), ("L", "KeyL", 76, Some("L"), Some("l")));
    check("1", Some(8), ("!", "Digit1", 49, Some("!"), Some("1")));
    check("/", Some(8), ("?", "Slash", 191, Some("?"), Some("/")));
    check("L", Some(8), ("L", "KeyL", 76, Some("L"), Some("L")));
    check(
        "Enter",
        Some(8),
        ("Enter", "Enter", 13, Some("\r"), Some("\r")),
    );
    check("l", Some(1), ("l", "KeyL", 76, None, None));
    check("l", Some(1 | 8), ("L", "KeyL", 76, None, None));
    check("a", Some(2), ("a", "KeyA", 65, None, None));
    check("a", Some(4), ("a", "KeyA", 65, None, None));
}

#[test]
fn test_single_key_event_params() {
    let params = |key, event_type, modifiers| {
        serde_json::to_value(single_key_event_params(key, event_type, modifiers)).unwrap()
    };
    assert_eq!(
        params("Shift", "keyDown", Some(8)),
        serde_json::json!({
            "type": "keyDown", "key": "Shift", "code": "ShiftLeft",
            "windowsVirtualKeyCode": 16, "modifiers": 8, "location": 1
        })
    );
    assert_eq!(
        params("Shift", "keyUp", None),
        serde_json::json!({
            "type": "keyUp", "key": "Shift", "code": "ShiftLeft",
            "windowsVirtualKeyCode": 16, "location": 1
        })
    );
    assert_eq!(
        params("w", "keyDown", None),
        serde_json::json!({
            "type": "keyDown", "key": "w", "code": "KeyW", "text": "w",
            "unmodifiedText": "w", "windowsVirtualKeyCode": 87
        })
    );
    assert_eq!(
        params("w", "keyDown", Some(8)),
        serde_json::json!({
            "type": "keyDown", "key": "W", "code": "KeyW", "text": "W",
            "unmodifiedText": "w", "windowsVirtualKeyCode": 87, "modifiers": 8
        })
    );
    assert_eq!(
        params("w", "keyUp", None),
        serde_json::json!({
            "type": "keyUp", "key": "w", "code": "KeyW", "windowsVirtualKeyCode": 87
        })
    );
}

#[test]
fn test_modifier_helpers() {
    assert_eq!(key_modifier_bit("Alt"), Some(1));
    assert_eq!(key_modifier_bit("AltRight"), Some(1));
    assert_eq!(key_modifier_bit("Control"), Some(2));
    assert_eq!(key_modifier_bit("ControlLeft"), Some(2));
    assert_eq!(key_modifier_bit("Meta"), Some(4));
    assert_eq!(key_modifier_bit("MetaRight"), Some(4));
    assert_eq!(key_modifier_bit("Shift"), Some(8));
    assert_eq!(key_modifier_bit("ShiftRight"), Some(8));
    assert_eq!(key_modifier_bit("KeyW"), None);
    assert_eq!(with_own_modifier_bit("Shift", None), Some(8));
    assert_eq!(with_own_modifier_bit("Control", Some(8)), Some(10));
    assert_eq!(with_own_modifier_bit("w", Some(2)), Some(2));
    assert_eq!(modifier_key_names(2 | 8), vec!["Control", "Shift"]);
    assert_eq!(
        modifier_key_names(1 | 2 | 4 | 8),
        vec!["Control", "Alt", "Shift", "Meta"]
    );
    assert_eq!(
        parse_key_chord("ShiftRight+KeyA"),
        ("KeyA".to_string(), Some(8))
    );
    assert_eq!(parse_key_chord("ControlLeft+l"), ("l".to_string(), Some(2)));
}

/// One key event as it reaches CDP, for the press-sequence assertions.
fn event_json(key: &str, event_type: &str, modifiers: Option<i32>) -> Value {
    serde_json::to_value(single_key_event_params(key, event_type, modifiers)).unwrap()
}

#[test]
fn campaign_meta_a_select_all_params() {
    // Only a Meta-only Cmd/Ctrl+A keyDown on a macOS target selects all.
    assert_eq!(
        meta_select_all_commands("a", "keyDown", 4, true),
        Some(vec!["selectAll".to_string()])
    );
    assert_eq!(
        meta_select_all_commands("A", "keyDown", 4, true),
        Some(vec!["selectAll".to_string()])
    );
    for (key, event, modifiers, target_macos) in [
        ("a", "keyUp", 4, true),
        ("a", "keyDown", 4 | 2, true),
        ("a", "keyDown", 4 | 1, true),
        ("a", "keyDown", 4 | 8, true),
        ("a", "keyDown", 4, false),
        ("a", "keyDown", 0, true),
        ("b", "keyDown", 4, true),
    ] {
        assert_eq!(
            meta_select_all_commands(key, event, modifiers, target_macos),
            None,
            "{key} {event} {modifiers} macos={target_macos}"
        );
    }

    // The command rides the keyDown and never a keyUp, even if one is passed in.
    let commands = meta_select_all_commands("a", "keyDown", 4, true);
    let down = serde_json::to_value(single_key_event_params_with_commands(
        "a",
        "keyDown",
        Some(4),
        commands.clone(),
    ))
    .unwrap();
    assert_eq!(down["commands"], serde_json::json!(["selectAll"]));
    let up = serde_json::to_value(single_key_event_params_with_commands(
        "a",
        "keyUp",
        Some(4),
        commands,
    ))
    .unwrap();
    assert_eq!(up.get("commands"), None);

    // The platform comes from the target browser, not from the CLI.
    assert!(user_agent_is_macos(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/130.0.0.0"
    ));
    assert!(!user_agent_is_macos(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/130.0.0.0"
    ));
    assert!(!user_agent_is_macos(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/130.0.0.0"
    ));

    // Only that press triggers the platform probe; ordinary keys never do.
    assert!(is_meta_only_select_all("a", 4, 0));
    assert!(is_meta_only_select_all("KeyA", 4, 0));
    assert!(is_meta_only_select_all("A", 4, 0));
    for (key, chord, held) in [
        ("Enter", 0, 0),
        ("a", 4 | 2, 0),
        ("a", 4 | 1, 0),
        ("a", 4, 8),
        ("a", 0, 0),
        ("b", 4, 0),
    ] {
        assert!(
            !is_meta_only_select_all(key, chord, held),
            "{key} {chord} {held}"
        );
    }
}

/// The releases still owed when the press stops at `aborted_at`, newest
/// first as they will be sent. The aborting event itself always reached the
/// page, which is exactly the case the press's bookkeeping must handle.
fn owed_at(steps: &[PressStep], aborted_at: usize) -> Vec<Value> {
    let mut owed = Vec::new();
    for step in &steps[..=aborted_at] {
        track_release(&mut owed, step, true);
    }
    owed.reverse();
    owed.iter()
        .map(|params| serde_json::to_value(params).unwrap())
        .collect()
}

/// The releases still owed when the page was already blocked, so the
/// aborting step never went out.
fn owed_at_skipped(steps: &[PressStep], aborted_at: usize) -> Vec<Value> {
    let mut owed = Vec::new();
    for step in &steps[..aborted_at] {
        track_release(&mut owed, step, true);
    }
    track_release(&mut owed, &steps[aborted_at], false);
    owed.reverse();
    owed.iter()
        .map(|params| serde_json::to_value(params).unwrap())
        .collect()
}

fn plan_keys(steps: &[PressStep]) -> Vec<(String, String)> {
    steps
        .iter()
        .map(|step| {
            (
                step.params.key.clone().unwrap_or_default(),
                step.params.event_type.clone(),
            )
        })
        .collect()
}

#[test]
fn campaign_press_dialog_release_sequence() {
    let options = PressOptions {
        target_macos: false,
        auto_dialog: true,
    };
    let steps = press_steps("a", 4, 0, options);
    assert_eq!(
        plan_keys(&steps),
        [
            ("Meta".to_string(), "keyDown".to_string()),
            ("a".to_string(), "keyDown".to_string()),
            ("a".to_string(), "keyUp".to_string()),
            ("Meta".to_string(), "keyUp".to_string()),
        ]
    );

    // A dialog on the modifier keydown owes only that modifier's release.
    assert_eq!(owed_at(&steps, 0), [event_json("Meta", "keyUp", None)]);
    // A dialog on the key keydown owes the key and then the modifier.
    assert_eq!(
        owed_at(&steps, 1),
        [
            event_json("a", "keyUp", Some(4)),
            event_json("Meta", "keyUp", None),
        ]
    );
    // A dialog on the key keyup leaves only the modifier: no duplicate keyup.
    assert_eq!(owed_at(&steps, 2), [event_json("Meta", "keyUp", None)]);
    // A dialog on the last release owes nothing.
    assert!(owed_at(&steps, 3).is_empty());

    // A dialog already queued when the next event is due stops the plan
    // without sending it: a keyDown owes nothing, a keyUp stays owed.
    assert!(owed_at_skipped(&steps, 0).is_empty());
    assert_eq!(
        owed_at_skipped(&steps, 1),
        [event_json("Meta", "keyUp", None)]
    );
    assert_eq!(
        owed_at_skipped(&steps, 2),
        [
            event_json("a", "keyUp", Some(4)),
            event_json("Meta", "keyUp", None),
        ]
    );
    assert_eq!(
        owed_at_skipped(&steps, 3),
        [event_json("Meta", "keyUp", None)]
    );

    // Two chord modifiers release the key first, then the modifiers in
    // reverse, and never the key when it never went down.
    let chord = press_steps("a", 2 | 8, 0, options);
    assert_eq!(
        owed_at(&chord, 1),
        [
            event_json("Shift", "keyUp", Some(2)),
            event_json("Control", "keyUp", None),
        ]
    );
    assert_eq!(
        owed_at(&chord, 2),
        [
            event_json("a", "keyUp", Some(10)),
            event_json("Shift", "keyUp", Some(2)),
            event_json("Control", "keyUp", None),
        ]
    );

    // A modifier held from `keyboard down` never shows up as a release.
    let held = press_steps("a", 0, 8, options);
    assert_eq!(
        plan_keys(&held),
        [
            ("A".to_string(), "keyDown".to_string()),
            ("A".to_string(), "keyUp".to_string()),
        ]
    );
    assert_eq!(owed_at(&held, 0), [event_json("A", "keyUp", Some(8))]);
}

#[test]
fn campaign_dialog_already_queued_is_found_before_sending() {
    let (tx, _) = broadcast::channel::<CdpEvent>(8);
    let mut events = tx.subscribe();
    let dialog = |session: Option<&str>, dialog_type: &str| CdpEvent {
        method: "Page.javascriptDialogOpening".to_string(),
        params: serde_json::json!({ "type": dialog_type, "message": "sure?" }),
        session_id: session.map(str::to_string),
    };

    // Another tab's dialog is not ours, and an auto-handled alert does not
    // block the page for the agent.
    tx.send(dialog(Some("S-OTHER"), "confirm")).unwrap();
    assert!(queued_owned_dialog(&mut events, "S-PAGE", true).is_none());
    tx.send(dialog(Some("S-PAGE"), "alert")).unwrap();
    assert!(queued_owned_dialog(&mut events, "S-PAGE", true).is_none());

    // Our own confirm is found before any event goes out on the wire.
    tx.send(dialog(Some("S-PAGE"), "confirm")).unwrap();
    let hit = queued_owned_dialog(&mut events, "S-PAGE", true).expect("own dialog");
    assert_eq!(hit.session.as_deref(), Some("S-PAGE"));

    // A direct-page session owns session-less events.
    tx.send(dialog(None, "confirm")).unwrap();
    assert!(queued_owned_dialog(&mut events, "", true).is_some());
    // With nothing queued the send proceeds.
    assert!(queued_owned_dialog(&mut events, "S-PAGE", true).is_none());
}

#[test]
fn campaign_scroll_behavior_and_composed_walk() {
    for value in [serde_json::json!({}), Value::Null] {
        assert_eq!(
            ScrollOutcome::from_page_value(&value),
            ScrollOutcome::default()
        );
    }

    const HARNESS: &str = r#"
const scroll = (__SCROLL_BY_JS__);
const styles = new WeakMap();
const doc = { nodeType: 9, host: null, scrollingElement: null, documentElement: null, defaultView: null };
const win = {
  scrollX: 0, scrollY: 0, innerWidth: 200, innerHeight: 200,
  lastBehavior: null, asyncNoop: false,
  getComputedStyle: (node) => styles.get(node) || { overflowX: 'visible', overflowY: 'visible' },
  scrollTo(options) {
    this.lastBehavior = options.behavior ?? null;
    if (this.asyncNoop) return;
    this.scrollX = Math.max(-800, Math.min(2000, options.left));
    this.scrollY = Math.max(0, Math.min(2000, options.top));
  },
};
doc.defaultView = win;
globalThis.document = doc;
globalThis.window = win;

function box(overflowX, overflowY, parent, maxX, maxY, styleExtra = {}) {
  const node = {
    nodeType: 1, ownerDocument: doc, scrollLeft: 0, scrollTop: 0,
    lastBehavior: null, calls: 0, assignedSlot: null, parentElement: parent || null,
    getRootNode: () => doc,
    scrollTo(options) {
      this.calls += 1;
      this.lastBehavior = options.behavior ?? null;
      this.scrollLeft = Math.max(0, Math.min(maxX, options.left));
      this.scrollTop = Math.max(0, Math.min(maxY, options.top));
    },
  };
  styles.set(node, { overflowX, overflowY, ...styleExtra });
  return node;
}
function run(fn) {
  win.scrollX = 0; win.scrollY = 0; win.lastBehavior = null; win.asyncNoop = false;
  doc.scrollingElement = null; doc.documentElement = null;
  return fn();
}

const out = {};

// Page scroll: instant RTL move, zero delta, and async RTL smooth scroll.
out.pageInstant = run(() => ({ res: __PAGE_INSTANT_JS__, behavior: win.lastBehavior }));
out.pageZero = run(() => __PAGE_ZERO_JS__);
out.pageRtlSmooth = run(() => {
  const root = { scrollWidth: 1000, scrollHeight: 1000 };
  styles.set(root, { scrollBehavior: 'smooth', direction: 'rtl' });
  doc.scrollingElement = root;
  win.asyncNoop = true;
  return { res: __PAGE_RTL_SMOOTH_JS__, behavior: win.lastBehavior };
});

// Clipped target scrolls itself instantly; zero delta reports no movement.
out.target = run(() => {
  const clipped = box('hidden', 'hidden', null, 500, 500);
  return {
    res: scroll.call(clipped, 0, 120),
    top: clipped.scrollTop,
    behavior: clipped.lastBehavior,
    zero: scroll.call(clipped, 0, 0),
  };
});

// Child inside a hidden wrapper skips the wrapper for the outer scrollable panel.
out.nested = run(() => {
  const panel = box('hidden', 'auto', null, 0, 800);
  const hidden = box('hidden', 'hidden', panel, 0, 500);
  const child = box('visible', 'visible', hidden, 0, 0);
  return {
    res: scroll.call(child, 0, 120),
    hiddenTop: hidden.scrollTop,
    panelTop: panel.scrollTop,
    behavior: panel.lastBehavior,
    winY: win.scrollY,
  };
});

// Diagonal scroll belongs to a panel that scrolls only vertically.
out.diagonal = run(() => {
  const vertical = box('hidden', 'auto', null, 0, 800);
  const inner = box('visible', 'visible', vertical, 0, 0);
  return { res: scroll.call(inner, 50, 120), left: vertical.scrollLeft, top: vertical.scrollTop, winY: win.scrollY };
});

// Slotted child walks assignedSlot before its light-DOM parentElement.
out.slotted = run(() => {
  const lightParent = box('hidden', 'auto', null, 0, 800);
  const shadowPanel = box('hidden', 'auto', null, 0, 800);
  const slot = box('visible', 'visible', shadowPanel, 0, 0);
  const child = box('visible', 'visible', lightParent, 0, 0);
  child.assignedSlot = slot;
  return {
    res: scroll.call(child, 0, 120),
    shadowTop: shadowPanel.scrollTop,
    lightTop: lightParent.scrollTop,
    winY: win.scrollY,
  };
});

// Shadow-tree node crosses getRootNode().host to reach outer scrollers.
out.shadowHost = run(() => {
  const hostPanel = box('hidden', 'auto', null, 0, 800);
  const host = box('visible', 'visible', hostPanel, 0, 0);
  const leaf = box('visible', 'visible', null, 0, 0);
  leaf.getRootNode = () => ({ host });
  return { res: scroll.call(leaf, 0, 120), panelTop: hostPanel.scrollTop, winY: win.scrollY };
});

// Element walk skips document.scrollingElement and falls back to win.scrollTo.
out.windowFallback = run(() => {
  const root = box('hidden', 'auto', null, 0, 800);
  const leaf = box('visible', 'visible', root, 0, 0);
  doc.scrollingElement = root;
  return {
    res: scroll.call(leaf, 0, 120),
    rootCalls: root.calls,
    winY: win.scrollY,
    behavior: win.lastBehavior,
  };
});

// Smooth async panel (LTR and RTL): stops at panel without forcing instant or scrolling window.
for (const [key, ox, oy, sw, sh, dx, dy, dir] of [
  ['smoothAsync', 'hidden', 'auto', 200, 1000, 0, 120, 'ltr'],
  ['rtlSmoothAsync', 'auto', 'hidden', 1000, 200, -120, 0, 'rtl'],
]) {
  out[key] = run(() => {
    const el = box(ox, oy, null, 800, 800, { scrollBehavior: 'smooth', direction: dir });
    Object.assign(el, { clientWidth: 200, clientHeight: 200, scrollWidth: sw, scrollHeight: sh });
    el.scrollTo = function(options) { this.lastBehavior = options.behavior ?? null; };
    return { res: scroll.call(el, dx, dy, true), behavior: el.lastBehavior, winX: win.scrollX, winY: win.scrollY };
  });
}

console.log(JSON.stringify(out));
"#;
    let script = HARNESS
        .replace("__SCROLL_BY_JS__", SCROLL_BY_JS)
        .replace("__PAGE_INSTANT_JS__", &page_scroll_js(-120.0, 40.0, false))
        .replace("__PAGE_ZERO_JS__", &page_scroll_js(0.0, 0.0, false))
        .replace("__PAGE_RTL_SMOOTH_JS__", &page_scroll_js(-120.0, 0.0, true));
    let results = run_node_json(&script);

    assert_eq!(
        ScrollOutcome::from_page_value(&results["pageInstant"]["res"]),
        ScrollOutcome {
            scrolled: true,
            x: -120.0,
            y: 40.0
        }
    );
    assert_eq!(
        ScrollOutcome::from_page_value(&results["pageZero"]),
        ScrollOutcome::default()
    );
    assert_eq!(
        ScrollOutcome::from_page_value(&results["pageRtlSmooth"]["res"]),
        ScrollOutcome {
            scrolled: true,
            x: -120.0,
            y: 0.0
        }
    );
    assert_eq!(
        results,
        serde_json::json!({
            "pageInstant": { "res": { "scrolled": true, "x": -120, "y": 40 }, "behavior": "instant" },
            "pageZero": { "scrolled": false, "x": 0, "y": 0 },
            "pageRtlSmooth": { "res": { "scrolled": true, "x": -120, "y": 0 }, "behavior": null },
            "target": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "top": 120,
                "behavior": "instant",
                "zero": { "scrolled": false, "x": 0, "y": 0 },
            },
            "nested": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "hiddenTop": 0,
                "panelTop": 120,
                "behavior": "instant",
                "winY": 0,
            },
            "diagonal": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "left": 0,
                "top": 120,
                "winY": 0,
            },
            "slotted": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "shadowTop": 120,
                "lightTop": 0,
                "winY": 0,
            },
            "shadowHost": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "panelTop": 120,
                "winY": 0,
            },
            "windowFallback": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "rootCalls": 0,
                "winY": 120,
                "behavior": "instant",
            },
            "smoothAsync": {
                "res": { "scrolled": true, "x": 0, "y": 120 },
                "behavior": null,
                "winX": 0,
                "winY": 0,
            },
            "rtlSmoothAsync": {
                "res": { "scrolled": true, "x": -120, "y": 0 },
                "behavior": null,
                "winX": 0,
                "winY": 0,
            },
        })
    );
}
