//! What `inspect` says about a file.

use crate::edit::{
    CAMERA_1, CAMERA_3, CONFIGURATION, Copy, Edit, Images, RECORDING, TRIGGER, fixture,
};
use cam_recorder_recording::report::Report;
use rust_hdf5::{H5Group, types::HBool};
use serde_json::{Value, json};
use std::path::Path;

const FIXTURES: [&str; 3] = ["valid", "dropped-frame", "unfinished.incomplete"];

fn json(path: &Path) -> Value {
    let json = Report::new(path).json(&json!({"command": "added"}));
    assert!(json.is_ascii());
    serde_json::from_str(&json).unwrap()
}

/// The expected reports were written by the viewer of the Python recorder.
#[test]
fn json_reports_agree_with_the_viewer_of_the_python_recorder() {
    for name in FIXTURES {
        let expected = std::fs::read_to_string(fixture(&format!("{name}.inspect.json")));
        let expected: Value = serde_json::from_str(&expected.unwrap()).unwrap();
        let path = fixture(&format!("{name}.h5"));
        assert!(!Report::new(&path).has_errors());

        let mut actual = json(&path);
        let actual = actual.as_object_mut().unwrap();
        assert_eq!(actual.remove("command").unwrap(), "added");
        let shown_path = actual.remove("path").unwrap();
        let shown_path = shown_path.as_str().unwrap();
        assert!(shown_path.ends_with(&format!("{name}.h5")));
        // The Python viewer does not count what it reads to find the objects.
        let bytes_read = actual.remove("metadata_bytes_read").unwrap();
        assert!(bytes_read.as_u64() > Some(1000));
        // The Python viewer does not look at the name.
        let is_finished = name != "unfinished.incomplete";
        assert_eq!(actual.remove("published").unwrap(), is_finished);
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(actual.remove(key).as_ref(), Some(value), "{name}: {key}");
        }
        assert!(actual.is_empty(), "{name}: {actual:?}");
    }
}

/// These have the same words as the output of the Python viewer, which breaks
/// long lines.
#[test]
fn text_reports_are_complete() {
    for name in FIXTURES {
        let expected = std::fs::read_to_string(fixture(&format!("{name}.inspect.txt")));
        let text = Report::new(&fixture(&format!("{name}.h5"))).text();
        let (first, others) = text.split_once('\n').unwrap();
        assert!(first.starts_with("Recording artifact: "));
        assert!(first.ends_with(&format!("{name}.h5")));
        assert_eq!(others, expected.unwrap(), "{name}");
    }
}

/// Looks for whole lines, without their indentation.
fn assert_lines(copy: &Copy, lines: &[&str]) {
    let text = Report::new(&copy.path).text();
    for line in lines {
        assert!(text.lines().any(|l| l.trim() == *line), "{line}\n{text}");
    }
}

#[test]
fn a_complete_recording_with_an_unfinished_name_is_shown_as_not_published() {
    let copy = Copy::named("valid.h5", "clip.incomplete.h5");
    let warning = "The recording is complete, but it was not published: \
                   its file still has the name of an unfinished one";
    assert_lines(
        &copy,
        &[
            "publication=complete (not published); capture complete=yes; valid=yes",
            &format!("Warning: {warning}"),
        ],
    );
    let report = json(&copy.path);
    assert_eq!(report["published"], false);
    assert_eq!(report["recording"]["completion_state"], "complete");
    assert_eq!(report["warnings"], json!([warning]));
    assert!(!Report::new(&copy.path).has_errors());
}

#[test]
fn text_shows_what_went_wrong() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let recording = root.at(RECORDING);
        recording.text("completion_state", "verification_failed");
        root.at(TRIGGER)
            .text("acknowledgement_failure", "no \u{1b}[2J answer\n");
        let rejected = recording.at("rejected_triggers");
        rejected.number("omitted_count", 3);
        rejected.text("limit", "configured_input");
    });
    assert_lines(
        &copy,
        &[
            "publication=verification_failed; capture complete=yes; valid=no",
            "Acknowledgement failure: no \\u{1b}[2J answer\\u{a}",
            "Warning: HDF5 omitted 3 rejection details after the configured_input limit. \
             See runtime.jsonl for the full history.",
        ],
    );
}

#[test]
fn text_shows_the_values_of_every_camera_and_of_the_configuration() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let configuration = root.at(CONFIGURATION);
        configuration.number("configuration_revision", 41);
        configuration.text("configuration_sha256", "applied");
        configuration.text("requested_configuration_sha256", "requested");
        root.at(TRIGGER).text("request_source", "front-gpi3");
        root.at(TRIGGER).number("request_detected_ns", 11);
        root.at(TRIGGER)
            .number("acknowledgement_high_started_ns", 12);
        root.at(TRIGGER)
            .number("acknowledgement_high_completed_ns", 13);
        root.at(TRIGGER)
            .number("acknowledgement_low_started_ns", 14);
        root.at(TRIGGER)
            .number("acknowledgement_low_completed_ns", 15);

        let camera = root.at(CAMERA_3);
        let settings = camera.at("settings");
        settings.boolean("reverse_horizontal", false);
        settings.boolean("reverse_vertical", true);
        let timing = camera.at("timing");
        for (name, rate) in [
            ("configured_rate_hz", 100.5),
            ("observed_rate_hz", 99.00990099009901),
            ("receive_rate_hz", 98.25),
            ("segment_rate_hz", 97.0),
        ] {
            timing.set_attr_numeric(name, &rate).unwrap();
        }
        let observations = camera.at("observations");
        let sources = ["exposure-start", ""];
        observations.dictionary("device_clock_source", &[0, 1, 1, 0, 0], &sources);
        observations.dictionary("clock_source", &[0; 5], &["host-\u{202e}boot"]);
        let has_ticks = [true, false, true, true, false].map(HBool::from);
        observations.column("raw_ticks_available", &has_ticks);
        let accounting = root.at(CAMERA_1).at("accounting");
        accounting.number("framegrabber_overflow_count", 0);
    });
    assert_lines(
        &copy,
        &[
            "Configuration: revision 41; configured FPS 100.0; pre/post 2/3 frames",
            "Applied SHA-256: applied",
            "Requested SHA-256: requested",
            "Trigger: logical position 2; request source front-gpi3; input Ctrl+R",
            "Host timing (ns): request=11; boundary committed=7015000102",
            "Acknowledgement command brackets (host ns): high=[12, 13]; low=[14, 15]; \
             startup route validated=yes",
            "Reversal: horizontal=no, vertical=yes; orientation 270 degrees",
            "FPS: configured=100.5; observed=99.00990099009901; receive=98.25; segment=97.0; \
             clock=sdk-dma-transfer",
            "Device clocks: unavailable=2, exposure-start=3",
            "Observation clocks: host-\\u{202e}boot=5",
            "Accounting: accepted_frames=5, camera_dropped_frame_count=0, \
             camera_frame_corrupt_count=0, expected_input_pulses=5, \
             framegrabber_overflow_count=0, generated_camera_triggers=5, \
             incomplete_frame_count=0, source=framegrabber_sdk, transport_events=0, \
             trigger_count_tolerance=0",
        ],
    );
    let observations = &json(&copy.path)["cameras"][1]["observations"];
    assert_eq!(observations["raw_ticks_available_count"], 3);
    assert_eq!(observations["device_timestamp_available_count"], 5);
}

#[test]
fn text_says_what_is_not_in_the_file() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let recording = root.at(RECORDING);
        recording.delete_link("losses").unwrap();
        recording.delete_link("evidence").unwrap();
        recording.delete_link("rejected_triggers").unwrap();
        recording.delete_link("recording_trigger").unwrap();
        let camera = root.at(CAMERA_1);
        camera.delete_link("accounting").unwrap();
        camera.delete_link("frame_id").unwrap();
        let ids = [2000, 2001, 2002, 2003, 2004];
        root.at(CAMERA_3).frame_ids(&ids, "another\ncounter");
    });
    assert_lines(
        &copy,
        &[
            "Trigger: logical position 2; request source unavailable; input unavailable",
            "Last pre-boundary frame IDs: hardware unavailable; frames unavailable",
            "Rejected requests attached to artifact: unavailable; reasons unavailable",
            "Integrity evidence: unavailable entries; kinds unavailable",
            "Loss descriptions: unavailable",
            "Accounting: unavailable",
            "Frame ID source: unavailable",
            "Frame ID source: another\\u{a}counter",
            "Error: /Video/recording/losses: missing required dataset losses",
        ],
    );
}

#[test]
fn many_problems_are_counted_and_not_all_shown() {
    let copy = Copy::of("valid.h5").edit(|root| {
        for number in 0..70 {
            let name = format!("Extra\u{7}{number}");
            root.at("Video").create_group(&name).unwrap();
        }
    });
    assert_lines(
        &copy,
        &[
            "Error: 6 more are not shown",
            "Error: /Video/Extra\\u{7}43: unexpected video member: Extra\\u{7}43",
        ],
    );
    let report = json(&copy.path);
    assert_eq!(report["errors_omitted"], 6);
    assert_eq!(report["errors"].as_array().unwrap().len(), 64);
}

#[test]
fn cameras_are_in_the_order_of_their_numbers() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let video = root.at("Video");
        video.link("Camera_10", "/Video/Camera_1").unwrap();
        video.link("Camera_2", "/Video/Camera_3").unwrap();
        video.delete_link("Camera_1").unwrap();
        video.delete_link("Camera_3").unwrap();
    });
    let report = json(&copy.path);
    let groups = [0, 1].map(|camera| &report["cameras"][camera]["group"]);
    assert_eq!(groups, ["Camera_2", "Camera_10"]);
    assert_eq!(
        copy.problems(),
        ["/Video: configured camera slot contradicts stored camera group"]
    );
}

#[test]
fn numbers_are_not_changed_by_the_report() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let camera = root.at(CAMERA_1);
        let rate = &99.00990099009901_f64;
        camera
            .at("timing")
            .set_attr_numeric("observed_rate_hz", rate)
            .unwrap();
        let digits = "-123456789012345678901234567890";
        camera.at("timing").text("drift_ns", digits);
        let evidence = r#"{"kind": "dropped_frame", "a": 115.33970337159295, "b": 99.00990099009901,
            "c": 1452.6206561575161}"#;
        root.at(RECORDING).texts("evidence", &[evidence]);
    });
    let text = Report::new(&copy.path).json(&json!({}));
    for line in [
        "\"observed_rate_hz\": 99.00990099009901,",
        "\"drift_ns\": -123456789012345678901234567890,",
        "\"a\": 115.33970337159295,",
        "\"b\": 99.00990099009901,",
        "\"c\": 1452.6206561575161,",
    ] {
        let is_there = text
            .lines()
            .any(|l| l.trim_end_matches(',').trim() == line.trim_end_matches(','));
        assert!(is_there, "{line}");
    }
}

/// A row that cannot be read is still a loss.
#[test]
fn damaged_evidence_is_counted() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let entries = [
            r#"{"kind": "dropped_frame", "camera_id": "SYN-C"}"#,
            "{\"kind",
        ];
        root.at(RECORDING).texts("evidence", &entries);
    });
    assert_lines(
        &copy,
        &["Integrity evidence: 2 entries; kinds dropped_frame=1"],
    );
    let report = json(&copy.path);
    assert_eq!(report["evidence"]["count"], 2);
    assert_eq!(report["evidence"]["by_camera"], json!({"SYN-C": 1}));

    let copy = Copy::of("valid.h5").edit(|root| root.at(RECORDING).texts("evidence", &["{"]));
    let losses = "recording: valid cannot be true with stored losses or failure evidence";
    assert!(copy.problems().iter().any(|p| p == losses));
}

#[test]
fn json_names_what_was_too_large_to_read() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let large = format!("{{\"a\":[0{}]}}", ",0".repeat(2_000_000));
        root.at(RECORDING).texts("evidence", &[&large]);
    });
    let report = json(&copy.path);
    assert_eq!(report["metadata_budget_exhausted"], true);
    let refusal = report["first_metadata_refusal"].as_object().unwrap();
    assert!(refusal["requested_bytes"].as_u64() > Some(64 << 20));
    assert_eq!(refusal["available_bytes"], 4 << 20);
}

/// Indentation would make this a hundred times larger.
#[test]
fn deeply_nested_evidence_does_not_flood_the_output() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let (open, close) = ("[".repeat(100), "]".repeat(100));
        let evidence = format!("{{\"a\":{open}0{}{close}}}", ",0".repeat(100_000));
        root.at(RECORDING).texts("evidence", &[&evidence]);
    });
    let text = Report::new(&copy.path).json(&json!({}));
    assert!(text.len() < 400_000, "{}", text.len());
    let report: Value = serde_json::from_str(&text).unwrap();
    let mut value = &report["evidence"]["entries"][0]["a"];
    for _ in 0..99 {
        value = &value[0];
    }
    assert_eq!(value.as_array().unwrap().len(), 100_001);
}

/// Many rows can share one long text.
#[test]
fn long_texts_that_many_rows_share_are_counted_quickly() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let texts = ["x", "y"].map(|end| "long".repeat(400_000) + end);
        let codes: Vec<_> = (0..100_000).map(|row| row % 2).collect();
        let observations = root.at(CAMERA_1).at("observations");
        observations.dictionary("clock_source", &codes, &[&texts[0], &texts[1]]);
    });
    let started = std::time::Instant::now();
    let recording = copy.open();
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    let observations = &recording.contents().cameras[0].observations;
    let counts = observations.clock_sources.as_ref().unwrap();
    assert_eq!(counts.values().collect::<Vec<_>>(), [&50_000, &50_000]);
}

#[test]
fn the_report_names_the_file_that_was_read() {
    let path = fixture("").join("..").join("data").join("valid.h5");
    let shown = json(&path)["path"].as_str().unwrap().to_owned();
    assert!(!shown.contains(".."), "{shown}");

    let copy = Copy::named("valid.h5", "måling \u{202e}5h.h5");
    let text = Report::new(&copy.path).text();
    let first = text.lines().next().unwrap();
    assert!(first.ends_with("måling \\u{202e}5h.h5"), "{first}");
}

/// This is what the file says, not what the recorder uses.
#[test]
fn json_describes_how_images_are_stored() {
    let change = |root: &H5Group| {
        let mut layout = Images::new([5, 5, 7], [2, 3, 4], 1);
        layout.filters.remove(0);
        root.at(CAMERA_1).images(&layout);
    };
    let report = json(&Copy::of("valid.h5").edit(change).path);
    assert_eq!(
        report["cameras"][0]["storage"],
        json!({"chunks": [2, 3, 4], "compression": null, "compression_opts": null,
               "shuffle": false, "fletcher32": true})
    );
}

/// Programs differ in which of two values they take.
#[test]
fn json_has_every_name_once() {
    let original = json(&fixture("valid.h5"));
    let copy = Copy::of("valid.h5").edit(|root| {
        for (group, report) in [
            (RECORDING, &original["recording"]),
            (CONFIGURATION, &original["configuration"]),
            (TRIGGER, &original["trigger"]),
            (CAMERA_3, &original["cameras"][1]),
        ] {
            let group = root.at(group);
            let stored = group.attr_names().unwrap();
            let names = report.as_object().unwrap().keys();
            for name in names.filter(|name| !stored.contains(name)) {
                group.number(name, 99);
            }
        }
        root.at(RECORDING).number("applied_configuration", 98);
    });
    let names = Names::of(&Report::new(&copy.path).json(&json!({})));
    assert_eq!(names.repeated, [""; 0]);
    let report = json(&copy.path);
    assert_eq!(report["recording"]["trigger_frame_index"], 2);
    assert_eq!(report["recording"]["applied_configuration"], 98);
    assert_eq!(report["cameras"][1]["available_frames"], 5);
    assert_eq!(report["cameras"][1]["group"], "Camera_3");
}

/// Finds names that an object has twice, which a [`Value`] cannot show.
#[derive(Default)]
struct Names {
    repeated: Vec<String>,
}

impl Names {
    fn of(json: &str) -> Self {
        let mut names = Self::default();
        let mut parser = serde_json::Deserializer::from_str(json);
        serde::de::DeserializeSeed::deserialize(&mut names, &mut parser).unwrap();
        names
    }
}

impl<'de> serde::de::DeserializeSeed<'de> for &mut Names {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, parser: D) -> Result<(), D::Error> {
        parser.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for &mut Names {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = std::collections::HashSet::new();
        while let Some(name) = map.next_key::<String>()? {
            map.next_value_seed(&mut *self)?;
            if !seen.insert(name.clone()) {
                self.repeated.push(name);
            }
        }
        Ok(())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut values: A) -> Result<(), A::Error> {
        while values.next_element_seed(&mut *self)?.is_some() {}
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
}
