//! Which settings fit the cameras, and what an attempt with them means.

use cam_recorder_config::{AppliedSession, CameraReadback, Readback, RequestedSession};
use cam_recorder_model::{
    CameraName::{self, *},
    Orientation, PixelFormat, ReadoutRegion,
};
use cam_recorder_session_file::SessionFile;
use cam_recorder_tuning::{
    CameraField, CameraOutcome, CameraSpeed, Conflict, Field, NoReport, Problem, Suggestion,
    SuggestionKind, Trial, changes, check_draft, check_exposure, check_rate, from_upright, judge,
    nearest_region, smaller_region, to_upright,
};
use proptest::prelude::*;

use crate::support::*;

fn region(x: u64, y: u64, width: u64, height: u64) -> ReadoutRegion {
    ReadoutRegion::new(x, y, width, height).unwrap()
}

/// The fields that are refused, with the kind of problem.
fn refused(
    change: impl FnOnce(&mut cam_recorder_config::TunedValues),
) -> Vec<(String, &'static str)> {
    let errors = check_draft(&applied(&session()), &changed(change), &limits()).unwrap_err();
    errors
        .into_iter()
        .map(|error| {
            assert!(!error.to_string().is_empty());
            let kind = match error.problem {
                Problem::Rule(_) => "rule",
                Problem::OutOfRange { .. } => "range",
                Problem::OffStep { .. } => "step",
                Problem::BeyondSensor { .. } => "sensor",
                Problem::UnsupportedFormat(_) => "format",
                other => panic!("{other:?}"),
            };
            (error.field, kind)
        })
        .collect()
}

#[test]
fn every_field_that_the_cameras_cannot_have_is_named() {
    let found = refused(|values| {
        values.frame_rate_hz = 20_000.0;
        values.post_trigger_frames = 0.0;
        values.pixel_format = PixelFormat::Mono10;
        camera(values, Camera1).gain_db = -1.0;
        camera(values, Camera2).exposure_time_us = 5.0;
        camera(values, Camera2).readout_region = [8.0, 32.0, 800.0, 602.0];
        camera(values, Camera4).black_level = 64.0;
        camera(values, Camera4).readout_region = [1664.0, 32.0, 800.0, 600.0];
    });
    let found: Vec<(&str, &str)> = found
        .iter()
        .map(|(field, kind)| (&**field, *kind))
        .collect();
    // The gain breaks the rule and the range, but one reason is enough.
    assert_eq!(
        found,
        [
            ("recording.post_trigger_frames", "rule"),
            ("camera1.gain_db", "rule"),
            ("hardware.frame_rate_hz", "range"),
            ("camera2.exposure_time_us", "range"),
            ("camera4.black_level", "range"),
            ("camera2.roi.x", "step"),
            ("camera2.roi.height", "step"),
            ("camera4.roi.width", "sensor"),
            ("camera.pixel_format", "format"),
        ]
    );
}

#[test]
fn a_fraction_of_a_pixel_is_named_once() {
    let found = refused(|values| {
        camera(values, Camera2).readout_region = [8.5, 32.0, 800.0, 600.0];
    });
    assert_eq!(found, [("camera2.roi".to_owned(), "rule")]);
}

#[test]
fn values_in_effect_are_never_refused() {
    let mut limits = limits();
    let ranges = limits.cameras.get_mut(&Camera1).unwrap();
    ranges.gain_db = range(0.0, 5.0, None);
    ranges.offset_x = range(0.0, 2000.0, Some(64.0));
    let applied = applied(&session());
    let mut values = applied.tuned_values();
    camera(&mut values, Camera1).gamma = 0.5;
    check_draft(&applied, &values, &limits).unwrap();
    camera(&mut values, Camera1).gain_db = 5.5;
    assert!(check_draft(&applied, &values, &limits).is_err());
}

#[test]
fn an_apply_changes_only_what_the_operator_changed() {
    let applied = applied(&session());
    let values = changed(|values| {
        values.frame_rate_hz = 50.0;
        camera(values, Camera4).readout_region = [0.0, 0.0, 640.0, 480.0];
        camera(values, Camera2).orientation_degrees = 180.0;
    });
    let draft = check_draft(&applied, &values, &limits()).unwrap();
    let changed: Vec<Field> = changes(&applied, &draft).into_iter().collect();
    assert_eq!(
        changed,
        [
            Field::FrameRate,
            Field::Camera(Camera2, CameraField::Orientation),
            Field::Camera(Camera4, CameraField::ReadoutRegion),
        ]
    );
    assert_eq!("camera4.roi".parse(), Ok(changed[2]));
    assert!("camera4.hardware_id".parse::<Field>().is_err());
}

#[test]
fn a_rate_that_decides_about_a_timing_limit_is_a_change_in_both_directions() {
    // A pulse of 10000 us fits only into the period of the slower rate.
    let fast = session_with_pulse(10_000.0);
    let mut values = fast.tuned_values();
    values.frame_rate_hz = 99.999_999_95;
    let slow = fast.with_tuned_values(&values).unwrap();
    assert_eq!(slow.settings().timing_errors(), []);
    assert_eq!(fast.settings().timing_errors().len(), 1);
    let expected = [Field::FrameRate].into();
    assert_eq!(changes(&slow, &fast), expected);
    assert_eq!(changes(&fast, &slow), expected);
}

proptest! {
    /// The file is written exactly if a page shows a change.
    #[test]
    fn a_save_and_a_draft_agree_about_changes(
        rate in prop_oneof![1.0..900.0_f64, (1..900_u32).prop_map(f64::from)],
        noise in prop_oneof![
            -0.99e-9..0.99e-9_f64,
            Just(1e-9),
            Just(-1e-9),
            -1e-15..1e-15_f64,
            1.01e-9..2e-9_f64,
        ],
        which_period in any::<[bool; 2]>(),
        near in proptest::array::uniform2(0..4_u8),
        gain_db in prop_oneof![4 => Just(0.0), 1 => Just(2.0)],
    ) {
        let other_rate = rate * (1.0 + noise);
        let time = |at: usize| {
            let period = 1e6 / if which_period[at] { rate } else { other_rate };
            match near[at] {
                0 => period,
                1 => period.next_down(),
                2 => period.next_up(),
                _ => period / 2.0,
            }
        };
        let text = |rate: f64, gain_db: f64| {
            format!(
                "schema_version = 2\n[hardware]\nboard_serial = \"b\"\n\
                 frame_rate_hz = {rate:?}\npulse_width_us = {:?}\n\
                 [recording]\ndirectory = \"/srv/data\"\n\
                 pre_trigger_frames = 3\npost_trigger_frames = 7\n\
                 [camera]\nroi = [0, 0, 128, 64]\n\
                 [camera1]\nhardware_id = \"cam-1\"\nexposure_time_us = {:?}\n\
                 gain_db = {gain_db:?}\n\
                 [camera2]\nhardware_id = \"cam-2\"\ngain_db = {gain_db:?}\n",
                time(0),
                time(1),
            )
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        for (rate, other_rate) in [(rate, other_rate), (other_rate, rate)] {
            let old = text(rate, 0.0);
            std::fs::write(&path, &old).unwrap();
            let file = SessionFile::read(&path).unwrap();
            let applied = with_exact_readback(file.session(), other_rate, gain_db);
            let is_same = changes(file.session(), &applied).is_empty();
            prop_assert_eq!(changes(&applied, file.session()).is_empty(), is_same);
            prop_assert_eq!(file.has(&applied), is_same);
            prop_assert!(!is_same || (noise.abs() < 1.001e-9 && gain_db == 0.0));

            let saved = file.save(&applied, std::time::SystemTime::now()).unwrap().file;
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap() == old, is_same);
            prop_assert!(saved.has(&applied));
            prop_assert!(changes(saved.session(), &applied).is_empty());
        }
    }
}

/// What a session has if the hardware takes this rate and this gain as they are.
fn with_exact_readback(session: &RequestedSession, rate: f64, gain_db: f64) -> AppliedSession {
    let settings = session.settings();
    let cameras = settings.cameras.values().map(|camera| {
        let mut own = camera.settings.clone();
        own.gain_db = gain_db;
        let readback = CameraReadback {
            pixel_format: settings.pixel_format,
            settings: own,
        };
        (camera.hardware_id.clone(), readback)
    });
    let readback = Readback {
        frame_rate_hz: rate,
        pulse_width_us: settings.hardware.pulse_width_us,
        cameras: cameras.collect(),
    };
    session.applied(&readback).unwrap()
}

fn exposure_conflict(rate: f64, exposures: [f64; 3]) -> Option<Conflict> {
    conflict_with_pulse(12.0, rate, exposures)
}

fn conflict_with_pulse(pulse_us: f64, rate: f64, exposures: [f64; 3]) -> Option<Conflict> {
    let values = changed(|values| {
        values.frame_rate_hz = rate;
        for (camera, exposure) in values.cameras.values_mut().zip(exposures) {
            camera.exposure_time_us = exposure;
        }
    });
    let session = session_with_pulse(pulse_us);
    let draft = session.with_tuned_values(&values).unwrap();
    check_exposure(draft.settings(), &limits()).err()
}

#[test]
fn an_exposure_with_its_margin_has_to_fit_into_a_period() {
    // A period of 10000 us divided by 1.005 leaves 9950.2 us.
    assert_eq!(exposure_conflict(100.0, [9950.0, 6.0, 9950.0]), None);
    let conflict = exposure_conflict(100.0, [9951.0, 6.0, 12_000.0]).unwrap();
    let fields: Vec<&str> = conflict.errors.iter().map(|error| &*error.field).collect();
    assert_eq!(
        fields,
        ["camera1.exposure_time_us", "camera4.exposure_time_us"]
    );
    // A camera needs 263 us after the exposure: 1 / (12263 us * 1.005) = 81.141 Hz
    assert_eq!(
        conflict.suggestions,
        [
            Suggestion::LowerRate(81.14),
            Suggestion::ShorterExposure(by_camera([(Camera1, 9687.0), (Camera4, 9687.0)])),
        ]
    );
    assert_eq!(exposure_conflict(81.14, [9951.0, 6.0, 12_000.0]), None);
}

#[test]
fn a_trigger_pulse_that_is_too_long_is_named_and_needs_a_lower_rate() {
    let fields = |conflict: &Conflict| -> Vec<String> {
        let errors = conflict.errors.iter();
        errors.map(|error| error.field.clone()).collect()
    };
    // At 240 Hz a period is 4166.7 us long.
    let conflict = conflict_with_pulse(6000.0, 240.0, [4500.0, 6.0, 6.0]).unwrap();
    assert_eq!(
        fields(&conflict),
        ["camera1.exposure_time_us", "hardware.frame_rate_hz"]
    );
    let text = conflict.errors[1].to_string();
    assert!(text.contains("pulse_width_us"), "{text}");
    // No exposure helps: 1 / (6000 us * 1.005) = 165.837 Hz
    assert_eq!(conflict.suggestions, [Suggestion::LowerRate(165.83)]);
    let better = conflict_with_pulse(6000.0, 165.83, [4500.0, 6.0, 6.0]);
    assert_eq!(better, None);

    // The pulse alone.
    let conflict = conflict_with_pulse(6000.0, 240.0, [6.0; 3]).unwrap();
    assert_eq!(fields(&conflict), ["hardware.frame_rate_hz"]);
    assert_eq!(conflict.suggestions, [Suggestion::LowerRate(165.83)]);
    // An exposure that fits now also needs its time at the lower rate:
    // 1 / (4263 us * 1.005) = 233.408 Hz
    let conflict = conflict_with_pulse(4170.0, 240.0, [4000.0, 6.0, 6.0]).unwrap();
    assert_eq!(fields(&conflict), ["hardware.frame_rate_hz"]);
    assert_eq!(conflict.suggestions, [Suggestion::LowerRate(233.4)]);

    // A pulse that fits is no reason for anything.
    let conflict = conflict_with_pulse(4000.0, 240.0, [4500.0, 6.0, 6.0]).unwrap();
    assert_eq!(fields(&conflict), ["camera1.exposure_time_us"]);
    assert_eq!(conflict.suggestions.len(), 2);
}

/// Applies the settings to cameras that behave like the measured ones.
fn rate_conflict(values: &cam_recorder_config::TunedValues) -> Option<Conflict> {
    let requested = session().with_tuned_values(values).unwrap();
    conflict_after(&requested, &trial(&requested))
}

fn conflict_after(requested: &RequestedSession, trial: &Trial) -> Option<Conflict> {
    judge(requested, trial, &limits()).err().map(|rejected| {
        assert_eq!(rejected.problems, [""; 0]);
        rejected.conflict
    })
}

#[test]
fn a_long_readout_can_be_avoided_with_a_lower_rate_or_a_smaller_region() {
    let values = changed(|values| {
        values.frame_rate_hz = 300.0;
        camera(values, Camera2).readout_region = [0.0, 0.0, 2448.0, 2048.0];
    });
    let conflict = rate_conflict(&values).unwrap();
    assert_eq!(conflict.errors.len(), 1);
    // The readout takes 4679.5 us: 213.70 Hz without and 212.63 Hz with the margin.
    let highest = conflict.highest_rate_hz.unwrap();
    assert!((212.6..212.7).contains(&highest), "{highest}");
    let [Suggestion::LowerRate(_), Suggestion::SmallerRegion(regions)] =
        conflict.suggestions.as_slice()
    else {
        panic!("{conflict:?}");
    };
    // The conservative crop removes four more rows than the estimate alone.
    assert_eq!(regions[&Camera2].height(), 1368);
}

#[test]
fn a_long_exposure_can_be_avoided_with_a_lower_rate_or_a_shorter_one() {
    let values = changed(|values| {
        values.frame_rate_hz = 300.0;
        camera(values, Camera1).exposure_time_us = 3200.0;
        camera(values, Camera4).exposure_time_us = 3300.0;
    });
    let conflict = rate_conflict(&values).unwrap();
    assert_eq!(conflict.errors.len(), 2);
    // The period without its margin is 3316.7 us, and the camera needs 263 us more
    // than the exposure.
    let shorter = by_camera([(Camera1, 3053.5), (Camera4, 3053.5)]);
    assert_eq!(
        conflict.suggestions[1..],
        [Suggestion::ShorterExposure(shorter)]
    );
}

#[test]
fn rounding_to_a_step_must_not_suggest_the_rate_that_just_failed() {
    let session = session();
    let mut limits = limits();
    limits.frame_rate_hz.step = Some(1.0);
    let fast = speed(&session.settings().cameras[&Camera1].settings);
    let speeds = by_camera([(Camera1, fast), (Camera2, fast), (Camera4, fast)]);
    // The limit is within the rounding allowance of the 100 Hz step.
    let board_hz = 100.0_f64.next_down();
    let conflict = check_rate(session.settings(), &speeds, Some(board_hz), &limits).unwrap_err();
    assert_eq!(conflict.highest_rate_hz, Some(board_hz));
    assert!(conflict.suggestions.is_empty(), "{conflict:?}");
}

#[test]
fn a_slow_connection_is_no_reason_for_a_shorter_exposure() {
    let session = session();
    let fast = CameraSpeed {
        sensor_hz: 500.0,
        link_hz: 500.0,
        readout_us: 1000.0,
    };
    let slow = CameraSpeed {
        link_hz: 90.0,
        ..fast
    };
    let speeds = by_camera([(Camera1, fast), (Camera2, slow), (Camera4, fast)]);
    let check = |speeds, board_hz| check_rate(session.settings(), &speeds, board_hz, &limits());
    let conflict_of_slow = check(speeds.clone(), None).unwrap_err();
    let conflict = &conflict_of_slow;
    let kinds: Vec<_> = conflict.suggestions.iter().map(Suggestion::kind).collect();
    assert_eq!(
        kinds,
        [SuggestionKind::LowerRate, SuggestionKind::SmallerRegion]
    );

    // A camera can count its connection in both rates.
    let slow = CameraSpeed {
        sensor_hz: 90.0,
        ..slow
    };
    let slow = by_camera([(Camera1, fast), (Camera2, slow), (Camera4, fast)]);
    let conflict = check(slow, None).unwrap_err();
    let kinds: Vec<_> = conflict.suggestions.iter().map(Suggestion::kind).collect();
    assert_eq!(
        kinds,
        [SuggestionKind::LowerRate, SuggestionKind::SmallerRegion]
    );

    // Nothing but the rate is suggested if all cameras together are too much.
    let all_fast = by_camera([(Camera1, fast), (Camera2, fast), (Camera4, fast)]);
    check(all_fast.clone(), Some(100.0)).unwrap();
    let conflict = check(all_fast, Some(99.999)).unwrap_err();
    assert_eq!(conflict.suggestions, [Suggestion::LowerRate(99.99)]);

    // Nor if the board does not know what it can pass on.
    let all_fast = by_camera([(Camera1, fast), (Camera2, fast), (Camera4, fast)]);
    check(all_fast, Some(f64::NAN)).unwrap();
    let unknown = check(speeds.clone(), Some(f64::NAN)).unwrap_err();
    assert_eq!(unknown, conflict_of_slow);

    // Without an answer of a camera nothing is known.
    for unknown in [0.0, f64::NAN, f64::INFINITY] {
        let mut speeds = speeds.clone();
        speeds.get_mut(&Camera2).unwrap().link_hz = unknown;
        let conflict = check(speeds, None).unwrap_err();
        assert_eq!(conflict.errors[0].problem, Problem::UnknownRate);
        assert_eq!(
            (conflict.highest_rate_hz, conflict.suggestions),
            (None, vec![])
        );
    }
    let conflict = check(by_camera([(Camera1, fast), (Camera4, fast)]), None).unwrap_err();
    assert_eq!(conflict.errors[0].field, "camera2");
}

#[test]
fn a_smaller_region_is_not_suggested_if_the_exposure_is_too_long_as_well() {
    // On another camera or on the same one.
    for long_exposure in [Camera2, Camera1] {
        let values = changed(|values| {
            values.frame_rate_hz = 300.0;
            camera(values, Camera1).readout_region = [0.0, 0.0, 2448.0, 2048.0];
            camera(values, long_exposure).exposure_time_us = 3200.0;
        });
        let conflict = rate_conflict(&values).unwrap();
        let kinds: Vec<_> = conflict.suggestions.iter().map(Suggestion::kind).collect();
        assert_eq!(kinds, [SuggestionKind::LowerRate]);
    }
}

/// Lets the connection of a camera need this time for an image. The camera counts it in
/// both rates.
fn slow_down(trial: &mut Trial, name: CameraName, link_us: f64) {
    let speed = &mut report(trial, name).speed;
    speed.link_hz = speed.link_hz.min(1e6 / link_us);
    speed.sensor_hz = speed.link_hz;
}

#[test]
fn every_exposure_that_is_too_long_has_a_shorter_one() {
    // The period that follows from the reported rate can have another last digit.
    for exposure_us in 3054..=3316 {
        let values = changed(|values| {
            values.frame_rate_hz = 300.0;
            camera(values, Camera1).exposure_time_us = f64::from(exposure_us);
        });
        let conflict = rate_conflict(&values).unwrap();
        let shorter = Suggestion::ShorterExposure(by_camera([(Camera1, 3053.5)]));
        assert_eq!(conflict.suggestions[1..], [shorter], "{exposure_us} us");
    }
}

#[test]
fn a_connection_that_is_a_little_slower_than_the_exposure_is_the_reason() {
    let values = changed(|values| {
        values.frame_rate_hz = 300.0;
        camera(values, Camera1).exposure_time_us = 3100.0;
    });
    let requested = session().with_tuned_values(&values).unwrap();
    let kinds = |link_us| {
        let mut trial = trial(&requested);
        slow_down(&mut trial, Camera1, link_us);
        let conflict = conflict_after(&requested, &trial).unwrap();
        let kinds = conflict.suggestions.iter().map(Suggestion::kind);
        kinds.collect::<Vec<_>>()
    };
    let (rate, exposure) = (SuggestionKind::LowerRate, SuggestionKind::ShorterExposure);
    // The camera needs 3363 us for its exposure, and a period has 3316.7 us.
    assert_eq!(kinds(3363.0), [rate, exposure]);
    // A shorter exposure would change nothing here, and a smaller region is not enough.
    assert_eq!(kinds(3364.0), [rate]);
}

#[test]
fn a_shorter_exposure_can_reveal_a_limit_hidden_in_both_rates() {
    // At 300 Hz there are 3316.7 us available. The exposure needs 3363 us.
    let mut values = changed(|values| {
        values.frame_rate_hz = 300.0;
        camera(values, Camera1).exposure_time_us = 3100.0;
    });
    let requested = session().with_tuned_values(&values).unwrap();
    let mut first = trial(&requested);
    let initial = report(&mut first, Camera1).speed;
    slow_down(&mut first, Camera1, 3330.0);
    assert_eq!(report(&mut first, Camera1).speed, initial);
    let conflict = conflict_after(&requested, &first).unwrap();
    let Suggestion::ShorterExposure(shorter) = &conflict.suggestions[1] else {
        panic!("{conflict:?}");
    };
    camera(&mut values, Camera1).exposure_time_us = shorter[&Camera1];
    let revised = session().with_tuned_values(&values).unwrap();
    let mut second = trial(&revised);
    assert_eq!(conflict_after(&revised, &second), None);
    // Only the second Apply can see the connection costs 3330 us.
    slow_down(&mut second, Camera1, 3330.0);
    let conflict = conflict_after(&revised, &second).unwrap();
    assert_eq!(conflict.errors.len(), 1);
    assert!(matches!(
        conflict.errors[0].problem,
        Problem::CameraTooSlow {
            camera: Camera1,
            ..
        }
    ));
    let kinds: Vec<_> = conflict.suggestions.iter().map(Suggestion::kind).collect();
    assert_eq!(
        kinds,
        [SuggestionKind::LowerRate, SuggestionKind::SmallerRegion]
    );
}

#[test]
fn a_separate_transfer_limit_can_rule_out_a_shorter_exposure() {
    let values = changed(|values| {
        values.frame_rate_hz = 300.0;
        camera(values, Camera1).exposure_time_us = 3100.0;
    });
    let requested = session().with_tuned_values(&values).unwrap();
    let mut trial = trial(&requested);
    // Both connections are faster than the 3363 us exposure cycle. Only
    // the second fits the available 3316.7 us on its own.
    for (link_us, helps) in [(3330.0, false), (3310.0, true)] {
        report(&mut trial, Camera1).speed.link_hz = 1e6 / link_us;
        let conflict = conflict_after(&requested, &trial).unwrap();
        let mut expected = vec![SuggestionKind::LowerRate];
        if helps {
            expected.push(SuggestionKind::ShorterExposure);
        }
        let kinds: Vec<_> = conflict.suggestions.iter().map(Suggestion::kind).collect();
        assert_eq!(kinds, expected, "{link_us} us");
    }
}

proptest! {
    #[test]
    fn every_suggestion_is_enough(
        rate in 20.0..900.0_f64,
        pulse_us in 1.0..8_000.0_f64,
        link_us_per_row in 0.0..4.0_f64,
        exposures in proptest::array::uniform3(6.0..20_000.0_f64),
        heights in proptest::array::uniform3(2..512_u16),
    ) {
        let values = changed(|values| {
            values.frame_rate_hz = rate;
            for ((camera, exposure), height) in
                values.cameras.values_mut().zip(exposures).zip(heights)
            {
                camera.exposure_time_us = exposure;
                camera.readout_region = [0.0, 0.0, 2448.0, f64::from(height) * 4.0];
            }
        });
        let started = session_with_pulse(pulse_us);
        let conflict_of = |values: &cam_recorder_config::TunedValues| {
            let draft = started.with_tuned_values(values).unwrap();
            if let Err(conflict) = check_exposure(draft.settings(), &limits()) {
                return Some((true, conflict));
            }
            let mut trial = trial(&draft);
            for (name, camera) in &draft.settings().cameras {
                let rows = camera.settings.readout_region.height() as f64;
                slow_down(&mut trial, *name, rows * link_us_per_row);
            }
            conflict_after(&draft, &trial).map(|conflict| (false, conflict))
        };
        if let Some((before_the_trial, conflict)) = conflict_of(&values) {
            prop_assert!(!conflict.suggestions.is_empty());
            for suggestion in conflict.suggestions {
                let mut better = values.clone();
                match &suggestion {
                    Suggestion::LowerRate(rate) => better.frame_rate_hz = *rate,
                    Suggestion::ShorterExposure(exposures) => for (name, exposure) in exposures {
                        camera(&mut better, *name).exposure_time_us = *exposure;
                    },
                    Suggestion::SmallerRegion(regions) => for (name, region) in regions {
                        camera(&mut better, *name).readout_region =
                            region.to_array().map(|pixels| pixels as f64);
                    },
                }
                check_draft(&applied(&started), &better, &limits()).unwrap();
                let left = conflict_of(&better);
                // Before a trial the readout and connection are unknown.
                prop_assert!(!matches!(left, Some((true, _))), "{:?} leaves {:?}", suggestion, left);
                if before_the_trial {
                    continue;
                }
                if let Suggestion::ShorterExposure(shortened) = &suggestion {
                    // With no transfer limit the suggestion must work on its own.
                    let revised = started.with_tuned_values(&better).unwrap();
                    prop_assert_eq!(conflict_after(&revised, &trial(&revised)), None);

                    // With the original link, refuse exactly the cameras whose
                    // exposure hid a transfer that cannot fit. Allow 0.01 us
                    // for the camera's rounding of the reported period.
                    let original = started.with_tuned_values(&values).unwrap();
                    let first = trial(&original);
                    let available_us = 1e6 / rate / (1.0 + limits().rate_margin);
                    let mut hidden = Vec::new();
                    for (name, report) in first.cameras {
                        let settings = report.unwrap().readback.settings;
                        let link_us = settings.readout_region.height() as f64 * link_us_per_row;
                        if link_us > available_us {
                            prop_assert!(shortened.contains_key(&name));
                            prop_assert!(link_us <= settings.exposure_time_us + 263.0 + 0.01);
                            hidden.push(name);
                        }
                    }
                    let errors = left.map(|(_, conflict)| conflict.errors).unwrap_or_default();
                    prop_assert_eq!(errors.len(), hidden.len());
                    for (error, name) in errors.into_iter().zip(hidden) {
                        prop_assert!(
                            matches!(error.problem, Problem::CameraTooSlow { camera, .. } if camera == name),
                            "expected a slow link on {:?}, got {:?}", name, error
                        );
                    }
                } else {
                    prop_assert!(left.is_none(), "{:?} leaves {:?}", suggestion, left);
                }
            }
        }
    }
}

#[test]
fn a_reported_value_has_to_be_the_requested_one() {
    let requested = session();
    let outcome = |change: &dyn Fn(&mut cam_recorder_tuning::Trial)| {
        let mut trial = trial(&requested);
        change(&mut trial);
        judge(&requested, &trial, &limits())
    };
    let rounded = outcome(&|trial| {
        report(trial, Camera2).readback.settings.exposure_time_us = 2999.5;
        report(trial, Camera2).readback.settings.gain_db = 0.0;
    });
    assert_eq!(
        rounded.unwrap().tuned_values().cameras[&Camera2].exposure_time_us,
        2999.5
    );

    let differs = |change: &dyn Fn(&mut cam_recorder_config::CameraReadback)| {
        let rejected = outcome(&|trial| change(&mut report(trial, Camera2).readback)).unwrap_err();
        assert_eq!(rejected.cameras[&Camera1], CameraOutcome::Confirmed);
        match &rejected.cameras[&Camera2] {
            CameraOutcome::Differs(errors) => errors[0].field.clone(),
            other => panic!("{other:?}"),
        }
    };
    let field = differs(&|back| back.settings.readout_region = region(16, 32, 784, 600));
    assert_eq!(field, "camera2.roi");
    assert_eq!(differs(&|back| back.settings.gamma = 1.1), "camera2.gamma");
    assert_eq!(
        differs(&|back| back.settings.gamma = f64::NAN),
        "camera2.gamma"
    );
    assert_eq!(
        differs(&|back| back.settings.reverse_vertical = true),
        "camera2.reverse_vertical"
    );
    let field = differs(&|back| back.pixel_format = PixelFormat::Mono12);
    assert_eq!(field, "camera.pixel_format");

    let swapped = outcome(&|trial| report(trial, Camera2).hardware_id = "cam-back".into());
    let swapped = swapped.unwrap_err();
    assert!(matches!(
        swapped.cameras[&Camera2],
        CameraOutcome::Failed(_)
    ));
    for rate in [90.0, 99.0, 99.89, 100.11, f64::NAN] {
        let slower = outcome(&|trial| trial.trigger.as_mut().unwrap().frame_rate_hz = rate);
        let problems = slower.unwrap_err().problems;
        assert!(
            problems[0].contains("hardware.frame_rate_hz"),
            "{problems:?}"
        );
    }
    let pulse = |width| outcome(&|trial| trial.trigger.as_mut().unwrap().pulse_width_us = width);
    for width in [0.5, 11.9, 12.1, 500.0, 9999.0, 1e6, f64::NAN] {
        let problems = pulse(width).unwrap_err().problems;
        assert!(
            problems[0].contains("hardware.pulse_width_us"),
            "{problems:?}"
        );
    }
    // The board has steps of 0.0032 us.
    assert_eq!(
        pulse(12.0032).unwrap().settings().hardware.pulse_width_us,
        12.0032
    );
    let silent = outcome(&|trial| trial.trigger = Err("no answer".into()));
    assert!(silent.unwrap_err().problems[0].contains("no answer"));
}

#[test]
fn only_the_reports_of_the_requested_cameras_count() {
    let requested = session();
    // The same camera a second time, or one that the session does not know.
    for hardware_id in ["cam-left", "cam-top"] {
        let mut trial = trial(&requested);
        let mut extra = report(&mut trial, Camera1).clone();
        extra.hardware_id = hardware_id.into();
        extra.readback.settings.gain_db = 19.0;
        trial.cameras.insert(Camera3, Ok(extra));
        let rejected = judge(&requested, &trial, &limits()).unwrap_err();
        assert_eq!(
            rejected.to_string(),
            "there is a report of camera3, which the session does not have"
        );
    }
    // A camera under the names of two others.
    let mut trial = trial(&requested);
    let twice = report(&mut trial, Camera1).clone();
    *report(&mut trial, Camera2) = twice;
    let rejected = judge(&requested, &trial, &limits()).unwrap_err();
    let outcome = &rejected.cameras[&Camera2];
    assert!(matches!(outcome, CameraOutcome::Failed(_)), "{outcome:?}");
}

#[test]
fn a_camera_without_a_report_may_have_been_set() {
    let requested = session();
    let unknown = Trial::unknown("the connection broke");
    let mut one_not_set = unknown.clone();
    let not_set = Err(NoReport::NotSet);
    one_not_set.cameras.insert(Camera4, not_set);
    let text = |trial| judge(&requested, trial, &limits()).unwrap_err().to_string();
    let not_known = |name| format!("it is not known which settings {name} has; ");
    let of_two = not_known("camera1") + &not_known("camera2");
    let trigger = "the frame trigger: the connection broke";
    assert_eq!(
        text(&unknown),
        of_two.clone() + &not_known("camera4") + trigger
    );
    assert_eq!(
        text(&one_not_set),
        of_two + "camera4 was not set; " + trigger
    );
}

#[test]
fn a_shorter_exposure_is_shorter_than_the_requested_one_although_it_was_rounded_up() {
    let values = changed(|values| {
        values.frame_rate_hz = 300.0;
        camera(values, Camera1).exposure_time_us = 3054.6;
    });
    let requested = session().with_tuned_values(&values).unwrap();
    let mut limits = limits();
    for ranges in limits.cameras.values_mut() {
        ranges.exposure_time_us.step = None;
    }
    let mut trial = trial(&requested);
    let report = report(&mut trial, Camera1);
    // A period has 3316.7 us.
    report.readback.settings.exposure_time_us = 3055.5;
    let hz = 1e6 / 3317.0;
    (report.speed.sensor_hz, report.speed.link_hz) = (hz, hz);
    let conflict = judge(&requested, &trial, &limits).unwrap_err().conflict;
    // It has to be at least 0.3 us shorter, so 3055 us without the rounding.
    let shorter = Suggestion::ShorterExposure(by_camera([(Camera1, 3054.0)]));
    assert_eq!(conflict.suggestions[1..], [shorter]);
}

#[test]
fn values_are_compared_with_the_rounding_of_real_cameras() {
    type Setting = fn(&mut cam_recorder_config::CameraSettings) -> &mut f64;
    let exposure: Setting = |settings| &mut settings.exposure_time_us;
    let gain: Setting = |settings| &mut settings.gain_db;
    let black: Setting = |settings| &mut settings.black_level;
    let gamma: Setting = |settings| &mut settings.gamma;
    let mut without_steps = limits();
    for ranges in without_steps.cameras.values_mut() {
        ranges.exposure_time_us.step = None;
    }
    for (setting, wanted, reported, limits, confirmed) in [
        // Measured with real cameras, which name no steps.
        (exposure, 50.5, 51.0, &without_steps, true),
        (exposure, 1234.567, 1235.0, &without_steps, true),
        (gain, 0.1, 0.100_016_886, &without_steps, true),
        (gain, 5.0, 4.999_976_194, &without_steps, true),
        (black, 0.1, 0.125, &without_steps, true),
        (black, 2.3, 2.25, &without_steps, true),
        (gamma, 0.45, 0.449_996_948, &without_steps, true),
        // More than rounding.
        (exposure, 3002.0, 3000.0, &without_steps, false),
        (gain, 6.01, 6.0, &without_steps, false),
        (black, 0.1, 0.0, &without_steps, false),
        (gamma, 1.001, 1.0, &without_steps, false),
        // A step that a camera names is the better limit.
        (exposure, 3000.4, 3000.0, &limits(), true),
        (exposure, 3000.6, 3000.0, &limits(), false),
    ] {
        let mut requested = session().tuned_values();
        let camera = camera(&mut requested, Camera2);
        for (target, field) in [
            (&mut camera.exposure_time_us, exposure),
            (&mut camera.gain_db, gain),
            (&mut camera.black_level, black),
            (&mut camera.gamma, gamma),
        ] {
            if std::ptr::fn_addr_eq(field, setting) {
                *target = wanted;
            }
        }
        let requested = session().with_tuned_values(&requested).unwrap();
        let mut trial = trial(&requested);
        *setting(&mut report(&mut trial, Camera2).readback.settings) = reported;
        let judged = judge(&requested, &trial, limits);
        assert_eq!(
            judged.is_ok(),
            confirmed,
            "{wanted} and {reported}: {judged:?}"
        );
    }
}

#[test]
fn the_timing_is_checked_with_the_values_that_were_read_back() {
    // A period of 10000 us divided by 1.005 leaves 9950.2 us.
    let values = changed(|values| camera(values, Camera2).exposure_time_us = 9950.0);
    let requested = session().with_tuned_values(&values).unwrap();
    check_exposure(requested.settings(), &limits()).unwrap();
    let mut trial = trial(&requested);
    let readback = report(&mut trial, Camera2);
    readback.readback.settings.exposure_time_us = 9950.5;
    readback.speed.sensor_hz = 500.0;
    readback.speed.link_hz = 500.0;
    let conflict = judge(&requested, &trial, &limits()).unwrap_err().conflict;
    assert_eq!(conflict.errors[0].field, "camera2.exposure_time_us");
}

#[test]
fn a_turned_image_shows_the_region_at_the_right_place() {
    // Sensor of 100 x 60 with a region near its upper left corner.
    let near_corner = region(10, 5, 30, 20);
    for (orientation, upright) in [
        (Orientation::Deg0, region(10, 5, 30, 20)),
        // The upper left corner is on the right after a quarter turn clockwise.
        (Orientation::Deg90, region(35, 10, 20, 30)),
        (Orientation::Deg180, region(60, 35, 30, 20)),
        (Orientation::Deg270, region(5, 60, 20, 30)),
    ] {
        assert_eq!(
            to_upright(near_corner, (100, 60), orientation),
            Some(upright)
        );
        assert_eq!(
            from_upright(upright, (100, 60), orientation),
            Some(near_corner)
        );
        assert_eq!(
            to_upright(region(71, 5, 30, 20), (100, 60), orientation),
            None
        );
    }
}

#[test]
fn a_smaller_region_keeps_its_middle_and_its_proportions() {
    let smaller = |x, y, width, height, rows| {
        smaller_region(region(x, y, width, height), rows, &ranges()).map(ReadoutRegion::to_array)
    };
    assert_eq!(
        smaller(0, 0, 2048, 2048, 1024.0),
        Some([512, 512, 1024, 1024])
    );
    assert_eq!(
        smaller(800, 400, 1600, 800, 401.9),
        Some([1200, 600, 800, 400])
    );
    // Never larger, also without a need.
    assert_eq!(smaller(16, 32, 800, 600, 5000.0), Some([16, 32, 800, 600]));
    // 32 columns are the least that the camera reads.
    assert_eq!(smaller(0, 0, 64, 2048, 1000.0), None);
    assert_eq!(smaller(0, 0, 2048, 2048, -3.0), None);
}

proptest! {
    #[test]
    fn a_drawn_region_moves_to_the_nearest_possible_one(
        drawn in proptest::array::uniform4(-5000.0..5000.0_f64),
        steps in proptest::array::uniform4(proptest::sample::select(&[1.0, 2.0, 4.0, 16.0][..])),
        sensor in (40..2500_u32, 40..2500_u32),
    ) {
        let (width, height) = (f64::from(sensor.0), f64::from(sensor.1));
        let mut ranges = ranges();
        ranges.offset_x = range(0.0, width - 1.0, Some(steps[0]));
        ranges.offset_y = range(0.0, height - 1.0, Some(steps[1]));
        ranges.width = range(32.0, width, Some(steps[2]));
        ranges.height = range(8.0, height, Some(steps[3]));
        let mut limits = limits();
        limits.cameras.insert(Camera2, ranges.clone());
        let found = nearest_region(drawn, &ranges).unwrap();
        let place = |region: ReadoutRegion| region.to_array().map(|pixels| pixels as f64);
        let values = changed(|values| {
            camera(values, CameraName::Camera2).readout_region = place(found);
        });
        // The session file and the camera accept it, so it is inside of the sensor.
        check_draft(&applied(&session()), &values, &limits).unwrap();
        // A region that is possible already does not move.
        prop_assert_eq!(nearest_region(place(found), &ranges), Some(found));
        // Each part is within half a step, unless an edge is in the way.
        let [x, y, w, h] = place(found);
        for (part, drawn, step, low, high) in [
            (w, drawn[2], steps[2], 32.0, width),
            (h, drawn[3], steps[3], 8.0, height),
            (x, drawn[0], steps[0], 0.0, width - w),
            (y, drawn[1], steps[1], 0.0, height - h),
        ] {
            let reachable = drawn.clamp(low, high);
            prop_assert!((part - reachable).abs() < step, "{} for {}", part, drawn);
        }
    }

    #[test]
    fn turning_a_region_can_be_undone(
        sensor in (1..5000_u64, 1..5000_u64),
        parts in proptest::array::uniform4(0.0..1.0_f64),
        quarter in 0..4_usize,
    ) {
        let along = |length: u64, start: f64, size: f64| {
            let start = (length as f64 * start) as u64;
            (start, 1 + ((length - start - 1) as f64 * size) as u64)
        };
        let (x, width) = along(sensor.0, parts[0], parts[1]);
        let (y, height) = along(sensor.1, parts[2], parts[3]);
        let region = region(x, y, width, height);
        let orientation = Orientation::ALL[quarter];
        let upright = to_upright(region, sensor, orientation).unwrap();
        prop_assert_eq!(from_upright(upright, sensor, orientation), Some(region));
    }
}
