use super::*;

#[test]
fn cursor_history_only_collects_during_cursor_recordings() {
    let mut state = RecordingState::new();
    state.shared_cursor.lock().unwrap().record(1.0, 2.0, 0);
    assert!(state.shared_cursor.lock().unwrap().samples.is_empty());

    recording_start(
        &mut state,
        "unused.webm",
        RecordingOptions {
            cursor: true,
            ..Default::default()
        },
    )
    .unwrap();
    state.shared_cursor.lock().unwrap().record(3.0, 4.0, 0);
    assert_eq!(state.shared_cursor.lock().unwrap().samples.len(), 1);
}

#[test]
fn cursor_history_lookup_and_interpolation() {
    let mut history = RecordingCursorHistory::default();
    for (time, x, y, buttons) in [
        (10.0, 100.0, 50.0, 0),
        (11.0, 200.0, 50.0, 1),
        (12.0, 300.0, 50.0, 0),
        (14.0, 500.0, 150.0, 0),
    ] {
        history.record_at(time, x, y, buttons);
    }

    assert!(!history.at(9.0).visible);
    assert_eq!(history.at(11.5).x, 200.0);
    assert_eq!(history.at(11.5).buttons, 1);
    assert_eq!(history.at(12.0).x, 300.0);
    assert!(!history.at(f64::NAN).visible);

    // Unpressed movement interpolates; button-down transitions hold the prior sample.
    let moving = history.interpolated_at(13.0);
    assert_eq!((moving.x, moving.y), (400.0, 100.0));
    let before_press = history.interpolated_at(10.5);
    assert_eq!(
        (before_press.x, before_press.y, before_press.buttons),
        (100.0, 50.0, 0)
    );
}

#[test]
fn click_starts_only_on_button_transitions() {
    let mut history = RecordingCursorHistory::default();
    history.record_at(1.0, 10.0, 20.0, 0);
    history.record_at(2.0, 10.0, 20.0, 1);
    history.record_at(3.0, 20.0, 30.0, 1);
    history.record_at(4.0, 20.0, 30.0, 0);
    history.record_at(5.0, 30.0, 40.0, 1);

    let clicks = history.click_starts();
    assert_eq!(clicks.len(), 2);
    assert_eq!((clicks[0].0, clicks[0].1.x), (2.0, 10.0));
    assert_eq!((clicks[1].0, clicks[1].1.x), (5.0, 30.0));
}

#[test]
fn cursor_for_video_frame_anchors_active_drag_and_renders_transitions_immediately() {
    let mut drag = RecordingCursorHistory::default();
    drag.record_at(10.0, 10.0, 20.0, 0);
    drag.record_at(11.0, 110.0, 120.0, 1);
    drag.record_at(12.0, 210.0, 220.0, 1);
    drag.record_at(13.0, 310.0, 320.0, 0);
    drag.record_at(14.0, 410.0, 420.0, 0);
    let drag_frame = video_frame(0, Vec::new(), 11.0, 1000.0, 500.0);

    let pressed = cursor_for_video_frame(&drag, &drag_frame, 12.5);
    assert_eq!((pressed.x, pressed.y, pressed.buttons), (110.0, 120.0, 1));

    let released_frame = CapturedVideoFrame {
        timestamp: 13.0,
        ..drag_frame
    };
    let moving = cursor_for_video_frame(&drag, &released_frame, 13.5);
    assert_eq!((moving.x, moving.y, moving.buttons), (360.0, 370.0, 0));

    // Release, movement, and a new press render immediately even on a stale page frame.
    let mut stale = RecordingCursorHistory::default();
    stale.record_at(10.0, 100.0, 100.0, 1);
    stale.record_at(11.0, 200.0, 200.0, 1);
    stale.record_at(12.0, 200.0, 200.0, 0);
    stale.record_at(13.0, 400.0, 300.0, 0);
    stale.record_at(14.0, 600.0, 400.0, 0);
    stale.record_at(15.0, 600.0, 400.0, 1);
    let stale_frame = video_frame(0, Vec::new(), 11.0, 1000.0, 500.0);

    let released = cursor_for_video_frame(&stale, &stale_frame, 12.0);
    assert_eq!(
        (released.x, released.y, released.buttons),
        (200.0, 200.0, 0)
    );
    let free_move = cursor_for_video_frame(&stale, &stale_frame, 13.5);
    assert_eq!(
        (free_move.x, free_move.y, free_move.buttons),
        (500.0, 350.0, 0)
    );
    let pressed_again = cursor_for_video_frame(&stale, &stale_frame, 15.0);
    assert_eq!(
        (pressed_again.x, pressed_again.y, pressed_again.buttons),
        (600.0, 400.0, 1)
    );

    // A press before the first input repaint is still immediately visible.
    let mut initial = RecordingCursorHistory::default();
    initial.record_at(10.0, 100.0, 100.0, 0);
    initial.record_at(11.0, 200.0, 200.0, 1);
    let before_input = video_frame(0, Vec::new(), 9.0, 1000.0, 500.0);
    let first_press = cursor_for_video_frame(&initial, &before_input, 11.0);
    assert!(first_press.visible);
    assert_eq!(
        (first_press.x, first_press.y, first_press.buttons),
        (200.0, 200.0, 1)
    );
}

#[test]
fn cursor_scales_from_page_to_screencast_pixels() {
    let frame = video_frame(0, Vec::new(), 0.0, 640.0, 360.0);
    let scaled = scaled_cursor(
        RecordingCursorState {
            x: 320.0,
            y: 180.0,
            buttons: 0,
            visible: true,
        },
        &frame,
        1280,
        720,
    );
    assert_eq!((scaled.x, scaled.y), (640.0, 360.0));
}

#[test]
fn cursor_and_ripple_compositing_hotspot_and_antialiasing() {
    let base = image::RgbImage::from_pixel(100, 100, image::Rgb([255, 255, 255]));
    for buttons in [0, 1] {
        let mut output = base.clone();
        composite_cursor(
            &mut output,
            RecordingCursorState {
                x: 40.0,
                y: 30.0,
                buttons,
                visible: true,
            },
        );
        assert!(output.get_pixel(40, 31)[0] < 180);
        assert_eq!(output.get_pixel(10, 10), base.get_pixel(10, 10));
    }

    let mut frame = base;
    composite_ripple(&mut frame, 40.0, 30.0, 0.5);
    composite_cursor(
        &mut frame,
        RecordingCursorState {
            x: 40.0,
            y: 30.0,
            buttons: 0,
            visible: true,
        },
    );
    assert!(frame
        .pixels()
        .any(|pixel| pixel.0.iter().any(|&channel| channel > 0 && channel < 255)));
    assert_ne!(frame.get_pixel(40, 42), &image::Rgb([255, 255, 255]));
    assert_eq!(frame.get_pixel(5, 5), &image::Rgb([255, 255, 255]));
}

#[test]
fn cursor_video_transport_preserves_decoded_pixels() {
    let source =
        image::RgbImage::from_fn(64, 64, |x, y| image::Rgb([x as u8 * 3, y as u8 * 3, 77]));
    let png = encode_png(&source);
    let header = b"P6\n64 64\n255\n";

    let plain = cursor_video_frame(&png, RecordingCursorState::default()).unwrap();
    assert_eq!(&plain[..header.len()], header);
    assert_eq!(&plain[header.len()..], source.as_raw());

    let composited = cursor_video_frame(
        &png,
        RecordingCursorState {
            x: 30.0,
            y: 20.0,
            buttons: 1,
            visible: true,
        },
    )
    .unwrap();
    for y in 0..64 {
        for x in 0..64 {
            if !(26..54).contains(&x) || !(16..46).contains(&y) {
                let offset = header.len() + (y * 64 + x) * 3;
                assert_eq!(&composited[offset..offset + 3], &plain[offset..offset + 3]);
            }
        }
    }
}
