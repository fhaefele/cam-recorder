//! Single situations with the expected image of every position.

use cam_recorder_playback::alignment::{
    Alignment, AlignmentError, CameraFrames, Cell, Frame, align,
};

/// Cameras at 200 Hz with one frame before the trigger and arrival times in ms.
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
        trigger_id: first_id + 1,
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

#[track_caller]
fn expect<const N: usize>(times_ms: [&[f64]; N], first: i64, expected: [&str; N]) {
    let alignment = align(200.0, &cameras(times_ms)).unwrap();
    let found: Vec<_> = (0..N).map(|camera| shown(&alignment, camera)).collect();
    assert_eq!(found, expected);
    assert_eq!(alignment.first_trigger_relative(), first);
}

const STEADY: &[f64] = &[0.0, 5.0, 10.0, 15.0, 20.0, 25.0];

#[test]
fn a_camera_that_started_one_pulse_later_is_moved() {
    let late = &[5.0, 10.0, 15.0, 20.0, 25.0, 30.0];
    expect([STEADY, late], -1, ["0 1 2 3 4 5 -", "- 0 1 2 3 4 5"]);
}

#[test]
fn a_skipped_pulse_leaves_a_hole() {
    let skipped = &[0.0, 5.0, 15.0, 20.0, 25.0, 30.0];
    expect([STEADY, skipped], -1, ["0 1 2 3 4 5 -", "0 1 - 2 3 4 5"]);
}

#[test]
fn images_have_to_arrive_within_half_a_millisecond_of_each_other() {
    let just = &[0.0, 5.0, 10.5, 15.0, 20.0, 25.0];
    expect([STEADY, just], -1, ["0 1 2 3 4 5", "0 1 2 3 4 5"]);
    let more = &[0.0, 5.0, 10.500_001, 15.0, 20.0, 25.0];
    expect([STEADY, more], -1, ["0 1 2 3 4 5", "0 1 ? 3 4 5"]);
}

#[test]
fn a_stretch_of_late_images_is_uncertain_and_ends() {
    let late = &[0.0, 5.0, 11.6, 16.7, 21.4, 25.0];
    expect([STEADY, late], -1, ["0 1 2 3 4 5", "0 1 ? ? ? 5"]);
}

/// Images 2 and 3 arrive when images 3 and 4 are expected.
#[test]
fn images_that_are_late_by_a_whole_period_are_not_shown_at_the_next_pulse() {
    let late = &[0.0, 5.0, 15.0, 19.8, 21.0, 25.0];
    expect([STEADY, late], -1, ["0 1 2 3 4 5", "0 1 ? ? ? 5"]);
}

#[test]
fn a_recording_that_ends_too_early_to_tell_a_delay_from_a_skipped_pulse_stays_open() {
    let one = &[0.0, 5.0, 10.0, 15.0, 20.0, 30.0];
    expect([STEADY, one], -1, ["0 1 2 3 4 5 -", "0 1 2 3 4 ? ?"]);
    let getting_closer = &[0.0, 5.0, 10.0, 15.0, 25.0, 29.7];
    expect(
        [STEADY, getting_closer],
        -1,
        ["0 1 2 3 4 5 -", "0 1 2 3 ? ? ?"],
    );
    let not_closer = &[0.0, 5.0, 10.0, 15.0, 25.0, 29.9];
    expect([STEADY, not_closer], -1, ["0 1 2 3 4 5 -", "0 1 2 3 - 4 5"]);
}

#[test]
fn images_that_are_late_together_are_shown_together() {
    let paused = &[0.0, 5.0, 10.0, 16.2, 21.2, 26.2];
    expect([paused, paused], -1, ["0 1 2 3 4 5", "0 1 2 3 4 5"]);
}

#[test]
fn one_camera_that_disagrees_does_not_spoil_the_others() {
    let [b, c, d] = [10.1, 10.45, 10.7].map(|late| [0.0, 5.0, late, 15.0, 20.0, 25.0]);
    let clean = "0 1 2 3 4 5";
    expect(
        [STEADY, &b, &c, &d],
        -1,
        [clean, clean, clean, "0 1 ? 3 4 5"],
    );
    let always = STEADY.iter().map(|time| time + 1.0).collect::<Vec<_>>();
    expect([STEADY, STEADY, &always], -1, [clean, clean, "? ? ? ? ? ?"]);
}

#[test]
fn a_lost_image_with_a_time_leaves_a_hole_at_its_pulse() {
    let mut cameras = cameras([STEADY, STEADY]);
    cameras[1].frames[2].image = None;
    let alignment = align(200.0, &cameras).unwrap();
    assert_eq!(shown(&alignment, 1), "0 1 - 3 4 5");
    // The number is missing if the frame has no time either.
    cameras[1].frames.remove(2);
    let alignment = align(200.0, &cameras).unwrap();
    assert_eq!(shown(&alignment, 1), "0 1 - 3 4 5");
}

#[test]
fn constant_differences_are_not_explained_away() {
    let error = |later_ms: f64| {
        let later: Vec<_> = STEADY.iter().map(|time| time + later_ms).collect();
        align(200.0, &cameras([STEADY, &later])).map(|_| ())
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
    let good = cameras([STEADY, STEADY]);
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
            |c| c.iter_mut().for_each(|c| c.trigger_id = 7),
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
