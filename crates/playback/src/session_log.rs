//! What a recording does not know about its cameras but the log of its session
//! does.

use cam_recorder_events::{Decision, Decoded, EventBody, LogReader, Request, SegmentRef};
use cam_recorder_recording::{Attributes, Contents, FileState};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

const FILE_NAME: &str = "runtime.jsonl";

/// The settings of a recording as the hardware description in the log names them.
/// The region and the pixel format have the same name.
const HARDWARE_NAMES: [(&str, &str); 6] = [
    ("exposure_time_us", "exposure_us"),
    ("gain_db", "gain"),
    ("black_level", "black_level"),
    ("gamma", "gamma"),
    ("reverse_horizontal", "reverse_x"),
    ("reverse_vertical", "reverse_y"),
];

/// How long the cameras of the recorder need between the end of an exposure and
/// the start of the next one if the readout does not take longer: 263 µs, as
/// measured with several regions and exposures.
const PAUSE_US: std::ops::RangeInclusive<f64> = 200.0..=300.0;
/// Less than this moves no image to another pulse.
const ROUNDING_US: f64 = 1.0;

/// The request that made a recording. All three together identify it, even if
/// the files of several sessions were moved around.
struct AcceptedRequest<'a> {
    event_id: &'a str,
    detected_ns: i128,
    boundary_committed_ns: i128,
}

impl<'a> AcceptedRequest<'a> {
    fn of(contents: &'a Contents) -> Option<Self> {
        let attributes = &contents.trigger.as_ref()?.attributes;
        Some(Self {
            event_id: attributes.text("event_id")?,
            detected_ns: attributes.integer("request_detected_ns")?,
            boundary_committed_ns: attributes.integer("boundary_committed_ns")?,
        })
    }

    /// The acquisition and revision of this request, if it matches.
    fn segment_in<'log>(&self, request: &'log Request) -> Option<&'log SegmentRef> {
        let Decision::Accepted {
            segment,
            boundary_committed_ns,
        } = &request.decision
        else {
            return None;
        };
        let is_this = segment.event_id.as_str() == self.event_id
            && i128::from(request.detected_ns.0) == self.detected_ns
            && i128::from(boundary_committed_ns.0) == self.boundary_committed_ns;
        is_this.then_some(segment)
    }
}

/// What the log says about the cameras before a request.
#[derive(Default)]
struct Configured {
    /// By hardware ID, when the capture started.
    hardware: Map<String, Value>,
    /// The acquisition and settings that the hardware description belongs to.
    acquisition: u64,
    started_with: u64,
    /// All that were applied later, by their number.
    applied: BTreeMap<u64, Map<String, Value>>,
    /// The number of the one that the request was made with.
    requested_with: u64,
}

impl Configured {
    /// The settings of a camera at the request, and whether they have the names of
    /// the recording. Nothing if the log does not have them.
    fn settings(&self, id: &str) -> Option<(&Value, bool)> {
        if let Some(applied) = self.applied.get(&self.requested_with) {
            let mut cameras = applied.values();
            return Some((cameras.find(|camera| camera["hardware_id"] == id)?, true));
        }
        let is_current = self.started_with == self.requested_with;
        is_current.then_some((self.hardware.get(id)?.get("camera")?, false))
    }

    /// Whether a camera of the same model with the same format and image size needs
    /// another time to read out its sensor. Where the region lies does not matter,
    /// because the time depends on the number of its lines.
    fn has_other_readout(&self, camera: &Value) -> bool {
        let mut others = self.hardware.values().map(|other| &other["camera"]);
        others.any(|other| {
            let is_same = |name| other.pointer(name) == camera.pointer(name);
            ["/model", "/pixel_format", "/roi/2", "/roi/3"]
                .into_iter()
                .all(is_same)
                && !is_same("/sensor_readout_time_us")
        })
    }

    /// The first setting that the recording and the log both have, but not with
    /// the same value.
    fn contradiction(&self, id: &str, stored: &Attributes) -> Option<&'static str> {
        let (logged, has_same_names) = self.settings(id)?;
        let differs = |&&(name, of_hardware): &&(&'static str, &str)| {
            let logged = &logged[if has_same_names { name } else { of_hardware }];
            let number = stored.number(name).zip(logged.as_f64());
            let flag = stored.boolean(name).zip(logged.as_bool());
            number.is_some_and(|(stored, logged)| stored != logged)
                || flag.is_some_and(|(stored, logged)| stored != logged)
        };
        HARDWARE_NAMES.iter().find(differs).map(|&(name, _)| name)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Evidence<'a> {
    Beside(&'a Path),
    /// The recorder retains the hardware description at acceptance. A writer
    /// can finish after a replacement, when the current cameras are different.
    Captured(&'a Request, &'a [u8]),
}

impl Evidence<'_> {
    pub(crate) fn check_request(self, contents: &Contents) -> Result<(), String> {
        if let Self::Captured(accepted, _) = self {
            let segment = AcceptedRequest::of(contents)
                .and_then(|r| r.segment_in(accepted))
                .ok_or("the recording does not match the accepted request")?;
            check_revision(contents, segment.configuration_revision)?;
        }
        Ok(())
    }

    fn configuration(self, contents: &Contents) -> Result<Configured, String> {
        let request = AcceptedRequest::of(contents)
            .ok_or("the recording does not say which request it belongs to")?;
        match self {
            Self::Beside(path) => {
                let log = open_beside(path).map_err(|error| {
                    format!("there is no readable {FILE_NAME} beside the recording: {error}")
                })?;
                configuration_at(&request, log)
            }
            Self::Captured(accepted, cameras) => {
                let segment = request
                    .segment_in(accepted)
                    .ok_or("the recording does not match the accepted request")?;
                let hardware = serde_json::from_slice(cameras)
                    .map_err(|_| "the hardware description is unavailable")?;
                Ok(Configured {
                    hardware,
                    acquisition: segment.capture_acquisition_index.get(),
                    started_with: segment.configuration_revision,
                    requested_with: segment.configuration_revision,
                    ..Configured::default()
                })
            }
        }
    }
}

fn check_revision(contents: &Contents, requested_with: u64) -> Result<(), String> {
    if let Some(revision) = contents
        .configuration
        .attributes
        .integer("configuration_revision")
        && revision != i128::from(requested_with)
    {
        return Err("the recording and its request have different settings revisions".into());
    }
    Ok(())
}

/// The sensor readout time in microseconds of every camera of a recording, as
/// the hardware reported it when the capture started. Fails if the recording and
/// the log do not agree about its other settings.
pub(crate) fn readout_times_us(
    evidence: Evidence<'_>,
    contents: &Contents,
) -> Result<Vec<f64>, String> {
    let configured = evidence.configuration(contents)?;
    check_revision(contents, configured.requested_with)?;
    let period_us = contents.configuration.frame_rate().map(|rate| 1e6 / rate);
    let mut times = Vec::new();
    for camera in &contents.cameras {
        let id = camera.hardware_id.as_deref().unwrap_or_default();
        let time = || {
            let settings = camera.settings.as_ref();
            let settings = settings.ok_or("the settings of the camera are unknown")?;
            let hardware = configured.hardware.get(id);
            let hardware = hardware.and_then(|hardware| hardware.get("camera"));
            let hardware = hardware.ok_or("the session log does not describe this camera")?;
            let time = readout_time_us(hardware, settings)?;
            if !is_confirmed(hardware, time)? && configured.has_other_readout(hardware) {
                return Err("the sensor readout time differs from that of an equal camera".into());
            }
            if period_us.is_some_and(|period| time > period + ROUNDING_US) {
                return Err("the sensor readout time is longer than the period".into());
            }
            match configured.contradiction(id, settings) {
                Some(name) => Err(format!("settings/{name} contradicts the session log")),
                None => Ok(time),
            }
        };
        times.push(time().map_err(|problem| format!("{}: {problem}", camera.name))?);
    }
    Ok(times)
}

/// Changes when the log beside a recording appears or grows.
pub(crate) fn state(recording: &Path) -> Option<FileState> {
    let metadata = path_beside(recording).and_then(|path| path.metadata());
    Some(FileState::of(&metadata.ok()?))
}

fn path_beside(recording: &Path) -> io::Result<PathBuf> {
    // A link can lead to a recording in another directory.
    Ok(recording.canonicalize()?.with_file_name(FILE_NAME))
}

fn open_beside(recording: &Path) -> io::Result<BufReader<File>> {
    let path = path_beside(recording)?;
    // Opening a pipe would wait for somebody who writes to it.
    if !path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    File::open(path).map(BufReader::new)
}

/// The last configuration before a request.
fn configuration_at(request: &AcceptedRequest, log: impl BufRead) -> Result<Configured, String> {
    let mut configured = Err("the session log has no hardware configuration".to_owned());
    let mut explicit = false;
    let mut reader = LogReader::new(log);
    while let Some(entry) = reader.next() {
        let record = match entry.content {
            Ok(record) => record,
            Err(problem) => {
                // The line can have been a newer configuration.
                configured = Err(format!("line {} of the session log: {problem}", entry.line));
                continue;
            }
        };
        match record.body {
            Decoded::Event(EventBody::TuningUnlocked(event)) => {
                explicit |= event.explicit_restarts;
            }
            Decoded::Event(EventBody::TuningLocked(event)) => {
                // A fresh history count also identifies an explicit session
                // when the unlock and restart markers have been lost.
                explicit |= event.pre_trigger_frames.is_some();
            }
            Decoded::Event(EventBody::TuningRestarting(_)) => {
                explicit = true;
                configured = Err("the new acquisition has no hardware configuration".into());
            }
            Decoded::Event(EventBody::HardwareConfiguration(hardware)) => {
                configured = Ok(Configured {
                    hardware: hardware.cameras,
                    acquisition: record.acquisition_index.get(),
                    started_with: record.configuration_revision,
                    ..Configured::default()
                });
            }
            Decoded::Event(EventBody::ConfigurationApplied(applied)) => {
                if let Ok(configured) = &mut configured {
                    let settings = applied.resolved_configuration;
                    let number = record.configuration_revision;
                    configured.applied.insert(number, settings);
                }
            }
            Decoded::Event(EventBody::Request(found)) => {
                if let Some(segment) = request.segment_in(&found) {
                    let configured = configured?;
                    if configured.acquisition != segment.capture_acquisition_index.get()
                        || segment.capture_acquisition_index != record.acquisition_index
                    {
                        return Err(
                            "the hardware description belongs to another acquisition".into()
                        );
                    }
                    // Older sessions can apply settings in place. With explicit
                    // restarts the full transition has to prove this acquisition.
                    if explicit
                        && (!reader.is_consistent_so_far()
                            || configured.started_with != segment.configuration_revision)
                    {
                        return Err(
                            "the log does not confirm the camera settings after tuning".into()
                        );
                    }
                    return Ok(Configured {
                        requested_with: segment.configuration_revision,
                        ..configured
                    });
                }
            }
            Decoded::Invalid(problem)
                if matches!(
                    record.name.as_str(),
                    "hardware-configuration"
                        | "tuning-restarting"
                        | "tuning-unlocked"
                        | "tuning-locked"
                ) =>
            {
                explicit |= record.name != "hardware-configuration";
                configured = Err(format!("line {} of the session log: {problem}", entry.line));
            }
            _ => {}
        }
    }
    Err("the session log beside the recording does not contain its request".into())
}

/// The time depends on the region and the pixel format, which can have been
/// changed since the capture started.
fn readout_time_us(hardware: &Value, settings: &Attributes) -> Result<f64, String> {
    let region = settings.integers::<4>("roi");
    let logged = hardware["roi"].as_array().and_then(|values| {
        let values = values.iter().map(|value| value.as_i64().map(i128::from));
        values.collect::<Option<Vec<_>>>()
    });
    let same_region = region.is_some_and(|region| logged.as_deref() == Some(&region));
    let format = settings.text("pixel_format");
    if !same_region || format.is_none() || hardware["pixel_format"].as_str() != format {
        return Err("the camera was set up differently when the session log described it".into());
    }
    let time = hardware["sensor_readout_time_us"].as_f64();
    time.filter(|time| time.is_finite() && *time > 0.0)
        .ok_or_else(|| "the session log has no sensor readout time".into())
}

/// Compares the readout time with the maximum rate of the camera, which depends
/// either on it or on the exposure, whatever takes longer. Fails if neither
/// explains the rate. Says whether only the readout time does.
fn is_confirmed(hardware: &Value, readout_us: f64) -> Result<bool, String> {
    let maximum_hz = hardware["maximum_acquisition_rate_hz"].as_f64();
    let maximum_hz = maximum_hz.filter(|rate| rate.is_finite() && *rate > 0.0);
    let shortest_us = 1e6
        / maximum_hz.ok_or(
            "the session log has no maximum rate that the sensor readout time can be compared with",
        )?;
    let exposure_us = hardware["exposure_us"].as_f64();
    let is_exposure = exposure_us.is_some_and(|time| PAUSE_US.contains(&(shortest_us - time)));
    if (shortest_us - readout_us).abs() <= ROUNDING_US {
        return Ok(!is_exposure);
    }
    if is_exposure && readout_us < shortest_us {
        return Ok(false);
    }
    Err("the sensor readout time contradicts the maximum rate of the camera".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::Event;
    use cam_recorder_recording::Recording;
    use serde_json::json;

    const REQUEST: AcceptedRequest = AcceptedRequest {
        event_id: "/synthetic/b.h5",
        detected_ns: 500,
        boundary_committed_ns: 700,
    };

    fn line(event: &str, body: Value) -> String {
        let mut line = json!({
            "event": event, "event_version": Event::VERSION, "monotonic_ns": 1, "acquisition_index": 1,
            "configuration_revision": 0,
        });
        let fields = body.as_object().unwrap().clone();
        line.as_object_mut().unwrap().extend(fields);
        format!("{line}\n")
    }

    fn configuration(readout_us: f64) -> String {
        line(
            "hardware-configuration",
            json!({
                "board": {}, "camera_ids": ["SYN-A"], "ports": {}, "grab_strategy": "x",
                "cameras": {"SYN-A": {"camera": {"sensor_readout_time_us": readout_us}}},
            }),
        )
    }

    fn request(event_id: &str, detected_ns: i64, boundary_ns: i64) -> String {
        line(
            "request",
            json!({
                "source": "keyboard", "detected_ns": detected_ns, "configured_input": "Ctrl+R",
                "decision": "accepted", "decision_timestamp_ns": 600, "rejection_reason": null,
                "boundary_committed_ns": boundary_ns, "event_id": event_id,
                "capture_acquisition_index": 1, "configuration_revision": 0,
                "recording_capacity": 4, "outstanding_segments": 1,
            }),
        )
    }

    fn found(lines: &[String]) -> Result<f64, String> {
        let configured = configuration_at(&REQUEST, lines.concat().as_bytes())?;
        Ok(
            configured.hardware["SYN-A"]["camera"]["sensor_readout_time_us"]
                .as_f64()
                .unwrap(),
        )
    }

    #[test]
    fn the_last_configuration_before_the_request_counts() {
        let this = request("/synthetic/b.h5", 500, 700);
        let log = [
            configuration(1.5),
            // An earlier session reserved the same name.
            request("/synthetic/b.h5", 400, 700),
            request("/synthetic/a.h5", 500, 700),
            configuration(2.5),
            this.clone(),
            configuration(3.5),
        ];
        assert_eq!(found(&log), Ok(2.5));
        assert!(found(&log[..4]).unwrap_err().contains("does not contain"));
        assert!(found(&[this]).unwrap_err().contains("no hardware"));
    }

    #[test]
    fn a_damaged_line_can_hide_a_newer_configuration() {
        let this = request("/synthetic/b.h5", 500, 700);
        let damaged = "{\"event\": \"hardw\n".to_owned();
        let log = |lines: &[&String]| lines.iter().map(|line| (*line).clone()).collect::<Vec<_>>();
        let (old, new) = (configuration(1.5), configuration(2.5));
        let hidden = found(&log(&[&old, &damaged, &this])).unwrap_err();
        assert!(hidden.starts_with("line 2 "), "{hidden}");
        assert_eq!(found(&log(&[&old, &damaged, &new, &this])), Ok(2.5));
        assert_eq!(found(&log(&[&new, &this, &damaged])), Ok(2.5));
    }

    #[test]
    fn a_tuning_restart_needs_fresh_hardware_even_when_the_revision_is_unchanged() {
        let example = |name| {
            include_str!("../../events/tests/session.jsonl")
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|entry| entry["event"] == name)
                .unwrap()
        };
        let mut unlocked = example("tuning-unlocked");
        unlocked["explicit_restarts"] = json!(true);
        let mut stopped = example("acquisition-stopped");
        stopped["configuration_revision"] = json!(0);
        stopped["outstanding_segments"] = json!(0);
        stopped["integrity_faults"] = json!([]);
        stopped["observation_losses"] = json!(0);
        let restart = json!({"event": "tuning-restarting", "event_version": 2, "monotonic_ns": 2000,
            "acquisition_index": 1, "configuration_revision": 0, "next_acquisition_index": 2,
            "acknowledgement_output": "low", "frame_triggers_stopped": true, "outstanding_segments": 0});
        let mut log = vec![
            example("session-start"),
            example("startup"),
            example("hardware-configuration"),
            unlocked,
            stopped,
            restart,
        ];
        let first = log.len();
        for name in [
            "startup",
            "hardware-configuration",
            "acknowledgement-startup",
            "tuning-locked",
            "request",
        ] {
            let mut line = example(name);
            line["acquisition_index"] = json!(2);
            line["configuration_revision"] = json!(0);
            log.push(line);
        }
        let hardware = first + 1;
        log[hardware + 2]["pre_trigger_frames"] = log[first]["pre_trigger_frames"].clone();
        log[hardware]["cameras"]["SYN-LEFT"]["camera"]["sensor_readout_time_us"] = json!(23.5);
        let request = log.last_mut().unwrap();
        request["capture_acquisition_index"] = json!(2);
        let request = log.last().unwrap();
        let accepted = AcceptedRequest {
            event_id: request["event_id"].as_str().unwrap(),
            detected_ns: i128::from(request["detected_ns"].as_u64().unwrap()),
            boundary_committed_ns: i128::from(request["boundary_committed_ns"].as_u64().unwrap()),
        };
        let read = |log: &[Value]| {
            let text: String = log.iter().map(|one| format!("{one}\n")).collect();
            configuration_at(&accepted, text.as_bytes())
                .map(|found| found.hardware["SYN-LEFT"]["camera"]["sensor_readout_time_us"].clone())
        };
        assert_eq!(read(&log), Ok(json!(23.5)));
        let mut unmarked = log.clone();
        unmarked.retain(|line| {
            line["event"] != "tuning-unlocked" && line["event"] != "tuning-restarting"
        });
        assert!(read(&unmarked).is_err());
        for index in [first - 1, first, hardware, hardware + 1, hardware + 2] {
            let mut damaged = log.clone();
            damaged.remove(index);
            assert!(read(&damaged).is_err(), "removed {index}");
        }
        for after in [hardware, hardware + 1, hardware + 2] {
            let mut duplicate = log.clone();
            let mut changed = log[hardware].clone();
            changed["cameras"]["SYN-LEFT"]["camera"]["sensor_readout_time_us"] = json!(71.0);
            duplicate.insert(after + 1, changed);
            assert!(
                read(&duplicate).is_err(),
                "second hardware report after {after}"
            );
        }
        let mut wrong = log.clone();
        wrong[hardware]["acquisition_index"] = json!(1);
        assert!(read(&wrong).is_err());
    }

    #[test]
    fn readout_times_belong_to_one_region_and_format() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data/valid.h5");
        let recording = Recording::open(&path).unwrap();
        let settings = recording.contents().cameras[0].settings.as_ref().unwrap();
        let good = json!({
            "roi": [16, 8, 7, 5], "pixel_format": "Mono8", "sensor_readout_time_us": 4321.5,
        });
        assert_eq!(readout_time_us(&good, settings), Ok(4321.5));
        for (key, value) in [
            ("roi", json!([16, 8, 7, 6])),
            ("roi", json!([16, 8, 7])),
            ("pixel_format", json!("Mono10")),
            (
                "sensor_readout_time_us",
                json!({"available": false, "reason": "x"}),
            ),
            ("sensor_readout_time_us", json!(0)),
        ] {
            let mut changed = good.clone();
            changed[key] = value;
            assert!(readout_time_us(&changed, settings).is_err(), "{key}");
        }
    }

    #[test]
    fn cameras_are_equal_wherever_their_regions_lie() {
        let camera = |roi: [i64; 4], readout_us: f64| {
            json!({"camera": {"model": "x", "pixel_format": "Mono8", "roi": roi,
                              "sensor_readout_time_us": readout_us}})
        };
        let is_other = |roi, readout_us| {
            let cameras = json!({"a": camera([0, 0, 7, 5], 50.0), "b": camera(roi, readout_us)});
            let configured = Configured {
                hardware: cameras.as_object().unwrap().clone(),
                ..Configured::default()
            };
            configured.has_other_readout(&cameras["b"]["camera"])
        };
        assert!(is_other([16, 8, 7, 5], 40.0));
        assert!(!is_other([16, 8, 7, 5], 50.0));
        assert!(!is_other([0, 0, 7, 4], 40.0));
    }

    /// Settings can be changed while the cameras run. A request keeps those that it
    /// was made with, also if it is written later.
    #[test]
    fn settings_are_compared_with_those_of_the_request() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data/valid.h5");
        let recording = Recording::open(&path).unwrap();
        let stored = recording.contents().cameras[0].settings.as_ref().unwrap();
        let exposure_us = stored.number("exposure_time_us").unwrap();
        let with_revision = |line: String, revision: u64| {
            let new = format!("\"configuration_revision\":{revision}");
            line.replace("\"configuration_revision\":0", &new)
        };
        let started = |longer_us: f64| {
            let camera = json!({"exposure_us": exposure_us + longer_us});
            line(
                "hardware-configuration",
                json!({
                    "board": {}, "camera_ids": ["SYN-A"], "ports": {}, "grab_strategy": "x",
                    "cameras": {"SYN-A": {"camera": camera}},
                }),
            )
        };
        let applied = |longer_us: f64, revision| {
            let camera =
                json!({"hardware_id": "SYN-A", "exposure_time_us": exposure_us + longer_us});
            let applied = line(
                "configuration-applied",
                json!({
                    "configuration_sha256": "x", "snapshot": "x", "requested_configuration": {},
                    "resolved_configuration": {"schema_version": 2, "camera1": camera},
                }),
            );
            with_revision(applied, revision)
        };
        let contradiction = |lines: &[String], revision| {
            let request = with_revision(request("/synthetic/b.h5", 500, 700), revision);
            let log = lines.concat() + &request;
            let configured = configuration_at(&REQUEST, log.as_bytes()).unwrap();
            configured.contradiction("SYN-A", stored)
        };
        let exposure = Some("exposure_time_us");
        let first = [started(0.0), applied(1.0, 1), applied(2.0, 2)];
        let second = [started(1.0), applied(0.0, 1), applied(2.0, 2)];
        for (lines, found) in [
            (first, [None, exposure, exposure]),
            (second, [exposure, None, exposure]),
        ] {
            assert_eq!(
                [0, 1, 2].map(|revision| contradiction(&lines, revision)),
                found
            );
            // The log does not say what was changed.
            assert_eq!(contradiction(&lines, 3), None);
        }
    }
}
