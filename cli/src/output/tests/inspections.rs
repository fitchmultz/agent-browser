use crate::color;
use crate::output::{
    format_a11y_text, format_profiler_stop_text, format_react_tree_text, format_storage_text,
    format_stream_status_text, format_vitals_text, OutputOptions,
};
use serde_json::json;

#[test]
fn test_format_react_tree_text_distinguishes_populated_and_empty_trees() {
    let comments = "# React component tree\n# Columns: depth id parent name";
    let populated = format!("{comments}\n0 1 - App\n  1 2 1 Button\n");
    let empty = "No React component tree found. Confirm that a React root has mounted.";
    for (tree, expected) in [
        (populated.as_str(), populated.as_str()),
        (comments, empty),
        (" \n\t", empty),
    ] {
        let data = json!({ "tree": tree });
        assert_eq!(
            format_react_tree_text(Some("react_tree"), &data).as_deref(),
            Some(expected)
        );
    }
    let data = json!({ "tree": populated });
    assert_eq!(format_react_tree_text(Some("snapshot"), &data), None);
    assert_eq!(
        format_react_tree_text(Some("react_tree"), &json!({ "tree": ["App"] })),
        None
    );
}

#[test]
fn test_format_stream_status_text_reports_enabled_and_disabled_states() {
    for (data, expected) in [
        (
            json!({ "enabled": true, "port": 9223, "connected": true, "screencasting": false }),
            "Streaming enabled on ws://127.0.0.1:9223\nConnected: true\nScreencasting: false",
        ),
        (
            json!({ "enabled": false, "port": null, "connected": false, "screencasting": false }),
            "Streaming disabled",
        ),
    ] {
        assert_eq!(
            format_stream_status_text(Some("stream_status"), &data).as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn test_format_profiler_stop_text_surfaces_a_dropped_events_warning() {
    let warning = "Tracing event buffer overflowed while stopping; some events dropped";
    for (reported, expected) in [
        (None, None),
        (Some(warning), Some(warning)),
        (Some("   "), None),
    ] {
        let data = json!({ "path": "/tmp/profile.json", "eventCount": 42, "warning": reported });
        let (saved, stderr) = format_profiler_stop_text(&data, &OutputOptions::default());
        assert_eq!(
            saved,
            format!(
                "{} Profile saved to {} (42 events)",
                color::success_indicator(),
                color::green("/tmp/profile.json")
            )
        );
        match (stderr, expected) {
            (Some(stderr), Some(expected)) => assert!(stderr.contains(expected), "{stderr}"),
            (None, None) => {}
            (stderr, expected) => panic!("warning mismatch: {stderr:?}, expected {expected:?}"),
        }
    }
}

#[test]
fn test_format_storage_text_reports_entries_and_empty_stores() {
    for (data, expected) in [
        (
            json!({ "data": { "token": "abc123", "user": "alice" } }),
            "token: abc123\nuser: alice",
        ),
        (
            json!({ "key": "token", "value": "abc123" }),
            "token: abc123",
        ),
        (json!({ "data": {} }), "No storage entries"),
    ] {
        assert_eq!(
            format_storage_text(&data).as_deref(),
            Some(expected),
            "{data}"
        );
    }
}

#[test]
fn test_format_a11y_text_summary() {
    let data = json!({
        "url": "https://example.com",
        "axeVersion": "4.12.1",
        "counts": { "violations": 1, "incomplete": 0, "passes": 24, "inapplicable": 40 },
        "violations": [{
            "id": "image-alt",
            "impact": "critical",
            "help": "Images must have alternative text",
            "helpUrl": "https://dequeuniversity.com/rules/axe/4.12/image-alt",
            "nodeCount": 2,
            "nodes": [
                { "target": ["img.hero"], "html": "<img class=\"hero\">" },
                { "target": ["#logo > img"], "html": "<img>" }
            ]
        }],
        "incomplete": []
    });

    let rendered = format_a11y_text(&data);

    assert_eq!(
        rendered,
        "url: https://example.com\n\
axe-core: 4.12.1  violations: 1  incomplete: 0  passes: 24\n\
\n\
[critical] image-alt: Images must have alternative text (2 nodes)\n\
\x20 https://dequeuniversity.com/rules/axe/4.12/image-alt\n\
\x20 - img.hero\n\
\x20 - #logo > img"
    );
}

#[test]
fn test_format_a11y_text_no_violations() {
    let data = json!({
        "url": "https://example.com",
        "axeVersion": "4.12.1",
        "counts": { "violations": 0, "incomplete": 0, "passes": 30, "inapplicable": 44 },
        "violations": [],
        "incomplete": []
    });

    let rendered = format_a11y_text(&data);

    assert_eq!(
        rendered,
        "url: https://example.com\n\
axe-core: 4.12.1  violations: 0  incomplete: 0  passes: 30"
    );
}

#[test]
fn test_format_a11y_text_preserves_shadow_and_frame_boundaries() {
    let data = json!({
        "url": "https://example.com",
        "axeVersion": "4.12.1",
        "counts": { "violations": 1, "incomplete": 0, "passes": 1 },
        "violations": [{
            "id": "image-alt",
            "impact": "critical",
            "help": "Images must have alternative text",
            "nodeCount": 2,
            "nodes": [
                { "target": [["#shadow-host", "img"]] },
                { "target": ["iframe", "#nested-image"] }
            ]
        }],
        "incomplete": []
    });

    let rendered = format_a11y_text(&data);

    assert!(rendered.contains("  - #shadow-host >>> img"));
    assert!(rendered.contains("  - iframe -> #nested-image"));
}

#[test]
fn test_format_vitals_text_summary() {
    let data = json!({
        "url": "https://example.com/dashboard",
        "ttfb": 12.34,
        "fcp": 56.0,
        "lcp": {
            "startTime": 123.45,
            "size": 1200,
            "element": "img",
            "url": "https://example.com/assets/hero.png"
        },
        "cls": {
            "score": 0.0123,
            "entries": []
        },
        "inp": null,
        "hydration": {
            "startTime": 130.0,
            "endTime": 180.25,
            "duration": 50.25
        },
        "phases": [{ "label": "Hydrated" }],
        "hydratedComponents": [{ "name": "App" }, { "name": "Nav" }]
    });

    let rendered = format_vitals_text(&data);

    assert_eq!(
        rendered,
        "url: https://example.com/dashboard\n\
ttfb: 12.34ms  fcp: 56ms  lcp: 123.45ms  cls: 0.01  inp: -\n\
lcp: element: img  asset: https://example.com/assets/hero.png\n\
hydration: 50.25ms  phases: 1  hydratedComponents: 2"
    );
}

#[test]
fn test_format_vitals_text_handles_missing_values() {
    let data = json!({
        "url": "https://example.com",
        "lcp": null,
        "cls": { "score": 0.0, "entries": [] },
        "phases": [],
        "hydratedComponents": []
    });

    let rendered = format_vitals_text(&data);

    assert_eq!(
        rendered,
        "url: https://example.com\n\
ttfb: -  fcp: -  lcp: -  cls: 0  inp: -\n\
hydration: -  phases: 0  hydratedComponents: 0"
    );
}
