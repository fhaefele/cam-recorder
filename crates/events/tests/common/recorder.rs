//! Sessions that a recorder could have written.

use super::SESSION;
use cam_recorder_events::RecordingSummary;
use serde_json::{Value, json};
use std::collections::VecDeque;

/// Where the example session stores everything.
pub const RUN: &str = "/data/record-20300102T030405.000006Z";

/// Writes the events of a session in the order of a recorder, and counts for
/// itself what becomes of the requests. The facts that nobody gives are those of
/// the example session.
pub struct Recorder {
    pub events: Vec<Value>,
    pub summary: RecordingSummary,
    pub acquisition: u64,
    /// As the events have it that resolve symbolic links.
    run_directory: String,
    /// As the operator configured it.
    directory: String,
    run_id: String,
    revision: u64,
    /// Before and after the request.
    window: [u64; 2],
    accepted: u64,
    /// The recording for which the cameras still work.
    captured: Option<Accepted>,
    /// The recordings that are being written, with what they will be.
    written: VecDeque<(Accepted, &'static str)>,
}

#[derive(Clone)]
struct Accepted {
    path: String,
    acquisition: u64,
    revision: u64,
}

impl Recorder {
    pub fn new() -> Self {
        Self::with_directories(RUN.into(), RUN.into())
    }

    /// Of one of several runs, whose directory has two names.
    pub fn of_run(run: u32) -> Self {
        let directory = |parent| format!("{parent}/record-{run:04}");
        let mut recorder = Self::with_directories(directory("/mnt/disk7"), directory("/data"));
        recorder.run_id = format!("{run:032x}");
        recorder
    }

    fn with_directories(run_directory: String, directory: String) -> Self {
        let mut recorder = Self {
            events: Vec::new(),
            summary: RecordingSummary::default(),
            acquisition: 1,
            run_directory: run_directory.clone(),
            directory,
            run_id: format!("{:032x}", 10),
            revision: 0,
            window: [50, 150],
            accepted: 0,
            captured: None,
            written: VecDeque::new(),
        };
        recorder.emit("session-start", json!({"run_directory": run_directory}));
        recorder
    }

    pub fn emit(&mut self, name: &str, facts: Value) {
        let words = ["phase", "state", "decision"];
        let is_meant = |event: &Value| {
            let has = |&word: &&str| facts.get(word).is_none_or(|fact| event[word] == *fact);
            event["event"] == name && words.iter().all(has)
        };
        let mut lines = SESSION
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        let mut event = lines
            .find(is_meant)
            .unwrap_or_else(|| panic!("no {name} {facts}"));
        event["monotonic_ns"] = (1000 + 7 * self.events.len()).into();
        event["acquisition_index"] = self.acquisition.into();
        event["configuration_revision"] = self.revision.into();
        event
            .as_object_mut()
            .unwrap()
            .extend(facts.as_object().unwrap().clone());
        self.events.push(event);
    }

    fn emit_for(&mut self, recording: &Accepted, name: &str, mut facts: Value) {
        facts["event_id"] = recording.path.clone().into();
        facts["capture_acquisition_index"] = recording.acquisition.into();
        facts["configuration_revision"] = recording.revision.into();
        self.emit(name, facts);
    }

    fn settings(&self) -> Value {
        let [before, after] = self.window;
        json!({
            "camera1": {"hardware_id": "SYN-LEFT", "gain_db": 1.5},
            "camera2": {"hardware_id": "SYN-RIGHT", "gain_db": 0.0},
            "recording": {"pre_trigger_frames": before, "post_trigger_frames": after},
        })
    }

    /// The cameras are open and requests are accepted.
    pub fn open(&mut self) {
        self.emit("front-gpio-startup", json!({}));
        self.emit("integrity-counters", json!({}));
        if self.acquisition == 1 {
            let directory = self.run_directory.clone();
            self.emit("preview-ready", json!({"run_directory": directory}));
        }
        let [before, after] = self.window;
        let settings = format!(
            "{}/effective-session-{:04}.toml",
            self.directory, self.revision
        );
        self.emit(
            "startup",
            json!({"run_directory": self.run_directory, "run_id": self.run_id,
                "effective_configuration_path": settings,
                "pre_trigger_frames": before, "post_trigger_frames": after,
                "resolved_configuration": self.settings()}),
        );
        self.emit("resource-preflight", json!({}));
        self.emit("hardware-configuration", json!({}));
        self.emit("lifecycle", json!({"state": "hardware-ready"}));
        self.emit("acknowledgement-startup", json!({}));
        self.emit("camera-timing", json!({}));
        if self.acquisition > 1 {
            let history = json!({"pre_trigger_frames": before});
            self.emit("recovery-history-ready", history.clone());
            self.emit("recovery-complete", history);
        }
        self.emit("lifecycle", json!({"state": "armed"}));
        self.emit("trigger-eligibility", json!({}));
    }

    pub fn reject(&mut self) {
        self.emit("request", json!({"decision": "capturing_post"}));
        self.summary.rejected += 1;
    }

    pub fn accept(&mut self) {
        assert!(self.captured.is_none());
        self.accepted += 1;
        let recording = Accepted {
            path: format!("{}/clip-{:06}.h5", self.directory, self.accepted),
            acquisition: self.acquisition,
            revision: self.revision,
        };
        self.emit_for(&recording, "request", json!({"decision": "accepted"}));
        let issued = json!({"phase": "command-issued"});
        self.emit_for(&recording, "acknowledgement", issued);
        self.captured = Some(recording);
    }

    /// The last frame is there and the writer has begun.
    pub fn capture(&mut self, valid: bool) {
        let Some(recording) = self.captured.take() else {
            return;
        };
        let frames: u64 = self.window.iter().sum();
        let counts = json!({"frame_counts": {"SYN-LEFT": frames, "SYN-RIGHT": frames}});
        self.emit_for(&recording, "capture-complete", counts);
        let completed = json!({"phase": "completed"});
        self.emit_for(&recording, "acknowledgement", completed);
        let losses: &[&str] = if valid { &[] } else { &["one frame"] };
        let judged = json!({"phase": "segment-summary", "valid": valid, "losses": losses});
        self.emit_for(&recording, "frame-loss", judged);
        self.start_writing(recording, if valid { "valid" } else { "invalid" });
    }

    fn start_writing(&mut self, recording: Accepted, result: &'static str) {
        let path = json!({"path": recording.path});
        self.emit_for(&recording, "writer-start", path);
        self.written.push_back((recording, result));
    }

    /// The first recording that is being written gets its result. Nothing more is
    /// known of one that is "lost".
    pub fn finish(&mut self, failure: Option<&'static str>) {
        let Some((recording, result)) = self.written.pop_front() else {
            return;
        };
        let path = recording.path.clone();
        let count = match failure.unwrap_or(result) {
            "valid" => {
                let stored = json!({"path": path});
                self.emit_for(&recording, "writer-complete", stored);
                &mut self.summary.saved_valid
            }
            "invalid" => {
                let stored = json!({"path": path, "valid": false, "failure_cause": "one frame"});
                self.emit_for(&recording, "writer-complete", stored);
                &mut self.summary.saved_invalid
            }
            "incomplete" => {
                let stored = json!({"path": path.replace(".h5", ".incomplete.h5")});
                self.emit_for(&recording, "segment-incomplete", stored);
                &mut self.summary.incomplete
            }
            "not stored" => {
                self.emit_for(&recording, "writer-failure", json!({}));
                &mut self.summary.publication_failures
            }
            "lost" => {
                self.summary.publication_failures += 1;
                return;
            }
            other => panic!("{other}"),
        };
        *count += 1;
        self.emit_for(&recording, "capacity-released", json!({}));
    }

    /// A frame is lost and the cameras have to start again.
    pub fn fail(&mut self) {
        match self.captured.clone() {
            Some(recording) => self.emit_for(&recording, "integrity-fault", json!({})),
            None => {
                self.emit("integrity-fault", json!({}));
                let fault = self.events.last_mut().unwrap().as_object_mut().unwrap();
                fault.remove("event_id");
                fault.remove("capture_acquisition_index");
            }
        }
        let reason = json!({"reason": "acquisition-integrity-fault"});
        self.emit("shutdown-requested", reason);
        self.emit("frame-loss", json!({"phase": "observed"}));
        self.emit("recovery-started", json!({}));
        let interrupted = self.captured.take();
        if let Some(recording) = &interrupted {
            let completed = json!({"phase": "completed"});
            self.emit_for(recording, "acknowledgement", completed);
        }
        self.close(true);
        if let Some(recording) = interrupted {
            let unfinished = recording.path.replace(".h5", ".incomplete.h5");
            self.start_writing(recording.clone(), "incomplete");
            let queued = json!({"path": unfinished});
            self.emit_for(&recording, "segment-incomplete-queued", queued);
        }
    }

    pub fn restart(&mut self) {
        self.emit("recovery-acquisition-stopped", json!({}));
        let next = json!({"next_acquisition_index": self.acquisition + 1});
        self.emit("recovery-restarting", next);
        self.acquisition += 1;
        self.emit("recovery-retry", json!({}));
    }

    pub fn recover(&mut self) {
        self.fail();
        self.restart();
        self.open();
    }

    /// The operator changes the length of the window.
    pub fn apply_settings(&mut self, window: [u64; 2]) {
        self.emit("lifecycle", json!({"state": "tuning-draining"}));
        self.emit("tuning-unlocked", json!({}));
        self.revision += 1;
        self.window = window;
        let snapshot = format!(
            "{}/effective-session-{:04}.toml",
            self.directory, self.revision
        );
        let settings = self.settings();
        self.emit(
            "configuration-applied",
            json!({"snapshot": snapshot, "resolved_configuration": settings}),
        );
        self.emit("tuning-locked", json!({}));
    }

    fn close(&mut self, has_failed: bool) {
        self.emit("lifecycle", json!({"state": "frame-triggers-stopped"}));
        let mut stopped = json!({});
        if !has_failed {
            stopped = json!({"integrity_faults": [], "observation_losses": 0});
        }
        self.emit("acquisition-stopped", stopped);
    }

    /// Ends a session whose cameras are open.
    pub fn stop(mut self) -> Self {
        self.emit("shutdown-requested", json!({"reason": "ctrl-c"}));
        self.capture(true);
        self.close(false);
        self.emit("publication-monitor", json!({}));
        while !self.written.is_empty() {
            self.finish(None);
        }
        self.end(json!({}))
    }

    pub fn end(mut self, stopped: Value) -> Self {
        let mut facts = json!({"summary": self.summary});
        facts
            .as_object_mut()
            .unwrap()
            .extend(stopped.as_object().unwrap().clone());
        self.emit("shutdown-complete", facts);
        self
    }

    pub fn log(&self) -> String {
        text(&self.events)
    }
}

pub fn text(events: &[Value]) -> String {
    events.iter().map(|event| format!("{event}\n")).collect()
}

/// A whole session with one recording for every result, which is "valid",
/// "invalid", "incomplete", "not stored" or "lost". All events agree with each
/// other. After an incomplete one, the next acquisition begins.
pub fn log_with(results: &[&str]) -> String {
    let mut recorder = Recorder::new();
    recorder.open();
    for result in results {
        recorder.accept();
        let failure = match *result {
            "incomplete" => {
                recorder.recover();
                None
            }
            "valid" | "invalid" => {
                recorder.capture(*result == "valid");
                None
            }
            "not stored" => Some("not stored"),
            _ => Some("lost"),
        };
        if failure.is_some() {
            recorder.capture(true);
        }
        recorder.finish(failure);
    }
    recorder.stop().log()
}
