//! Single situations with the expected image of every position.

use cam_recorder_playback::alignment::{
    Alignment, AlignmentError, CameraFrames, Cell, Frame, align,
};
use std::time::{Duration, Instant};

/// Cameras with one frame before the trigger and arrival times in ms.
fn cameras<const N: usize>(times_ms: [&[f64]; N]) -> Vec<CameraFrames> {
    let cameras = times_ms.iter().zip((1000..).step_by(1000));
    let camera = |(times, first_id): (&&[f64], u64)| CameraFrames {
        frames: times
            .iter()
            .zip(0..)
            .map(|(time_ms, image)| Frame {
                id: first_id + image,
                time_ns: 70_000_000 + (time_ms * 1e6).round() as i64,
                image: Some(image),
            })
            .collect(),
        trigger_id: Some(first_id + 1),
    };
    cameras.map(camera).collect()
}

/// One line per camera with an image number, `-` or `?` for each position.
fn shown(alignment: &Alignment, camera: usize) -> String {
    let cells = (0..alignment.len()).map(|position| alignment.cell(camera, position).unwrap());
    let texts = cells.map(|cell| match cell {
        Cell::Image(image) => image.to_string(),
        Cell::Missing => "-".into(),
        Cell::Uncertain => "?".into(),
    });
    texts.collect::<Vec<_>>().join(" ")
}

/// Frames on time before the times of a situation. That many prove a level at
/// 200 Hz.
const BEFORE: u64 = 7;

/// Times after some that prove when the pulses come.
fn after_a_start(times_ms: &[f64]) -> Vec<f64> {
    let before = (1..=BEFORE).rev().map(|n| times_ms[0] - 5.0 * n as f64);
    before.chain(times_ms.iter().copied()).collect()
}

/// The cameras run at 200 Hz and start on time. Positions and images count from
/// the first given time.
#[track_caller]
fn expect<const N: usize>(
    times_ms: [&[f64]; N],
    first: impl Into<Option<i64>>,
    expected: [&str; N],
) {
    let times_ms = times_ms.map(after_a_start);
    let mut cameras = cameras(times_ms.each_ref().map(Vec::as_slice));
    for camera in &mut cameras {
        camera.trigger_id = camera.trigger_id.map(|id| id + BEFORE);
        for image in camera.frames.iter_mut().filter_map(|f| f.image.as_mut()) {
            *image = image.wrapping_sub(BEFORE);
        }
    }
    let alignment = align(200.0, &cameras).unwrap();
    let after_the_start = |camera| {
        let shown = shown(&alignment, camera);
        let cells = shown.split(' ').skip(BEFORE as usize);
        cells.collect::<Vec<_>>().join(" ")
    };
    assert_eq!(std::array::from_fn(after_the_start), expected);
    let relative = alignment.first_trigger_relative();
    assert_eq!(relative, first.into().map(|first| first - BEFORE as i64));
}

/// Arrival times in ms of frames that answer these pulses, in periods.
fn times(rate_hz: f64, pulses: impl IntoIterator<Item = f64>) -> Vec<f64> {
    let times = pulses.into_iter().map(|pulse| pulse * 1000.0 / rate_hz);
    times.collect()
}

/// The numbers from `from` up to but without `to`, as [`shown`] writes images.
fn images(from: u64, to: u64) -> String {
    let images: Vec<_> = (from..to).map(|image| image.to_string()).collect();
    images.join(" ")
}

const STEADY: [f64; 6] = [0.0, 5.0, 10.0, 15.0, 20.0, 25.0];

#[test]
fn a_camera_that_started_one_pulse_later_is_moved() {
    let late = STEADY.map(|time| time + 5.0);
    let alignment = align(200.0, &cameras([&STEADY, &late])).unwrap();
    assert_eq!(shown(&alignment, 0), "0 1 2 3 4 5 -");
    assert_eq!(shown(&alignment, 1), "- 0 1 2 3 4 5");
    assert_eq!(alignment.first_trigger_relative(), Some(-1));
}

#[test]
fn a_skipped_pulse_leaves_a_hole() {
    let every = times(200.0, (0..9).map(f64::from));
    let skipped = [0.0, 5.0, 15.0, 20.0, 25.0, 30.0, 35.0, 40.0, 45.0];
    let expected = ["0 1 2 3 4 5 6 7 8 -", "0 1 - 2 3 4 5 6 7 8"];
    expect([&every, &skipped], -1, expected);
}

#[test]
fn images_have_to_arrive_within_half_a_millisecond_of_each_other() {
    let just = &[0.0, 5.0, 10.5, 15.0, 20.0, 25.0];
    expect([&STEADY, just], -1, ["0 1 2 3 4 5", "0 1 2 3 4 5"]);
    let more = &[0.0, 5.0, 10.500_001, 15.0, 20.0, 25.0];
    expect([&STEADY, more], -1, ["0 1 2 3 4 5", "0 1 ? 3 4 5"]);
}

#[test]
fn a_stretch_of_late_images_is_uncertain_and_ends() {
    let late = &[0.0, 5.0, 11.6, 16.7, 21.4, 25.0];
    expect([&STEADY, late], -1, ["0 1 2 3 4 5", "0 1 ? ? ? 5"]);
}

/// Neither do the images before it have enough others behind them.
#[test]
fn a_late_image_near_the_start_leaves_the_others_known() {
    let every = times(200.0, (0..12).map(f64::from));
    let mut late = every.clone();
    late[3] += 1.6;
    let alignment = align(200.0, &cameras([&every, &late])).unwrap();
    assert_eq!(shown(&alignment, 1), "0 1 2 ? 4 5 6 7 8 9 10 11");
    assert_eq!(alignment.first_trigger_relative(), Some(-1));
}

/// Images 2 and 3 arrive when images 3 and 4 are expected.
#[test]
fn images_that_are_late_by_a_whole_period_are_not_shown_at_the_next_pulse() {
    let late = &[0.0, 5.0, 15.0, 19.8, 21.0, 25.0];
    expect([&STEADY, late], -1, ["0 1 2 3 4 5", "0 1 ? ? ? 5"]);
}

#[test]
fn a_recording_that_ends_too_early_to_tell_a_delay_from_a_skipped_pulse_stays_open() {
    let one = &[0.0, 5.0, 10.0, 15.0, 20.0, 30.0];
    expect([&STEADY, one], -1, ["0 1 2 3 4 5 -", "0 1 2 3 4 ? ?"]);
    let getting_closer = &[0.0, 5.0, 10.0, 15.0, 25.0, 29.7];
    expect(
        [&STEADY, getting_closer],
        -1,
        ["0 1 2 3 4 5 -", "0 1 2 3 ? ? ?"],
    );
    let not_closer = &[0.0, 5.0, 10.0, 15.0, 25.0, 30.0];
    expect(
        [&STEADY, not_closer],
        -1,
        ["0 1 2 3 4 5 -", "0 1 2 3 ? ? ?"],
    );
}

/// A camera that is late until the end, by about one period, looks as if it had
/// skipped a pulse.
#[test]
fn a_delay_until_the_end_is_not_taken_for_a_skipped_pulse() {
    let on_time = times(200.0, (0..12).map(f64::from));
    for late_ms in [
        [0.0, 5.0, 4.8],
        // A second delay follows before the first one is over.
        [5.0, 4.0, 5.2],
    ] {
        let mut late = on_time.clone();
        for (time, late_ms) in late[9..].iter_mut().zip(late_ms) {
            *time += late_ms;
        }
        let alignment = align(200.0, &cameras([&on_time, &late])).unwrap();
        let doubted = if late_ms[0] == 0.0 {
            "9 ? ? ?"
        } else {
            "? ? ? ?"
        };
        assert_eq!(shown(&alignment, 0), format!("{} -", images(0, 12)));
        assert_eq!(shown(&alignment, 1), format!("{} {doubted}", images(0, 9)));
    }

    // Close to the highest rate of a camera, a delay ends slowly.
    for recovery in [0.04, 0.02, 0.01] {
        let on_time = times(210.0, (0..60).map(f64::from));
        let late = (0..6).map(|frame| f64::from(54 + frame) + 1.05 - recovery * f64::from(frame));
        let late = times(210.0, (0..54).map(f64::from).chain(late));
        let alignment = align(210.0, &cameras([&on_time, &late])).unwrap();
        assert_eq!(shown(&alignment, 0), format!("{} -", images(0, 60)));
        let doubted = format!("{} ? ? ? ? ? ? ?", images(0, 54));
        assert_eq!(shown(&alignment, 1), doubted, "{recovery}");
    }
}

/// The second delay begins before the first one is over.
#[test]
fn a_camera_that_is_late_in_the_whole_of_a_short_recording_has_no_certain_image() {
    let late = [2.31, 2.01, 1.72, 1.42, 1.12, 2.53, 2.23, 1.93, 1.64, 1.34];
    let late = (0..).zip(late).map(|(pulse, late)| f64::from(pulse) + late);
    let on_time = times(700.0, (0..10).map(f64::from));
    let recorded = cameras([&on_time, &on_time, &times(700.0, late)]);
    let alignment = align(700.0, &recorded).unwrap();
    assert_eq!(shown(&alignment, 0), images(0, 10));
    assert_eq!(shown(&alignment, 2), "? ? ? ? ? ? ? ? ? ?");
}

/// Measured on real cameras: the image after a skipped pulse comes 2.02 periods
/// after the one before it, and the numbers of the frames have no gap.
#[test]
fn images_are_known_again_right_after_a_skipped_pulse() {
    for rate_hz in [60.0, 200.0, 210.0, 700.0] {
        let every = times(rate_hz, (0..60).map(f64::from));
        let after = (31..60).map(f64::from);
        let skipped = (0..29).map(f64::from).chain([30.02]).chain(after);
        let alignment = align(rate_hz, &cameras([&every, &times(rate_hz, skipped)])).unwrap();
        assert_eq!(shown(&alignment, 0), images(0, 60), "{rate_hz} Hz");
        let expected = format!("{} - {}", images(0, 29), images(29, 59));
        assert_eq!(shown(&alignment, 1), expected, "{rate_hz} Hz");
    }
}

/// Between two pulses, the clocks can come further apart than the images of one.
#[test]
fn very_low_rates_are_aligned() {
    for rate_hz in [0.79, 0.5, 0.05] {
        for clock in [1.0, 1.0002, 0.9998] {
            let started_first = times(rate_hz, (0..12).map(|pulse| f64::from(pulse) * clock));
            let skipped = (1..14).filter(|pulse| *pulse != 6);
            let skipped = times(rate_hz, skipped.map(|pulse| f64::from(pulse) * clock));
            let alignment = align(rate_hz, &cameras([&started_first, &skipped])).unwrap();
            let shown = [0, 1].map(|camera| shown(&alignment, camera));
            let expected = [
                "0 1 2 3 4 5 6 7 8 9 10 11 - -",
                "- 0 1 2 3 4 - 5 6 7 8 9 10 11",
            ];
            assert_eq!(shown, expected, "{rate_hz} Hz, clock {clock}");
        }
    }
}

#[test]
fn images_that_are_late_together_are_shown_together() {
    let paused = &[0.0, 5.0, 10.0, 15.9, 20.9, 25.9];
    expect([paused, paused], -1, ["0 1 2 3 4 5", "0 1 2 3 4 5"]);
}

#[test]
fn one_camera_that_disagrees_does_not_spoil_the_others() {
    let [b, c, d] = [10.1, 10.45, 10.7].map(|late| [0.0, 5.0, late, 15.0, 20.0, 25.0]);
    let clean = "0 1 2 3 4 5";
    expect(
        [&STEADY, &b, &c, &d],
        -1,
        [clean, clean, clean, "0 1 ? 3 4 5"],
    );
    let always = STEADY.iter().map(|time| time + 1.0).collect::<Vec<_>>();
    expect(
        [&STEADY, &STEADY, &always],
        None,
        [clean, clean, "? ? ? ? ? ?"],
    );
}

/// The third camera seems to be early, for example because its readout time is
/// wrong. It can have the earliest trigger.
#[test]
fn a_camera_without_known_pulses_adds_no_positions() {
    let early = STEADY.iter().map(|time| time - 3.0).collect::<Vec<_>>();
    let clean = "0 1 2 3 4 5";
    expect(
        [&STEADY, &STEADY, &early],
        None,
        [clean, clean, "? ? ? ? ? ?"],
    );
}

/// The end of the delay left no time, and a pulse was skipped right after it.
#[test]
fn a_late_image_before_images_without_a_time_is_uncertain() {
    let on_time = times(200.0, (0..32).map(f64::from));
    let pulses = (0..12).map(f64::from).chain([13.02]);
    let pulses = pulses.chain([13.4, 14.0]).chain((18..32).map(f64::from));
    let mut recorded = cameras([&on_time, &times(200.0, pulses)]);
    recorded[1].frames.drain(13..15);
    let alignment = align(200.0, &recorded).unwrap();
    let expected = format!("{} ? ? ? ? ? ? {}", images(0, 12), images(15, 29));
    assert_eq!(shown(&alignment, 1), expected);
}

/// Frames without a time and then a skipped pulse, but the next image is late
/// again. The images before cannot be told from those of the next pulse.
#[test]
fn a_gap_before_a_late_image_proves_no_level() {
    let on_time = times(100.0, (0..24).map(f64::from));
    let late = [9.4, 10.0, 10.6, 12.0, 13.0, 15.07, 15.67, 16.28];
    let pulses = (0..8).map(f64::from).chain(late);
    let pulses = pulses.chain((17..24).map(f64::from));
    let mut recorded = cameras([&on_time, &times(100.0, pulses)]);
    recorded[1].frames.drain(11..13);
    let alignment = align(100.0, &recorded).unwrap();
    let expected = format!("{} ? ? ? ? ? ? ? ? ? {}", images(0, 8), images(16, 23));
    assert_eq!(shown(&alignment, 1), expected);
}

/// The whole recording is one delay that ends as slowly as allowed.
#[test]
fn a_short_recording_with_a_slow_recovery_is_not_shown_one_pulse_off() {
    for clock in [1.0, 1.000_19] {
        let on_time = times(700.0, (0..6).map(|pulse| f64::from(pulse) * clock));
        let late = (0..5).map(|frame| f64::from(frame) * (clock - 0.0501) + 1.02);
        let recorded = cameras([&on_time, &times(700.0, late)]);
        if let Ok(alignment) = align(700.0, &recorded) {
            let shown = shown(&alignment, 1);
            assert!(!shown.contains(|c: char| c.is_ascii_digit()), "{shown}");
        }
    }
}

#[test]
fn the_trigger_is_known_only_from_images_that_are() {
    let first = |times_ms: [&[f64]; 2], trigger: u64| {
        let times_ms = times_ms.map(after_a_start);
        let mut cameras = cameras([&times_ms[0], &times_ms[1]]);
        for (camera, first_id) in cameras.iter_mut().zip([1000, 2000]) {
            camera.trigger_id = Some(first_id + BEFORE + trigger);
        }
        let alignment = align(200.0, &cameras).unwrap();
        let relative = alignment.first_trigger_relative();
        relative.map(|first| first + BEFORE as i64)
    };
    // One pulse was skipped somewhere around the late images 2 to 4.
    let after = |pulse: f64| (0..10).map(move |pulses| 5.0 * (pulse + f64::from(pulses)));
    let late: Vec<_> = [0.0, 5.0, 15.0, 19.8, 21.4]
        .into_iter()
        .chain(after(6.0))
        .collect();
    assert_eq!(first([&STEADY, &late], 1), Some(-1));
    assert_eq!(first([&STEADY, &late], 5), Some(-5));
    // Image 2 may belong to pulse 3, but the first camera answered pulse 2.
    assert_eq!(first([&STEADY, &late], 2), Some(-2));
    // Here only the second camera can tell whether pulse 2 or 3 is the earliest.
    let started_later: Vec<_> = after(1.0).collect();
    assert_eq!(first([&started_later, &late], 2), None);
    assert_eq!(first([&late, &late], 2), None);

    // The frame itself can be lost if those around it leave only one pulse.
    let [every, later] = [0, 1].map(|from| times(200.0, (from..from + 20).map(f64::from)));
    let mut cameras = cameras([&later, &every]);
    for camera in &mut cameras {
        camera.trigger_id = camera.trigger_id.map(|id| id + 9);
    }
    cameras[1].frames.remove(10);
    let alignment = align(200.0, &cameras).unwrap();
    assert_eq!(alignment.first_trigger_relative(), Some(-10));

    // The trigger of a camera that cannot tell it could be the earliest one.
    cameras[0].trigger_id = None;
    let alignment = align(200.0, &cameras).unwrap();
    assert_eq!(alignment.first_trigger_relative(), None);
}

/// The last image of camera 3 comes a nanosecond too late to prove its first one.
#[test]
fn an_unanchored_camera_may_have_the_earliest_trigger() {
    let later = [5., 10., 15., 20., 25., 30., 35.];
    for (end, expected) in [(30.150_000, Some(-2)), (30.150_001, None)] {
        let earlier = [0., 5., 10., 15., 20., 25., end];
        let mut input = cameras([&later, &later, &earlier]);
        for camera in &mut input {
            camera.trigger_id = Some(camera.frames[2].id);
        }
        let alignment = align(200.0, &input).unwrap();
        assert_eq!(alignment.first_trigger_relative(), expected, "{end}");
    }
}

#[test]
fn a_lost_image_leaves_a_hole_at_its_pulse() {
    let every = times(200.0, (0..20).map(f64::from));
    let mut cameras = cameras([&every, &every]);
    let expected = format!("{} - {}", images(0, 10), images(11, 20));
    cameras[1].frames[10].image = None;
    let alignment = align(200.0, &cameras).unwrap();
    assert_eq!(shown(&alignment, 1), expected);
    // The number is missing if the frame has no time either.
    cameras[1].frames.remove(10);
    let alignment = align(200.0, &cameras).unwrap();
    assert_eq!(shown(&alignment, 1), expected);
}

#[test]
fn constant_differences_are_not_explained_away() {
    let error = |later_ms: f64| {
        let later: Vec<_> = STEADY.iter().map(|time| time + later_ms).collect();
        align(200.0, &cameras([&STEADY, &later])).map(|_| ())
    };
    assert_eq!(error(0.15), Ok(()));
    // 4.7 ms would look like a camera that started one pulse later.
    for (later_ms, expected) in [
        (0.4, AlignmentError::Bias),
        (4.7, AlignmentError::Bias),
        (2.5, AlignmentError::NoMatch),
        (4.0, AlignmentError::NoMatch),
    ] {
        assert_eq!(error(later_ms), Err(expected), "{later_ms} ms");
    }
}

#[test]
fn recordings_that_cannot_be_judged_are_refused() {
    type Change = fn(&mut [CameraFrames]);
    let good = cameras([&STEADY, &STEADY]);
    let refused = |rate_hz: f64, change: Change| {
        let mut cameras = good.clone();
        change(&mut cameras);
        align(rate_hz, &cameras).unwrap_err()
    };
    for rate_hz in [0.0, -200.0, 1001.0, f64::NAN, f64::INFINITY] {
        assert_eq!(refused(rate_hz, |_| ()), AlignmentError::Rate, "{rate_hz}");
    }
    let cases: [(Change, AlignmentError); 7] = [
        (
            |c| c[1].frames[3].time_ns -= 6_000_000,
            AlignmentError::TimeWentBack,
        ),
        (|c| c[1].frames[3].id -= 1, AlignmentError::FrameNumbers),
        (|c| c[1].frames[5].id = u64::MAX, AlignmentError::TooLong),
        (|c| c[0].frames[5].time_ns = i64::MAX, AlignmentError::Pause),
        (
            |c| c.iter_mut().for_each(|c| c.trigger_id = Some(7)),
            AlignmentError::NoTriggerTime,
        ),
        (|c| c[1].frames.clear(), AlignmentError::NoMatch),
        (
            |c| c.iter_mut().for_each(|c| c.frames.truncate(1)),
            AlignmentError::NoMatch,
        ),
    ];
    for (change, expected) in cases {
        assert_eq!(refused(200.0, change), expected);
    }
    assert_eq!(align(200.0, &[]), Err(AlignmentError::NoMatch));
}

/// The delay ends by 1.1 % of a period per frame. Its last image comes one pulse
/// late, thousands of frames after the last one on time.
#[test]
fn a_long_recovery_does_not_move_an_image_to_the_next_pulse() {
    let every = times(200.0, (0..3010).map(f64::from));
    let mut recorded = cameras([&every, &every]);
    for (frame, left) in recorded[1].frames[7..].iter_mut().zip((-1..=3001).rev()) {
        frame.time_ns += 5_000_000 + left * 55_000;
    }
    let alignment = align(200.0, &recorded).unwrap();
    assert_eq!(shown(&alignment, 0), format!("{} -", images(0, 3010)));
    let late = vec!["?"; 3004].join(" ");
    assert_eq!(shown(&alignment, 1), format!("{} {late}", images(0, 7)));
}

/// The clock is off by 200 ppm as well.
#[test]
fn the_slowest_possible_recovery_is_not_a_level() {
    let recorded = cameras([&[0.0, 2.0004], &[2.0, 3.9004]]);
    assert_eq!(align(500.0, &recorded), Err(AlignmentError::NoMatch));
}

/// The end of the delay left no time.
#[test]
fn a_gap_proves_no_level_at_the_start_either() {
    let every = times(200.0, (0..9).map(f64::from));
    let late = [4.95, 5.0, 15.0, 20.0, 25.0, 30.0, 35.0, 40.0, 45.0];
    let mut recorded = cameras([&every, &late]);
    recorded[1].frames.remove(1);
    let alignment = align(200.0, &recorded).unwrap();
    assert_eq!(shown(&alignment, 1), "? ? ? 2 3 4 5 6 7 8");
}

/// The end of the delay was lost, and a pulse was skipped right after it.
#[test]
fn a_late_image_before_a_lost_frame_proves_no_level() {
    let every = times(200.0, (0..12).map(f64::from));
    let mut recorded = cameras([&every, &every]);
    recorded[1].frames[4].time_ns += 5_000_000;
    recorded[1].frames.remove(5);
    assert_eq!(align(200.0, &recorded), Err(AlignmentError::NoMatch));
}

/// Allowed jitter and an allowed error of the clock together make the last image
/// of the second camera come more than half a period before its expected time.
#[test]
fn an_early_image_at_the_end_is_not_said_to_be_missing() {
    let clock = 0.9998;
    let late = |pulse: i32| match pulse {
        0..8 => 0.24,
        249 => -0.24,
        _ if pulse % 2 == 0 => 0.24,
        _ => 0.0,
    };
    let time = |pulse: i32| f64::from(pulse) * clock + late(pulse);
    let every = times(4.0, (0..250).map(time));
    let skipped = times(4.0, (0..250).filter(|pulse| *pulse != 200).map(time));
    let alignment = align(4.0, &cameras([&every, &skipped])).unwrap();
    assert_eq!(alignment.len(), 250);
    assert_eq!(alignment.cell(1, 249), Some(Cell::Uncertain));
}

#[test]
fn extreme_times_are_refused() {
    let every = times(200.0, (0..20).map(f64::from));
    let mut recorded = cameras([&every, &every]);
    recorded[0].frames[0].time_ns = i64::MIN;
    recorded[1].frames[19].time_ns = i64::MAX;
    assert_eq!(align(200.0, &recorded), Err(AlignmentError::Pause));
    let mut recorded = cameras([&STEADY, &STEADY]);
    recorded[1].trigger_id = Some(u64::MAX);
    let alignment = align(200.0, &recorded).unwrap();
    assert_eq!(alignment.first_trigger_relative(), Some(-1));
}

#[test]
fn frame_numbers_can_be_of_any_size() {
    let every = times(200.0, (0..20).map(f64::from));
    for first_id in [(1 << 63) - 10, u64::MAX - 19] {
        let mut recorded = cameras([&every, &every]);
        for (id, frame) in (first_id..=u64::MAX).zip(&mut recorded[1].frames) {
            frame.id = id;
        }
        recorded[1].trigger_id = Some(first_id + 1);
        let alignment = align(200.0, &recorded).unwrap();
        assert_eq!(shown(&alignment, 1), images(0, 20));
        assert_eq!(alignment.first_trigger_relative(), Some(-1));
    }
}

/// Every image could be compared with all later ones.
#[test]
fn a_delay_in_a_large_recording_takes_no_longer_than_its_frames() {
    let every = times(200.0, (0..100_000).map(f64::from));
    let mut recorded = cameras([&every, &every]);
    for (frame, late) in recorded[1].frames[7..].iter_mut().zip(0..) {
        frame.time_ns += 5_000_000 + late * 250_000;
    }
    let started = Instant::now();
    let _ = align(200.0, &recorded);
    let taken = started.elapsed();
    assert!(taken < Duration::from_secs(2), "{taken:?}");
}
