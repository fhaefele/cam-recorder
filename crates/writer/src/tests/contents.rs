//! What a stored recording says, read by the reader of recordings.

use std::{num::NonZeroUsize, path::Path, sync::Arc};

use cam_recorder_events::{
    DeviceNanos, RequestSource, SegmentIncomplete, Validity, WriterComplete,
};
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_output::SegmentReservation;
use cam_recorder_recording::{Compression, Playback, Recording, Samples};
use cam_recorder_segments::{Damage, DamageKind, Handoff, Route, TriggerRequest};

use super::rig::{Delivered, Rig, Setup, damage, hardware_id, sample, session_record};
use crate::{CapturedImage, Publication, probe::Production};

pub const ONE: CameraName = CameraName::Camera1;
pub const THREE: CameraName = CameraName::Camera3;

pub fn complete(publication: Publication) -> (WriterComplete, Recording) {
    let Publication::Complete(event) = publication else {
        panic!("{publication:?}");
    };
    let recording = Recording::open(event.path.as_ref()).unwrap();
    (event, recording)
}

pub fn incomplete(publication: Publication) -> (SegmentIncomplete, Recording) {
    let Publication::Incomplete(event) = publication else {
        panic!("{publication:?}");
    };
    let recording = Recording::open(event.path.as_ref()).unwrap();
    (event, recording)
}

fn open(event: &WriterComplete) -> rust_hdf5::H5File {
    let options = rust_hdf5::H5File::options().no_locking();
    options.open(Path::new(&event.path)).unwrap()
}

fn cause(event: &WriterComplete) -> &str {
    match &event.validity {
        Validity::Invalid { cause } => cause,
        Validity::Valid => panic!("the recording is valid"),
    }
}

/// The groups whose images a camera has in the file.
#[track_caller]
pub fn assert_images(
    recording: &Recording,
    camera: CameraName,
    groups: &[u64],
    format: PixelFormat,
) {
    let id = hardware_id(camera);
    let mut cameras = recording.contents().cameras.iter();
    let index = cameras.position(|camera| camera.hardware_id.as_ref() == Some(&id));
    let index = index.unwrap();
    let images = &recording.contents().cameras[index];
    let images = images.stored_images.as_ref().unwrap();
    assert_eq!(images.count, groups.len() as u64);
    let shape = (images.width as usize, images.height as usize);
    for (position, &group) in (0..).zip(groups) {
        let samples = recording.read_image(index, position).unwrap();
        assert_samples(&samples, group, camera, shape, format);
    }
}

/// The image has the width and height of `shape`.
#[track_caller]
pub fn assert_samples(
    samples: &Samples,
    group: u64,
    camera: CameraName,
    (width, height): (usize, usize),
    format: PixelFormat,
) {
    let expected = (0..height)
        .flat_map(|row| (0..width).map(move |column| sample(group, camera, row, column, format)));
    match samples {
        Samples::Eight(samples) => {
            assert!(samples.iter().copied().map(u16::from).eq(expected));
        }
        Samples::Sixteen(samples) => assert!(samples.iter().copied().eq(expected)),
    }
}

/// An invalid segment for which every column of a recording has values.
pub fn damaged(rig: &mut Rig) -> (SegmentReservation, Handoff<CapturedImage>) {
    let mut request = rig.request(RequestSource::Keyboard, "");
    request.route = None;
    rig.refused(request);
    let request = rig.request(RequestSource::FrontGpi0, "GPI 2");
    rig.refused(request);
    rig.arm();
    let reservation = rig.trigger();
    rig.group(|camera| match camera {
        CameraName::Camera1 => Delivered::Untimed(damage(DamageKind::Corrupt), None),
        _ => Delivered::Image,
    });
    rig.groups(rig.setup.post - 1);
    (reservation, rig.selector.hand_over().unwrap())
}

#[test]
fn every_pixel_format_reads_back_as_captured() {
    for format in PixelFormat::ALL {
        let mut rig = Rig::new(Setup::with(format));
        let (event, recording) = complete(rig.store_with(Arc::new(Production)));
        assert_eq!(event.validity, Validity::Valid);
        let image = 24 * 260 * format.bytes_per_sample() as u64;
        assert_eq!(event.uncompressed_bytes, 10 * (image + 16));
        assert_eq!(recording.findings().iter().next(), None);
        assert!(matches!(recording.playback(), Playback::Ready(_)));
        for camera in [ONE, THREE] {
            assert_images(&recording, camera, &[0, 1, 2, 3, 4], format);
        }
        assert_eq!(rig.files().len(), 1);
        assert_eq!(rig.retained(), 0);
    }
}

/// Whoever counts the frames up to this time has to get those before the trigger,
/// also if some were still waiting at the time of the request.
#[test]
fn the_time_of_the_trigger_is_that_of_the_last_frame_before_it() {
    let mut rig = Rig::new(Setup::small());
    rig.queued = 1;
    let (reservation, handoff) = rig.record();
    let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
    let (event, recording) = complete(publication);
    let contents = recording.contents();
    let stored = contents.recording.integer("trigger_timestamp_ns").unwrap();
    let file = open(&event);
    let last = ["Camera_1", "Camera_3"].map(|camera| {
        let times = file.dataset(&format!("/Video/{camera}/timestamp_ns"));
        times.unwrap().read_raw::<i64>().unwrap()[1]
    });
    assert_eq!(stored, i128::from(*last.iter().max().unwrap()));
    let trigger = &contents.trigger.as_ref().unwrap().attributes;
    assert!(trigger.integer("request_detected_ns").unwrap() < stored);
}

#[test]
fn a_single_thread_is_enough() {
    let mut rig = Rig::new(Setup::small());
    rig.threads = NonZeroUsize::MIN;
    let (_, recording) = complete(rig.store_with(Arc::new(Production)));
    assert_images(&recording, THREE, &[0, 1, 2, 3, 4], PixelFormat::Mono8);
}

/// Nothing is lost yet when these are refused.
#[test]
fn a_session_of_which_no_recording_can_be_stored_is_refused() {
    use CameraName::*;
    let refused = |cameras: &[CameraName], (width, height), format, exposure_us| {
        let mut setup = Setup::with(format);
        setup.cameras = cameras.iter().map(|&name| (name, width, height)).collect();
        let error = session_record(&setup.toml(), exposure_us).err();
        error.map_or(String::new(), |error| error.to_string())
    };
    let (two, three) = ([Camera1, Camera2], [Camera1, Camera2, Camera3]);
    let (mono8, mono12) = (PixelFormat::Mono8, PixelFormat::Mono12);
    assert_eq!(refused(&two, (5120, 5120), mono8, 1500.0), "");
    let error = refused(&three, (4096, 3000), mono12, 1500.0);
    assert!(error.contains("73728000 bytes together"), "{error}");
    let error = refused(&two, (5328, 4608), mono12, 1500.0);
    assert!(error.contains("an image of camera1 takes"), "{error}");
    let error = refused(&two, (24, 260), mono8, 9000.0);
    assert!(error.contains("exposure"), "{error}");
}

#[test]
fn a_session_whose_recordings_have_too_many_parts_is_refused() {
    use CameraName::*;
    let refused = |height, frames: u32| {
        let mut setup = Setup::small();
        setup.cameras = [Camera1, Camera2, Camera3, Camera4]
            .map(|camera| (camera, 16, height))
            .into();
        (setup.pre, setup.post) = (1, frames - 1);
        let error = session_record(&setup.toml(), 1500.0).err();
        error.map_or(String::new(), |error| error.to_string())
    };
    // The last chunk of an image counts even if it has only a few rows.
    let error = refused(2564, 100_000);
    assert!(error.contains("4400000 parts"), "{error}");
    assert_eq!(refused(2560, 100_000), "");
    // The limit is 4194304 = 4 * 16 * 65536.
    assert_eq!(refused(4096, 65_536), "");
    assert_ne!(refused(4096, 65_537), "");
}

#[test]
fn a_session_with_a_camera_identity_that_no_recording_can_hold_is_refused() {
    let session = |id: &str| {
        let toml = Setup::small().toml().replace(&hardware_id(THREE), id);
        session_record(&toml, 1500.0)
    };
    // Counted in characters, not in bytes.
    for character in ["A", "Ä"] {
        session(&character.repeat(512)).unwrap();
        let error = session(&character.repeat(513)).unwrap_err().to_string();
        assert!(error.contains("camera3 has 513 characters"), "{error}");
    }
    for id in [r"SYN\u0000", r"\u0000SYN", r"SYN\u0000RED"] {
        let error = session(id).unwrap_err().to_string();
        assert!(error.contains("camera3 contains a zero"), "{error}");
    }
}

/// The reader has a limit for the memory that the list of the losses needs.
#[test]
fn many_long_error_texts_do_not_make_a_recording_unreadable() {
    let mut setup = Setup::small();
    setup.cameras = vec![(ONE, 16, 4), (THREE, 16, 4)];
    setup.post = 3500;
    setup.capacity = 1;
    let mut rig = Rig::new(setup.clone());
    rig.arm();
    let reservation = rig.trigger();
    for _ in 0..setup.post {
        rig.group(|camera| match camera {
            ONE => Delivered::Lost(Damage {
                error_description: Some(",".repeat(600)),
                ..damage(DamageKind::Corrupt)
            }),
            _ => Delivered::Image,
        });
    }
    let (event, recording) = complete(rig.store_ended(reservation));
    assert!(cause(&event).contains("kind=corrupt_frame;"));
    assert_eq!(recording.findings().iter().next(), None);
    let groups: Vec<_> = (0..u64::from(setup.pre + setup.post)).collect();
    assert_images(&recording, THREE, &groups, setup.format);
    assert_images(&recording, ONE, &[0, 1], setup.format);
}

#[test]
fn four_unequal_cameras_keep_their_own_shapes() {
    let mut setup = Setup::with(PixelFormat::Mono12);
    setup.cameras = vec![
        (CameraName::Camera1, 32, 40),
        (CameraName::Camera2, 48, 600),
        (CameraName::Camera3, 16, 256),
        (CameraName::Camera4, 160, 8),
    ];
    setup.level = 0;
    let mut rig = Rig::new(setup.clone());
    rig.arm();
    let reservation = rig.trigger();
    rig.groups(3);
    let (_, recording) = complete(rig.store_ended(reservation));
    assert_eq!(recording.findings().iter().next(), None);
    for (&(camera, width, height), stored) in
        setup.cameras.iter().zip(&recording.contents().cameras)
    {
        assert_images(&recording, camera, &[0, 1, 2, 3, 4], setup.format);
        let images = stored.stored_images.as_ref().unwrap();
        assert_eq!((images.width, images.height), (width, height));
        let chunks = [1, height.min(256), width];
        assert_eq!(images.chunks.as_deref(), Some(&chunks[..]));
        let compression = Compression::Gzip { level: Some(0) };
        assert_eq!(images.compression, Some(compression));
    }
}

#[test]
fn an_invalid_segment_is_published_with_its_losses() {
    for (kind, counter, text) in [
        (
            DamageKind::Dropped,
            "camera_dropped_frame_count",
            "kind=dropped_frame;",
        ),
        (
            DamageKind::Corrupt,
            "camera_frame_corrupt_count",
            "kind=corrupt_frame;",
        ),
        (
            DamageKind::Incomplete,
            "incomplete_frame_count",
            "kind=incomplete_frame;",
        ),
        (
            DamageKind::FailedBuffer,
            "incomplete_frame_count",
            "kind=failed_buffer;",
        ),
    ] {
        let mut rig = Rig::new(Setup::small());
        rig.arm();
        let reservation = rig.trigger();
        rig.groups(1);
        rig.group(|camera| match camera {
            CameraName::Camera1 => Delivered::Lost(damage(kind)),
            _ => Delivered::Image,
        });
        rig.groups(1);
        let (event, recording) = complete(rig.store_ended(reservation));
        assert!(cause(&event).starts_with(text), "{event:?}");
        assert!(event.path.ends_with("/take-000001.h5"));

        let contents = recording.contents();
        assert_eq!(contents.valid(), Some(false));
        assert_eq!(contents.capture_complete(), Some(true));
        let losses = contents.losses.as_deref().unwrap();
        assert_eq!(losses, [cause(&event)]);
        let evidence = &contents.evidence.as_ref().unwrap()[0];
        assert_eq!(evidence["expected_position"], 3);
        assert_eq!(evidence["error_description"], "Übertragung gestört");
        let [red, blue] = &contents.cameras[..] else {
            panic!();
        };
        let counted = |camera: &cam_recorder_recording::Camera, name: &str| {
            camera.accounting.as_ref().unwrap().integer(name).unwrap()
        };
        assert_eq!(counted(red, counter), 1);
        assert_eq!(counted(red, "transport_events"), 1);
        assert_eq!(counted(red, "accepted_frames"), 4);
        assert_eq!(counted(blue, "transport_events"), 0);
        assert_eq!(red.observations.count, Some(5));
        assert_eq!(
            red.frame_ids.as_ref().unwrap()[..],
            [1000, 1001, 1002, 1004]
        );
        assert_images(&recording, ONE, &[0, 1, 2, 4], PixelFormat::Mono8);
        assert_images(&recording, THREE, &[0, 1, 2, 3, 4], PixelFormat::Mono8);
    }
}

/// A driver can report a lost frame without its number, and nobody may have
/// read the clock then.
#[test]
fn unknown_facts_about_a_lost_frame_are_not_stored_as_known() {
    let mut rig = Rig::new(Setup::small());
    rig.arm();
    let reservation = rig.trigger();
    rig.groups(1);
    rig.group(|camera| match camera {
        CameraName::Camera1 => Delivered::Unknown(damage(DamageKind::Dropped)),
        _ => Delivered::Image,
    });
    rig.groups(1);
    let (event, recording) = complete(rig.store_ended(reservation));
    assert!(!cause(&event).contains("frame_id="), "{event:?}");
    assert_eq!(recording.findings().errors().next(), None);
    let evidence = &recording.contents().evidence.as_ref().unwrap()[0];
    assert_eq!(evidence["expected_position"], 3);
    assert!(!evidence.contains_key("frame_id"));
    assert_images(&recording, ONE, &[0, 1, 2, 4], PixelFormat::Mono8);
    assert_images(&recording, THREE, &[0, 1, 2, 3, 4], PixelFormat::Mono8);
    let cameras = &recording.contents().cameras;
    let [red, blue] = [0, 1].map(|index| cameras[index].timing.as_ref().unwrap());
    assert_eq!(red.integer("observed_frames"), Some(5));
    assert_eq!(red.integer("frame_id_gaps"), Some(0));
    let has_receive_rate = [red, blue].map(|timing| timing.contains("receive_rate_hz"));
    assert_eq!(has_receive_rate, [false, true]);

    let clocks = cameras[0].observations.clock_sources.as_ref().unwrap();
    assert_eq!((clocks[""], clocks["host-monotonic"]), (1, 4));

    let file = open(&event);
    let column = |name| {
        let path = format!("/Video/Camera_1/observations/{name}");
        file.dataset(&path).unwrap()
    };
    let ids: Vec<u64> = column("frame_id").read_raw().unwrap();
    assert_eq!(ids, [1000, 1001, 1002, 0, 1004]);
    for name in ["frame_id_available", "device_timestamp_available"] {
        let known: Vec<u8> = column(name).read_raw().unwrap();
        assert_eq!(known, [1, 1, 1, 0, 1]);
    }
    let received: Vec<i64> = column("received_timestamp_ns").read_raw().unwrap();
    assert_eq!(received[3], -1);
    // This column has to increase.
    let mut ordered = received;
    ordered[3] = ordered[2] + 1;
    let times: Vec<i64> = column("timestamp_ns").read_raw().unwrap();
    assert_eq!(times, ordered);

    let path = "/Video/Camera_1/accounting/acquisition_latency_ns";
    let latencies: Vec<i64> = file.dataset(path).unwrap().read_raw().unwrap();
    assert_eq!(latencies[3], -1);
    assert_eq!(
        latencies.iter().filter(|&&latency| latency >= 70).count(),
        4
    );
}

#[test]
fn gaps_that_nobody_reported_are_stored_as_losses() {
    for (number, text) in [
        (3004, "expected_frame_id=3003; "),
        (3001, "kind=counter_mismatch; "),
    ] {
        let mut rig = Rig::new(Setup::small());
        rig.arm();
        let reservation = rig.trigger();
        rig.groups(1);
        rig.group(|camera| match camera {
            CameraName::Camera3 => Delivered::Numbered(number),
            _ => Delivered::Image,
        });
        rig.groups(1);
        let (event, recording) = complete(rig.store_ended(reservation));
        assert!(cause(&event).contains(text), "{event:?}");
        assert_images(&recording, THREE, &[0, 1, 2, 3, 4], PixelFormat::Mono8);
        let ids = recording.contents().cameras[1].frame_ids.clone().unwrap();
        assert_eq!(ids[3], number);
    }
}

#[test]
fn a_failed_acknowledgement_makes_the_recording_invalid() {
    let mut rig = Rig::new(Setup::small());
    rig.arm();
    let request = rig.request(RequestSource::FrontGpi0, "GPI 0");
    let reservation = rig.trigger_with(request, Some("the output did not switch"));
    rig.groups(3);
    let (event, recording) = complete(rig.store_ended(reservation));
    assert_eq!(
        cause(&event),
        "Recording Trigger Acknowledgement failed: the output did not switch"
    );
    let trigger = recording.contents().trigger.as_ref().unwrap();
    let text = |name| trigger.attributes.text(name).unwrap();
    assert_eq!(text("acknowledgement_failure"), "the output did not switch");
    assert_eq!(text("request_source"), "front-gpi0");
    assert_eq!(text("event_id"), event.path);
}

#[test]
fn a_capture_that_ended_early_keeps_its_temporary_name() {
    let mut rig = Rig::new(Setup::small());
    rig.arm();
    let reservation = rig.trigger();
    rig.groups(1);
    rig.stop_capture();
    let (event, recording) = incomplete(rig.store_ended(reservation));
    assert!(event.path.ends_with("/take-000001.incomplete.h5"));
    assert_eq!(rig.files().len(), 1);
    assert_eq!(event.frame_counts["SYN-RED"], 3);
    assert_eq!(event.camera_timing["SYN-BLUE"].observed_frames, 3);
    let contents = recording.contents();
    assert_eq!(contents.capture_complete(), Some(false));
    let stored = contents.recording.text("failure_cause").unwrap();
    assert_eq!(stored, event.failure_cause);
    assert!(!stored.is_empty());
    assert_images(&recording, ONE, &[0, 1, 2], PixelFormat::Mono8);
}

#[test]
fn a_long_reason_for_the_end_of_a_capture_is_shortened_only_in_the_file() {
    let mut rig = Rig::new(Setup::small());
    let reason = "z".repeat(3000);
    let (reservation, handoff) = rig.record_stopped(1, &reason);
    let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
    let (event, recording) = incomplete(publication);
    assert!(event.failure_cause.contains(&reason));
    let contents = recording.contents();
    let stored = contents.recording.text("failure_cause").unwrap();
    assert_eq!(stored.len(), 500);
    let (beginning, _) = stored.split_once(" [cut]").unwrap();
    assert!(event.failure_cause.starts_with(beginning));
    let loss = format!("capture incomplete: {}", event.failure_cause);
    assert!(contents.losses.as_ref().unwrap().contains(&loss));
}

/// Readers take an empty reason for the sign of a capture that did not end early.
#[test]
fn a_capture_that_ended_for_no_known_reason_is_stored() {
    for reason in ["", " \n"] {
        let mut rig = Rig::new(Setup::small());
        let (reservation, handoff) = rig.record_stopped(1, reason);
        let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
        let (event, recording) = incomplete(publication);
        assert_eq!(event.failure_cause, "unknown reason");
        assert_eq!(recording.findings().errors().next(), None);
        let contents = recording.contents();
        let stored = contents.recording.text("failure_cause");
        assert_eq!(stored, Some("unknown reason"));
        let loss = "capture incomplete: unknown reason".to_owned();
        assert!(contents.losses.as_ref().unwrap().contains(&loss));
        assert_images(&recording, ONE, &[0, 1, 2], PixelFormat::Mono8);
    }
}

#[test]
fn a_segment_without_any_image_is_stored() {
    let mut setup = Setup::small();
    setup.pre = 0;
    let mut rig = Rig::new(setup);
    rig.arm();
    let reservation = rig.trigger();
    rig.stop_capture();
    let (event, recording) = incomplete(rig.store_ended(reservation));
    assert_eq!(event.frame_counts["SYN-RED"], 0);
    assert_images(&recording, ONE, &[], PixelFormat::Mono8);
}

/// Drivers know nothing about some lost frames, or say 0.
#[test]
fn unknown_transfer_times_are_not_stored_as_known() {
    for time in [None, Some(DeviceNanos(0))] {
        let mut setup = Setup::small();
        setup.pre = 0;
        setup.post = 2;
        let mut rig = Rig::new(setup);
        rig.arm();
        let reservation = rig.trigger();
        for _ in 0..2 {
            rig.group(|camera| match camera {
                CameraName::Camera1 => Delivered::Untimed(damage(DamageKind::Dropped), time),
                _ => Delivered::Image,
            });
        }
        let (event, recording) = complete(rig.store_ended(reservation));
        assert!(
            cause(&event).starts_with("kind=dropped_frame;"),
            "{event:?}"
        );
        assert_eq!(recording.findings().errors().next(), None);
        let cameras = &recording.contents().cameras;
        let source = |camera: usize| {
            let timing = cameras[camera].timing.as_ref().unwrap();
            timing.text("clock_source").unwrap()
        };
        assert_eq!((source(0), source(1)), ("unspecified", "sdk-dma-transfer"));
        let known = |camera: usize| cameras[camera].observations.with_device_timestamp;
        assert_eq!((known(0), known(1)), (Some(0), Some(2)));
        assert_images(&recording, ONE, &[], PixelFormat::Mono8);
        assert_images(&recording, THREE, &[0, 1], PixelFormat::Mono8);
    }
}

#[test]
fn refused_requests_are_stored_with_the_next_segment() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = damaged(&mut rig);
    let (_, recording) = complete(rig.store_handoff(reservation, handoff, Arc::new(Production)));
    let rejections = &recording.contents().rejections;
    assert_eq!(rejections.count, Some(2));
    let sources = rejections.by_source.as_ref().unwrap();
    assert_eq!(sources["keyboard"], 1);
    assert_eq!(sources["front-gpi0"], 1);
}

/// Texts from outside cannot make a recording fail.
#[test]
fn texts_that_do_not_fit_are_shortened() {
    let mut rig = Rig::new(Setup::small());
    rig.arm();
    let request = TriggerRequest {
        configured_input: format!("zero\0{}", "ü".repeat(40_000)).into(),
        route: Some(Route {
            validated: false,
            details_json: format!("\"{}\"", "x".repeat(70_000)).into(),
        }),
        ..rig.request(RequestSource::FrontGpi0, "")
    };
    let failure = "f".repeat(80_000);
    let reservation = rig.trigger_with(request, Some(&failure));
    rig.groups(3);
    let (_, recording) = complete(rig.store_ended(reservation));
    let trigger = recording.contents().trigger.as_ref().unwrap();
    let text = |name| trigger.attributes.text(name).unwrap();
    let input = text("configured_input");
    assert!(input.starts_with("zero\u{fffd}ü") && input.ends_with(" [cut]"));
    assert_eq!(
        text("acknowledgement_route_startup_json"),
        r#"{"omitted_bytes":70002}"#
    );
    assert!(text("acknowledgement_failure").len() <= 64_000);
}

#[test]
fn a_segment_of_another_session_is_not_stored() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    rig.session = Rig::new(Setup::with(PixelFormat::Mono12)).session;
    let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
    assert!(matches!(publication, Publication::Failed(..)));
    assert!(rig.files().is_empty());
    assert_eq!(rig.retained(), 0);
}
