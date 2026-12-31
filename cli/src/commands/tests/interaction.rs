use super::{args, argv, default_flags};
use crate::commands::{parse_batch_command, parse_command, ParseError};
use serde_json::json;

#[test]
fn test_click() {
    let cmd = parse_command(&args("click #button"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "click");
    assert_eq!(cmd["selector"], "#button");
}

#[test]
fn test_click_human() {
    let cmd = parse_command(&args("click @e1 --human"), &default_flags()).unwrap();
    assert_eq!(cmd["selector"], "@e1");
    assert_eq!(cmd["inputMode"], "human");
}

#[test]
fn test_click_accepts_flags_before_and_after_the_selector() {
    let cmd = parse_command(&args("click --button right #item"), &default_flags()).unwrap();
    assert_eq!(cmd["selector"], "#item");
    assert_eq!(cmd["button"], "right");

    let cmd = parse_command(
        &args("click #item --button middle --modifiers ctrl+shift"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["button"], "middle");
    assert_eq!(cmd["modifiers"], 10);
    assert!(cmd.get("clickCount").is_none());
}

#[test]
fn test_dblclick_accepts_button_modifiers_and_human() {
    let cmd = parse_command(
        &args("dblclick #b --button right --modifiers shift --human"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "dblclick");
    assert_eq!(cmd["selector"], "#b");
    assert_eq!(cmd["button"], "right");
    assert_eq!(cmd["modifiers"], 8);
    assert_eq!(cmd["inputMode"], "human");
}

#[test]
fn test_click_rejects_bad_flags_and_combinations() {
    for line in [
        "click #b --button bogus",
        "click #b --modifiers ctrl,super",
        "click #b --button",
        "click #b --bogus",
        "click #b --new-tab --button right",
        "dblclick #b --new-tab",
    ] {
        assert!(
            parse_command(&args(line), &default_flags()).is_err(),
            "{} should be rejected",
            line
        );
    }
}

#[test]
fn test_mouse_move_interpolation_options() {
    let cmd = parse_command(
        &args("mouse move 600 400 --duration 250 --steps 24 --seed 42 --human"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["duration"], 250);
    assert_eq!(cmd["steps"], 24);
    assert_eq!(cmd["seed"], 42);
    assert_eq!(cmd["inputMode"], "human");
}

#[test]
fn test_mouse_move_decimal_coordinates() {
    let cmd = parse_command(&args("mouse move 10.5 20.25"), &default_flags()).unwrap();
    assert_eq!(cmd["x"], 10.5);
    assert_eq!(cmd["y"], 20.25);
}

#[test]
fn test_mouse_rejects_invalid_or_nonfinite_values() {
    for command in [
        "mouse move nope 1",
        "mouse move NaN 1",
        "mouse move 1 nope",
        "mouse move 1 inf",
        "mouse wheel nope",
        "mouse wheel NaN",
        "mouse wheel 1 nope",
        "mouse wheel 1 -inf",
    ] {
        assert!(matches!(
            parse_command(&args(command), &default_flags()),
            Err(ParseError::InvalidValue { .. })
        ));
    }
}

#[test]
fn test_fill() {
    let cmd = parse_command(&args("fill #input hello world"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "fill");
    assert_eq!(cmd["selector"], "#input");
    assert_eq!(cmd["value"], "hello world");
}

#[test]
fn test_fill_and_type_preserve_text_after_end_of_options() {
    let fill_args = args("fill #input -- --config /missing --json café 世界");
    let fill = parse_command(&crate::flags::clean_args(&fill_args), &default_flags()).unwrap();
    assert_eq!(fill["value"], "--config /missing --json café 世界");

    let empty_fill = parse_command(&args("fill #input --"), &default_flags()).unwrap();
    assert_eq!(empty_fill["value"], "");

    let type_args = args("type #input --clear --delay 7 -- --clear --delay 99 café 世界 -- --help");
    let typed = parse_command(&crate::flags::clean_args(&type_args), &default_flags()).unwrap();
    assert_eq!(typed["clear"], true);
    assert_eq!(typed["delay"], 7);
    assert_eq!(typed["text"], "--clear --delay 99 café 世界 -- --help");

    let empty_type =
        parse_command(&args("type #input --clear --delay 7 --"), &default_flags()).unwrap();
    assert_eq!(empty_type["clear"], true);
    assert_eq!(empty_type["delay"], 7);
    assert_eq!(empty_type["text"], "");
}

#[test]
fn test_type_command() {
    let cmd = parse_command(&args("type #input some text"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "type");
    assert_eq!(cmd["selector"], "#input");
    assert_eq!(cmd["text"], "some text");
}

#[test]
fn test_find_fill_value_survives_for_all_locators() {
    // fill is advertised for these locators, so the value must reach dispatch.
    // Force-red: drop the value block from the text/alt/title arms and these
    // assertions fail (value missing).
    for (loc, action) in [
        ("text", "getbytext"),
        ("alt", "getbyalttext"),
        ("title", "getbytitle"),
    ] {
        let cmd = parse_command(
            &args(&format!("find {loc} Label fill hello")),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], action, "{loc}");
        assert_eq!(cmd["value"], "hello", "{loc} dropped the fill value");
    }
}

#[test]
fn test_select() {
    let cmd = parse_command(&args("select #menu option1"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "select");
    assert_eq!(cmd["selector"], "#menu");
    assert_eq!(cmd["values"], "option1");
}

#[test]
fn test_select_multiple_values() {
    let cmd = parse_command(&args("select #menu opt1 opt2 opt3"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "select");
    assert_eq!(cmd["selector"], "#menu");
    assert_eq!(cmd["values"], json!(["opt1", "opt2", "opt3"]));
}

#[test]
fn test_select_by_flag() {
    for by in ["value", "label"] {
        let cmd = parse_command(
            &args(&format!("select #menu 1 --by {by}")),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["values"], "1");
        assert_eq!(cmd["by"], by);
    }
    let cmd = parse_command(&args("select #menu --by value 1 2"), &default_flags()).unwrap();
    assert_eq!(cmd["values"], json!(["1", "2"]));
    assert_eq!(cmd["by"], "value");
    let cmd = parse_command(&args("select #menu 1"), &default_flags()).unwrap();
    assert!(cmd.get("by").is_none());
}

#[test]
fn test_select_by_flag_is_validated() {
    let err = parse_command(&args("select #menu 1 --by text"), &default_flags()).unwrap_err();
    assert!(err.format().contains("--by"));
    let err = parse_command(&args("select #menu 1 --by"), &default_flags()).unwrap_err();
    assert!(err.format().contains("select"));
    let err = parse_command(
        &args("select #menu 1 --by value --by label"),
        &default_flags(),
    )
    .unwrap_err();
    assert!(err.format().contains("more than once"));
    let cmd = parse_command(&args("select #menu 1 --by=label"), &default_flags()).unwrap();
    assert_eq!(cmd["by"], "label");
    assert_eq!(cmd["values"], "1");
    let err = parse_command(&args("select #menu --by=nope 1"), &default_flags()).unwrap_err();
    assert!(err.format().contains("--by"));
}

#[test]
fn test_select_values_that_start_with_a_dash_are_data() {
    for value in ["-- Select --", "- None -", "-none-", "--x", "-1", "--"] {
        let tokens = if value == "--" {
            argv(&["select", "#d", "--", "--"])
        } else {
            argv(&["select", "#d", value])
        };
        let cmd = parse_command(&tokens, &default_flags()).unwrap();
        assert_eq!(cmd["selector"], "#d");
        assert_eq!(cmd["values"], value, "{value}");
        assert!(cmd.get("by").is_none());
    }
    let cmd = parse_command(&argv(&["select", "#m", "x", "-none-"]), &default_flags()).unwrap();
    assert_eq!(cmd["values"], json!(["x", "-none-"]));
    // After `--` a value that looks like the flag is literal.
    let cmd = parse_command(
        &argv(&["select", "#d", "--", "--by", "value"]),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["values"], json!(["--by", "value"]));
    assert!(cmd.get("by").is_none());
    // The flag still works next to a dash-leading value.
    let cmd = parse_command(
        &argv(&["select", "#d", "-- Select --", "--by", "label"]),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["values"], "-- Select --");
    assert_eq!(cmd["by"], "label");
}

#[test]
fn test_select_dash_values_in_a_batch() {
    let cmd =
        parse_batch_command(&argv(&["select", "#d", "-- Select --"]), &default_flags()).unwrap();
    assert_eq!(cmd["values"], "-- Select --");
    let cmd =
        parse_batch_command(&argv(&["select", "#d", "x", "-none-"]), &default_flags()).unwrap();
    assert_eq!(cmd["values"], json!(["x", "-none-"]));
}

#[test]
fn test_eval_basic() {
    let cmd = parse_command(&args("eval document.title"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "evaluate");
    assert_eq!(cmd["script"], "document.title");
}

#[test]
fn test_eval_base64_short_flag() {
    // "document.title" in base64
    let cmd = parse_command(&args("eval -b ZG9jdW1lbnQudGl0bGU="), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "evaluate");
    assert_eq!(cmd["script"], "document.title");
}

#[test]
fn test_eval_base64_long_flag() {
    // "document.title" in base64
    let cmd = parse_command(
        &args("eval --base64 ZG9jdW1lbnQudGl0bGU="),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "evaluate");
    assert_eq!(cmd["script"], "document.title");
}

#[test]
fn test_eval_base64_with_special_chars() {
    // "document.querySelector('[src*=\"_next\"]')" in base64
    let cmd = parse_command(
        &args("eval -b ZG9jdW1lbnQucXVlcnlTZWxlY3RvcignW3NyYyo9Il9uZXh0Il0nKQ=="),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "evaluate");
    assert_eq!(cmd["script"], "document.querySelector('[src*=\"_next\"]')");
}

#[test]
fn test_eval_base64_invalid() {
    let result = parse_command(&args("eval -b !!!invalid!!!"), &default_flags());
    let err = result.unwrap_err();
    assert!(matches!(err, ParseError::InvalidValue { .. }));
    assert!(err.format().contains("Invalid base64"));
}

#[test]
fn test_mouse_wheel() {
    let cmd = parse_command(&args("mouse wheel 100.5 50.25"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "wheel");
    assert_eq!(cmd["deltaY"], 100.5);
    assert_eq!(cmd["deltaX"], 50.25);
}

#[test]
fn test_mouse_wheel_defaults_and_zero() {
    let defaults = parse_command(&args("mouse wheel"), &default_flags()).unwrap();
    assert_eq!(defaults["deltaY"], 100.0);
    assert_eq!(defaults["deltaX"], 0.0);

    let zero = parse_command(&args("mouse wheel 0 0"), &default_flags()).unwrap();
    assert_eq!(zero["deltaY"], 0.0);
    assert_eq!(zero["deltaX"], 0.0);
}

#[test]
fn test_set_media() {
    let cmd = parse_command(&args("set media dark"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "emulatemedia");
    assert_eq!(cmd["colorScheme"], "dark");
    assert_eq!(cmd["reducedMotion"], "no-preference");
}

#[test]
fn test_set_media_reduced_motion() {
    let cmd = parse_command(&args("set media light reduced-motion"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "emulatemedia");
    assert_eq!(cmd["colorScheme"], "light");
    assert_eq!(cmd["reducedMotion"], "reduce");
}

#[test]
fn test_set_viewport() {
    let cmd = parse_command(&args("set viewport 1920 1080"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "viewport");
    assert_eq!(cmd["width"], 1920);
    assert_eq!(cmd["height"], 1080);
    assert!(cmd.get("deviceScaleFactor").is_none());
}

#[test]
fn test_set_viewport_with_scale() {
    let cmd = parse_command(&args("set viewport 1920 1080 2"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "viewport");
    assert_eq!(cmd["width"], 1920);
    assert_eq!(cmd["height"], 1080);
    assert_eq!(cmd["deviceScaleFactor"], 2.0);
}

#[test]
fn test_set_viewport_with_fractional_scale() {
    let cmd = parse_command(&args("set viewport 375 812 3"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "viewport");
    assert_eq!(cmd["width"], 375);
    assert_eq!(cmd["height"], 812);
    assert_eq!(cmd["deviceScaleFactor"], 3.0);
}

#[test]
fn test_set_viewport_missing_height() {
    let result = parse_command(&args("set viewport 1920"), &default_flags());
    assert!(result.is_err());
}

#[test]
fn test_set_viewport_invalid_scale() {
    let result = parse_command(&args("set viewport 1920 1080 abc"), &default_flags());
    assert!(result.is_err());
}

#[test]
fn test_set_rejects_non_finite_float_arguments() {
    for command in [
        "set viewport 800 600 nan",
        "set viewport 800 600 inf",
        "set geo nan 10",
        "set geo 10 inf",
    ] {
        let error = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            error.contains("finite number"),
            "command should reject non-finite value: {}",
            command
        );
    }
}

#[test]
fn test_find_first_no_value() {
    let cmd = parse_command(&args("find first a click"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "nth");
    assert_eq!(cmd["index"], 0);
    assert!(cmd.get("value").is_none());
}

#[test]
fn test_find_first_with_value() {
    let cmd = parse_command(&args("find first input fill hello"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "nth");
    assert_eq!(cmd["index"], 0);
    assert_eq!(cmd["value"], "hello");
}

#[test]
fn test_find_nth_no_value() {
    let cmd = parse_command(&args("find nth 2 a click"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "nth");
    assert_eq!(cmd["index"], 2);
    assert!(cmd.get("value").is_none());
}

#[test]
fn test_find_role_fill_does_not_include_flags_in_value() {
    let cmd = parse_command(
        &args("find role textbox fill hello --name username --exact"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "getbyrole");
    assert_eq!(cmd["role"], "textbox");
    assert_eq!(cmd["subaction"], "fill");
    assert_eq!(cmd["name"], "username");
    assert_eq!(cmd["exact"], true);
    assert_eq!(cmd["value"], "hello");
}

#[test]
fn test_find_role_flags_without_action_default_to_click() {
    let cmd = parse_command(
        &args("find role button --name Submit --exact"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "getbyrole");
    assert_eq!(cmd["role"], "button");
    assert_eq!(cmd["subaction"], "click");
    assert_eq!(cmd["name"], "Submit");
    assert_eq!(cmd["exact"], true);
    assert!(cmd.get("value").is_none());
}

#[test]
fn test_find_text_exact_without_action_defaults_to_click() {
    let cmd = parse_command(&args("find text Submit --exact"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "getbytext");
    assert_eq!(cmd["text"], "Submit");
    assert_eq!(cmd["subaction"], "click");
    assert_eq!(cmd["exact"], true);
    assert!(cmd.get("value").is_none());
}

#[test]
fn test_find_exact_without_action_defaults_to_click_for_name_bearing_locators() {
    for (locator, lookup, action) in [
        ("label", "label", "getbylabel"),
        ("placeholder", "placeholder", "getbyplaceholder"),
        ("alt", "text", "getbyalttext"),
        ("title", "text", "getbytitle"),
    ] {
        let cmd = parse_command(
            &args(&format!("find {locator} Target --exact")),
            &default_flags(),
        )
        .unwrap();
        assert_eq!(cmd["action"], action, "{locator}");
        assert_eq!(cmd[lookup], "Target", "{locator}");
        assert_eq!(cmd["subaction"], "click", "{locator}");
        assert_eq!(cmd["exact"], true, "{locator}");
        assert!(cmd.get("value").is_none(), "{locator}");
    }
}

#[test]
fn test_find_text_rejects_name_flag_when_action_is_omitted() {
    let err = parse_command(&args("find text Submit --name Cancel"), &default_flags())
        .expect_err("--name is not valid for find text");
    let message = err.format();
    assert!(matches!(&err, ParseError::InvalidValue { .. }), "{message}");
    assert!(message.contains("--name"), "{message}");
}

#[test]
fn test_find_first_rejects_exact_flag_when_action_is_omitted() {
    let err = parse_command(&args("find first button --exact"), &default_flags())
        .expect_err("--exact is not valid for find first");
    let message = err.format();
    assert!(matches!(&err, ParseError::InvalidValue { .. }), "{message}");
    assert!(message.contains("--exact"), "{message}");
}

#[test]
fn test_find_role_rejects_flag_as_name_value_when_action_is_omitted() {
    for input in [
        "find role button --name --exact",
        "find role button --name --name Submit",
    ] {
        let err = parse_command(&args(input), &default_flags())
            .expect_err("a find flag is not a --name value");
        assert!(
            matches!(&err, ParseError::MissingArguments { .. }),
            "{input}: {}",
            err.format()
        );
    }
}

#[test]
fn test_find_role_name_after_action_takes_next_token_literally() {
    let cmd = parse_command(
        &args("find role button click --name --exact"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["subaction"], "click");
    assert_eq!(cmd["name"], "--exact");
    assert_eq!(cmd["exact"], false);
}

#[test]
fn test_find_flags_after_action_are_accepted_for_every_locator() {
    // Argv shape built by the MCP `find` tool: the action (explicit or a
    // synthesized `click`) comes first, then text, `--name`, `--exact`.
    for (input, action, subaction) in [
        ("find testid fixture text --exact", "getbytestid", "text"),
        ("find testid fixture click --exact", "getbytestid", "click"),
        (
            "find testid fixture fill hello --exact",
            "getbytestid",
            "fill",
        ),
        ("find first button click --exact", "nth", "click"),
        ("find last button click --exact", "nth", "click"),
        ("find text Submit click --name Cancel", "getbytext", "click"),
    ] {
        let cmd = parse_command(&args(input), &default_flags())
            .unwrap_or_else(|e| panic!("{input}: {}", e.format()));
        assert_eq!(cmd["action"], action, "{input}");
        assert_eq!(cmd["subaction"], subaction, "{input}");
    }
    let cmd = parse_command(
        &args("find testid fixture fill hello --exact"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["value"], "hello");
}

#[test]
fn test_scroll_defaults() {
    let cmd = parse_command(&args("scroll"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "scroll");
    assert_eq!(cmd["direction"], "down");
    assert_eq!(cmd["amount"], 300);
    assert!(cmd.get("selector").is_none());
}

#[test]
fn test_scroll_direction_and_amount() {
    let cmd = parse_command(&args("scroll up 200"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "scroll");
    assert_eq!(cmd["direction"], "up");
    assert_eq!(cmd["amount"], 200);
}

#[test]
fn test_scroll_with_selector() {
    let cmd = parse_command(
        &args("scroll down 500 --selector div.scroll-container"),
        &default_flags(),
    )
    .unwrap();
    assert_eq!(cmd["action"], "scroll");
    assert_eq!(cmd["direction"], "down");
    assert_eq!(cmd["amount"], 500);
    assert_eq!(cmd["selector"], "div.scroll-container");
}

#[test]
fn test_scroll_with_selector_short_flag() {
    let cmd = parse_command(&args("scroll left 100 -s .sidebar"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "scroll");
    assert_eq!(cmd["direction"], "left");
    assert_eq!(cmd["amount"], 100);
    assert_eq!(cmd["selector"], ".sidebar");
}

#[test]
fn test_scroll_selector_before_positional() {
    let cmd = parse_command(&args("scroll --selector .panel down 400"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "scroll");
    assert_eq!(cmd["direction"], "down");
    assert_eq!(cmd["amount"], 400);
    assert_eq!(cmd["selector"], ".panel");
}

#[test]
fn test_scroll_selector_only() {
    let cmd = parse_command(&args("scroll --selector .content"), &default_flags()).unwrap();
    assert_eq!(cmd["action"], "scroll");
    assert_eq!(cmd["direction"], "down");
    assert_eq!(cmd["amount"], 300);
    assert_eq!(cmd["selector"], ".content");
}

#[test]
fn test_scroll_selector_missing_value() {
    let result = parse_command(&args("scroll down 500 --selector"), &default_flags());
    assert!(matches!(
        result.unwrap_err(),
        ParseError::MissingArguments { .. }
    ));
}

#[test]
fn test_scroll_rejects_invalid_direction() {
    for command in ["scroll -100", "scroll sideways"] {
        let err = parse_command(&args(command), &default_flags())
            .unwrap_err()
            .format();
        assert!(
            err.contains("Invalid scroll direction:"),
            "{command}: {err}"
        );
    }

    let cmd = parse_command(&args("scroll down -100"), &default_flags()).unwrap();
    assert_eq!(cmd["direction"], "down");
    assert_eq!(cmd["amount"], -100);

    let cmd = parse_command(&args("scroll down 500"), &default_flags()).unwrap();
    assert_eq!(cmd["amount"], 500);
}
