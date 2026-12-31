use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::super::red_fraction;
use super::{
    firefox_act, firefox_close, firefox_command, firefox_data_url, firefox_eval, firefox_fixture,
    firefox_frame_page, firefox_open, firefox_test_environment, launch_firefox,
    required_firefox_binary, SCALED_FRAME_STYLE,
};

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_scaled_frame_annotation_geometry() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let child = r#"<!doctype html><html><head><style>html,body{margin:0;height:100%}</style></head><body>
<button id='note' style='position:absolute;left:20px;top:30px;width:60px;height:40px;border:0'>Note</button>
</body></html>"#;
    firefox_open(
        &mut state,
        &firefox_data_url(&firefox_frame_page(
            SCALED_FRAME_STYLE,
            "display:none",
            child,
        )),
    )
    .await;
    assert_success(&firefox_act(&mut state, "frame", "#frame", json!({})).await);

    let path = tmp.path().join("scaled-annotated.png");
    let shot = firefox_command(
        &mut state,
        json!({ "id": "annotated", "action": "screenshot", "annotate": true, "path": path }),
    )
    .await;
    assert_success(&shot);
    let annotations = get_data(&shot)["annotations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let note = annotations
        .iter()
        .find(|annotation| annotation["name"] == "Note")
        .cloned()
        .unwrap_or(json!(null));
    assert_eq!(
        note["box"],
        json!({ "x": 180, "y": 150, "width": 120, "height": 80 }),
        "{note}"
    );
    assert!(std::fs::metadata(path).unwrap().len() > 0);
    firefox_close(&mut state).await;
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_smoke_full_page_annotations() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let html = "<!doctype html><html><body style='margin:0'><div style='height:1000px'></div><button style='position:absolute;top:1200px;left:20px'>Scroll target</button><div style='height:500px'></div></body></html>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(html));
    firefox_open(&mut state, &url).await;
    let scroll_y = firefox_eval(&mut state, "window.scrollTo(0, 500); window.scrollY")
        .await
        .as_f64()
        .unwrap();
    let document_y = firefox_eval(
        &mut state,
        "document.querySelector('button').getBoundingClientRect().top + window.scrollY",
    )
    .await
    .as_f64()
    .unwrap();
    let path = tmp.path().join("annotated-full-page.png");
    let screenshot = firefox_command(
        &mut state,
        json!({
            "id": "annotated-full-page",
            "action": "screenshot",
            "fullPage": true,
            "annotate": true,
            "path": path,
        }),
    )
    .await;
    assert_success(&screenshot);
    let annotation_y = get_data(&screenshot)["annotations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|annotation| annotation["name"] == "Scroll target")
        .and_then(|annotation| annotation["box"]["y"].as_i64());
    firefox_close(&mut state).await;

    assert!(scroll_y > 0.0, "page did not scroll");
    assert_eq!(annotation_y, Some(document_y.round() as i64));
    assert!(std::fs::metadata(path).unwrap().len() > 0);
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_element_screenshot_below_viewport() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;

    let url = format!(
        "data:text/html;base64,{}",
        STANDARD.encode(
            "<body style='margin:0'><div style='height:1600px'></div><button id='box' style='display:block;width:200px;height:200px;border:0;background:#c00'>box</button>"
        )
    );
    firefox_open(&mut state, &url).await;
    assert_eq!(firefox_eval(&mut state, "window.scrollY").await, json!(0));
    assert!(
        firefox_eval(
            &mut state,
            "document.querySelector('#box').getBoundingClientRect().top"
        )
        .await
        .as_f64()
        .unwrap()
            > 600.0
    );

    let path = tmp.path().join("below-viewport.png");
    let response = firefox_command(
        &mut state,
        json!({"id": "shot", "action": "screenshot", "selector": "#box", "path": path}),
    )
    .await;
    assert_success(&response);
    let (width, height, red) = red_fraction(path.to_str().unwrap());
    firefox_close(&mut state).await;

    assert_eq!((width, height), (200, 200));
    assert!(
        red > 0.99,
        "only {:.0}% of the clip is the element",
        red * 100.0
    );
}

#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_screenshot_annotate_excludes_iframe_overlays() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    firefox_eval(
        &mut state,
        "window.__annotationLabels = []; new MutationObserver(records => { for (const record of records) for (const node of record.addedNodes) if (node.id === '__agent_browser_annotations__') window.__annotationLabels.push(...Array.from(node.children, box => box.firstElementChild.textContent)); }).observe(document.documentElement, { childList: true }); true",
    )
    .await;
    let screenshot = firefox_command(
        &mut state,
        json!({ "id": "annotated", "action": "screenshot", "annotate": true }),
    )
    .await;
    assert_success(&screenshot);
    let annotations = get_data(&screenshot)["annotations"]
        .as_array()
        .unwrap()
        .clone();
    let drawn = firefox_eval(&mut state, "window.__annotationLabels")
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|label| label.as_str().unwrap().parse::<u64>().unwrap())
        .collect::<Vec<_>>();
    let ff = state.bidi.as_ref().unwrap();
    let in_frame = |annotation: &Value| {
        annotation["ref"]
            .as_str()
            .and_then(|ref_id| state.ref_map.get(ref_id))
            .and_then(|entry| entry.backend_node_id)
            .and_then(|id| ff.refs.iter().find(|(_, value)| **value == id))
            .is_some_and(|((context, _, _), _)| *context != ff.contexts.active())
    };
    let top_document_numbers = annotations
        .iter()
        .filter(|annotation| !in_frame(annotation))
        .map(|annotation| annotation["number"].as_u64().unwrap())
        .collect::<Vec<_>>();
    let has_frame_annotation = annotations.iter().any(in_frame);
    firefox_close(&mut state).await;

    assert!(
        has_frame_annotation,
        "iframe refs remain in the annotation list"
    );
    assert!(!drawn.is_empty(), "no annotations were drawn");
    assert_eq!(drawn, top_document_numbers);
}
