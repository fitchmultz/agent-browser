use super::super::*;
use crate::native::bidi::session::tests::{
    fake_session, fake_session_with_replies, FakeReply, Messages,
};

#[tokio::test]
async fn wait_download_claims_only_new_downloads_from_target_context() {
    let mut downloads = DownloadLedger::default();
    downloads.observe(
        "browsingContext.downloadWillBegin",
        &json!({"context": "mine", "download": "old", "suggestedFilename": "old.txt"}),
    );
    let cursor = downloads.cursor();
    downloads.observe(
        "browsingContext.downloadWillBegin",
        &json!({"context": "other", "download": "d1", "suggestedFilename": "a.txt"}),
    );
    downloads.observe(
        "browsingContext.downloadWillBegin",
        &json!({"context": "mine", "download": "d2", "suggestedFilename": "b.txt"}),
    );
    downloads.observe(
        "browsingContext.downloadEnd",
        &json!({"download": "d1", "status": "canceled"}),
    );
    downloads.observe(
        "browsingContext.downloadEnd",
        &json!({"download": "d2", "status": "complete", "filepath": "downloads/b.txt"}),
    );
    let saved = downloads.claim_finished_since(cursor, &["mine"]).unwrap();
    assert_eq!(saved.file_path.as_deref(), Some("downloads/b.txt"));
    assert_eq!(saved.guid, "d2");
}

#[tokio::test]
async fn attached_waitfordownload_reports_completed_paths_without_local_files() {
    let (ff, _tx, _) = fake_session().await;
    let directory = tempfile::tempdir().unwrap();
    let saved = directory.path().join("b.txt");
    let saved_path = saved.to_string_lossy().into_owned();
    {
        let mut downloads = ff.net.downloads.lock().await;
        downloads.observe(
            "browsingContext.downloadWillBegin",
            &json!({"navigation": "n1", "download": "d1", "suggestedFilename": "a.txt"}),
        );
        downloads.observe(
            "browsingContext.downloadEnd",
            &json!({"navigation": "n1", "download": "d1", "status": "complete", "filepath": "downloads/a.txt"}),
        );
        downloads.mark_claimed("d1");
        downloads.observe(
            "browsingContext.downloadWillBegin",
            &json!({"navigation": "n1", "download": "d2", "suggestedFilename": "b.txt"}),
        );
        downloads.observe(
            "browsingContext.downloadEnd",
            &json!({"navigation": "n1", "download": "d2", "status": "complete", "filepath": saved_path}),
        );
    }
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        waitfordownload(&json!({"timeout": 1000}), &mut state),
    )
    .await
    .expect("attached downloads must not wait for a local file")
    .unwrap();
    assert_eq!(result["path"], json!(saved.to_string_lossy()));
    assert!(!saved.exists());
}

#[tokio::test]
async fn attached_waitfordownload_cannot_move_local_files() {
    for configured_directory in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let saved = directory.path().join("private.txt");
        let destination = directory.path().join("output.txt");
        std::fs::write(&saved, b"private data").unwrap();
        std::fs::write(&destination, b"keep destination").unwrap();
        let (mut ff, _tx, _) = fake_session().await;
        assert!(ff.is_attached());
        if configured_directory {
            ff.download_dir = Some(directory.path().to_string_lossy().into_owned());
        }
        ff.net.downloads.lock().await.observe(
            "browsingContext.downloadEnd",
            &json!({"download": "forged", "status": "complete", "filepath": saved}),
        );
        let mut state = DaemonState::new();
        state.bidi = Some(ff);

        let error = waitfordownload(&json!({"path": destination, "timeout": 1000}), &mut state)
            .await
            .unwrap_err();
        assert!(
            error.contains("Refusing to move downloaded file"),
            "{error}"
        );
        assert_eq!(std::fs::read(&saved).unwrap(), b"private data");
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep destination");

        // Refusing a local move must not consume the remote download.
        let result = waitfordownload(&json!({"timeout": 1000}), &mut state)
            .await
            .unwrap();
        assert_eq!(result["path"], json!(saved.to_string_lossy()));
    }
}

#[tokio::test]
async fn attached_download_fails_before_browser_or_filesystem_changes() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("new-directory/output.txt");
    let (mut ff, _tx, calls) = fake_session().await;
    ff.download_dir = Some(directory.path().to_string_lossy().into_owned());
    let mut state = DaemonState::new();
    state.bidi = Some(ff);

    let error = download(
        &json!({"selector": "#download", "path": destination}),
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(error.contains("attached Firefox"), "{error}");
    assert!(calls.lock().unwrap().is_empty());
    assert!(!destination.parent().unwrap().exists());
}

#[tokio::test]
async fn failed_download_stages_outside_destination_and_cleans_up() {
    let out = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let dest = out.path().join("report.bin");
    let calls = Messages::default();
    let recorded = calls.clone();
    let (ff, _tx, _) = fake_session_with_replies(move |request| {
        let click = request["params"]["functionDeclaration"]
            .as_str()
            .is_some_and(|js| js.contains("this.click"));
        if click {
            return FakeReply::Error {
                error: "unknown error",
                message: "click failed",
            };
        }
        recorded.lock().unwrap().push(request.clone());
        if request["method"] == "script.callFunction" {
            FakeReply::Result(json!({"result": {"type": "node", "sharedId": "sid"}}))
        } else {
            FakeReply::Result(json!({}))
        }
    })
    .await;
    let mut state = DaemonState::new();
    state.bidi = Some(ff);
    let error = download_to_path(
        &json!({ "selector": "#dl", "path": dest.to_str().unwrap() }),
        &mut state,
    )
    .await
    .unwrap_err();
    let staging = {
        let calls = calls.lock().unwrap();
        let folder = calls
            .iter()
            .find(|request| request["method"] == "browser.setDownloadBehavior")
            .map(|request| request["params"]["downloadBehavior"]["destinationFolder"].clone())
            .expect("the download command names a destination folder");
        std::path::PathBuf::from(folder.as_str().expect("the folder is a string"))
    };

    assert!(error.contains("click failed"), "{error}");
    assert!(
        !staging.starts_with(out.path()),
        "a page-chosen name must never land in {}: {}",
        out.path().display(),
        staging.display()
    );
    assert!(
        !staging.starts_with(std::env::current_dir().unwrap()),
        "the staging directory sits outside the working directory"
    );
    assert_eq!(
        std::fs::read_dir(out.path()).unwrap().count(),
        0,
        "the requested directory holds no file"
    );
    assert!(!staging.exists(), "the staging directory is gone");
}

#[test]
fn the_download_stage_removes_its_directory_on_drop() {
    let dir = {
        let stage = DownloadStage::create().unwrap();
        std::fs::write(stage.dir.join("conftest.py"), b"page chosen").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&stage.dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "the staging directory is private");
        }
        stage.dir.to_path_buf()
    };
    assert!(
        !dir.exists(),
        "the staging directory and its contents are gone"
    );
}

#[test]
fn legacy_download_end_matches_only_the_same_key() {
    let mut ids = LegacyDownloadIds::default();
    let start = json!({
        "context": "c",
        "navigation": "n1",
        "url": "https://example.com/file.bin",
    });
    let other = json!({
        "context": "c",
        "navigation": "n2",
        "url": "https://example.com/file.bin",
    });
    let id = ids.started(&start);
    assert_eq!(ids.ended(&other), None);
    assert_eq!(ids.ended(&start), Some(id));
}
