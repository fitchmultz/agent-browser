use super::*;

fn ffmpeg_args(output_path: &str, fps: u32, cursor: bool, vfr: &str) -> Vec<String> {
    build_ffmpeg_command(output_path, fps, cursor, vfr)
        .as_std()
        .get_args()
        .filter_map(|arg| arg.to_str().map(String::from))
        .collect()
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

#[cfg(unix)]
fn shell_encoder_command(args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

#[test]
fn build_ffmpeg_command_configures_codec_vfr_threading_and_cursor_transport() {
    let webm = ffmpeg_args("out.webm", DEFAULT_FPS, false, "-fps_mode");
    assert!(webm.iter().any(|arg| arg == "-hide_banner"));
    assert_eq!(flag_value(&webm, "-f"), Some("image2pipe"));
    assert_eq!(flag_value(&webm, "-c:v"), Some("png"));
    assert_eq!(flag_value(&webm, "-framerate"), Some("30"));
    assert_eq!(flag_value(&webm, "-fps_mode"), Some("vfr"));
    assert!(!webm.iter().any(|arg| arg == "-use_wallclock_as_timestamps"));
    assert!(webm.iter().any(|arg| arg == "libvpx"));
    assert_eq!(flag_value(&webm, "-crf"), Some("18"));
    assert_eq!(flag_value(&webm, "-b:v"), Some("8000k"));
    assert_eq!(flag_value(&webm, "-deadline"), Some("realtime"));
    assert_eq!(flag_value(&webm, "-threads"), Some("1"));
    assert_eq!(webm.last().map(String::as_str), Some("out.webm"));

    let high_fps_cursor = ffmpeg_args("OUT.WEBM", 60, true, "-vsync");
    assert!(high_fps_cursor.iter().any(|arg| arg == "libvpx"));
    assert!(!high_fps_cursor.iter().any(|arg| arg == "libx264"));
    assert_eq!(flag_value(&high_fps_cursor, "-c:v"), Some("ppm"));
    assert_eq!(flag_value(&high_fps_cursor, "-framerate"), Some("60"));
    assert_eq!(flag_value(&high_fps_cursor, "-vsync"), Some("vfr"));
    assert_eq!(
        flag_value(&high_fps_cursor, "-threads"),
        Some(HIGH_FPS_ENCODER_THREADS)
    );

    let mp4 = ffmpeg_args("out.mp4", DEFAULT_FPS, false, "-fps_mode");
    assert!(mp4.iter().any(|arg| arg == "libx264"));
    assert_eq!(flag_value(&mp4, "-threads"), Some("1"));
    assert_eq!(mp4.last().map(String::as_str), Some("out.mp4"));
}

#[test]
fn ffmpeg_version_parsing_and_vfr_option_selection() {
    let cases = [
        (
            "ffmpeg version 4.4.2-0ubuntu0.22.04.1 Copyright (c) 2000-2021",
            Some((4, 4)),
            "-vsync",
        ),
        (
            "ffmpeg version n5.0.1 Copyright (c) 2000-2022",
            Some((5, 0)),
            "-vsync",
        ),
        (
            "ffmpeg version 5.1.2 Copyright (c) 2000-2022",
            Some((5, 1)),
            "-fps_mode",
        ),
        ("ffmpeg version 7 Copyright", Some((7, 0)), "-fps_mode"),
        (
            "ffmpeg version 8.1.1-full_build Copyright",
            Some((8, 1)),
            "-fps_mode",
        ),
        (
            "ffmpeg version N-112345-g1234abcd Copyright",
            None,
            "-fps_mode",
        ),
        ("not ffmpeg output", None, "-fps_mode"),
        ("", None, "-fps_mode"),
    ];
    for (output, expected_version, expected_vfr) in cases {
        assert_eq!(parse_ffmpeg_version(output), expected_version, "{output:?}");
        assert_eq!(vfr_option(Some(output)), expected_vfr, "{output:?}");
    }
    assert_eq!(vfr_option(None), "-fps_mode");
}

#[test]
fn ffmpeg_error_tail_preserves_cause_across_line_and_utf8_boundaries() {
    let short = "Unable to choose an output format for 'take'\nError opening output files: Invalid argument\n";
    assert_eq!(
        ffmpeg_error_tail(short),
        "Unable to choose an output format for 'take'\nError opening output files: Invalid argument"
    );

    let banner = format!(
        "ffmpeg version 8.1 Copyright (c) 2000-2026 the FFmpeg developers\n  built with clang\n  configuration: {}\n",
        "--enable-libx264 ".repeat(40)
    );
    let cause = "[out#0 @ 0x1] Unable to choose an output format for './take'; use a specific format\nError opening output file ./take.\nError opening output files: Invalid argument";
    let tail = ffmpeg_error_tail(&format!("{banner}{cause}\n"));
    assert!(tail.ends_with(cause), "tail was: {tail}");
    assert!(!tail.contains("ffmpeg version"), "tail was: {tail}");
    assert!(tail.chars().count() <= FFMPEG_STDERR_TAIL_CHARS);
    assert!(tail.starts_with("[out#0"), "tail was: {tail}");

    let long_line = "x".repeat(FFMPEG_STDERR_TAIL_CHARS + 50);
    assert_eq!(
        ffmpeg_error_tail(&long_line).chars().count(),
        FFMPEG_STDERR_TAIL_CHARS
    );

    let progress = format!(
        "{}\rframe=   12 fps=0.0 q=0.0\rError: ✗ muxer",
        "é".repeat(500)
    );
    let progress_tail = ffmpeg_error_tail(&progress);
    assert!(
        progress_tail.ends_with("Error: ✗ muxer"),
        "tail was: {progress_tail}"
    );
    assert!(
        progress_tail.starts_with("frame="),
        "tail was: {progress_tail}"
    );
}

#[tokio::test]
async fn spawn_ffmpeg_reports_missing_binary() {
    let mut command = tokio::process::Command::new("agent-browser-no-such-ffmpeg");
    let err = spawn_ffmpeg_command(&mut command).unwrap_err();
    assert!(err.contains("ffmpeg not found"), "{err}");
    assert!(err.contains("Install ffmpeg"), "{err}");
}

#[tokio::test]
async fn busy_encoder_holds_latest_frame_instead_of_failing() {
    let (frame_tx, frame_rx) = watch::channel(WatchFrames::default());
    let captured = AtomicU64::new(0);
    let outputs = FrameOutputs {
        frames: &frame_tx,
        contact: None,
        captured: &captured,
    };
    let stalled = tokio::time::Instant::now() - Duration::from_secs(1);
    for sequence in 0..20 {
        outputs
            .send(CapturedVideoFrame {
                captured_at: stalled,
                ..video_frame(sequence, Vec::new(), cursor_timestamp(), 64.0, 64.0)
            })
            .expect("busy encoder must not fail the recording");
    }
    assert_eq!(frame_rx.borrow().seed.as_ref().unwrap().sequence, 0);
    assert_eq!(frame_rx.borrow().latest.as_ref().unwrap().sequence, 19);
    assert_eq!(captured.load(Ordering::Relaxed), 20);
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_encoder_keeps_take_and_reports_late_frames() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stalled.webm");
    let cmd = shell_encoder_command(&["-c", "cat > \"$1\"", "sh", path.to_str().unwrap()]);
    let (tx, rx) = watch::channel(WatchFrames::default());
    let encoder = tokio::spawn(encode_stream_with_command(
        cmd,
        10,
        false,
        Arc::new(Mutex::new(RecordingCursorHistory::default())),
        rx,
    ));
    tx.send_modify(|slot| {
        slot.push(CapturedVideoFrame {
            captured_at: tokio::time::Instant::now() - Duration::from_secs(1),
            ..video_frame(0, b"\x89PNG".repeat(32), cursor_timestamp(), 64.0, 64.0)
        });
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    drop(tx);
    let encoded = encoder
        .await
        .unwrap()
        .expect("a stall must not lose the take");
    assert!(encoded.frames >= 10, "frames {}", encoded.frames);
    assert!(encoded.late_frames >= 4, "late {}", encoded.late_frames);
    assert!(std::fs::metadata(&path).unwrap().len() > 0);
}

#[cfg(unix)]
#[tokio::test]
async fn early_ffmpeg_exit_surfaces_stderr_tail() {
    let cmd = shell_encoder_command(&[
        "-c",
        "printf \"Unrecognized option 'fps_mode'.\\nError splitting the argument list: Option not found\\n\" >&2; exit 1",
    ]);
    let (tx, rx) = watch::channel(WatchFrames::default());
    let encoder = tokio::spawn(encode_stream_with_command(
        cmd,
        30,
        false,
        Arc::new(Mutex::new(RecordingCursorHistory::default())),
        rx,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send_modify(|slot| {
        slot.push(video_frame(
            0,
            vec![b'x'; 256 * 1024],
            cursor_timestamp(),
            64.0,
            64.0,
        ));
    });
    drop(tx);
    let err = encoder.await.unwrap().unwrap_err();
    assert!(
        err.contains("ffmpeg failed:") && err.contains("Unrecognized option 'fps_mode'"),
        "expected ffmpeg stderr tail, got: {err}"
    );
    assert!(!err.contains("Broken pipe"), "got: {err}");
}

#[cfg(unix)]
#[tokio::test]
async fn silent_ffmpeg_exit_includes_exit_status() {
    let cmd = shell_encoder_command(&["-c", "kill -KILL $$"]);
    let (tx, rx) = watch::channel(WatchFrames::default());
    let encoder = tokio::spawn(encode_stream_with_command(
        cmd,
        30,
        false,
        Arc::new(Mutex::new(RecordingCursorHistory::default())),
        rx,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send_modify(|slot| {
        slot.push(video_frame(
            0,
            vec![b'x'; 256 * 1024],
            cursor_timestamp(),
            64.0,
            64.0,
        ));
    });
    drop(tx);
    let err = encoder.await.unwrap().unwrap_err();
    assert!(
        err.contains("ffmpeg write failed:") && err.contains("(ffmpeg ") && err.contains("9"),
        "expected write error with SIGKILL status, got: {err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn captures_during_ffmpeg_startup_keep_seed_frame_and_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("startup.webm");
    let cmd = shell_encoder_command(&["-c", "cat > \"$1\"", "sh", path.to_str().unwrap()]);
    let (tx, rx) = watch::channel(WatchFrames::default());
    let seed_at = tokio::time::Instant::now();
    tx.send_modify(|slot| {
        slot.push(CapturedVideoFrame {
            captured_at: seed_at,
            ..video_frame(0, b"SEED_FRAME\n".to_vec(), cursor_timestamp(), 64.0, 64.0)
        });
    });
    // Simulate a newer capture overwriting the watch channel before ffmpeg
    // finishes starting and the encoder reads its first frame.
    tokio::time::sleep(Duration::from_millis(350)).await;
    tx.send_modify(|slot| {
        slot.push(CapturedVideoFrame {
            elapsed: seed_at.elapsed(),
            ..video_frame(1, b"NEXT_FRAME\n".to_vec(), cursor_timestamp(), 64.0, 64.0)
        });
    });

    let encoder = tokio::spawn(encode_stream_with_command(
        cmd,
        10,
        false,
        Arc::new(Mutex::new(RecordingCursorHistory::default())),
        rx,
    ));
    tokio::time::sleep(Duration::from_millis(150)).await;
    drop(tx);
    let encoded = encoder.await.unwrap().unwrap();
    let output = std::fs::read_to_string(&path).unwrap();
    assert!(
        output.starts_with("SEED_FRAME\n"),
        "expected seed frame first, got: {output:?}"
    );
    assert!(
        output.contains("NEXT_FRAME\n"),
        "expected newer frame after seed, got: {output:?}"
    );
    assert!(
        encoded.frames >= 5,
        "timeline was shortened across startup: got {} frames",
        encoded.frames
    );
}

#[tokio::test]
async fn collect_screenshots_keeps_at_most_one_request_in_flight() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let in_flight = Arc::new(AtomicU64::new(0));
    let max_in_flight = Arc::new(AtomicU64::new(0));
    let total = Arc::new(AtomicU64::new(0));

    let srv_in_flight = Arc::clone(&in_flight);
    let srv_max = Arc::clone(&max_in_flight);
    let srv_total = Arc::clone(&total);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (ws_tx, mut ws_rx) = ws.split();
        let ws_tx = Arc::new(tokio::sync::Mutex::new(ws_tx));

        while let Some(Ok(Message::Text(text))) = ws_rx.next().await {
            let parsed: Value = serde_json::from_str(&text).unwrap();
            let id = parsed["id"].as_u64().unwrap();
            if parsed["method"].as_str() == Some("Page.captureScreenshot") {
                srv_total.fetch_add(1, Ordering::SeqCst);
                let current = srv_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                srv_max.fetch_max(current, Ordering::SeqCst);

                let ws_tx = Arc::clone(&ws_tx);
                let srv_in_flight = Arc::clone(&srv_in_flight);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    srv_in_flight.fetch_sub(1, Ordering::SeqCst);
                    let resp = json!({ "id": id, "result": { "data": "AAAA" } });
                    let _ = ws_tx
                        .lock()
                        .await
                        .send(Message::Text(resp.to_string()))
                        .await;
                });
            }
        }
    });

    let client = CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
        .await
        .unwrap();
    let (_event_tx, mut events) = mpsc::channel(8);
    let (frame_tx, mut frame_rx) = watch::channel(WatchFrames::default());
    let captured = AtomicU64::new(0);
    let outputs = FrameOutputs {
        frames: &frame_tx,
        contact: None,
        captured: &captured,
    };
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let mut sequence = 0u64;

    let drain = tokio::spawn(async move {
        let mut count = 0usize;
        while frame_rx.changed().await.is_ok() {
            count += 1;
            if count >= 3 {
                let _ = cancel_tx.send(());
                break;
            }
        }
        while frame_rx.changed().await.is_ok() {}
    });

    collect_screenshots(
        &client,
        "S-1",
        &mut events,
        &outputs,
        PageSize {
            width: 390.0,
            height: 844.0,
            scale: 2.0,
        },
        60,
        &mut sequence,
        tokio::time::Instant::now(),
        &mut cancel_rx,
    )
    .await
    .unwrap();

    drop(frame_tx);
    drain.await.unwrap();
    assert!(!client.is_screenshot_gate_active());
    assert!(total.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "at most one Page.captureScreenshot may be in flight at a time"
    );

    drop(client);
    server.abort();
}

#[tokio::test]
async fn collect_screenshots_releases_gate_on_error() {
    let server = crate::native::test_wire::spawn_ws(|parsed| {
        let id = parsed["id"].as_u64()?;
        Some(json!({ "id": id, "result": { "data": "AAAA" } }))
    })
    .await;

    let client = CdpClient::connect(&format!("ws://127.0.0.1:{}", server.port))
        .await
        .unwrap();
    let (_event_tx, mut events) = mpsc::channel(8);
    let (frame_tx, frame_rx) = watch::channel(WatchFrames::default());
    drop(frame_rx);
    let captured = AtomicU64::new(0);
    let outputs = FrameOutputs {
        frames: &frame_tx,
        contact: None,
        captured: &captured,
    };
    let (_cancel_tx, mut cancel_rx) = oneshot::channel();
    let mut sequence = 0u64;

    let err = collect_screenshots(
        &client,
        "S-1",
        &mut events,
        &outputs,
        PageSize {
            width: 390.0,
            height: 844.0,
            scale: 2.0,
        },
        60,
        &mut sequence,
        tokio::time::Instant::now(),
        &mut cancel_rx,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("Recording encoder stopped unexpectedly"),
        "{err}"
    );
    assert!(
        !client.is_screenshot_gate_active(),
        "screenshot gate must be released when collect_screenshots exits with an error"
    );
}

/// Requires FFmpeg and ffprobe, but no browser. Check the actual file timeline.
#[tokio::test]
#[ignore]
async fn recording_sparse_frames_preserve_timestamps() {
    for (extension, cursor) in [
        ("webm", false),
        ("mp4", false),
        ("webm", true),
        ("mp4", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("sparse.{extension}"));
        let (tx, rx) = watch::channel(WatchFrames::default());
        let encoder = tokio::spawn(encode_stream(
            path.to_string_lossy().into_owned(),
            30,
            cursor,
            Arc::new(Mutex::new(RecordingCursorHistory::default())),
            rx,
        ));
        for (sequence, color) in [[255, 0, 0], [0, 0, 255]].into_iter().enumerate() {
            let png = solid_png(64, 64, color);
            tx.send_modify(|slot| {
                slot.push(video_frame(
                    sequence as u64,
                    png,
                    cursor_timestamp(),
                    64.0,
                    64.0,
                ));
            });
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        drop(tx);
        let count = encoder.await.unwrap().unwrap().frames;
        assert!(count >= 24, "expected repeated frames, got {count}");
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let data: Value = serde_json::from_slice(&probe.stdout).unwrap();
        let times: Vec<f64> = data["packets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|packet| packet["pts_time"].as_str().unwrap().parse().unwrap())
            .collect();
        assert!(times.len() >= 3, "{extension}: {times:?}");
        assert_eq!(times.len() as u64, count);
        assert!(
            times
                .windows(2)
                .all(|pair| ((pair[1] - pair[0]) - 1.0 / 30.0).abs() < 0.002),
            "{extension}: {times:?}"
        );
        let decoded = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        for (at, channel) in [(0.2, 0), (0.6, 2)] {
            let index = times.iter().position(|time| *time >= at).unwrap();
            let pixel = &decoded.stdout[index * 64 * 64 * 3..][..3];
            assert!(
                pixel[channel] > 200 && pixel[2 - channel] < 50,
                "{extension}: wrong color at {at}s: {pixel:?}"
            );
        }
        assert!(
            (0.7..1.1).contains(times.last().unwrap()),
            "{extension}: {times:?}"
        );
    }
}
