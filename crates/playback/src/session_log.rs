//! What a recording does not know about its cameras but the log of its session
//! does.

use crate::file_state::FileState;
use cam_recorder_events::{Decision, Decoded, EventBody, LogReader, Request};
use cam_recorder_recording::Contents;
use serde_json::{Map, Value};
use std::{
    fs::File,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

const FILE_NAME: &str = "runtime.jsonl";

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

    fn is(&self, request: &Request) -> bool {
        let Decision::Accepted {
            segment,
            boundary_committed_ns,
        } = &request.decision
        else {
            return false;
        };
        segment.event_id.as_str() == self.event_id
            && i128::from(request.detected_ns.0) == self.detected_ns
            && i128::from(boundary_committed_ns.0) == self.boundary_committed_ns
    }
}

/// The sensor readout time in microseconds of every camera of a recording, as
/// the hardware reported it when the capture started.
pub(crate) fn readout_times_us(path: &Path, contents: &Contents) -> Result<Vec<f64>, String> {
    let request = AcceptedRequest::of(contents)
        .ok_or("the recording does not say which request it belongs to")?;
    let log = open_beside(path).map_err(|error| {
        format!("there is no readable {FILE_NAME} beside the recording: {error}")
    })?;
    let cameras = configuration_at(&request, log)?;
    let mut times = Vec::new();
    for camera in &contents.cameras {
        let id = camera.hardware_id.as_deref().unwrap_or_default();
        let time = cameras
            .get(id)
            .and_then(|hardware| hardware.get("camera"))
            .ok_or("the session log does not describe this camera".to_owned())
            .and_then(|hardware| readout_time_us(hardware, camera.settings.as_ref()));
        times.push(time.map_err(|problem| format!("{}: {problem}", camera.name))?);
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

/// The cameras of the last configuration before a request.
fn configuration_at(
    request: &AcceptedRequest,
    log: impl BufRead,
) -> Result<Map<String, Value>, String> {
    let mut cameras = Err("the session log has no hardware configuration".to_owned());
    for entry in LogReader::new(log) {
        let record = match entry.content {
            Ok(record) => record,
            Err(problem) => {
                // The line can have been a newer configuration.
                cameras = Err(format!("line {} of the session log: {problem}", entry.line));
                continue;
            }
        };
        match record.body {
            Decoded::Event(EventBody::HardwareConfiguration(hardware)) => {
                cameras = Ok(hardware.cameras);
            }
            Decoded::Event(EventBody::Request(found)) if request.is(&found) => return cameras,
            Decoded::Invalid(problem) if record.name == "hardware-configuration" => {
                cameras = Err(format!("line {} of the session log: {problem}", entry.line));
            }
            _ => {}
        }
    }
    Err("the session log beside the recording does not contain its request".into())
}

/// The time depends on the region and the pixel format, which can have been
/// changed since the capture started.
fn readout_time_us(
    hardware: &Value,
    settings: Option<&cam_recorder_recording::Attributes>,
) -> Result<f64, String> {
    let settings = settings.ok_or("the settings of the camera are unknown")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::Event;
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
        let cameras = configuration_at(&REQUEST, lines.concat().as_bytes())?;
        Ok(cameras["SYN-A"]["camera"]["sensor_readout_time_us"]
            .as_f64()
            .unwrap())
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
    fn readout_times_belong_to_one_region_and_format() {
        use cam_recorder_recording::Recording;
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data/valid.h5");
        let recording = Recording::open(&path).unwrap();
        let settings = recording.contents().cameras[0].settings.as_ref();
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
        assert!(readout_time_us(&good, None).is_err());
    }
}
