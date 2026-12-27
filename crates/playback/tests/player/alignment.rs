use crate::{
    browser::{Browser, Picture},
    synthetic::{Camera, PERIOD_NS, Recording},
};
use serde_json::json;
use std::{fs, path::Path};

/// The frames that are shown at every position, checked by their samples.
fn shown(browser: &Browser, recording: &Recording, order: &str) -> Vec<String> {
    let count = browser.recording()[order]["position_count"]
        .as_u64()
        .unwrap();
    let id = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let position = |position| browser.frame(&id, position, order).unwrap();
    let positions: Vec<_> = (0..count).map(position).collect();
    let camera = |(index, camera): (usize, &Camera)| {
        let cells = positions.iter().map(|shown| match shown.picture(index) {
            Ok(picture) => {
                let mut frames = 0..camera.frames.len();
                let frame = frames.find(|&f| camera.samples(recording.shade, f) == picture.samples);
                frame.unwrap().to_string()
            }
            Err(state) => state.replace("missing", "-").replace("uncertain", "?"),
        });
        cells.collect::<Vec<_>>().join(" ")
    };
    recording.cameras.iter().enumerate().map(camera).collect()
}

fn written(recording: &Recording) -> (tempfile::TempDir, Browser) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write_with_log(&path);
    let browser = Browser::of_files(&[&path]);
    (directory, browser)
}

#[test]
fn a_camera_that_is_one_frame_behind_is_paired_by_time_and_its_gap_stays_visible() {
    let recording = Recording::new(vec![Camera::new(1, 0..8), Camera::new(2, 1..9)]);
    let (_directory, browser) = written(&recording);

    let described = browser.recording();
    assert_eq!(described["alignment"], "timestamps");
    assert_eq!(described["timestamps"]["first_trigger_relative"], -2);
    assert_eq!(described["recorded"]["position_count"], 8);
    assert_eq!(
        shown(&browser, &recording, "timestamps"),
        ["0 1 2 3 4 5 6 7 -", "- 0 1 2 3 4 5 6 7"]
    );
    // This order pairs different pulses, so the browser has to ask for it.
    assert_eq!(
        shown(&browser, &recording, "recorded"),
        ["0 1 2 3 4 5 6 7", "0 1 2 3 4 5 6 7"]
    );
}

#[test]
fn a_skipped_pulse_and_a_late_stretch_are_marked_and_not_filled() {
    let mut late = Camera::new(2, (0..8).chain(9..26));
    for (frame, late_ns) in [(15, 1_600_000), (16, 1_200_000), (17, 700_000)] {
        late.frames[frame].late_ns = late_ns;
    }
    let recording = Recording::new(vec![Camera::new(1, 0..25), late]);
    let (_directory, browser) = written(&recording);
    assert_eq!(
        shown(&browser, &recording, "timestamps"),
        [
            "0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 -",
            "0 1 2 3 4 5 6 7 - 8 9 10 11 12 13 14 ? ? ? 18 19 20 21 22 23 24"
        ]
    );
}

#[test]
fn a_lost_image_leaves_a_hole_in_both_orders() {
    let mut recording = Recording::simple(3);
    recording.cameras[1].frames[4].is_lost = true;
    let (_directory, browser) = written(&recording);
    assert_eq!(browser.recording()["valid"], false);
    assert_eq!(browser.recording()["losses"].as_array().unwrap().len(), 1);
    for order in ["timestamps", "recorded"] {
        assert_eq!(
            shown(&browser, &recording, order),
            ["0 1 2 3 4 5 6 7 8 9", "0 1 2 3 - 5 6 7 8 9"],
            "{order}"
        );
    }
}

/// Without the correction, the images of camera 2 look one pulse late.
#[test]
fn exposure_and_readout_times_are_taken_out_first() {
    let mut recording = Recording::simple(0);
    recording.cameras[1].exposure_us += 2200.0;
    recording.cameras[1].readout_us += PERIOD_NS as f64 / 1000.0 - 2200.0;
    let (_directory, browser) = written(&recording);
    let both = "0 1 2 3 4 5 6 7 8 9";
    assert_eq!(shown(&browser, &recording, "timestamps"), [both, both]);
}

#[test]
fn without_a_usable_log_the_reason_is_given_and_nothing_is_guessed() {
    let recording = Recording::simple(0);
    let missing_time = |log: String| {
        log.replace(
            "\"sensor_readout_time_us\":2000.0",
            "\"sensor_readout_time_us\":null",
        )
    };
    let other_session = |log: String| log.replace("\"detected_ns\":9", "\"detected_ns\":8");
    let other_region = |log: String| log.replace("[0,0,7,5]", "[0,0,7,6]");
    type Change<'a> = &'a dyn Fn(String) -> String;
    let cases: [(Option<Change>, &str); 4] = [
        (None, "no readable runtime.jsonl"),
        (Some(&missing_time), "no sensor readout time"),
        (Some(&other_session), "does not contain its request"),
        (Some(&other_region), "set up differently"),
    ];
    for (change, reason) in cases {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.h5");
        recording.write(&path);
        if let Some(change) = change {
            let log = recording.log(&path);
            let changed = change(log.clone());
            assert_ne!(changed, log);
            fs::write(directory.path().join("runtime.jsonl"), changed).unwrap();
        }
        let browser = Browser::of_files(&[&path]);
        let described = browser.recording();
        assert_eq!(described["alignment"], json!(null));
        let error = described["timestamps"]["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
        let id = described["recording_id"].as_str().unwrap();
        assert_eq!(browser.frame(id, 0, "timestamps").err().unwrap(), error);
        assert_eq!(shown(&browser, &recording, "recorded").len(), 2);
    }
}

/// The log says how fast the camera can be as well. Wrong pairs would look right
/// here, because the images of one camera only seem to be a pulse older.
#[test]
fn a_readout_time_that_contradicts_the_rate_of_its_camera_is_no_evidence() {
    let read_out_in = |exposure_us: f64, readout_us: [f64; 2]| {
        let cameras = (1..).zip(readout_us).map(|(slot, readout_us)| {
            let mut camera = Camera::new(slot, 0..60);
            (camera.exposure_us, camera.readout_us) = (exposure_us, readout_us);
            // A smaller region is read out in less time.
            camera.height = if readout_us < 2000.0 { 3 } else { 5 };
            camera
        });
        Recording::new(cameras.collect())
    };
    let one_bit = |time: f64, bit: u32| f64::from_bits(time.to_bits() ^ 1 << bit);
    let short = read_out_in(500.0, [4680.0; 2]);
    let long = read_out_in(4500.0, [4680.0; 2]);
    let of_two_kinds = read_out_in(3000.0, [2611.0, 1577.0]);
    let maximum = "contradicts the maximum rate";
    let equal = "differs from that of an equal camera";
    let cases = [
        (&short, 4680.0, None),
        (&short, one_bit(4680.0, 54), Some(maximum)),
        (&short, one_bit(4680.0, 55), Some(maximum)),
        (&short, 9680.0, Some(maximum)),
        (&short, 4180.0, Some(maximum)),
        (&long, 4680.0, None),
        (&long, one_bit(4680.0, 54), Some(equal)),
        (&long, 680.0, Some(equal)),
        (&of_two_kinds, 1577.0, None),
        (&of_two_kinds, 6577.0, Some(maximum)),
    ];
    for (recording, readout_us, reason) in cases {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.h5");
        recording.write(&path);
        let mut log = recording.log(&path);
        let stored = format!(
            "\"sensor_readout_time_us\":{:?}",
            recording.cameras[1].readout_us
        );
        let last = log.rfind(&stored).unwrap();
        let logged = format!("\"sensor_readout_time_us\":{readout_us:?}");
        log.replace_range(last..last + stored.len(), &logged);
        fs::write(directory.path().join("runtime.jsonl"), log).unwrap();
        let described = Browser::of_files(&[&path]).recording();
        let error = described["timestamps"]["error"].as_str();
        match reason {
            None => assert_eq!(error, None, "{readout_us}"),
            Some(reason) => {
                let error = error.unwrap_or_else(|| panic!("{readout_us} is believed"));
                assert!(error.contains(reason), "{readout_us}: {error}");
            }
        }
    }

    // Both values fit each other, but not the pulses.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    short.write(&path);
    let log = read_out_in(500.0, [4680.0, 9680.0]).log(&path);
    fs::write(directory.path().join("runtime.jsonl"), log).unwrap();
    let described = Browser::of_files(&[&path]).recording();
    let error = described["timestamps"]["error"].as_str().unwrap();
    assert!(error.contains("longer than the period"), "{error}");
}

/// The rates fit the exposure as well, so they prove no readout time.
#[test]
fn equal_cameras_are_compared_even_if_a_wrong_readout_time_fits_the_rate() {
    let camera = |slot, exposure_us, late_ns| {
        let mut camera = Camera::new(slot, 0..2);
        (camera.exposure_us, camera.readout_us) = (exposure_us, 300.0);
        for frame in &mut camera.frames {
            frame.late_ns = late_ns;
        }
        camera
    };
    let mut recording = Recording::new(vec![camera(1, 30.0, 150_000), camera(2, 4717.0, 0)]);
    recording.pre = 1;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let log = recording.log(&path);
    let readout = |time: &str| format!("\"sensor_readout_time_us\":{time}");
    let last = log.rfind(&readout("300.0")).unwrap();
    let wrong = log[last..].replacen(&readout("300.0"), &readout("4980.0"), 1);
    let log_path = directory.path().join("runtime.jsonl");
    fs::write(&log_path, log[..last].to_owned() + &wrong).unwrap();
    let described = Browser::of_files(&[&path]).recording();
    assert!(described["alignment"].is_null(), "{described}");
    fs::write(&log_path, log).unwrap();
    let described = Browser::of_files(&[&path]).recording();
    assert_eq!(described["alignment"], "timestamps");
}

/// The rate is rounded, so the period of a camera at its limit can seem shorter
/// than its readout.
#[test]
fn a_readout_time_can_be_as_long_as_the_period() {
    let aligned = |readout_us: f64| {
        let mut recording = Recording::simple(0);
        for camera in &mut recording.cameras {
            camera.readout_us = readout_us;
        }
        let (_directory, browser) = written(&recording);
        browser.recording()["alignment"] == "timestamps"
    };
    assert!(aligned(5000.0));
    assert!(aligned(5000.9));
    assert!(!aligned(5001.1));
}

/// Its images cannot be paired, so nobody knows whether its trigger was the
/// earliest one.
#[test]
fn a_camera_with_a_wrong_readout_time_leaves_the_trigger_unknown() {
    let recording = Recording::new((1..4).map(|slot| Camera::new(slot, 0..10)).collect());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let mut wrong = recording.clone();
    wrong.cameras[2].readout_us += 3000.0;
    fs::write(directory.path().join("runtime.jsonl"), wrong.log(&path)).unwrap();
    let browser = Browser::of_files(&[&path]);
    let described = browser.recording();
    let first = &described["timestamps"]["first_trigger_relative"];
    assert_eq!(*first, json!(null));
    let id = described["recording_id"].as_str().unwrap();
    let trigger = browser.frame(id, 2, "timestamps").unwrap();
    assert_eq!(trigger.header["trigger_relative"], json!(null));
    let all = "0 1 2 3 4 5 6 7 8 9";
    let doubted = "? ? ? ? ? ? ? ? ? ?";
    assert_eq!(
        shown(&browser, &recording, "timestamps"),
        [all, all, doubted]
    );
}

/// Copying a session can bring the recording first and a part of the log later.
#[test]
fn a_log_that_arrives_later_is_used_when_the_recording_is_selected_again() {
    let recording = Recording::simple(0);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let browser = Browser::of_files(&[&path]);
    let id = browser.ids("clip.h5").remove(0);
    let log = recording.log(&path);
    let select = |log: &str| {
        fs::write(directory.path().join("runtime.jsonl"), log).unwrap();
        browser.select(&id).unwrap()
    };
    let half = select(&log[..log.len() / 2]);
    let error = half["timestamps"]["error"].as_str().unwrap();
    assert!(error.contains("does not contain its request"), "{error}");
    let whole = select(&log);
    assert_eq!(whole["alignment"], "timestamps");
    assert_eq!(whole["recording_id"], id);
    let both = "0 1 2 3 4 5 6 7 8 9";
    assert_eq!(shown(&browser, &recording, "timestamps"), [both, both]);
}

/// The images would be paired rightly, but with wrong numbers.
#[test]
fn a_trigger_that_contradicts_the_window_is_refused_in_both_orders() {
    for pre in [2, 0] {
        let mut recording = Recording::simple(0);
        (recording.pre, recording.boundary_error) = (pre, 1);
        let (_directory, browser) = written(&recording);
        let described = browser.recording();
        assert_eq!(described["alignment"], json!(null));
        for order in ["timestamps", "recorded"] {
            let error = described[order]["error"].as_str().unwrap();
            assert!(error.contains("contradicts"), "{pre}, {order}: {error}");
        }
    }
}

/// Images still belong together then, but every number would be off by one.
#[test]
fn the_trigger_is_checked_for_every_camera_whatever_was_lost() {
    for lost in [[None, Some(4)], [Some(6), Some(6)], [Some(3), Some(9)]] {
        let mut recording = Recording::simple(0);
        recording.boundary_error = 1;
        for (camera, lost) in recording.cameras.iter_mut().zip(lost) {
            if let Some(frame) = lost {
                camera.frames[frame].is_lost = true;
            }
        }
        let (_directory, browser) = written(&recording);
        let timestamps = &browser.recording()["timestamps"];
        assert_eq!(timestamps["first_trigger_relative"], json!(null));
        let error = timestamps["error"].as_str().unwrap();
        assert!(error.contains("contradicts"), "{lost:?}: {error}");
    }
}

/// The number of the last frame before the trigger is unknown, so nothing says
/// whether that of the trigger is right.
#[test]
fn a_trigger_that_nothing_proves_has_no_position() {
    let mut recording = Recording::new((1..3).map(|slot| Camera::new(slot, 0..20)).collect());
    recording.pre = 9;
    for camera in &mut recording.cameras {
        (camera.frames[8].is_lost, camera.frames[8].has_no_id) = (true, true);
    }
    let (_directory, browser) = written(&recording);
    let timestamps = &browser.recording()["timestamps"];
    assert_eq!(timestamps["position_count"], 20, "{timestamps}");
    assert_eq!(timestamps["first_trigger_relative"], json!(null));
}

/// The changed time moves the first image of camera 2 to a pulse that it skipped.
#[test]
fn a_timestamp_that_contradicts_its_ticks_is_refused() {
    let skipped = Camera::new(2, [0].into_iter().chain(2..11));
    let mut recording = Recording::new(vec![Camera::new(1, 0..10), skipped]);
    recording.cameras[1].frames[0].late_ns = 805_696;
    recording.cameras[1].frames[0].flipped_bits = 1 << 22;
    let (_directory, browser) = written(&recording);
    assert_eq!(browser.recording()["alignment"], json!(null));
    let error = &browser.recording()["timestamps"]["error"];
    let error = error.as_str().unwrap();
    assert!(error.contains("contradict their own ticks"), "{error}");
    assert_eq!(
        shown(&browser, &recording, "recorded"),
        ["0 1 2 3 4 5 6 7 8 9"; 2]
    );
}

#[test]
fn an_unmeasured_clock_is_used_for_equal_cameras_only() {
    let mut recording = Recording::simple(0);
    recording.clock = "gentl-buffer-acquisition";
    let (_directory, browser) = written(&recording);
    assert_eq!(browser.recording()["alignment"], "timestamps");

    recording.cameras[1].exposure_us += 1.0;
    let (_directory, browser) = written(&recording);
    let error = &browser.recording()["timestamps"]["error"];
    assert!(error.as_str().unwrap().contains("differ"), "{error}");
}

#[test]
fn one_camera_needs_no_log() {
    let recording = Recording::new(vec![Camera::new(3, 0..4)]);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let browser = Browser::of_files(&[&path]);
    assert_eq!(browser.recording()["alignment"], "recorded");
    assert_eq!(shown(&browser, &recording, "recorded"), ["0 1 2 3"]);
}

#[test]
fn a_moved_session_keeps_its_alignment() {
    let recording = Recording::simple(0);
    let directory = tempfile::tempdir().unwrap();
    let (old, new) = (directory.path().join("old"), directory.path().join("new"));
    fs::create_dir(&old).unwrap();
    recording.write_with_log(&old.join("clip.h5"));
    fs::rename(&old, &new).unwrap();
    let browser = Browser::of_files(&[Path::new(&new.join("clip.h5"))]);
    assert_eq!(browser.recording()["alignment"], "timestamps");
}

/// The last two images of camera 2 come late by a period, and the damaged number
/// of the last one says that this is the next pulse.
#[test]
fn a_frame_number_without_a_reason_is_no_evidence() {
    let mut late = Camera::new(2, 0..9);
    late.frames[7].late_ns = 5_050_000;
    late.frames[8].late_ns = 5_000_000;
    late.frames[8].id_error = 1;
    let mut recording = Recording::new(vec![Camera::new(1, 1..10), late]);
    // A real loss of another camera explains nothing.
    for (is_lost, reason) in [
        (false, "frame identifier sequence"),
        (true, "a jump in the frame numbers"),
    ] {
        recording.cameras[0].frames[4].is_lost = is_lost;
        let (_directory, browser) = written(&recording);
        let described = browser.recording();
        assert_eq!(described["valid"], !is_lost);
        let error = described["timestamps"]["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
    }
}

/// One changed bit makes camera 2 seem almost a whole period late.
/// It says that a frame is missing before the second one, not before the last.
#[test]
fn an_earlier_loss_cannot_explain_a_later_jump() {
    let mut recording = Recording::new(vec![Camera::new(1, 1..11), Camera::new(2, 0..10)]);
    let frames = &mut recording.cameras[1].frames;
    (frames[0].is_lost, frames[0].has_no_id) = (true, true);
    (frames[8].late_ns, frames[9].late_ns) = (5_050_000, 5_000_000);
    frames[9].id_error = 1;
    let (_directory, browser) = written(&recording);
    let id = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let shown = browser.frame(&id, 9, "timestamps");
    let wrong = recording.cameras[1].samples(0, 9);
    let is_shown = |picture: Picture| picture.samples == wrong;
    let problem = shown.map(|shown| shown.picture(1).is_ok_and(is_shown));
    assert_ne!(problem, Ok(true));
}

#[test]
fn an_exposure_time_that_something_else_contradicts_is_no_evidence() {
    let mut recording = Recording::simple(0);
    for camera in &mut recording.cameras {
        camera.exposure_us = 4900.0;
    }
    recording.cameras[1].stored_exposure_us = Some(19.140625);
    for (configured, reason) in [
        (
            true,
            "exposure_time_us contradicts the applied configuration",
        ),
        (false, "exposure_time_us contradicts the session log"),
    ] {
        recording.configured = configured;
        let (_directory, browser) = written(&recording);
        let described = browser.recording();
        assert_eq!(described["alignment"], json!(null));
        let error = described["timestamps"]["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
        let id = described["recording_id"].as_str().unwrap();
        assert!(browser.frame(id, 1, "timestamps").is_err());
        let both = "0 1 2 3 4 5 6 7 8 9";
        assert_eq!(shown(&browser, &recording, "recorded"), [both, both]);
    }
}
