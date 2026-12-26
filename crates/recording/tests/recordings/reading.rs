use crate::edit::{CAMERA_1, Copy, Edit, fixture};
use cam_recorder_model::{Orientation, PixelFormat};
use cam_recorder_recording::{
    CompletionState, Contents, Playback, Recording, Samples, Timeline, report::Report,
};
use serde_json::Value;

/// The formula of `make_fixtures.py`.
fn sample(camera: usize, frame: usize, row: usize, column: usize, bits: u32) -> u16 {
    let value = (1 + camera) * 616 + frame * 131 + row * 17 + column * 3;
    (value % (1 << bits)) as u16
}

fn first_camera(frame: usize) -> Samples {
    let samples = (0..5 * 7).map(|i| sample(0, frame, i / 7, i % 7, 8) as u8);
    Samples::Eight(samples.collect())
}

fn second_camera(frame: usize) -> Samples {
    let samples = (0..300 * 4).map(|i| sample(1, frame, i / 4, i % 4, 12));
    Samples::Sixteen(samples.collect())
}

fn timeline(recording: &Recording) -> &Timeline {
    match recording.playback() {
        Playback::Ready(timeline) => timeline,
        other => panic!("{other:?}"),
    }
}

fn states(contents: &Contents) -> (Option<CompletionState>, Option<bool>, Option<bool>) {
    let published = contents.completion_state();
    (published, contents.capture_complete(), contents.valid())
}

#[test]
fn every_image_of_a_valid_recording_is_at_its_position() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    let contents = recording.contents();
    assert_eq!(recording.findings().iter().next(), None);
    let complete = Some(CompletionState::Complete);
    assert_eq!(states(contents), (complete, Some(true), Some(true)));

    let [first, second] = &contents.cameras[..] else {
        panic!("{} cameras", contents.cameras.len());
    };
    assert_eq!((&*first.name, &*second.name), ("camera1", "camera3"));
    assert_eq!(second.hardware_id.as_deref(), Some("SYN-C"));
    assert_eq!(second.pixel_format(), Some(PixelFormat::Mono12));
    assert_eq!(second.orientation, Some(Orientation::Deg270));
    assert_eq!(
        second.frame_ids.as_deref(),
        Some(&[2000, 2001, 2002, 2003, 2004][..])
    );

    let timeline = timeline(&recording);
    assert_eq!((timeline.len(), timeline.first_trigger_relative()), (5, -2));
    for position in 0..5 {
        let read = |camera| {
            let image = timeline.image(camera, position).unwrap();
            recording.read_image(camera, image).unwrap()
        };
        assert_eq!(read(0), first_camera(position as usize));
        assert_eq!(read(1), second_camera(position as usize));
    }
    assert_eq!(timeline.image(0, 5), None);
    assert_eq!(timeline.image(2, 0), None);
    assert!(recording.read_image(0, 5).is_err());
    assert!(recording.read_image(2, 0).is_err());
}

#[test]
fn a_lost_frame_leaves_a_hole_and_moves_no_other_image() {
    let recording = Recording::open(&fixture("dropped-frame.h5")).unwrap();
    let complete = Some(CompletionState::Complete);
    assert_eq!(
        states(recording.contents()),
        (complete, Some(true), Some(false))
    );
    assert_eq!(recording.findings().iter().next(), None);
    let timeline = timeline(&recording);
    let images = |camera| {
        (0..5)
            .map(|p| timeline.image(camera, p))
            .collect::<Vec<_>>()
    };
    assert_eq!(images(0), [0, 1, 2, 3, 4].map(Some));
    assert_eq!(images(1), [Some(0), Some(1), Some(2), None, Some(3)]);
    assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(4));
}

#[test]
fn an_unfinished_recording_can_be_inspected_but_not_played() {
    let recording = Recording::open(&fixture("unfinished.incomplete.h5")).unwrap();
    let incomplete = Some(CompletionState::Incomplete);
    assert_eq!(
        states(recording.contents()),
        (incomplete, Some(false), Some(false))
    );
    assert_eq!(recording.findings().iter().next(), None);
    assert!(matches!(recording.playback(), Playback::Unpublished(_)));
    assert_eq!(recording.read_image(0, 2).unwrap(), first_camera(2));
}

/// The expected reports were written by the viewer of the Python recorder.
#[test]
fn json_reports_agree_with_the_viewer_of_the_python_recorder() {
    for name in ["valid", "dropped-frame", "unfinished.incomplete"] {
        let expected = fixture(&format!("{name}.inspect.json"));
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(expected).unwrap()).unwrap();
        let path = fixture(&format!("{name}.h5"));
        let report = Report::new(&path);
        assert!(!report.has_errors());
        let json = report.json(&serde_json::json!({"command": "added"}));
        assert!(json.is_ascii());

        let mut actual: Value = serde_json::from_str(&json).unwrap();
        let actual_fields = actual.as_object_mut().unwrap();
        assert_eq!(actual_fields.remove("command").unwrap(), "added");
        let shown_path = actual_fields.remove("path").unwrap();
        assert!(
            shown_path
                .as_str()
                .unwrap()
                .ends_with(&format!("{name}.h5"))
        );
        // The two readers do not read the same columns.
        assert!(
            actual_fields
                .remove("metadata_bytes_read")
                .unwrap()
                .as_u64()
                > Some(1000)
        );
        assert_eq!(actual, expected, "{name}");
    }
}

#[test]
fn the_text_report_keeps_published_complete_and_valid_apart() {
    for (name, states) in [
        (
            "valid.h5",
            "publication=complete; capture complete=yes; valid=yes",
        ),
        (
            "dropped-frame.h5",
            "publication=complete; capture complete=yes; valid=no",
        ),
        (
            "unfinished.incomplete.h5",
            "publication=incomplete; capture complete=no; valid=no",
        ),
    ] {
        let text = Report::new(&fixture(name)).text();
        assert_eq!(text.lines().nth(1).unwrap().trim(), states);
    }
    let text = Report::new(&fixture("dropped-frame.h5")).text();
    for line in [
        "  Camera_3 (hardware SYN-C): 4 stored frames; shape [H,W] [300, 4]; Mono12 (12 meaningful bits, uint16)",
        "    Settings: ROI [16, 8, 4, 300]; exposure 1001.0 us; gain 1.5 dB; black level 0.25; gamma 1.0",
        "    Retained observations: pre=2; post=3; expected total=5",
        "    Observations: 5; statuses accepted=4, dropped=1",
        "  Rejected requests attached to artifact: 2; reasons not_armed=1, writer_busy=1",
        "  Last pre-boundary frame IDs: hardware [\"SYN-A\", \"SYN-C\"]; frames [1001, 2001]",
    ] {
        assert!(text.lines().any(|shown| shown == line), "{line}\n{text}");
    }
}

#[test]
fn the_session_file_is_returned_byte_by_byte() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    assert_eq!(
        recording.effective_toml().unwrap(),
        "schema_version = 2\n# måling\n[camera1]\nhardware_id = \"SYN-A\"\n"
    );
}

#[test]
fn images_are_not_read_from_a_file_that_changed() {
    let copy = Copy::of("valid.h5");
    let recording = Recording::open(&copy.path).unwrap();
    assert!(recording.read_image(0, 0).is_ok());
    let mut bytes = std::fs::read(&copy.path).unwrap();
    bytes.push(0);
    std::fs::write(&copy.path, bytes).unwrap();
    assert!(recording.read_image(0, 0).is_err());
}

#[test]
fn observed_frames_say_when_each_image_arrived_and_which_one_was_lost() {
    let recording = Recording::open(&fixture("dropped-frame.h5")).unwrap();
    let frames = recording.observed_frames(1, "sdk-dma-transfer").unwrap();
    let images: Vec<_> = frames.iter().map(|frame| frame.image).collect();
    assert_eq!(images, [Some(0), Some(1), Some(2), None, Some(3)]);
    for (position, frame) in (0..).zip(&frames) {
        assert_eq!(frame.frame_id, Some(2000 + position));
        let arrival = 7_000_000_340 + position * 10_000_000;
        assert_eq!(frame.device_timestamp_ns, Some(arrival));
    }
    let frames = recording.observed_frames(1, "another-clock").unwrap();
    assert!(frames.iter().all(|f| f.device_timestamp_ns.is_none()));
    assert!(recording.observed_frames(2, "sdk-dma-transfer").is_err());
}

#[test]
fn a_recording_can_be_shared_between_threads() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    std::thread::scope(|scope| {
        for frame in 0..4 {
            let recording = &recording;
            scope.spawn(move || {
                let image = recording.read_image(1, frame).unwrap();
                assert_eq!(image, second_camera(frame as usize));
            });
        }
    });
}

#[test]
fn images_that_were_never_written_are_not_shown_as_black() {
    let edit = |chunk: Option<[u64; 3]>| {
        Copy::of("valid.h5").edit(|root| {
            let camera = root.at(CAMERA_1);
            camera.delete_link("images").unwrap();
            let mut images = camera.new_dataset::<u8>().shape([5, 5, 7]);
            if let Some(chunk) = chunk {
                images = images.chunk(&chunk);
            }
            images.create("images").unwrap();
        })
    };
    let chunked = edit(Some([1, 5, 7]));
    let recording = Recording::open(&chunked.path).unwrap();
    assert!(matches!(recording.playback(), Playback::Ready(_)));
    assert!(recording.read_image(0, 3).is_err());

    // Without chunks, nothing tells whether they were written.
    let whole = edit(None);
    let recording = Recording::open(&whole.path).unwrap();
    assert!(matches!(recording.playback(), Playback::Refused(_)));
    assert!(recording.read_image(0, 3).is_err());
}
