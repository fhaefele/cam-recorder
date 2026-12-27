use crate::edit::{CAMERA_1, CAMERA_3, CONFIGURATION, Copy, Edit, Images, RECORDING, TRIGGER};
use cam_recorder_model::Orientation;
use cam_recorder_recording::{Impact, Playback, StoredJson, report::Report};
use rust_hdf5::{H5Group, types::HBool};

/// Changes a valid recording and returns its problems with their impact.
fn findings(change: impl FnOnce(&H5Group)) -> Vec<(Impact, String)> {
    let copy = Copy::of("valid.h5").edit(change);
    let recording = copy.open();
    recording
        .findings()
        .iter()
        .map(|finding| (finding.impact, finding.to_string()))
        .collect()
}

#[test]
fn contradictions_about_the_images_prevent_playback() {
    type Case = (fn(&H5Group), &'static str);
    let cases: [Case; 34] = [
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
        (
            |root| root.at(RECORDING).texts("losses", &["anything"]),
            "recording: valid cannot be true with stored losses or failure evidence",
        ),
        (
            |root| root.at(RECORDING).boolean("capture_complete", false),
            "recording: valid cannot be true when capture_complete is false",
        ),
        (
            |root| root.at(RECORDING).boolean("capture_complete", false),
            "recording: capture_complete must be true for complete publication",
        ),
        (
            |root| root.at(CONFIGURATION).number("fps", -100),
            "configuration/fps: expected a positive configured rate",
        ),
        (
            |root| {
                let configuration = r#"{"schema_version": 3}"#;
                root.at(CONFIGURATION)
                    .text("resolved_configuration_json", configuration)
            },
            "configuration/resolved_configuration_json: unsupported resolved configuration schema",
        ),
        (
            |root| {
                let configuration = r#"{"schema_version": 2,
                    "camera1": {"hardware_id": "SYN-A", "orientation_degrees": 45}}"#;
                root.at(CONFIGURATION)
                    .text("resolved_configuration_json", configuration)
            },
            "Camera_1: unsupported Camera Orientation",
        ),
        (
            |root| root.at(CAMERA_1).text("id", &"X".repeat(513)),
            "/Video/Camera_1: invalid camera hardware identity",
        ),
        (
            |root| {
                let settings = root.at(CAMERA_1).at("settings");
                settings
                    .set_attr_array_numeric("image_shape", &[7_i64, 5])
                    .unwrap();
            },
            "Camera_1: image shape/pixel format contradict camera settings",
        ),
        (
            |root| {
                let settings = root.at(CAMERA_3).at("settings");
                let region = [16_i64, 8, 300, 4];
                settings.set_attr_array_numeric("roi", &region).unwrap();
            },
            "Camera_3: image shape/pixel format contradict camera settings",
        ),
        (
            |root| root.at(CAMERA_3).at("settings").number("bit_depth", 10),
            "Camera_3: image shape/pixel format contradict camera settings",
        ),
        (
            |root| {
                let accounting = root.at(CAMERA_3).at("accounting");
                accounting.number("generated_camera_triggers", 6)
            },
            "Camera_3: accounting/generated_camera_triggers must be within 0 of 5",
        ),
        (
            |root| {
                let ids = [1000_u64, 1001, 1002, 1003, 1005];
                root.at(CAMERA_1)
                    .at("observations")
                    .column("frame_id", &ids)
            },
            "/Video/Camera_1/observations: \
             accepted observations/frame_id does not match image frame_id",
        ),
        (
            |root| {
                let available = [true, true, false, true, true].map(HBool::from);
                let observations = root.at(CAMERA_1).at("observations");
                observations.column("frame_id_available", &available)
            },
            "/Video/Camera_1/observations: accepted observations require an available frame_id",
        ),
        (
            |root| {
                let observations = root.at(CAMERA_1).at("observations");
                observations.column("raw_ticks", &[0_u64; 4])
            },
            "/Video/Camera_1/observations/raw_ticks: row count does not match status",
        ),
        (
            |root| {
                let observations = root.at(CAMERA_1).at("observations");
                observations.dictionary("source", &[0, 0, 0, 0, 1], &["framegrabber_sdk"])
            },
            "/Video/Camera_1/observations/source: source: invalid dictionary code",
        ),
        (
            |root| {
                let camera = root.at(CAMERA_1);
                camera.delete_link("timestamp_ns").unwrap();
                let times = camera.new_dataset::<i64>().shape([5]).chunk(&[5]);
                times.create("timestamp_ns").unwrap();
            },
            "/Video/Camera_1/timestamp_ns: \
             timestamp_ns: unsupported or excessive metadata vector",
        ),
        (
            // Other readers show a column of zeros, which is "accepted".
            |root| {
                let observations = root.at(CAMERA_1).at("observations");
                observations.delete_link("status").unwrap();
                let status = observations.new_dataset::<u32>().shape([5]);
                status.create("status").unwrap();
            },
            "/Video/Camera_1/observations/status: status: was never written",
        ),
    ];
    for (change, problem) in cases {
        let copy = Copy::of("valid.h5").edit(change);
        let recording = copy.open();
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
    let recording = copy.open();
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

/// The digest stays as it was. The recorder stores the orientation twice.
#[test]
fn a_damaged_orientation_does_not_turn_the_images() {
    // The applied configuration is the first one in the file.
    let with_180_degrees_in = |configuration: usize| {
        Copy::of("valid.h5").patch(|bytes| {
            let stored = bytes.windows(3).enumerate();
            let mut stored = stored.filter(|(_, part)| part == b"270");
            let (at, _) = stored.nth(configuration).unwrap();
            bytes[at..][..3].copy_from_slice(b"180");
        })
    };
    let orientation = |copy: &Copy| copy.open().contents().cameras[1].orientation;

    let damaged = with_180_degrees_in(0);
    let problem = "Camera_3: the Camera Orientation is uncertain, because the applied \
                   configuration is damaged and the requested one differs";
    assert!(damaged.problems().iter().any(|p| p == problem));
    assert_eq!(orientation(&damaged), None);
    assert!(matches!(damaged.open().playback(), Playback::Refused(_)));

    let only_requested = with_180_degrees_in(1);
    assert_eq!(orientation(&only_requested), Some(Orientation::Deg270));
    assert!(matches!(
        only_requested.open().playback(),
        Playback::Ready(_)
    ));
}

#[test]
fn unexplained_losses_leave_the_positions_unknown() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        root.at(RECORDING).texts("losses", &["something else"]);
    });
    let recording = copy.open();
    let problem = "unexplained or contradictory recording losses";
    assert_eq!(
        recording.playback(),
        &Playback::PositionsUnknown(problem.into())
    );
    let expected = [
        "recording: losses do not describe the evidence".to_owned(),
        format!("Frame positions are unknown: {problem}"),
    ];
    assert_eq!(copy.problems(), expected);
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

/// The images can still be shown, but nobody may conclude anything from the
/// numbers, the times or the settings.
#[test]
fn contradictions_about_the_frames_are_told_from_other_damage() {
    type Case = (fn(&H5Group), &'static str);
    let cases: [Case; 4] = [
        (
            |root| {
                let settings = root.at(CAMERA_1).at("settings");
                let region = [0_i64, 8, 7, 5];
                settings.set_attr_array_numeric("roi", &region).unwrap();
            },
            "Camera_1: settings/roi contradicts the applied configuration",
        ),
        (
            |root| {
                let timing = root.at(CAMERA_1).at("timing");
                timing.number("configured_rate_hz", 199);
            },
            "Camera_1: timing/configured_rate_hz contradicts configuration/fps",
        ),
        (
            |root| {
                let times = [1_i64, 2, 3, 5, 4];
                root.at(CAMERA_1).column("timestamp_ns", &times);
            },
            "/Video/Camera_1/timestamp_ns: the times of the frames do not increase",
        ),
        (
            |root| {
                let boundaries = [1002_u64, 2002];
                root.at(TRIGGER).column("boundary_frame_id", &boundaries);
            },
            "Camera_1: last pre-trigger boundary contradicts ordinal positions",
        ),
    ];
    for (change, problem) in cases {
        let copy = Copy::of("valid.h5").edit(change);
        let recording = copy.open();
        let found = recording.findings();
        let against = found.against_frames().map(ToString::to_string);
        assert_eq!(against.as_deref(), Some(problem));
        assert!(found.against_images().is_none());
    }
    let copy = Copy::of("valid.h5").edit(|root| {
        let rejected = root.at(RECORDING).at("rejected_triggers");
        rejected.number("omitted_count", 7);
    });
    let recording = copy.open();
    assert_eq!(recording.findings().errors().count(), 1);
    assert!(recording.findings().against_frames().is_none());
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
    let recording = copy.open();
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

/// The recorder writes a gap in the frame IDs as evidence, so a recording with
/// one cannot be valid. Which images these are is still certain.
#[test]
fn a_valid_recording_has_no_jump_in_its_frame_numbers() {
    let with_ids = |ids: [u64; 5], source: &str| {
        Copy::of("valid.h5").edit(|root| {
            let camera = root.at(CAMERA_1);
            camera.at("observations").frame_ids(&ids, source);
            camera.frame_ids(&ids, source);
            let evidence_source = match source {
                "gentl-delivery-counter" => "cxp_framegrabber",
                "cxp-source-tag" => "deterministic_cxp_fixture",
                "pylon-image-number" => "pylon_adapter",
                _ => "framegrabber_sdk",
            };
            camera.at("accounting").text("source", evidence_source);
            let observations = camera.at("observations");
            observations.dictionary("source", &[0; 5], &[evidence_source]);
        })
    };
    let jump = "frame identifier sequence contradicts ordinal positions";
    let warning = format!("Frame positions are unknown: {jump}");
    let error = format!("Camera_1: {jump}");
    for source in [
        "sdk-dma-number",
        "gentl-delivery-counter",
        "cxp-source-tag",
        "unknown",
    ] {
        for ids in [
            [1000, 1001, 1002, 1004, 1005],
            [1000, 1001, 1001, 1002, 1003],
            [1000, 1001, 1002, 1003, 7],
        ] {
            let copy = with_ids(ids, source);
            assert_eq!(copy.problems(), [&*error, &*warning], "{source} {ids:?}");
            let playback = Playback::PositionsUnknown(jump.into());
            assert_eq!(copy.open().playback(), &playback);
        }
    }
    // The recorder does not look for gaps in this one.
    let pylon = with_ids([1000, 1001, 1002, 1004, 1005], "pylon-image-number");
    assert_eq!(pylon.problems(), [warning]);
    // The tags of CoaXPress start again after 65535.
    let wrapped = with_ids([65534, 65535, 0, 1, 2], "cxp-source-tag");
    let boundary = "last pre-trigger boundary contradicts ordinal positions";
    assert_eq!(
        wrapped.problems(),
        [
            format!("Camera_1: {boundary}"),
            format!("Frame positions are unknown: {boundary}")
        ]
    );
}

#[test]
fn a_boundary_that_is_not_the_last_frame_before_the_trigger_is_an_error() {
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at(TRIGGER)
            .column("boundary_frame_id", &[1001_u64, 2002]);
    });
    let problem = "last pre-trigger boundary contradicts ordinal positions";
    assert_eq!(
        copy.problems(),
        [
            format!("Camera_3: {problem}"),
            format!("Frame positions are unknown: {problem}")
        ]
    );
}

/// The recorder refuses such frames.
#[test]
fn the_times_of_the_frames_must_increase() {
    type Case = (&'static str, [i64; 5]);
    let cases: [Case; 4] = [
        ("Camera_1", [5, 4, 3, 2, 1]),
        ("Camera_3", [1, 2, 2, 3, 4]),
        ("Camera_1", [0; 5]),
        ("Camera_3", [1, 2, 3, 4, i64::MIN]),
    ];
    for (camera, times) in cases {
        let groups = [camera.to_owned(), format!("{camera}/observations")];
        let copy = Copy::of("valid.h5").edit(|root| {
            for group in &groups {
                root.at(&format!("Video/{group}"))
                    .column("timestamp_ns", &times);
            }
        });
        let problem = "the times of the frames do not increase";
        let problems = groups.map(|group| format!("/Video/{group}/timestamp_ns: {problem}"));
        assert_eq!(copy.problems(), problems);
        assert!(matches!(copy.open().playback(), Playback::Ready(_)));
    }
}

#[test]
fn a_recording_with_losses_cannot_call_itself_valid() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        root.at(RECORDING).boolean("valid", true);
    });
    let problem = "/Video/Camera_3/observations: valid cannot be true with failed observations";
    assert!(copy.problems().iter().any(|p| p == problem));
}

#[test]
fn counters_that_contradict_the_losses_leave_the_positions_unknown() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let accounting = root.at(CAMERA_3).at("accounting");
        accounting.number("transport_events", 2);
    });
    let problem = "camera3: accounting/transport_events must be 1";
    assert_eq!(
        copy.open().playback(),
        &Playback::PositionsUnknown(problem.into())
    );
    assert_eq!(copy.open().findings().errors().next(), None);
}

/// The frame after the lost one has the number before it. Images, observations,
/// evidence and descriptions agree about that.
#[test]
fn a_loss_has_its_position_between_the_frames_around_it() {
    let copy = Copy::of("dropped-frame.h5");
    let sound = copy.open();
    assert_eq!(
        sound.contents().cameras[1].frame_ids,
        Some(vec![2000, 2001, 2002, 2004])
    );
    assert!(matches!(sound.playback(), Playback::Ready(_)));
    let copy = copy.patch(|bytes| {
        for text in ["frame_id=2003", "\"frame_id\": 2003"] {
            let part = |part: &[u8]| part == text.as_bytes();
            let at = bytes.windows(text.len()).position(part).unwrap();
            bytes[at + text.len() - 1] = b'4';
        }
        let numbers = |ids: &[u64]| ids.iter().flat_map(|id| id.to_le_bytes()).collect();
        for (old, new) in [
            // Those of the images.
            ([2001, 2002, 2004], [2001, 2002, 2003]),
            ([2002, 2003, 2004], [2002, 2004, 2003]),
        ] {
            let [old, new]: [Vec<u8>; 2] = [numbers(&old), numbers(&new)];
            let at = bytes.windows(24).position(|part| part == old).unwrap();
            bytes[at..][..24].copy_from_slice(&new);
        }
    });
    let problem = "the frames did not arrive in the order of their frame identifiers";
    let recording = copy.open();
    assert_eq!(
        recording.playback(),
        &Playback::PositionsUnknown(problem.into())
    );
    let errors: Vec<_> = recording.findings().errors().map(|e| &e.problem).collect();
    assert_eq!(
        errors,
        ["a jump in the frame numbers has no evidence of a loss"]
    );
}

#[test]
fn failed_observations_must_be_in_the_evidence_unless_it_was_shortened() {
    for shortened in [false, true] {
        let copy = Copy::of("dropped-frame.h5").edit(|root| {
            let recording = root.at(RECORDING);
            recording.texts("evidence", &[]);
            if shortened {
                recording.texts("losses", &["1 more losses do not fit into the recording"]);
            }
        });
        let report = Report::new(&copy.path);
        assert_eq!(report.has_errors(), !shortened, "{}", report.text());
        let missing = "an observation without an image is missing from the evidence";
        assert_eq!(report.text().contains(missing), !shortened);
        assert!(matches!(
            copy.open().playback(),
            Playback::PositionsUnknown(_)
        ));
    }
}

#[test]
fn the_number_of_a_lost_frame_must_fit_the_counter() {
    // All columns and the evidence agree. Even the steps are right modulo 65536.
    let with_tag = |tag: u64| {
        Copy::of("dropped-frame.h5").edit(|root| {
            let camera = root.at(CAMERA_3);
            let source = "deterministic_cxp_fixture";
            camera.at("accounting").text("source", source);
            camera.frame_ids(&[2000, 2001, 2002, 2004], "cxp-source-tag");
            let observations = camera.at("observations");
            observations.frame_ids(&[2000, 2001, 2002, tag, 2004], "cxp-source-tag");
            observations.dictionary("source", &[0; 5], &[source]);
            let recording = root.at(RECORDING);
            let entry = format!(
                r#"{{"camera_id":"SYN-C","expected_position":3,"frame_id":{tag},
                    "kind":"dropped_frame","source":"{source}"}}"#
            );
            let loss = format!(
                "kind=dropped_frame; source={source}; camera=SYN-C; expected_position=3; frame_id={tag}"
            );
            recording.texts("evidence", &[&entry]);
            recording.texts("losses", &[&loss]);
        })
    };
    let sound = with_tag(2003);
    assert!(sound.problems().is_empty(), "{:?}", sound.problems());
    let copy = with_tag(65536 + 2003);
    let report = Report::new(&copy.path);
    assert!(report.has_errors(), "{}", report.text());
    assert!(
        report
            .text()
            .contains("Error: Camera_3: CXP source tag outside 16-bit range")
    );
}

#[test]
fn an_unavailable_number_is_not_a_jump_to_zero() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let observations = root.at(CAMERA_3).at("observations");
        observations.frame_ids(&[2000, 2001, 2002, 0, 2004], "sdk-dma-number");
        let available = [true, true, true, false, true].map(HBool::from);
        observations.column("frame_id_available", &available);
        let recording = root.at(RECORDING);
        let entry = r#"{"camera_id":"SYN-C","expected_position":3,
            "kind":"dropped_frame","source":"framegrabber_sdk"}"#;
        recording.texts("evidence", &[entry]);
        recording.texts(
            "losses",
            &["kind=dropped_frame; source=framegrabber_sdk; camera=SYN-C; expected_position=3"],
        );
    });
    let recording = copy.open();
    assert_eq!(recording.findings().errors().next(), None);
    assert!(matches!(
        recording.playback(),
        Playback::PositionsUnknown(_)
    ));
}

#[test]
fn observations_numbered_like_the_images_must_identify_the_counter() {
    let without_source = |name| {
        Copy::of(name).edit(|root| {
            let observations = root.at(CAMERA_3).at("observations");
            observations.column("frame_id", &[2000_u64, 2001, 2002, 2003, 2004]);
        })
    };
    let copy = without_source("valid.h5");
    assert!(Report::new(&copy.path).has_errors());
    let error = "/Video/Camera_3/observations/frame_id: missing required attribute source";
    assert_eq!(copy.problems(), [error]);

    // Both recorders omit the attribute when a lost frame requires a
    // separate column. The image column still identifies the counter.
    let dropped = without_source("dropped-frame.h5");
    assert!(dropped.problems().is_empty(), "{:?}", dropped.problems());
}

#[test]
fn a_damaged_source_name_is_not_an_omitted_attribute() {
    let copy = Copy::of("dropped-frame.h5").patch(|bytes| {
        // First the shared column, then the observations, then the images.
        let source = b"sdk-dma-number";
        let mut counters = bytes
            .windows(source.len())
            .enumerate()
            .filter(|(_, b)| *b == source);
        let (at, _) = counters.nth(1).unwrap();
        let name = bytes[..at]
            .windows(6)
            .rposition(|b| b == b"source")
            .unwrap();
        bytes[name + 5] ^= 3;
    });
    assert!(Report::new(&copy.path).has_errors());
    assert_eq!(
        copy.problems(),
        ["/Video/Camera_3/observations/frame_id: unexpected attribute sourcf"]
    );
}

/// After a loss, both have a column of their own.
#[test]
fn observations_have_the_frame_id_source_of_their_images() {
    let errors_with = |source: &str| {
        let copy = Copy::of("dropped-frame.h5").edit(|root| {
            let observations = root.at(CAMERA_3).at("observations");
            observations.frame_ids(&[2000, 2001, 2002, 2003, 2004], source);
        });
        let recording = copy.open();
        let errors = recording.findings().errors().map(ToString::to_string);
        errors.collect::<Vec<_>>()
    };
    assert_eq!(errors_with("sdk-dma-number"), [""; 0]);
    let place = "/Video/Camera_3/observations/frame_id";
    let problem = format!("{place}: source contradicts that of the images");
    assert_eq!(errors_with("sdk-dma-numbes"), [problem]);
}

#[test]
fn no_counter_is_negative_even_after_a_loss() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let accounting = root.at(CAMERA_3).at("accounting");
        accounting.number("accepted_frames", -4);
        accounting.number("generated_camera_triggers", -1);
        accounting.boolean("framegrabber_buffer_count", true);
    });
    let recording = copy.open();
    let errors: Vec<_> = recording.findings().errors().map(|e| &e.problem).collect();
    let problem = |name| format!("accounting/{name} must be a nonnegative integer");
    assert_eq!(
        errors,
        [
            &problem("generated_camera_triggers"),
            &problem("accepted_frames"),
            &problem("framegrabber_buffer_count"),
        ]
    );
}

#[test]
fn an_unknown_member_makes_the_list_of_cameras_incomplete() {
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at("Video").create_group("Camera_x").unwrap();
    });
    assert!(!copy.open().contents().camera_list_complete);
    assert!(Copy::of("valid.h5").open().contents().camera_list_complete);
}

/// One image of every camera is in memory at the same time.
#[test]
fn the_images_of_all_cameras_together_are_limited() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let mut layout = Images::new([1, 4096, 6000], [1, 4096, 6000], 1);
        layout.filters.remove(0);
        let images = root.at(CAMERA_1).images(&layout);
        images.write_raw_bytes(&vec![0; 4096 * 6000]).unwrap();
        for camera in ["Camera_4", "Camera_5"] {
            let camera = root.at("Video").create_group(camera).unwrap();
            camera.link("images", "/Video/Camera_1/images").unwrap();
        }
    });
    let problems = copy.problems();
    for problem in [
        "/Video: one image of every camera takes more than 64 MiB",
        "/Video: two images share a part of the file",
    ] {
        assert!(problems.iter().any(|p| p == problem), "{problems:#?}");
    }
}

#[test]
fn damaged_settings_are_kept_apart_from_missing_ones() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let configuration = root.at(CONFIGURATION);
        configuration.text("resolved_configuration_json", "{");
    });
    let recording = copy.open();
    let configuration = &recording.contents().configuration;
    assert_eq!(configuration.applied, StoredJson::Unreadable);
    assert!(matches!(configuration.requested, StoredJson::Object(_)));
}

/// Small columns can be a part of the header of their dataset.
#[test]
fn a_column_must_have_the_size_that_it_declares() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let camera = root.at(CAMERA_1);
        camera.delete_link("timestamp_ns").unwrap();
        let times = camera.new_dataset::<i64>().shape([77]).compact();
        let times = times.create("timestamp_ns").unwrap();
        times
            .write_raw(&(1000..1077).collect::<Vec<i64>>())
            .unwrap();
    });
    let copy = copy.patch(|bytes| {
        let rows = 77_u64.to_le_bytes();
        let shape = bytes.windows(8).position(|part| part == rows);
        bytes[shape.unwrap()] = 5;
    });
    let problem = "the stored value does not have its declared size";
    let problem = format!("/Video/Camera_1/timestamp_ns: {problem}");
    assert_eq!(copy.problems(), [problem]);
}

/// Two places of a file say the same thing, and one of them is wrong.
#[test]
fn every_pair_of_statements_is_compared() {
    type Case = (fn(&H5Group), &'static str);
    let cases: [Case; 15] = [
        (
            |root| {
                let settings = root.at(CAMERA_1).at("settings");
                let region = [0_i64, 8, 7, 5];
                settings.set_attr_array_numeric("roi", &region).unwrap();
            },
            "Camera_1: settings/roi contradicts the applied configuration",
        ),
        (
            |root| {
                let timing = root.at(CAMERA_1).at("timing");
                timing.number("configured_rate_hz", 101);
            },
            "Camera_1: timing/configured_rate_hz contradicts configuration/fps",
        ),
        (
            |root| root.at(CONFIGURATION).number("fps", 101),
            "configuration/fps: contradicts the applied configuration",
        ),
        (
            |root| {
                root.at(CONFIGURATION).number("pre_trigger_frames", 3);
                root.at(CONFIGURATION).number("post_trigger_frames", 2);
            },
            "configuration/pre_trigger_frames: contradicts the applied configuration",
        ),
        (
            |root| root.at(CONFIGURATION).number("post_trigger_frames", 4),
            "configuration/post_trigger_frames: contradicts the applied configuration",
        ),
        (
            |root| {
                let trigger = root.at(TRIGGER);
                trigger.texts("boundary_camera_id", &["SYN-A", "SYN-A", "SYN-C"]);
                trigger.column("boundary_frame_id", &[1001_u64, 1001, 2001]);
            },
            "/Video/recording/recording_trigger: inconsistent boundary camera coverage",
        ),
        (
            |root| {
                let accounting = root.at(CAMERA_1).at("accounting");
                accounting.text("source", "pylon_adapter");
            },
            "Camera_1: accounting/source contradicts the source of frame_id",
        ),
        (
            |root| {
                let accounting = root.at(CAMERA_1).at("accounting");
                accounting.column("acquisition_latency_ns", &[1_i64; 4]);
            },
            "/Video/Camera_1/accounting/acquisition_latency_ns: \
             row count does not match observations",
        ),
        (
            |root| {
                let observations = root.at(CAMERA_1).at("observations");
                let entries = ["framegrabber_sdk", "pylon_adapter"];
                observations.dictionary("source", &[0, 0, 1, 0, 0], &entries);
            },
            "Camera_1: observations/source contradicts the source of frame_id",
        ),
        (
            |root| {
                let times = [1_i64, 2, 3, 4, 5];
                root.at(CAMERA_1).column("timestamp_ns", &times);
            },
            "/Video/Camera_1/observations/timestamp_ns: \
             accepted observations do not have the times of their images",
        ),
        (
            |root| {
                let camera = root.at(CAMERA_1);
                camera.delete_link("images").unwrap();
                camera.link("images", "/Video/Camera_3/images").unwrap();
            },
            "/Video: two images share a part of the file",
        ),
        (
            |root| {
                let settings = root.at(CONFIGURATION);
                settings.delete_link("effective-session.toml").unwrap();
                settings.texts("effective-session.toml", &["schema_version = 2"]);
            },
            "/Video/recording/configuration/effective-session.toml: \
             expected one text of a fixed size",
        ),
        (
            |root| root.at(RECORDING).number("validated", 1),
            "/Video/recording: unexpected attribute validated",
        ),
        (
            |root| {
                let observations = root.at(CAMERA_1).at("observations");
                observations.column("statuses", &[0_u32; 5]);
            },
            "/Video/Camera_1/observations: unexpected member statuses",
        ),
        (
            |root| {
                let observations = root.at(CAMERA_1).at("observations");
                observations.column("frame_id_dictionary", &[0_u32; 5]);
            },
            "/Video/Camera_1/observations: unexpected member frame_id_dictionary",
        ),
    ];
    for (change, problem) in cases {
        let problems = Copy::of("valid.h5").edit(change).problems();
        let is_found = problems.iter().any(|p| p == problem);
        assert!(is_found, "{problem}\n{problems:#?}");
    }
}

/// The applied configuration of the fixtures only has some of the settings.
#[test]
fn all_settings_of_a_camera_are_the_applied_ones() {
    let applied = serde_json::json!({
        "schema_version": 2,
        "camera": {"pixel_format": "Mono8"},
        "camera1": {
            "hardware_id": "SYN-A", "orientation_degrees": 0, "roi": [16, 8, 7, 5],
            "exposure_time_us": 1000, "gain_db": 1.5, "black_level": 0.25, "gamma": 1.0,
            "reverse_horizontal": false, "reverse_vertical": false,
        },
    });
    let problems = |section: &str, name: &str, value: serde_json::Value| {
        let mut applied = applied.clone();
        applied[section][name] = value;
        let copy = Copy::of("valid.h5").edit(|root| {
            let configuration = root.at(CONFIGURATION);
            configuration.text("resolved_configuration_json", &applied.to_string());
        });
        let mut problems = copy.problems();
        problems.retain(|problem| problem.starts_with("Camera_1: settings/"));
        problems
    };
    assert!(problems("camera1", "gain_db", 1.5.into()).is_empty());
    for (section, name, value) in [
        ("camera", "pixel_format", "Mono10".into()),
        ("camera1", "roi", serde_json::json!([16, 8, 7, 5, 0])),
        ("camera1", "exposure_time_us", 1000.5.into()),
        ("camera1", "gain_db", "1.5".into()),
        ("camera1", "black_level", 0.into()),
        ("camera1", "gamma", true.into()),
        ("camera1", "reverse_horizontal", true.into()),
        ("camera1", "reverse_vertical", 0.into()),
    ] {
        let problem = format!("settings/{name} contradicts the applied configuration");
        let found = problems(section, name, value);
        assert!(found.contains(&format!("Camera_1: {problem}")), "{found:?}");
    }
}

/// The last image would get the time of the frame that was dropped before it.
#[test]
fn images_have_the_times_of_their_observations() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let times = [7000000300_i64, 7010000300, 7020000300, 7030000300];
        root.at(CAMERA_3).column("timestamp_ns", &times);
    });
    let problem = "accepted observations do not have the times of their images";
    let place = "/Video/Camera_3/observations/timestamp_ns";
    assert_eq!(copy.problems(), [format!("{place}: {problem}")]);
}

#[test]
fn settings_must_be_finite_numbers() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for name in ["gain_db", "exposure_time_us", "black_level", "gamma"] {
            let copy = Copy::of("valid.h5").edit(|root| {
                let settings = root.at(CAMERA_1).at("settings");
                settings.set_attr_numeric(name, &value).unwrap();
            });
            let problem = format!("Camera_1: settings/{name} must be a finite number");
            assert!(copy.problems().contains(&problem), "{name} {value}");
            assert!(matches!(copy.open().playback(), Playback::Refused(_)));
        }
    }
}

#[test]
fn reported_losses_are_the_observations_without_an_image() {
    let cases = [
        (2002, 3, "dropped_frame"),
        (2003, 2, "dropped_frame"),
        (2003, 3, "corrupt_frame"),
    ];
    for (frame, row, kind) in cases {
        let copy = Copy::of("dropped-frame.h5").edit(|root| {
            let entry = format!(
                r#"{{"camera_id": "SYN-C", "expected_position": {row}, "frame_id": {frame},
                    "kind": "{kind}", "reported_by_transport": true,
                    "source": "framegrabber_sdk"}}"#
            );
            root.at(RECORDING).texts("evidence", &[&entry]);
        });
        let problem = "/Video/Camera_3/observations: \
                       evidence contradicts the observations without an image";
        let problems = copy.problems();
        assert!(problems.iter().any(|p| p == problem), "{problems:#?}");
    }
}

#[test]
fn a_wrong_boundary_is_an_error_also_in_a_recording_with_losses() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        root.at(TRIGGER)
            .column("boundary_frame_id", &[1001_u64, 2000]);
    });
    let problem = "Camera_3: last pre-trigger boundary contradicts ordinal positions";
    let problems = copy.problems();
    assert!(problems.iter().any(|p| p == problem), "{problems:#?}");
    let playback = copy.open().playback().clone();
    assert!(
        matches!(playback, Playback::PositionsUnknown(_)),
        "{playback:?}"
    );
}

#[test]
fn evidence_and_boundaries_are_about_stored_cameras() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let entry = r#"{"camera_id": "SYN-X", "kind": "dropped_frame", "source": "other"}"#;
        root.at(RECORDING).texts("evidence", &[entry]);
        let trigger = root.at(TRIGGER);
        trigger.texts("boundary_camera_id", &["SYN-A", "SYN-X"]);
    });
    let problems = copy.problems();
    for problem in [
        "recording: evidence is about a camera that is not stored",
        "recording: losses do not describe the evidence",
        "/Video/recording/recording_trigger: inconsistent boundary camera coverage",
    ] {
        assert!(problems.iter().any(|p| p == problem), "{problems:#?}");
    }
}

#[test]
fn settings_that_are_gone_are_not_taken_for_settings_that_were_never_stored() {
    let settings = (
        "resolved_configuration_json",
        r#"{"schema_version": 2,
            "camera1": {"hardware_id": "SYN-A", "orientation_degrees": 0},
            "camera3": {"hardware_id": "SYN-C", "orientation_degrees": 90}}"#,
    );
    let digest = ("configuration_sha256", "an unimportant value");
    let errors_with = |texts: &[(&str, &str)]| {
        let copy = Copy::of("valid.h5").edit(|root| {
            root.at(RECORDING).delete_link("configuration").unwrap();
            let configuration = root.at(RECORDING).create_group("configuration").unwrap();
            for (name, number) in [
                ("fps", 100),
                ("pre_trigger_frames", 2),
                ("post_trigger_frames", 3),
            ] {
                configuration.number(name, number);
            }
            for (name, value) in texts {
                configuration.text(name, value);
            }
        });
        let recording = copy.open();
        let errors = recording.findings().errors();
        errors.map(ToString::to_string).collect::<Vec<_>>()
    };
    let missing = "missing, but the file has configuration_sha256";
    let of_settings = format!("configuration/resolved_configuration_json: {missing}");
    let of_file = format!("/Video/recording/configuration/effective-session.toml: {missing}");
    assert_eq!(errors_with(&[digest]), [of_settings, of_file]);
    // Older recorders stored neither or no digest.
    assert_eq!(errors_with(&[settings]), [""; 0]);
    assert_eq!(errors_with(&[]), [""; 0]);
}

#[test]
fn an_unknown_source_of_frame_ids_is_an_error_with_and_without_losses() {
    for name in ["valid.h5", "dropped-frame.h5"] {
        let copy = Copy::of(name).patch(|bytes| {
            let source = b"sdk-dma-number";
            let mut parts = bytes.windows(source.len());
            let position = parts.position(|part| part == source).unwrap();
            bytes[position] ^= 1;
        });
        let errors: Vec<_> = copy.problems();
        let problem = "Camera_1: unsupported identifier provenance";
        assert!(errors.iter().any(|p| p == problem), "{name} {errors:#?}");
    }
}

#[test]
fn a_camera_has_one_boundary_also_in_a_recording_with_losses() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        root.at(TRIGGER)
            .texts("boundary_camera_id", &["SYN-A", "SYN-A"]);
    });
    let problem = "/Video/recording/recording_trigger: inconsistent boundary camera coverage";
    let problems = copy.problems();
    assert!(problems.iter().any(|p| p == problem), "{problems:#?}");
}

/// The images cannot replace the observation, because one of them can be missing
/// before the trigger.
#[test]
fn a_boundary_is_not_compared_with_a_frame_whose_number_is_unknown() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let available = [true, false, true, true, true].map(rust_hdf5::types::HBool::from);
        let observations = root.at(CAMERA_3).at("observations");
        observations.column("frame_id_available", &available);
        root.at(TRIGGER)
            .column("boundary_frame_id", &[1001_u64, 2005]);
    });
    let problem = "Camera_3: last pre-trigger boundary contradicts ordinal positions";
    let problems = copy.problems();
    assert!(!problems.iter().any(|p| p == problem), "{problems:#?}");
}

/// The other camera lost a frame, and only a known counter tells where.
#[test]
fn an_undeclared_source_of_frame_ids_gives_no_positions_after_a_loss() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let ids = [1000, 1001, 1002, 1003, 1004];
        root.at(CAMERA_1).frame_ids(&ids, "unknown");
    });
    let problem = "camera1: unknown frame identifier provenance";
    let playback = Playback::PositionsUnknown(problem.into());
    assert_eq!(copy.open().playback(), &playback);
}

#[test]
fn the_session_file_has_the_applied_settings() {
    let sound = [
        "[camera1]\nroi = [16, 8, 7, 5]\nhardware_id = 'SYN-A'",
        // The default is not that of the camera that has its own value.
        "[camera]\nroi = [16, 8, 7, 5]\n[camera3]\nroi = [16, 8, 4, 300]",
        "[hardware]\nframe_rate_hz = 100\n[recording]\npre_trigger_frames = 0b10",
        // The applied settings of older recordings do not have these.
        "[hardware]\npulse_width_us = 3\n[preview]\nenabled = true\n[camera]\ngain_db = 1.5",
        "",
    ];
    let damaged = [
        ("[camera1]\nroi = [17, 8, 7, 5]", "camera1.roi"),
        ("[camera1]\nroi = [16, 8, 7]", "camera1.roi"),
        ("[camera3]\nhardware_id = 'SYN-A'", "camera3.hardware_id"),
        ("[camera3]\nhardware_id = 2030-01-02", "camera3.hardware_id"),
        ("[camera]\nroi = [16, 8, 7, 5]", "camera.roi"),
        (
            "[hardware]\nframe_rate_hz = 100.1",
            "hardware.frame_rate_hz",
        ),
        (
            "[recording]\npre_trigger_frames = 3",
            "recording.pre_trigger_frames",
        ),
        (
            "[recording]\npre_trigger_frames = true",
            "recording.pre_trigger_frames",
        ),
        ("camera1 = 5", "camera1"),
    ];
    let with = |text: &str| {
        let text = format!("schema_version = 2\n{text}\n");
        let copy = Copy::of("valid.h5").edit(|root| root.at(CONFIGURATION).session_file(&text));
        let recording = copy.open();
        assert!(matches!(recording.playback(), Playback::Ready(_)));
        let result = recording
            .effective_toml()
            .map(|found| assert_eq!(found, text));
        (copy.problems(), result)
    };
    for text in sound {
        assert_eq!(with(text), (vec![], Ok(())), "{text}");
    }
    for (text, key) in damaged {
        let problem = format!("{key} contradicts the applied configuration");
        let place = "/Video/recording/configuration/effective-session.toml";
        let refusal = format!("invalid embedded effective-session.toml: {problem}");
        let expected = (vec![format!("{place}: {problem}")], Err(refusal));
        assert_eq!(with(text), expected, "{text}");
    }
}

/// The other camera lost a frame, which says nothing about this one.
#[test]
fn a_loss_of_one_camera_does_not_explain_a_jump_of_another_one() {
    let with_last = |camera: &str, columns: [&[u64]; 2]| {
        let copy = Copy::of("dropped-frame.h5").edit(|root| {
            let camera = root.at(camera);
            camera.at("observations").column("frame_id", columns[0]);
            camera.frame_ids(columns[1], "sdk-dma-number");
        });
        copy.problems()
    };
    let jump = "a jump in the frame numbers has no evidence of a loss";
    let ids = [1000, 1001, 1002, 1003, 1005];
    let problems = with_last(CAMERA_1, [&ids; 2]);
    assert!(
        problems.contains(&format!("Camera_1: {jump}")),
        "{problems:#?}"
    );

    // Its own loss explains one jump and not the other.
    let (seen, stored) = ([2000, 2001, 2002, 2003, 2005], [2000, 2001, 2002, 2005]);
    let problems = with_last(CAMERA_3, [&seen, &stored]);
    assert!(
        problems.contains(&format!("Camera_3: {jump}")),
        "{problems:#?}"
    );
    let (seen, stored) = ([2000, 2001, 2002, 2003, 2004], [2000, 2001, 2002, 2004]);
    let problems = with_last(CAMERA_3, [&seen, &stored]);
    assert!(!problems.iter().any(|p| p.contains(jump)), "{problems:#?}");
}

#[test]
fn a_jump_is_reported_for_every_camera_that_has_one() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        for (camera, first) in [(CAMERA_1, 1000), (CAMERA_3, 2000)] {
            let camera = root.at(camera);
            let ids = [0, 1, 2, 3, 9].map(|step| first + step);
            camera.at("observations").column("frame_id", &ids);
            let stored = match first {
                1000 => &ids[..],
                _ => &[2000, 2001, 2002, 2009],
            };
            camera.frame_ids(stored, "sdk-dma-number");
        }
    });
    let problems = copy.problems();
    for camera in ["Camera_1", "Camera_3"] {
        let jump = format!("{camera}: a jump in the frame numbers has no evidence of a loss");
        assert!(problems.contains(&jump), "{problems:#?}");
    }
}

/// The Python recorder writes every text with exactly as many bytes as it has.
#[test]
fn a_text_has_the_length_that_it_declares() {
    let zeros = |text: &str, from: usize, to: usize| {
        Copy::of("valid.h5").patch(|bytes| {
            let mut parts = bytes.windows(text.len());
            let start = parts.position(|part| part == text.as_bytes()).unwrap();
            bytes[start + from..start + to].fill(0);
        })
    };
    let session = "schema_version = 2\n# måling\n[camera1]\nhardware_id = \"SYN-A\"\n";
    for (from, to) in [
        (19, session.len()),
        (session.len() - 1, session.len()),
        (20, 21),
    ] {
        let copy = zeros(session, from, to);
        let error = copy.open().effective_toml().unwrap_err();
        let problem = "a text has zeros where its characters should be";
        let expected = format!("invalid embedded effective-session.toml: {problem}");
        assert_eq!(error, expected);
        let place = "/Video/recording/configuration/effective-session.toml";
        assert_eq!(copy.problems(), [format!("{place}: {problem}")]);
    }
    for text in [
        "/synthetic/clip.h5",
        "Ctrl+R",
        "front-gpi0",
        "writer_busy",
        "host-monotonic",
    ] {
        for (from, to) in [(0, text.len()), (text.len() - 1, text.len()), (1, 2)] {
            let copy = zeros(text, from, to);
            assert!(!copy.problems().is_empty(), "{text} {from}..{to}");
        }
    }
}

#[test]
fn settings_are_in_the_ranges_of_the_recorder() {
    let cases = [
        ("exposure_time_us", 0.0, "positive"),
        ("exposure_time_us", -1000.0, "positive"),
        (
            "exposure_time_us",
            10_000.5,
            "at most the time between two frames",
        ),
        ("gamma", -1.0, "positive"),
        ("gamma", 0.0, "positive"),
        ("gain_db", -0.5, "at least 0"),
    ];
    for (name, value, range) in cases {
        let copy = Copy::of("valid.h5").edit(|root| {
            let settings = root.at(CAMERA_1).at("settings");
            settings.set_attr_numeric(name, &value).unwrap();
        });
        let problem = format!("Camera_1: settings/{name} must be {range}");
        let problems = copy.problems();
        assert!(problems.contains(&problem), "{problems:#?}");
    }
    let sound = Copy::of("valid.h5").edit(|root| {
        let settings = root.at(CAMERA_1).at("settings");
        for (name, value) in [
            ("exposure_time_us", 10_000.0),
            ("gain_db", 0.0),
            ("black_level", -2.0),
        ] {
            settings.set_attr_numeric(name, &value).unwrap();
        }
    });
    assert_eq!(sound.problems(), [""; 0]);
    let copy = Copy::of("bare.h5").edit(|root| {
        let settings = root.at(CAMERA_1).at("settings");
        settings
            .set_attr_numeric("reverse_vertical", &1_i64)
            .unwrap();
    });
    let problem = "Camera_1: settings/reverse_vertical must be a Boolean";
    assert_eq!(copy.problems(), [problem]);
    for roi in [[-16_i64, 8, 3, 2], [16, -8, 3, 2]] {
        let copy = Copy::of("bare.h5").edit(|root| {
            let settings = root.at(CAMERA_1).at("settings");
            settings.set_attr_array_numeric("roi", &roi).unwrap();
        });
        let problem = "Camera_1: settings/roi must start inside the sensor";
        assert_eq!(copy.problems(), [problem]);
    }
}

#[test]
fn no_command_of_the_acknowledgement_ends_before_it_starts() {
    for level in ["high", "low"] {
        let copy = Copy::of("valid.h5").edit(|root| {
            let started = format!("acknowledgement_{level}_started_ns");
            root.at(TRIGGER).number(&started, 7_015_000_107);
        });
        let place = "/Video/recording/recording_trigger";
        let problem = format!("acknowledgement_{level}_completed_ns is before its start");
        assert_eq!(copy.problems(), [format!("{place}: {problem}")]);
    }
    let copy = Copy::of("valid.h5").edit(|root| {
        let trigger = root.at(TRIGGER);
        trigger.number("acknowledgement_high_completed_ns", 7_015_000_103);
        trigger.number("acknowledgement_high_started_ns", 7_015_000_103);
    });
    assert_eq!(copy.problems(), [""; 0], "both at the same time");
    // Python writes this if the pulse still lasts when the file is written.
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at(TRIGGER)
            .number("acknowledgement_low_completed_ns", 0);
    });
    assert_eq!(copy.problems(), [""; 0]);
}

/// Python adds a text to a dictionary when a row needs it for the first time.
#[test]
fn codes_of_a_dictionary_are_in_the_order_of_their_first_use() {
    let cases: [([u32; 5], &[&str], bool); 6] = [
        ([0, 1, 0, 1, 2], &["a", "b", "c"], true),
        ([1, 0, 0, 1, 1], &["a", "b"], false),
        ([0, 0, 2, 1, 1], &["a", "b", "c"], false),
        ([0, 0, 0, 0, 0], &["a", "b"], false),
        ([0, 0, 0, 1, 0], &["a"], false),
        ([0, 0, 2, 0, 0], &["a", "b"], false),
    ];
    for (codes, texts, is_sound) in cases {
        let copy = Copy::of("valid.h5").edit(|root| {
            let observations = root.at(CAMERA_1).at("observations");
            observations.dictionary("clock_source", &codes, texts);
        });
        let problem = "/Video/Camera_1/observations/clock_source: \
                       clock_source: invalid dictionary code";
        let problems = copy.problems();
        assert_eq!(problems, if is_sound { vec![] } else { vec![problem] });
    }
}

/// Nothing in a recording depends on these, so they are only wrong by themselves.
#[test]
fn statistics_are_no_negative_numbers() {
    let cases = [
        ("stall_count", -1.0),
        ("interval_stddev_ns", -0.5),
        ("segment_rate_hz", -99.5),
    ];
    for (name, value) in cases {
        let copy = Copy::of("valid.h5").edit(|root| {
            let timing = root.at(CAMERA_1).at("timing");
            timing.set_attr_numeric(name, &value).unwrap();
        });
        let problem = format!("Camera_1: timing/{name} must be a nonnegative number");
        assert_eq!(copy.problems(), [problem]);
        assert!(matches!(copy.open().playback(), Playback::Ready(_)));
    }
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at(CONFIGURATION).number("configuration_revision", -1);
        // Python stores this for a rate that it could not measure.
        let timing = root.at(CAMERA_1).at("timing");
        timing
            .set_attr_numeric("observed_rate_hz", &f64::NAN)
            .unwrap();
    });
    let problem = "configuration: configuration_revision must be a nonnegative integer";
    assert_eq!(copy.problems(), [problem]);
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at(CONFIGURATION).number("configuration_revision", 0);
    });
    assert_eq!(copy.problems(), [""; 0]);
}
