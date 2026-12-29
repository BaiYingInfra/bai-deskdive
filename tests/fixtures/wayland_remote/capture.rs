use super::*;

#[test]
fn exact_monitor_keeps_the_original_allocation_at_signed_origins() {
    let monitors = place_monitors(vec![LogicalOutput {
        name: "DP-2".into(),
        logical: Rect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        },
        native: (3840, 2160),
        scale: 2.0,
    }])
    .unwrap();
    let bounds = monitors[0].info.bounds;
    let mut shot = Some(RgbaImage::new(3840, 2160));
    let pixels = shot.as_ref().unwrap().as_ptr();
    let frame = capture_grim_with(
        &monitors,
        bounds,
        &mut |_| Ok(shot.take().unwrap()),
        &mut || unreachable!(),
    )
    .unwrap();
    assert_eq!(frame.as_ptr(), pixels);
    let frame = map_spectacle_frame(frame, &monitors, bounds).unwrap();
    assert_eq!(frame.as_ptr(), pixels);
    assert!(compose_outputs(&[&monitors[0]], bounds, |_| Ok(RgbaImage::new(1, 1))).is_err());
    let oversized = Rect {
        width: 32768,
        height: 32768,
        ..bounds
    };
    assert!(
        capture_grim_with(
            &monitors,
            oversized,
            &mut |_| unreachable!(),
            &mut || unreachable!()
        )
        .is_err()
    );
}

#[test]
fn canvas_cap_is_inclusive_and_rejects_arithmetic_overflow() {
    let bounds = |width, height| Rect {
        x: -4,
        y: 7,
        width,
        height,
    };
    assert!(validate_canvas(bounds(16384, 16384)).is_ok());
    for (w, h) in [(16384, 16385), (u32::MAX, u32::MAX), (0, 4), (4, 0)] {
        assert!(validate_canvas(bounds(w, h)).is_err());
    }
}

#[test]
fn retirement_does_not_wait_for_the_capture_lock_or_acknowledge_a_live_producer() {
    let mut driver = desktop();
    let stop = CancellationToken::new();
    let workers = TaskTracker::new();
    let producer = workers.token();
    driver.portal = Some((stop.clone(), workers));
    let _capturing = driver.capture.lock().unwrap();
    driver.retire_native_captures();
    assert!(stop.is_cancelled());
    assert!(!driver.native_captures_idle());
    drop(producer);
    assert!(driver.native_captures_idle());
}
