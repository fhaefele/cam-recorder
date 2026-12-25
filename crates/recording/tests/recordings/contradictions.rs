use crate::edit::{CAMERA_1, CONFIGURATION, Copy, Edit, RECORDING, TRIGGER};
use cam_recorder_recording::{Impact, Playback, Recording};
use rust_hdf5::H5Group;

fn open(copy: &Copy) -> Recording {
    Recording::open(&copy.path).unwrap()
}

/// Changes a valid recording and returns its problems with their impact.
fn findings(change: impl FnOnce(&H5Group)) -> Vec<(Impact, String)> {
    let copy = Copy::of("valid.h5").edit(change);
    let recording = open(&copy);
    recording
        .findings()
        .iter()
        .map(|finding| (finding.impact, finding.to_string()))
        .collect()
}

#[test]
fn contradictions_about_the_images_prevent_playback() {
    type Case = (fn(&H5Group), &'static str);
    let cases: [Case; 17] = [
        (
            |root| root.at(RECORDING).text("completion_state", "published"),
            "recording: completion_state is not a known publication state",
        ),
        (
            |root| root.at(RECORDING).number("valid", 1),
            "recording: valid must be a Boolean declaration",
        ),
        (
            |root| root.at(RECORDING).text("failure_cause", "power"),
            "recording: failure_cause must be present only for incomplete capture",
        ),
        (
            |root| {
                root.at(TRIGGER)
                    .text("acknowledgement_failure", "no answer")
            },
            "recording: valid cannot be true with recording_trigger/acknowledgement_failure",
        ),
        (
            |root| root.at(RECORDING).number("trigger_frame_index", 2),
            "recording: unexpected stored trigger_frame_index, derived from pre_trigger_frames",
        ),
        (
            |root| root.at(CONFIGURATION).number("post_trigger_frames", 99_999),
            "recording: recording window exceeds 100000 observations",
        ),
        (
            |root| root.at(CONFIGURATION).number("fps", 0),
            "configuration/fps: expected a positive configured rate",
        ),
        (
            |root| root.at(CONFIGURATION).number("post_trigger_frames", 4),
            "Camera_1: capture_complete contradicts the configured observation window",
        ),
        (
            |root| root.at(CAMERA_1).number("available_frames", 5),
            "Camera_1: unexpected stored available_frames, derived from window and row counts",
        ),
        (
            |root| root.at(CAMERA_1).at("timing").number("observed_frames", 4),
            "Camera_1: timing/observed_frames must be 5",
        ),
        (
            |root| {
                root.at(CAMERA_1)
                    .at("accounting")
                    .number("accepted_frames", 4)
            },
            "Camera_1: accounting/accepted_frames must be 5",
        ),
        (
            |root| {
                root.at(CAMERA_1)
                    .at("settings")
                    .text("pixel_format", "Mono10")
            },
            "Camera_1: image shape/pixel format contradict camera settings",
        ),
        (
            |root| root.at(CAMERA_1).text("id", "SYN-C"),
            "/Video: duplicate camera hardware identities",
        ),
        (
            |root| root.at(CAMERA_1).text("id", "SYN-X"),
            "/Video: configured camera membership contradicts stored cameras",
        ),
        (
            |root| root.at(CAMERA_1).delete_link("frame_id").unwrap(),
            "/Video/Camera_1/frame_id: missing required dataset frame_id",
        ),
        (
            |root| {
                let video = root.at("Video");
                video.create_group("Camera_17").unwrap();
            },
            "/Video/Camera_17: unexpected video member: Camera_17",
        ),
        (
            |root| root.at(RECORDING).delete_link("evidence").unwrap(),
            "/Video/recording/evidence: missing required dataset evidence",
        ),
    ];
    for (change, problem) in cases {
        let copy = Copy::of("valid.h5").edit(change);
        let recording = open(&copy);
        let found: Vec<_> = recording
            .findings()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(found.iter().any(|f| f == problem), "{problem}\n{found:#?}");
        let playback = recording.playback();
        assert!(
            matches!(playback, Playback::Refused(_)),
            "{problem}: {playback:?}"
        );
    }
}

#[test]
fn damage_beside_the_images_is_an_error_but_leaves_them_playable() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let digest = "0".repeat(64);
        root.at(CONFIGURATION).text("configuration_sha256", &digest);
        root.at(RECORDING).delete_link("rejected_triggers").unwrap();
    });
    let recording = open(&copy);
    let found: Vec<_> = recording
        .findings()
        .errors()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        found,
        [
            "configuration/resolved_configuration_json: does not match configuration_sha256",
            "/Video/recording: missing required group rejected_triggers",
        ]
    );
    assert!(matches!(recording.playback(), Playback::Ready(_)));
}

#[test]
fn unexplained_losses_leave_the_positions_unknown() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let recording = root.at(RECORDING);
        recording.delete_link("losses").unwrap();
        // Any other text will do.
        let cameras = "/Video/recording/recording_trigger/boundary_camera_id";
        recording.link("losses", cameras).unwrap();
    });
    let recording = open(&copy);
    let problem = "unexplained or contradictory recording losses";
    assert_eq!(
        recording.playback(),
        &Playback::PositionsUnknown(problem.into())
    );
    let notes: Vec<_> = recording.findings().iter().collect();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].impact, Impact::Note);
    assert!(notes[0].problem.ends_with(problem));
}

#[test]
fn what_cannot_be_checked_is_only_a_note() {
    let omitted = findings(|root| {
        let rejected = root.at(RECORDING).at("rejected_triggers");
        rejected.number("omitted_count", 7);
        rejected.text("limit", "configured_input");
    });
    assert_eq!(omitted.len(), 1);
    assert_eq!(omitted[0].0, Impact::Note);
    assert!(omitted[0].1.contains("omitted 7 rejection details"));

    let contradictory = findings(|root| {
        let rejected = root.at(RECORDING).at("rejected_triggers");
        rejected.number("omitted_count", 7);
    });
    assert_eq!(contradictory.len(), 1);
    assert_eq!(contradictory[0].0, Impact::Evidence);
}

#[test]
fn text_of_variable_length_is_never_read() {
    let found = findings(|root| {
        root.at(TRIGGER)
            .set_attr_string("decision", "accepted")
            .unwrap();
    });
    assert_eq!(
        found,
        [(
            Impact::Evidence,
            "/Video/recording/recording_trigger/@decision: \
             recordings do not contain variable-length data"
                .to_owned()
        )]
    );
}

#[test]
fn a_damaged_value_is_named_even_if_its_column_is_sound() {
    let copy = Copy::of("valid.h5");
    let mut bytes = std::fs::read(&copy.path).unwrap();
    let reason = bytes.windows(11).position(|text| text == b"writer_busy");
    bytes[reason.unwrap()] = 0xff;
    std::fs::write(&copy.path, bytes).unwrap();
    let recording = open(&copy);
    let found: Vec<_> = recording
        .findings()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        found[0],
        "/Video/recording/rejected_triggers/reason: text that is not UTF-8"
    );
    assert_eq!(recording.contents().rejections.by_reason, None);
}
