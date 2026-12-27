//! Builds a run directory: a log written as plain JSON, settings and copies of
//! synthetic recordings.

use cam_recorder_config::DeclaredSession;
use cam_recorder_events::{
    Decision, Event, EventBody, LogReader, Outcome as RecordOutcome, RecordStatus, RecordingResult,
    SessionEnd, StatusStream,
};
use cam_recorder_run_report::{Outcome, RequestState, RunReport};
use rust_hdf5::{DatatypeMessage, H5File, H5Group, types::HBool};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use tempfile::TempDir;

/// Where the recorder wrote the run. The tests read it somewhere else, as after
/// a move.
pub const RUN: &str = "/data/record-20300102T030405.000006Z";

/// Why a camera that follows another one does not count the events of a generator.
pub const FOLLOWS: &str = "CXP route CamAPulseGenerator0RisingEdge uses another process; local \
                           PulseGenerator0 statistics for CamBPulseGenerator0RisingEdge cannot \
                           establish missed Frame Triggers or missing camera responses on that \
                           route";

const DROPPED: &str = "kind=dropped_frame; source=framegrabber_sdk; camera=SYN-C; \
                       expected_position=3; frame_id=2003; reported_by_transport=True";

/// The settings with some revision, which differ in the width of the pulses. A
/// recording repeats the settings of its cameras, which are always the same.
pub struct Settings {
    pub toml: String,
    pub json: String,
    pub sha256: String,
}

pub fn settings(revision: u64) -> Settings {
    let text = format!(
        r#"schema_version = 2
[hardware]
board_serial = "SYN-BOARD"
frame_rate_hz = 100
pulse_width_us = {}
[camera]
pixel_format = "Mono12"
gain_db = 1.5
black_level = 0.25
[camera1]
hardware_id = "SYN-A"
roi = [16, 8, 7, 5]
exposure_time_us = 1000
[camera3]
hardware_id = "SYN-C"
roi = [16, 8, 4, 300]
exposure_time_us = 1001
reverse_horizontal = true
orientation_degrees = 270
[recording]
directory = "/data"
pre_trigger_frames = 2
post_trigger_frames = 3
recording_capacity = 2
filename = "clip"
keyboard_binding = "Ctrl+R"
front_gpio_enabled = false
"#,
        12 + revision
    );
    let declared = DeclaredSession::parse(text.as_bytes()).unwrap();
    let session = declared.with_directory(Path::new("/data")).unwrap();
    Settings {
        toml: session.effective_toml().to_owned(),
        json: session.canonical_json().to_owned(),
        sha256: session.sha256().to_owned(),
    }
}

/// What the operator asked for, which the cameras rounded.
fn requested(revision: u64) -> Settings {
    settings(revision + 500)
}

/// How the recorder ends a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Valid,
    Invalid,
    Incomplete,
    Failed,
}

pub struct Run {
    directory: TempDir,
    pub events: Vec<Value>,
    clock: u64,
    pub acquisition: u64,
    pub revision: u64,
    counts: BTreeMap<&'static str, u64>,
}

pub fn id(name: &str) -> String {
    format!("{RUN}/{name}.h5")
}

impl Run {
    pub fn start() -> Self {
        let mut run = Self {
            directory: tempfile::tempdir().unwrap(),
            events: Vec::new(),
            clock: 1000,
            acquisition: 1,
            revision: 0,
            counts: BTreeMap::new(),
        };
        run.event(
            "session-start",
            json!({"configuration_path": "/etc/syn.toml", "run_directory": RUN}),
        );
        let first = settings(0);
        run.write("effective-session.toml", first.toml.as_bytes());
        run.startup();
        run.arm();
        run.read_counters();
        run
    }

    /// Requests are accepted from now on.
    pub fn arm(&mut self) {
        self.event(
            "lifecycle",
            json!({"state": "armed", "request_gate": "open"}),
        );
    }

    /// The recorder reads all counters of all cameras.
    pub fn read_counters(&mut self) -> &mut Value {
        self.event(
            "integrity-counters",
            json!({"error": null, "unavailable": {"SYN-A": [], "SYN-C": []},
                "unavailable_reasons": {}, "raw_diagnostics": {}}),
        )
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path().join(name)
    }

    pub fn write(&self, name: &str, content: &[u8]) {
        fs::write(self.file(name), content).unwrap();
    }

    pub fn remove(&self, name: &str) {
        fs::remove_file(self.file(name)).unwrap();
    }

    pub fn rename(&self, from: &str, to: &str) {
        fs::rename(self.file(from), self.file(to)).unwrap();
    }

    fn settings_name(&self) -> String {
        match self.revision {
            0 => "effective-session.toml".into(),
            revision => format!("effective-session-{revision:04}.toml"),
        }
    }

    pub fn event(&mut self, name: &str, facts: Value) -> &mut Value {
        self.clock += 10;
        let mut event = json!({"event": name, "event_version": 2, "monotonic_ns": self.clock,
            "acquisition_index": self.acquisition, "configuration_revision": self.revision});
        let facts = facts.as_object().unwrap().clone();
        event.as_object_mut().unwrap().extend(facts);
        self.events.push(event);
        self.events.last_mut().unwrap()
    }

    /// Lets the clock of the session go on.
    pub fn wait(&mut self, ns: u64) {
        self.clock += ns;
    }

    pub fn startup(&mut self) {
        self.announce_startup();
        self.event("acknowledgement-startup", route(true, true));
    }

    pub fn announce_startup(&mut self) {
        let path = format!("{RUN}/{}", self.settings_name());
        let resolved: Value = serde_json::from_str(&settings(self.revision).json).unwrap();
        let asked: Value = serde_json::from_str(&requested(self.revision).json).unwrap();
        self.event(
            "startup",
            json!({"configuration_path": "/etc/syn.toml", "run_directory": RUN,
                "run_id": "000a000a000a000a000a000a000a000a", "filename_template": "clip",
                "configuration_sha256": settings(self.revision).sha256,
                "effective_configuration_path": path, "camera_count": 2,
                "recording_capacity": 2, "outstanding_segments": 0, "frame_rate_hz": 100.0,
                "pre_trigger_frames": 2, "post_trigger_frames": 3, "keyboard_binding": "Ctrl+R",
                "front_gpio_enabled": false, "resolved_configuration": resolved,
                "requested_configuration": asked,
                "requested_configuration_sha256": requested(self.revision).sha256,
                "machine": {"node": "syn-host", "platform": "Linux-syn", "cpu_count": 8}}),
        );
    }

    pub fn restart_for_tuning(&mut self) {
        self.stop_acquisition();
        let next = self.acquisition + 1;
        self.event(
            "tuning-restarting",
            json!({"next_acquisition_index": next, "acknowledgement_output": "low",
                "frame_triggers_stopped": true, "outstanding_segments": 0}),
        );
        self.acquisition = next;
    }

    pub fn tuning_hardware(&mut self) {
        self.event(
            "hardware-configuration",
            json!({"camera_ids": ["SYN-A", "SYN-C"], "board": {}, "ports": {},
                "cameras": {}, "grab_strategy": "synthetic"}),
        );
        self.event("acknowledgement-startup", route(true, true));
    }

    /// Apply, then a second restart with unchanged settings to discard the
    /// history accumulated while admission was closed.
    pub fn tune_with_restarts(&mut self) {
        self.event("tuning-unlocked", json!({"explicit_restarts": true}));
        for apply in [true, false] {
            self.restart_for_tuning();
            if apply {
                self.apply();
            }
            self.announce_startup();
            self.tuning_hardware();
        }
        self.lock();
        self.events.last_mut().unwrap()["pre_trigger_frames"] = json!(2);
    }

    pub fn tune(&mut self) {
        self.event(
            "lifecycle",
            json!({"state": "tuning-draining", "request_gate": "closed"}),
        );
        self.event("tuning-unlocked", json!({}));
        self.apply();
        self.lock();
    }

    fn apply(&mut self) {
        self.revision += 1;
        let applied = settings(self.revision);
        let resolved: Value = serde_json::from_str(&applied.json).unwrap();
        let requested: Value = serde_json::from_str(&requested(self.revision).json).unwrap();
        let name = self.settings_name();
        self.write(&name, applied.toml.as_bytes());
        self.event(
            "configuration-applied",
            json!({"configuration_sha256": applied.sha256, "resolved_configuration": resolved,
                "requested_configuration": requested, "snapshot": format!("{RUN}/{name}")}),
        );
    }

    fn lock(&mut self) {
        self.event(
            "tuning-locked",
            json!({"recording_capacity": 2, "outstanding_segments": 0}),
        );
    }

    /// Ends the acquisition with the faults that had a line of their own.
    pub fn stop_acquisition(&mut self) -> &mut Value {
        let own = |event: &&Value| {
            event["event"] == "integrity-fault" && event["acquisition_index"] == self.acquisition
        };
        let faults = self.events.iter().filter(own);
        let faults: Vec<_> = faults.map(fault_of).collect();
        let counters = self.counters();
        self.event(
            "acquisition-stopped",
            json!({"frame_triggers_stopped": true, "preallocated_image_bytes": 0,
                "camera_timing": {}, "capture_timeout_ms": 1000, "frame_ids": {},
                "frame_id_sources": {}, "trigger_eligible": false,
                "observed_counts": {"SYN-A": 900, "SYN-C": 900}, "observation_losses": 0,
                "outstanding_segments": 0, "transport_counters": counters,
                "transport_counter_error": null, "integrity_faults": faults,
                "preview_failure_message": null, "ready_frame_counts": {},
                "ready_frame_count_error": null, "processes": [], "resident_bytes": 0}),
        )
    }

    /// What the lines since the last start of the cameras tell of the counters.
    fn counters(&self) -> Value {
        let mut known = json!({"SYN-A": no_faults(), "SYN-C": no_faults()});
        let is_start = |event: &Value| {
            event["event"] == "startup" || event["event"] == "configuration-applied"
        };
        let start = self.events.iter().rposition(is_start).unwrap_or(0);
        for event in &self.events[start..] {
            let told = if event["kind"] == "transport" {
                vec![json!({event["camera_id"].as_str().unwrap(): event["after"]})]
            } else if event["capture_acquisition_index"] == self.acquisition {
                let both = ["transport_counters_before", "transport_counters_after"];
                both.map(|key| event[key].clone()).to_vec()
            } else {
                continue;
            };
            for (camera, counters) in told.iter().filter_map(Value::as_object).flatten() {
                let counters = counters.as_object().unwrap().iter();
                for (name, value) in counters.filter(|(_, value)| value.is_u64()) {
                    // A line can tell an older value late.
                    let highest = known[camera][name].as_u64().max(value.as_u64());
                    known[camera][name] = json!(highest);
                }
            }
        }
        known
    }

    /// The cameras are started again after the first fault since the last start.
    /// Without one, they had a fault that concerns no image.
    pub fn recover(&mut self) {
        self.recover_with_gate(true);
    }

    pub fn recover_unlocked(&mut self) {
        self.recover_with_gate(false);
    }

    fn recover_with_gate(&mut self, rearm: bool) {
        let is_open = |event: &&Value| {
            event["event"] != "startup" && (rearm || event["event"] != "tuning-roi-context")
        };
        let since = self.events.iter().rev().take_while(is_open);
        let fault = since
            .filter(|event| event["event"] == "integrity-fault")
            .last();
        let fault = match fault.map(fault_of) {
            Some(fault) => fault,
            None => fault_of(self.event("integrity-fault", acquisition_error())),
        };
        self.event("recovery-started", json!({"fault": fault}));
        self.stop_acquisition();
        self.event(
            "recovery-acquisition-stopped",
            json!({"acknowledgement_output": "low", "frame_triggers_stopped": true,
                "outstanding_segments": 0}),
        );
        let next = self.acquisition + 1;
        self.event(
            "recovery-restarting",
            json!({"next_acquisition_index": next}),
        );
        self.acquisition = next;
        if rearm {
            self.startup();
        } else {
            self.event("front-gpio-startup", route(true, true)["details"].clone());
            self.announce_startup();
            self.tuning_hardware();
        }
        let mut ready = json!({"pre_trigger_frames": 2, "outstanding_segments": 0});
        self.event("recovery-history-ready", ready.clone());
        change(
            &mut ready,
            &json!({"trigger_gate_open": rearm, "trigger_eligible": rearm, "fault": fault,
                "episode_attempts": 1, "elapsed_ns": 9}),
        );
        self.event("recovery-complete", ready);
        if rearm {
            self.arm();
        }
    }

    pub fn reject(&mut self, reason: &str) {
        *self.counts.entry("rejected").or_default() += 1;
        self.event(
            "request",
            json!({"source": "front-gpi0", "detected_ns": 10, "configured_input": "rising-edge",
                "decision_timestamp_ns": 11, "event_id": "", "decision": reason,
                "recording_capacity": 2, "outstanding_segments": 0, "rejection_reason": reason,
                "boundary_committed_ns": null, "acknowledgement_route_startup": null}),
        );
    }

    /// Accepts a request at a time that belongs to its name.
    pub fn accept(&mut self, name: &str) {
        let at = time_of(name);
        self.event(
            "request",
            json!({"source": "keyboard", "detected_ns": at, "configured_input": "Ctrl+R",
                "decision_timestamp_ns": at + 1, "event_id": id(name),
                "capture_acquisition_index": self.acquisition, "decision": "accepted",
                "recording_capacity": 2, "outstanding_segments": 1, "rejection_reason": null,
                "boundary_committed_ns": at + 2}),
        );
    }

    pub fn about(&mut self, name: &str, event: &str, facts: Value) -> &mut Value {
        let acquisition = self.acquisition;
        let event = self.event(event, facts);
        event["event_id"] = json!(id(name));
        event["capture_acquisition_index"] = json!(acquisition);
        event
    }

    /// Logs the end of an accepted recording and stores its file.
    pub fn finish(&mut self, name: &str, end: End) {
        let path = id(name);
        let counted = match end {
            End::Valid => "saved_valid",
            End::Invalid => "saved_invalid",
            End::Incomplete => "incomplete",
            End::Failed => "publication_failures",
        };
        self.count(counted);
        self.capture(name, end);
        self.start_writing(name);
        match end {
            End::Incomplete => {
                let path = path.replace(".h5", ".incomplete.h5");
                self.about(
                    name,
                    "segment-incomplete",
                    json!({"path": path, "failure_cause": "stopped by the operator",
                        "frame_counts": {"SYN-A": 3, "SYN-C": 3}, "camera_timing": {}}),
                );
            }
            End::Failed => {
                let failure = json!({"error": "No space left on device"});
                self.about(name, "writer-failure", failure);
            }
            End::Valid | End::Invalid => {
                let valid = end == End::Valid;
                // Camera SYN-C lacks one image of 300 x 4 pixels otherwise.
                let bytes = if valid { 12_510 } else { 12_510 - 2400 - 16 };
                self.about(
                    name,
                    "writer-complete",
                    json!({"path": path, "valid": valid, "uncompressed_bytes": bytes,
                        "failure_cause": (!valid).then_some(DROPPED),
                        "write_duration_seconds": 0.5}),
                );
            }
        }
        self.release(name);
        self.store(name, end);
        if end == End::Incomplete {
            self.recover();
        }
    }

    /// Logs everything until the writer begins. The cameras can work for another
    /// recording then, or have to be started again after an incomplete one.
    pub fn capture(&mut self, name: &str, end: End) {
        self.acknowledge(name, "command-issued");
        if end == End::Incomplete {
            self.about(name, "integrity-fault", acquisition_error());
            return self.acknowledge(name, "completed");
        }
        let images = if end == End::Invalid { 4 } else { 5 };
        self.about(
            name,
            "capture-complete",
            json!({"frame_counts": {"SYN-A": 5, "SYN-C": images}}),
        );
        self.acknowledge(name, "completed");
        let losses: &[&str] = if end == End::Invalid { &[DROPPED] } else { &[] };
        self.about(
            name,
            "frame-loss",
            json!({"phase": "segment-summary", "valid": losses.is_empty(), "losses": losses,
                "repeated_failure": false}),
        );
    }

    pub fn acknowledge(&mut self, name: &str, phase: &str) {
        let at = time_of(name);
        self.about(
            name,
            "acknowledgement",
            json!({"phase": phase, "failure": null, "repeated_failure": false,
                "high_started_ns": at + 3, "high_completed_ns": at + 4, "low_started_ns": at + 5,
                "low_completed_ns": at + 6}),
        );
    }

    fn start_writing(&mut self, name: &str) {
        self.about(
            name,
            "writer-start",
            json!({"path": id(name), "outstanding_segments": 1}),
        );
    }

    fn release(&mut self, name: &str) {
        self.about(
            name,
            "capacity-released",
            json!({"recording_capacity": 2, "outstanding_segments": 0}),
        );
    }

    pub fn record(&mut self, name: &str, end: End) {
        self.accept(name);
        self.finish(name, end);
    }

    /// Stores the file of an accepted recording.
    pub fn store(&self, name: &str, end: End) {
        let (fixture, file) = match end {
            End::Valid => ("valid.h5", format!("{name}.h5")),
            End::Invalid => ("dropped-frame.h5", format!("{name}.h5")),
            End::Incomplete => ("unfinished.incomplete.h5", format!("{name}.incomplete.h5")),
            End::Failed => return,
        };
        self.write(&file, &recording(fixture, name, self.revision));
    }

    pub fn stop(&mut self) {
        self.stop_acquisition();
        self.shut_down();
    }

    pub fn shut_down(&mut self) {
        let of = |counts: &BTreeMap<_, _>, what| counts.get(what).copied().unwrap_or(0);
        let results = [
            "saved_valid",
            "saved_invalid",
            "incomplete",
            "publication_failures",
        ];
        let accepted: u64 = results.map(|what| of(&self.counts, what)).iter().sum();
        let mut summary = json!({"accepted": accepted, "rejected": of(&self.counts, "rejected")});
        for what in results {
            summary[what] = json!(of(&self.counts, what));
        }
        self.event(
            "shutdown-complete",
            json!({"summary": summary, "acknowledgement_output": "low",
                "frame_triggers_stopped": true, "outstanding_segments": 0}),
        );
    }

    /// Counts a result that [`finish`](Self::finish) did not.
    pub fn count(&mut self, what: &'static str) {
        *self.counts.entry(what).or_default() += 1;
    }

    pub fn log(&self) -> String {
        self.events
            .iter()
            .map(|event| format!("{event}\n"))
            .collect()
    }

    /// Writes the log and reads the whole run. `record` and the report judge the
    /// same events, so the report is never better than what `record` said.
    pub fn report(&self) -> RunReport {
        let log = self.log();
        self.write("runtime.jsonl", log.as_bytes());
        let report = RunReport::new(self.path());
        if let Some(recorded) = verdict_of_record(&log) {
            let is_stopped = matches!(report.session_end(), SessionEnd::Stopped(_));
            let is_complete = report.outcome() == Outcome::Complete;
            assert!(is_stopped || recorded != RecordOutcome::Ok, "{log}");
            assert!(!is_complete || recorded == RecordOutcome::Ok, "{log}");
        }
        let mut reader = LogReader::new(log.as_bytes());
        reader.by_ref().for_each(drop);
        let proven = reader.recordings();
        for request in report.requests() {
            let proof = (&*request.event_id, Some(RecordingResult::Valid));
            let is_valid = request.state == RequestState::Valid;
            assert!(!is_valid || proven.contains(&proof), "{log}");
        }
        report
    }
}

/// What `record` says at the end of a session with these events. Nothing if a
/// line is no event, because then no session wrote it.
fn verdict_of_record(log: &str) -> Option<RecordOutcome> {
    let events: Option<Vec<Event>> = LogReader::new(log.as_bytes())
        .map(|entry| entry.content.ok()?.into_event())
        .collect();
    let events = events?;
    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    let mut run_directory = None;
    let (mut accepted, mut stored) = (Vec::new(), BTreeSet::new());
    for event in &events {
        status.event(event);
        match &event.body {
            EventBody::SessionStart(start) => run_directory = Some(&*start.run_directory),
            EventBody::Request(request) => {
                if let Decision::Accepted { segment, .. } = &request.decision {
                    accepted.push(segment.event_id.to_string());
                }
            }
            EventBody::WriterComplete(complete) => {
                stored.insert(complete.path.clone());
            }
            _ => {}
        }
    }
    accepted.retain(|path| stored.contains(path));
    Some(status.finished(run_directory, &accepted))
}

/// The counters of a camera after its start.
pub fn no_faults() -> Value {
    json!({"trigger_input_count": 0, "camera_trigger_output_count": 9, "overflow_count": 0,
        "camera_frame_lost_count": 0, "camera_frame_corrupt_count": 0,
        "trigger_ack_missing_count": 0, "period_limit_violations": 0,
        "frame_trigger_missed_count": 0, "missing_camera_response_count": 0,
        "unavailable_reasons": {}, "raw_diagnostics": {}})
}

/// How requests are acknowledged, with the level of the reference input.
pub fn route(validated: bool, high: bool) -> Value {
    json!({"validated": validated, "details": {"adapter": "synthetic",
        "signal_mode": "single-ended", "input_bias": "pull-up",
        "output_inversion": "not-inverted", "front_gpi1_high": high,
        "front_gpo1_source": "GND"}})
}

/// A fault that concerns no image.
pub fn acquisition_error() -> Value {
    json!({"kind": "acquisition-error", "reason": "synthetic", "error_type": "TimeoutError"})
}

/// Sets some facts to other values.
pub fn change(facts: &mut Value, changes: &Value) {
    let changes = changes.as_object().unwrap().clone();
    facts.as_object_mut().unwrap().extend(changes);
}

/// The facts of a fault without those of the event.
pub fn fault_of(event: &Value) -> Value {
    let mut facts = event.as_object().unwrap().clone();
    facts.retain(|key, _| {
        ![
            "event",
            "event_version",
            "monotonic_ns",
            "acquisition_index",
            "configuration_revision",
            "event_id",
            "capture_acquisition_index",
        ]
        .contains(&key.as_str())
    });
    facts.into()
}

pub fn time_of(name: &str) -> u64 {
    name.bytes()
        .fold(7, |time, byte| time * 31 % 1_000_003 + u64::from(byte))
}

/// The state of each request by the name of its recording.
pub fn states(report: &RunReport) -> Vec<(&str, RequestState)> {
    let requests = report.requests().iter();
    requests
        .map(|request| {
            let name = request.event_id.rsplit('/').next().unwrap();
            (name.strip_suffix(".h5").unwrap(), request.state)
        })
        .collect()
}

pub fn document(report: &RunReport) -> Value {
    serde_json::from_str(&report.json(&BTreeMap::<String, u8>::new())).unwrap()
}

/// A recording of the request with that name. The same one is only made once,
/// because changing a file takes some milliseconds.
pub fn recording(fixture: &str, name: &str, revision: u64) -> Vec<u8> {
    type Made = std::sync::Mutex<BTreeMap<(String, String, u64), Vec<u8>>>;
    static MADE: LazyLock<Made> = LazyLock::new(Made::default);
    let key = (fixture.to_owned(), name.to_owned(), revision);
    if let Some(made) = MADE.lock().unwrap().get(&key) {
        return made.clone();
    }
    let applied = settings(revision);
    let requested = requested(revision);
    let at = time_of(name) as i64;
    let made = changed(&fs::read(fixture_path(fixture)).unwrap(), |video| {
        let recording = video.group("recording").unwrap();
        let configuration = recording.group("configuration").unwrap();
        text(&configuration, "resolved_configuration_json", &applied.json);
        text(&configuration, "configuration_sha256", &applied.sha256);
        text(
            &configuration,
            "requested_configuration_json",
            &requested.json,
        );
        text(
            &configuration,
            "requested_configuration_sha256",
            &requested.sha256,
        );
        number(&configuration, "configuration_revision", revision as i64);
        let trigger = recording.group("recording_trigger").unwrap();
        text(&trigger, "event_id", &id(name));
        number(&trigger, "request_detected_ns", at);
        number(&trigger, "decision_timestamp_ns", at + 1);
        number(&trigger, "boundary_committed_ns", at + 2);
        for (name, after) in [
            ("acknowledgement_high_started_ns", 3),
            ("acknowledgement_high_completed_ns", 4),
            ("acknowledgement_low_started_ns", 5),
            ("acknowledgement_low_completed_ns", 6),
        ] {
            number(&trigger, name, at + after);
        }
        let details = route(true, true)["details"].to_string();
        text(&trigger, "acknowledgement_route_startup_json", &details);
    });
    MADE.lock().unwrap().insert(key, made.clone());
    made
}

pub fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// The recording after a change of its group `Video`.
pub fn changed(content: &[u8], change: impl FnOnce(&H5Group)) -> Vec<u8> {
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), content).unwrap();
    let recording = H5File::open_rw(file.path()).unwrap();
    change(&recording.root_group().group("Video").unwrap());
    recording.close().unwrap();
    fs::read(file.path()).unwrap()
}

pub fn text(group: &H5Group, name: &str, value: &str) {
    let mut bytes = value.as_bytes().to_vec();
    bytes.resize(value.len().max(1), 0);
    let datatype = DatatypeMessage::FixedString {
        size: bytes.len() as u32,
        padding: 1,
        charset: 1,
    };
    group.set_attr_typed(name, datatype, bytes).unwrap();
}

pub fn number(group: &H5Group, name: &str, value: i64) {
    group.set_attr_numeric(name, &value).unwrap();
}

pub fn boolean(group: &H5Group, name: &str, value: bool) {
    group.set_attr_numeric(name, &HBool::from(value)).unwrap();
}
