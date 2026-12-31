use super::*;

#[test]
fn contact_sheet_selection_keeps_clean_source_and_advances_duplicate_final_frame() {
    let directory = tempfile::tempdir().unwrap();
    let sheet_path = directory.path().join("sheet.png");
    let clean = image::RgbImage::from_pixel(80, 80, image::Rgb([240, 240, 240]));
    let original = encode_png(&clean);
    let mut history = RecordingCursorHistory::default();
    history.record_at(0.5, 10.0, 20.0, 0);
    history.record_at(1.5, 20.0, 30.0, 0);
    history.record_at(2.5, 30.0, 40.0, 0);

    let mut collector = ContactSheetCollector::new(0.05);
    for index in 0..3 {
        let timestamp = index as f64 + 1.0;
        collector.consider(
            &original,
            Duration::from_secs(index),
            history.at(timestamp),
            80.0,
            80.0,
        );
    }
    assert_eq!(
        collector
            .previous_candidate
            .as_ref()
            .map(|previous| previous.source.as_ref()),
        Some(&clean)
    );
    assert_eq!(collector.latest.as_ref().unwrap().image_data, original);
    assert_eq!(collector.latest.as_ref().unwrap().cursor.x, 30.0);

    let selected = collector.finish();
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0].elapsed_ms, 0);
    assert_eq!(selected[1].elapsed_ms, 2000);
    assert!(selected
        .iter()
        .all(|frame| frame.rendered.width() == CONTACT_SHEET_CELL_WIDTH));

    write_contact_sheet(&sheet_path, &selected).unwrap();
    let sheet = image::open(sheet_path).unwrap().to_rgb8();
    assert_ne!(sheet.get_pixel(88, 192), &image::Rgb([240, 240, 240]));
}

#[tokio::test]
async fn seeded_frame_populates_static_recording_and_contact_sheet() {
    let image_data = solid_png(64, 64, [12, 34, 56]);
    let (frame_tx, mut frame_rx) = watch::channel(WatchFrames::default());
    let (contact_tx, contact_rx) = std::sync::mpsc::sync_channel(1);

    seed_recording_outputs(
        &frame_tx,
        Some(&contact_tx),
        video_frame(0, image_data.clone(), cursor_timestamp(), 64.0, 64.0),
    )
    .await
    .unwrap();

    frame_rx.changed().await.unwrap();
    assert_eq!(
        frame_rx
            .borrow_and_update()
            .latest
            .as_ref()
            .unwrap()
            .image_data
            .as_ref(),
        &image_data
    );
    drop(contact_tx);
    let cursor = Arc::new(Mutex::new(RecordingCursorHistory::default()));
    let frames =
        collect_contact_frames(contact_rx, DEFAULT_CONTACT_SHEET_THRESHOLD, false, &cursor)
            .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].elapsed_ms, 0);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("static.contact-sheet.png");
    write_contact_sheet(&path, &frames).unwrap();
    assert!(path.is_file());
}

#[test]
fn changed_pixel_regions_reports_separate_bounds() {
    let before = image::RgbImage::from_pixel(64, 64, image::Rgb([0, 0, 0]));
    let mut after = before.clone();
    for y in 8..16 {
        for x in 8..16 {
            after.put_pixel(x, y, image::Rgb([255, 255, 255]));
        }
    }
    for y in 40..48 {
        for x in 48..56 {
            after.put_pixel(x, y, image::Rgb([255, 255, 255]));
        }
    }
    let ratio = changed_pixel_ratio(&before, &after);
    let regions = changed_pixel_regions(&before, &after);
    assert!((ratio - 0.03125).abs() < f64::EPSILON);
    assert_eq!(
        regions,
        vec![[0.0, 0.0, 0.375, 0.375], [0.625, 0.5, 0.375, 0.375]]
    );
}

#[test]
fn contact_sheet_covers_every_flyout_control_and_distant_region() {
    let before = image::RgbImage::from_pixel(1024, 512, image::Rgb([255, 255, 255]));
    let mut after = before.clone();
    let mut changed_points = Vec::new();
    // Rows in a newly opened flyout, plus more than eight remote changes.
    for (x, y) in (0..6)
        .map(|row| (16, 16 + row * 32))
        .chain((0..12).map(|i| (256 + (i % 6) * 112, 32 + (i / 6) * 200)))
    {
        for py in y..y + 8 {
            for px in x..x + 16 {
                after.put_pixel(px, py, image::Rgb([0, 0, 0]));
                changed_points.push((px, py));
            }
        }
    }
    let regions = changed_pixel_regions(&before, &after);
    assert_eq!(regions.len(), 13, "flyout rows should form one region");
    for (x, y) in changed_points {
        assert!(
            regions.iter().any(|[rx, ry, rw, rh]| {
                let x = x as f32 / 1024.0;
                let y = y as f32 / 512.0;
                x >= *rx && x < rx + rw && y >= *ry && y < ry + rh
            }),
            "uncovered change at {x},{y}"
        );
    }
}

#[test]
fn contact_sheet_selects_subtle_loading_panel_and_its_return() {
    let mut collector = ContactSheetCollector::new(DEFAULT_CONTACT_SHEET_THRESHOLD);
    for (elapsed, color) in [
        (0, [226, 232, 240]),
        (120, [219, 234, 254]),
        (240, [226, 232, 240]),
    ] {
        let png = solid_png(64, 36, color);
        collector.consider(
            &png,
            Duration::from_millis(elapsed),
            RecordingCursorState::default(),
            64.0,
            36.0,
        );
    }
    assert_eq!(
        collector.finish().len(),
        3,
        "subtle loading transitions must be selected"
    );
}

#[test]
fn contact_sheet_row_copy_matches_opaque_overlay() {
    let mut actual = image::RgbaImage::from_pixel(23, 19, image::Rgba([17, 24, 39, 255]));
    let mut expected = actual.clone();
    let cell = image::RgbaImage::from_fn(13, 7, |x, y| {
        image::Rgba([x as u8 * 13, y as u8 * 19, 80, 255])
    });
    image::imageops::overlay(&mut expected, &cell, 5, 9);
    copy_contact_cell(&mut actual, &cell, 5, 9);
    assert_eq!(actual, expected);
}

#[test]
fn contact_sheet_preview_preserves_thin_changes_between_sample_points() {
    let mut collector = ContactSheetCollector::new(0.002);
    let mut source = image::RgbImage::new(1280, 16);
    for elapsed in [0, 10] {
        if elapsed != 0 {
            // Nearest-neighbor sampling at every fourth x would miss this.
            for y in 0..16 {
                source.put_pixel(1, y, image::Rgb([255; 3]));
            }
        }
        let png = encode_png(&source);
        collector.consider(
            &png,
            Duration::from_millis(elapsed),
            RecordingCursorState::default(),
            1280.0,
            16.0,
        );
    }
    assert_eq!(collector.finish().len(), 2);
}

#[test]
fn contact_sheet_streams_cells_and_preserves_accumulated_changes_and_flashes() {
    let mut collector = ContactSheetCollector::new(0.10);
    let base = image::RgbImage::new(100, 100);
    let mut send = |source: &image::RgbImage, elapsed| {
        let png = encode_png(source);
        collector.consider(
            &png,
            Duration::from_millis(elapsed),
            RecordingCursorState::default(),
            100.0,
            100.0,
        );
    };
    send(&base, 0);
    let mut changed = base.clone();
    for y in 0..5 {
        for x in 0..100 {
            changed.put_pixel(x, y, image::Rgb([255; 3]));
        }
    }
    send(&changed, 10);
    for y in 5..12 {
        for x in 0..100 {
            changed.put_pixel(x, y, image::Rgb([255; 3]));
        }
    }
    send(&changed, 20);
    // A one-frame flash must be selected, including its return to baseline.
    send(
        &image::RgbImage::from_pixel(100, 100, image::Rgb([255; 3])),
        30,
    );
    send(&base, 40);
    let frames = collector.finish();
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.elapsed_ms)
            .collect::<Vec<_>>(),
        vec![0, 20, 30, 40]
    );
    assert!(
        frames
            .iter()
            .all(|frame| frame.rendered.width() == CONTACT_SHEET_CELL_WIDTH),
        "selected cells must be rendered"
    );
}

#[test]
fn contact_sheet_compacts_high_rate_scroll_burst() {
    let mut collector = ContactSheetCollector::new(0.01);
    let mut last_png = Vec::new();
    for index in 0..=60u32 {
        let source = image::RgbImage::from_fn(100, 60, |x, y| {
            let document_y = y + index * 8;
            let band = ((document_y / 12) % 6) as u8;
            image::Rgb([
                band.saturating_mul(35),
                (x as u8).wrapping_add(band.saturating_mul(11)),
                255u8.saturating_sub(band.saturating_mul(25)),
            ])
        });
        let png = encode_png(&source);
        collector.consider(
            &png,
            Duration::from_millis(index as u64 * 16),
            RecordingCursorState::default(),
            100.0,
            60.0,
        );
        last_png = png;
    }
    // A held frame ends the burst and must still become the final cell.
    collector.consider(
        &last_png,
        Duration::from_millis(1_300),
        RecordingCursorState::default(),
        100.0,
        60.0,
    );

    let frames = collector.finish();
    let timestamps = frames
        .iter()
        .map(|frame| frame.elapsed_ms)
        .collect::<Vec<_>>();
    assert_eq!(timestamps.first(), Some(&0));
    assert_eq!(timestamps.last(), Some(&1_300));
    assert!(timestamps.len() <= CONTACT_SHEET_BURST_FRAMES + 1);
    assert!(
        timestamps
            .iter()
            .filter(|&&time| time > 0 && time < 960)
            .count()
            >= 3,
        "the compacted scroll should retain representative middle frames"
    );
}

#[test]
fn contact_sheet_renders_finalized_cells_during_capture() {
    let mut collector = ContactSheetCollector::new(0.01);
    for (elapsed, color) in [(0, [0, 0, 0]), (300, [255, 255, 255])] {
        let png = solid_png(100, 60, color);
        collector.consider(
            &png,
            Duration::from_millis(elapsed),
            RecordingCursorState::default(),
            100.0,
            60.0,
        );
    }

    assert_eq!(collector.selected.len(), 1);
    assert_eq!(collector.selected[0].elapsed_ms, 0);
    assert_eq!(
        collector.selected[0].rendered.width(),
        CONTACT_SHEET_CELL_WIDTH
    );
    assert_eq!(collector.pending.len(), 1);
}
