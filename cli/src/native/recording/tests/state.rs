use super::*;

fn options(fps: Option<u32>) -> RecordingOptions {
    RecordingOptions {
        fps,
        ..RecordingOptions::default()
    }
}

fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes
}

#[test]
fn recording_lifecycle_and_options() {
    let mut state = RecordingState::new();
    assert!(!state.active);
    assert!(!state.contact_sheet);
    assert!(!RecordingOptions::default().contact_sheet);
    assert!(state.output_path.is_empty());
    assert_eq!(state.frame_count, 0);
    assert_eq!(state.fps, DEFAULT_FPS);

    assert!(recording_stop(&mut state)
        .unwrap_err()
        .contains("No recording"));

    let started = recording_start(&mut state, "take.mp4", options(None)).unwrap();
    assert!(state.active);
    assert_eq!(state.output_path, "take.mp4");
    assert_eq!(state.frame_count, 0);
    assert_eq!(state.fps, 30);
    assert_eq!(started["fps"], 30);

    assert!(recording_start(&mut state, "other.mp4", options(None))
        .unwrap_err()
        .contains("already active"));

    let mut custom = RecordingState::new();
    let expected_sheet = Path::new("artifacts")
        .join("demo.contact-sheet.png")
        .to_string_lossy()
        .to_string();
    let result = recording_start(
        &mut custom,
        "artifacts/demo.webm",
        RecordingOptions {
            fps: Some(60),
            cursor: true,
            contact_sheet: true,
            contact_sheet_threshold: 0.12,
        },
    )
    .unwrap();
    assert_eq!(custom.fps, 60);
    assert_eq!(result["fps"], 60);
    assert!(custom.cursor);
    assert!(custom.contact_sheet);
    assert_eq!(custom.contact_sheet_threshold, 0.12);
    assert_eq!(
        custom.contact_sheet_path.as_deref(),
        Some(expected_sheet.as_str())
    );
    assert_eq!(result["contactSheetPath"], expected_sheet);
    assert_eq!(result["contactSheetThreshold"], 0.12);
}

#[test]
fn recording_start_rejects_invalid_inputs_without_activating() {
    let mut state = RecordingState::new();

    let too_high = recording_start(&mut state, "take.webm", options(Some(61)));
    assert!(too_high.unwrap_err().contains("valid range: 1-60"));
    assert!(!state.active);

    assert!(recording_start(&mut state, "take.webm", options(Some(0))).is_err());
    assert!(!state.active);

    let bad_threshold = recording_start(
        &mut state,
        "take.webm",
        RecordingOptions {
            contact_sheet_threshold: 1.5,
            ..RecordingOptions::default()
        },
    );
    assert!(bad_threshold.is_err());
    assert!(!state.active);

    for path in ["take", "dir.v2/take", ".hidden", "take."] {
        let err = recording_start(&mut state, path, RecordingOptions::default()).unwrap_err();
        assert!(err.contains(path), "error should name the path: {err}");
        assert!(err.contains("no extension"), "error was: {err}");
        assert!(err.contains(".webm"), "error should suggest .webm: {err}");
        assert!(err.contains(".mp4"), "error should suggest .mp4: {err}");
        assert!(!state.active);
    }
}

#[test]
fn recording_stop_reports_outcomes_and_rejects_empty_takes() {
    let mut state = RecordingState::new();
    recording_start(&mut state, "take.mp4", options(None)).unwrap();
    let empty_err = recording_stop(&mut state).unwrap_err();
    assert!(empty_err.contains("No frames"));
    assert!(!state.active);

    recording_start(&mut state, "take.webm", options(Some(60))).unwrap();
    state.frame_count = 120;
    state.captured_count = 45;
    state.late_frame_count = 5;
    state.device_scale = 2.0;
    let screencast = recording_stop(&mut state).unwrap();
    assert_eq!(screencast["frames"], 120);
    assert_eq!(screencast["capturedFrames"], 45);
    assert_eq!(screencast["lateFrames"], 5);
    assert_eq!(screencast["fps"], 60);
    assert!(screencast.get("capture").is_none());
    assert!(screencast.get("deviceScaleFactor").is_none());

    recording_start(&mut state, "take.webm", options(None)).unwrap();
    state.frame_count = 30;
    state.device_scale = 2.0;
    state.screenshot_capture = true;
    let screenshots = recording_stop(&mut state).unwrap();
    assert_eq!(screenshots["capture"], "screenshots");
    assert_eq!(screenshots["deviceScaleFactor"], 2.0);
}

#[test]
fn output_path_and_contact_sheet_path_rules() {
    // Only .webm and .mp4 are tuned, but ffmpeg muxes other containers too.
    for path in [
        "take.webm",
        "take.mp4",
        "./out/TAKE.WEBM",
        "/abs/path/Take.Mp4",
        "dir.v2/dotted.name.mkv",
        "take.webm.part",
    ] {
        assert!(validate_output_path(path).is_ok(), "{path} should pass");
    }

    for path in ["take", "take.", ".hidden", ".webm", "dir.v2/take", "dir/"] {
        assert!(validate_output_path(path).is_err(), "{path} should fail");
    }
    assert_eq!(
        validate_output_path("take").unwrap_err(),
        "Invalid output path: 'take' has no extension (use .webm or .mp4)"
    );

    assert_eq!(contact_sheet_path("demo.webm"), "demo.contact-sheet.png");
    assert_eq!(
        contact_sheet_path("artifacts/demo.capture.webm"),
        Path::new("artifacts")
            .join("demo.capture.contact-sheet.png")
            .to_string_lossy()
    );
}

#[test]
fn fps_period_and_threshold_validation() {
    assert_eq!(validate_fps(1).unwrap(), 1);
    assert_eq!(validate_fps(DEFAULT_FPS).unwrap(), 30);
    assert_eq!(validate_fps(MAX_FPS).unwrap(), 60);
    assert!(validate_fps(0).is_err());
    assert!(validate_fps(MAX_FPS + 1).is_err());

    assert_eq!(frame_period(1), Duration::from_secs(1));
    assert_eq!(frame_period(30), Duration::from_micros(33_333));
    assert_eq!(frame_period(60), Duration::from_micros(16_666));

    assert_eq!(validate_contact_sheet_threshold(0.0).unwrap(), 0.0);
    assert_eq!(validate_contact_sheet_threshold(1.0).unwrap(), 1.0);
    assert!(validate_contact_sheet_threshold(-0.01).is_err());
    assert!(validate_contact_sheet_threshold(1.01).is_err());
    assert!(validate_contact_sheet_threshold(f64::NAN).is_err());
}

#[test]
fn frame_data_scale_and_page_scale_detection() {
    assert_eq!(
        decode_frame_data(&json!({"data": "AQID"})),
        Some(vec![1, 2, 3])
    );
    assert_eq!(decode_frame_data(&json!({"data": "not-base64"})), None);
    assert_eq!(decode_frame_data(&json!({})), None);

    assert_eq!(png_dimensions(&png_header(2560, 1600)), Some((2560, 1600)));
    assert_eq!(frame_scale(&png_header(2560, 1600), 1280.0), Some(2.0));
    assert_eq!(frame_scale(&png_header(1280, 800), 1280.0), Some(1.0));
    assert_eq!(frame_scale(&png_header(1280, 800), 0.0), None);
    assert_eq!(png_dimensions(b"not a png at all, just bytes"), None);

    let hidpi = PageSize {
        width: 1280.0,
        height: 800.0,
        scale: 2.0,
    };
    assert!(below_page_scale(1.0, hidpi));
    assert!(!below_page_scale(2.0, hidpi));
    assert!(!below_page_scale(
        1.0,
        PageSize {
            scale: 1.0,
            ..hidpi
        }
    ));
}

#[test]
fn capture_session_owns_attachment_tracks_inflight_and_attached_states() {
    let empty: SharedCaptureSession = Arc::new(Mutex::new(None));
    assert!(!owns_attachment(&empty, "T-REC", "S-REC"));

    let inflight: SharedCaptureSession = Arc::new(Mutex::new(Some(CaptureSession {
        target_id: "T-REC".into(),
        session_id: None,
    })));
    assert!(owns_attachment(&inflight, "T-REC", "S-ANY"));
    assert!(!owns_attachment(&inflight, "T-OTHER", "S-ANY"));

    let attached: SharedCaptureSession = Arc::new(Mutex::new(Some(CaptureSession {
        target_id: "T-REC".into(),
        session_id: Some("S-REC".into()),
    })));
    assert!(owns_attachment(&attached, "T-REC", "S-REC"));
    assert!(!owns_attachment(&attached, "T-REC", "S-OTHER"));
}
