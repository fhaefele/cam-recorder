//! What the report about a run says of recordings by this writer. The log has the
//! same evidence as the segment.

use std::{fs, num::NonZeroU64, path::PathBuf, sync::Arc};

use cam_recorder_events::{Event, EventBody, HostNanos, RequestSource, Validity};
use cam_recorder_model::CameraName;
use cam_recorder_run_report::{RequestState, RunReport};
use cam_recorder_segments::{DamageKind, Handoff};
use serde_json::{Value, json};

use super::rig::{Delivered, Rig, Setup, damage};
use crate::{CapturedImage, Publication, probe::Production};

const ROUTE: &str = r#"{"adapter":"synthetic","signal_mode":"single-ended",
    "input_bias":"pull-up","output_inversion":"inverted","front_gpi1_high":true,
    "front_gpo1_source":"GPO1"}"#;

/// Records what `capture` lets the cameras deliver after a request, and reports
/// about the session.
fn report(input: &str, capture: &dyn Fn(&mut Rig)) -> RunReport {
    let mut rig = Rig::new(Setup::small());
    rig.arm();
    let mut request = rig.request(RequestSource::Keyboard, input);
    request.route.as_mut().unwrap().details_json = ROUTE.into();
    let reservation = rig.trigger_with(request, None);
    capture(&mut rig);
    let handoff = rig.selector.hand_over().unwrap();
    let log = Log::new(&rig, &handoff);
    log.report(rig.store_handoff(reservation, handoff, Arc::new(Production)))
}

struct Log {
    lines: Vec<String>,
    directory: PathBuf,
    event_id: String,
    revision: u64,
    frame_counts: Value,
}

impl Log {
    fn new(rig: &Rig, handoff: &Handoff<CapturedImage>) -> Self {
        let directory = rig.path("");
        let run = directory.to_str().unwrap().trim_end_matches('/').to_owned();
        let session = &rig.session;
        let (applied, requested) = (&session.applied, &session.requested);
        let json = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
        let resolved = json(applied.canonical_json());
        let recording = &resolved["recording"];
        for name in ["effective-session.toml", "effective-session-0003.toml"] {
            fs::write(directory.join(name), applied.effective_toml()).unwrap();
        }
        let segment = &handoff.segment;
        let cameras = segment.cameras().iter();
        let images = cameras.map(|camera| {
            let images = camera.frames.iter().flatten().count();
            (camera.camera_id.clone(), json!(images))
        });
        let mut log = Self {
            lines: Vec::new(),
            frame_counts: Value::Object(images.collect()),
            directory: directory.clone(),
            event_id: segment.identity.event_id.as_str().to_owned(),
            revision: 0,
        };
        log.add(
            "session-start",
            json!({"configuration_path": "/etc/syn.toml", "run_directory": run}),
        );
        log.add(
            "startup",
            json!({"configuration_path": "/etc/syn.toml", "run_directory": run,
                "run_id": "0a", "filename_template": recording["filename"],
                "configuration_sha256": applied.sha256(),
                "effective_configuration_path": format!("{run}/effective-session.toml"),
                "camera_count": 2, "recording_capacity": 2, "outstanding_segments": 0,
                "frame_rate_hz": 125.0, "pre_trigger_frames": 2, "post_trigger_frames": 3,
                "keyboard_binding": recording["keyboard_binding"],
                "front_gpio_enabled": recording["front_gpio_enabled"],
                "resolved_configuration": resolved,
                "requested_configuration": json(requested.canonical_json()),
                "requested_configuration_sha256": requested.sha256(),
                "machine": {"node": "syn-host", "platform": "syn", "cpu_count": 8}}),
        );
        // The session was tuned to the settings that it already had.
        log.revision = session.revision;
        log.add(
            "configuration-applied",
            json!({"configuration_sha256": applied.sha256(), "resolved_configuration": resolved,
                "requested_configuration": json(requested.canonical_json()),
                "snapshot": format!("{run}/effective-session-0003.toml")}),
        );
        log.add(
            "acknowledgement-startup",
            json!({"validated": true, "details": json(ROUTE)}),
        );
        log.add(
            "lifecycle",
            json!({"state": "armed", "request_gate": "open"}),
        );
        let trigger = &segment.trigger;
        let request = &trigger.request;
        log.about(
            "request",
            json!({"source": request.source, "detected_ns": request.detected_ns,
                "configured_input": &*request.configured_input, "decision": "accepted",
                "decision_timestamp_ns": trigger.decided_ns, "recording_capacity": 2,
                "outstanding_segments": 1, "rejection_reason": null,
                "boundary_committed_ns": trigger.committed_ns}),
        );
        let (high, low) = (&trigger.acknowledgement.high, &trigger.acknowledgement.low);
        for phase in ["command-issued", "completed"] {
            log.about(
                "acknowledgement",
                json!({"phase": phase, "failure": null, "repeated_failure": false,
                    "high_started_ns": high.started_ns, "high_completed_ns": high.completed_ns,
                    "low_started_ns": low.started_ns, "low_completed_ns": low.completed_ns}),
            );
        }
        log
    }

    fn add(&mut self, name: &str, facts: Value) {
        let mut line = json!({"event": name, "event_version": 2,
            "monotonic_ns": 7_000 + self.lines.len(), "acquisition_index": 1,
            "configuration_revision": self.revision});
        let Value::Object(facts) = facts else {
            panic!("no facts");
        };
        line.as_object_mut().unwrap().extend(facts);
        self.lines.push(line.to_string());
    }

    fn about(&mut self, name: &str, mut facts: Value) {
        facts["event_id"] = json!(self.event_id);
        facts["capture_acquisition_index"] = json!(1);
        self.add(name, facts);
    }

    /// Adds the result of the recording. The session goes on.
    fn report(mut self, publication: Publication) -> RunReport {
        let losses: Vec<_> = match &publication {
            Publication::Complete(event) => match &event.validity {
                Validity::Valid => Vec::new(),
                Validity::Invalid { cause } => vec![cause],
            },
            Publication::Incomplete(event) => vec![&event.failure_cause],
            Publication::Failed(failure, _) => panic!("{failure:?}"),
        };
        if let Publication::Incomplete(_) = publication {
            self.about(
                "integrity-fault",
                json!({"kind": "acquisition-error", "reason": "synthetic", "error_type": "io"}),
            );
        } else {
            let counts = self.frame_counts.take();
            self.about("capture-complete", json!({"frame_counts": counts}));
            self.about(
                "frame-loss",
                json!({"phase": "segment-summary", "valid": losses.is_empty(), "losses": losses,
                    "repeated_failure": false}),
            );
        }
        let start = json!({"path": self.event_id, "outstanding_segments": 1});
        self.about("writer-start", start);
        let event = Event {
            monotonic_ns: HostNanos(8_000),
            acquisition_index: NonZeroU64::MIN,
            configuration_revision: self.revision,
            body: match publication {
                Publication::Complete(event) => EventBody::WriterComplete(event),
                Publication::Incomplete(event) => EventBody::SegmentIncomplete(event),
                Publication::Failed(failure, _) => EventBody::WriterFailure(failure),
            },
        };
        self.lines.push(event.to_json());
        let log = self.lines.join("\n") + "\n";
        fs::write(self.directory.join("runtime.jsonl"), log).unwrap();
        RunReport::new(&self.directory)
    }
}

#[test]
fn every_recording_agrees_with_the_log() {
    let long = "z".repeat(70_000);
    let lose = |rig: &mut Rig| {
        rig.group(|camera| match camera {
            CameraName::Camera1 => Delivered::Lost(damage(DamageKind::Corrupt)),
            _ => Delivered::Image,
        });
        rig.groups(2);
    };
    let stop = |rig: &mut Rig| {
        rig.groups(1);
        rig.stop_capture_because(&long);
    };
    type Capture<'a> = &'a dyn Fn(&mut Rig);
    let cases: [(&str, Capture, RequestState); 4] = [
        ("Ctrl+R", &|rig| rig.groups(3), RequestState::Valid),
        (&long, &|rig| rig.groups(3), RequestState::Valid),
        ("Ctrl+R", &lose, RequestState::Invalid),
        ("Ctrl+R", &stop, RequestState::Incomplete),
    ];
    for (input, capture, state) in cases {
        let report = report(input, capture);
        let request = &report.requests()[0];
        assert_eq!(request.state, state, "{:?}", request.reason);
        assert_eq!(report.errors(), [""; 0]);
    }
}
