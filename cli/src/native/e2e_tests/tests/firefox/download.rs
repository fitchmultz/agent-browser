use serde_json::json;

use crate::native::actions::DaemonState;

use super::super::super::{assert_success, get_data};
use super::{
    firefox_act, firefox_close, firefox_command, firefox_eval, firefox_fixture, firefox_open,
    firefox_ref, firefox_test_environment, launch_firefox, required_firefox_binary,
};

/// PR3: clicking a download link saves the file to the requested path.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_download() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("download.txt");
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;

    let resp = firefox_act(
        &mut state,
        "download",
        "#dl",
        json!({ "path": dest.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "downloaded");

    let wait_dest = out.path().join("waited.txt");
    let ff = state.bidi.as_ref().unwrap();
    let bidi = ff.bidi.clone();
    let context = ff.contexts.active_tab().to_string();
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        bidi.call_function(
            &context,
            "function() { document.querySelector('#dl').click(); return true; }",
            None,
            vec![],
        )
        .await
        .unwrap();
    });
    let resp = firefox_command(
        &mut state,
        json!({
            "id": "waitfordownload",
            "action": "waitfordownload",
            "path": wait_dest.to_str().unwrap(),
            "timeout": 5000,
        }),
    )
    .await;
    trigger.await.unwrap();
    assert_success(&resp);
    assert_eq!(get_data(&resp)["path"], json!(wait_dest.to_string_lossy()));
    assert_eq!(std::fs::read_to_string(&wait_dest).unwrap(), "downloaded");

    let repeated_dest = out.path().join("repeated.txt");
    let resp = firefox_act(
        &mut state,
        "download",
        "#dl",
        json!({ "path": repeated_dest.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        std::fs::read_to_string(&repeated_dest).unwrap(),
        "downloaded"
    );

    let inline_dest = out.path().join("inline.txt");
    let resp = firefox_act(
        &mut state,
        "download",
        "#dl-inline",
        json!({ "path": inline_dest.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(std::fs::read_to_string(&inline_dest).unwrap(), "real");
    firefox_close(&mut state).await;
}

/// A download started from a frame saves that frame's file, not one the embedding page finishes first.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_frame_download_ignores_the_embedding_page() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("frame.txt");
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    let link = firefox_ref(&mut state, "Frame download").await;
    firefox_eval(
        &mut state,
        "for (const ms of [100, 200, 300]) setTimeout(() => document.querySelector('#dl').click(), ms); 0",
    )
    .await;

    let resp = firefox_act(
        &mut state,
        "download",
        &link,
        json!({ "path": dest.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "ok");
    firefox_close(&mut state).await;
}

/// A download never leaves a page-chosen file name in the directory the user asked for.
#[tokio::test]
#[ignore = "requires FIREFOX_BIN; run serially"]
async fn e2e_firefox_download_never_writes_a_page_chosen_name() {
    required_firefox_binary();
    let tmp = tempfile::tempdir().unwrap();
    let _env = firefox_test_environment(tmp.path());
    let fixture = firefox_fixture().await;
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("report.bin");
    let mut state = DaemonState::new();
    launch_firefox(&mut state, json!({})).await;
    firefox_open(&mut state, &fixture.url).await;
    firefox_eval(
        &mut state,
        "const hostile = document.createElement('a'); hostile.id = 'dl-hostile'; hostile.href = '/payload';
         const stall = document.createElement('a'); stall.id = 'dl-stall'; stall.href = '/stall';
         document.body.append(hostile, stall); 0",
    )
    .await;

    let resp = firefox_act(
        &mut state,
        "download",
        "#dl-hostile",
        json!({ "path": dest.to_str().unwrap() }),
    )
    .await;
    assert_success(&resp);
    assert_eq!(
        std::fs::read_to_string(&dest).unwrap(),
        "page chose this name"
    );
    assert_eq!(
        file_names(out.path()),
        ["report.bin"],
        "the destination holds only the requested file"
    );

    let stalled = out.path().join("stalled");
    let resp = firefox_act(
        &mut state,
        "download",
        "#dl-stall",
        json!({ "path": stalled.join("report.bin").to_str().unwrap() }),
    )
    .await;
    assert_eq!(resp["success"], false, "{resp}");
    assert_eq!(
        file_names(&stalled),
        Vec::<String>::new(),
        "a failed download leaves nothing in the destination"
    );
    firefox_close(&mut state).await;
}

fn file_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
