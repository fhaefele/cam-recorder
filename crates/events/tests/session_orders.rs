//! Sessions of a recorder whose threads report side by side.
//!
//! The model knows what really happens. Every thread writes its own events in
//! order, but at any time later, and waits for another one only where the
//! documentation of the crate asks for it. Whatever order the log has by that,
//! the verdict has to be the truth.

mod common;

use cam_recorder_events::{LogReader, Outcome, SessionEnd};
use common::{Accepted, Recorder, judge, judge_log, read};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::{collections::VecDeque, mem};

const SLOTS: usize = 3;

/// The threads. Each slot has a writer of its own.
const SESSION: usize = 0;
const REQUESTS: usize = 1;
const CAPTURE: usize = 2;
const MONITOR: usize = 3;
const ACKNOWLEDGEMENT: usize = 4;
const PROOF: usize = 5;
const OPERATOR: usize = 6;
const WRITERS: usize = 7;

#[derive(Clone, Copy, PartialEq)]
enum Signal {
    Off,
    On,
    Over,
}

#[derive(Clone, Copy, PartialEq)]
enum Frames {
    Missing,
    /// The cameras stopped before the last one.
    CutOff,
    Whole,
}

struct Recording {
    accepted: Accepted,
    slot: usize,
    signal: Signal,
    frames: Frames,
    is_good: bool,
    is_judged: bool,
    has_writer: bool,
    is_settled: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Cameras {
    Closed,
    Open,
    Stopping,
    Stopped,
}

#[derive(Clone, Copy, PartialEq)]
enum Recovery {
    None,
    Stopping,
    Restarted,
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Write(usize),
    Open,
    Retry,
    FillHistory,
    CompleteRecovery,
    Accept,
    Reject,
    Measure,
    SwitchOutput(usize),
    KeepOutput(usize),
    Capture(usize),
    Fault,
    NamedFault(usize),
    Loss,
    Judge(usize),
    StartWriter(usize),
    Finish(usize),
    FailWriter(usize),
    Tune,
    ApplySettings,
    Recover,
    StopTriggers,
    StopCameras,
    Restart,
    Stop,
}

impl Action {
    fn is_trouble(self) -> bool {
        use Action::*;
        matches!(
            self,
            Retry
                | Reject
                | Measure
                | Fault
                | NamedFault(_)
                | Loss
                | KeepOutput(_)
                | FailWriter(_)
                | Tune
                | Stop
        )
    }
}

struct Model {
    /// Makes the events and counts the results.
    recorder: Recorder,
    /// The events that are not written yet.
    threads: Vec<VecDeque<Value>>,
    log: Vec<Value>,
    recordings: Vec<Recording>,
    cameras: Cameras,
    /// The running acquisition lost a frame.
    is_faulty: bool,
    recovery: Recovery,
    has_history: bool,
    is_tuning: bool,
    is_stopping: bool,
    /// The operator gave up a recovery on its way.
    is_cancelled: bool,
}

impl Model {
    fn new() -> Self {
        let mut recorder = Recorder::new();
        Self {
            log: mem::take(&mut recorder.events),
            recorder,
            threads: vec![VecDeque::new(); WRITERS + SLOTS],
            recordings: Vec::new(),
            cameras: Cameras::Closed,
            is_faulty: false,
            recovery: Recovery::None,
            has_history: true,
            is_tuning: false,
            is_stopping: false,
            is_cancelled: false,
        }
    }

    fn post(&mut self, thread: usize, name: &str, facts: Value) {
        self.recorder.emit(name, facts);
        self.threads[thread].append(&mut mem::take(&mut self.recorder.events).into());
    }

    fn post_for(&mut self, thread: usize, at: usize, name: &str, facts: Value) {
        let accepted = &self.recordings[at].accepted;
        self.recorder.emit_for(accepted, name, facts);
        self.threads[thread].append(&mut mem::take(&mut self.recorder.events).into());
    }

    /// Every line has the acquisition and the settings that the lines before it
    /// lead to, or the settings of its recording.
    fn write(&mut self, mut event: Value) {
        let last = self.log.last().unwrap();
        let is_restart = last["event"] == "recovery-restarting";
        let index = if is_restart {
            "next_acquisition_index"
        } else {
            "acquisition_index"
        };
        event["acquisition_index"] = last[index].clone();
        let is_own = event["event"] == "configuration-applied"
            || event.get("capture_acquisition_index").is_some();
        if !is_own {
            let mut lines = self.log.iter().rev();
            let of_session = |line: &&Value| {
                line.get("capture_acquisition_index").is_none() && line["event"] != "request"
            };
            let last = lines.find(of_session).unwrap();
            event["configuration_revision"] = last["configuration_revision"].clone();
        }
        self.log.push(event);
    }

    fn has_written(&self, threads: &[usize]) -> bool {
        threads
            .iter()
            .all(|&thread| self.threads[thread].is_empty())
    }

    fn has_written_about(&self, at: usize, thread: usize) -> bool {
        let path = self.recordings[at].accepted.path.as_str();
        let mut waiting = self.threads[thread].iter();
        !waiting.any(|event| event["event_id"] == path)
    }

    fn capture(&mut self) -> Option<&mut Recording> {
        let mut recordings = self.recordings.iter_mut();
        recordings.find(|recording| recording.frames == Frames::Missing)
    }

    fn free_slot(&self) -> Option<usize> {
        (0..SLOTS).find(|&slot| {
            let mut recordings = self.recordings.iter();
            recordings.all(|recording| recording.slot != slot || recording.is_settled)
        })
    }

    /// Everything that can happen now.
    fn actions(&self) -> Vec<Action> {
        use Action::*;
        let is_open = self.cameras == Cameras::Open;
        let is_restarted = self.recovery == Recovery::Restarted;
        let is_going_on = !self.is_stopping;
        let is_capturing = self
            .recordings
            .iter()
            .any(|recording| recording.frames == Frames::Missing);
        let has_news = self.threads[SESSION]
            .iter()
            .any(|event| event["event"] == "startup" || event["event"] == "configuration-applied");
        let can_accept = is_open
            && is_going_on
            && !self.is_tuning
            && self.recovery != Recovery::Stopping
            && self.has_history
            && !is_capturing
            && self.free_slot().is_some();
        let can_close = self.is_stopping || self.recovery == Recovery::Stopping;
        let can_lose = is_open || self.cameras == Cameras::Stopping;
        let mut actions: Vec<_> = (0..self.threads.len())
            .filter(|&thread| !self.has_written(&[thread]))
            .map(Write)
            .collect();
        let mut add = |possible: &[(bool, Action)]| {
            let possible = possible.iter().filter(|(is_possible, _)| *is_possible);
            actions.extend(possible.map(|(_, action)| *action));
        };
        // `recovery-restarting` comes before everything of the new acquisition.
        let can_open =
            self.cameras == Cameras::Closed && is_going_on && self.has_written(&[SESSION]);
        // Every fault is known before the recovery starts, the settings and the
        // cameras of a request before it, and the request before both change.
        add(&[
            (can_open, Open),
            (can_open && is_restarted, Retry),
            (
                is_open && is_going_on && is_restarted && !self.has_history,
                FillHistory,
            ),
            (
                is_open && is_going_on && is_restarted && self.has_history,
                CompleteRecovery,
            ),
            (can_accept && !has_news, Accept),
            (is_open, Reject),
            (is_open, Measure),
            (can_lose, Fault),
            (can_lose, Loss),
            (
                is_open && is_going_on && !self.is_tuning && self.recovery == Recovery::None,
                Tune,
            ),
            (
                self.is_tuning
                    && is_open
                    && is_going_on
                    && !is_capturing
                    && self.has_written(&[REQUESTS]),
                ApplySettings,
            ),
            (
                self.is_faulty
                    && is_open
                    && is_going_on
                    && !self.is_tuning
                    && self.recovery != Recovery::Stopping
                    && self.has_written(&[CAPTURE]),
                Recover,
            ),
            (
                is_open && can_close && self.has_written(&[REQUESTS]),
                StopTriggers,
            ),
            // It tells the faults again, and nothing uses the cameras after it.
            (
                self.cameras == Cameras::Stopping
                    && self.has_written(&[MONITOR])
                    && (!self.is_faulty || self.has_written(&[CAPTURE])),
                StopCameras,
            ),
            (
                self.cameras == Cameras::Stopped && is_going_on && self.has_written(&[CAPTURE]),
                Restart,
            ),
            (is_going_on, Stop),
        ]);
        for (at, recording) in self.recordings.iter().enumerate() {
            // Its request is the first event.
            if recording.is_settled || !self.has_written_about(at, REQUESTS) {
                continue;
            }
            let is_running = is_open && recording.accepted.acquisition == self.recorder.acquisition;
            let has_frames = recording.frames != Frames::Missing;
            let is_over = recording.signal == Signal::Over;
            let can_judge = !recording.is_judged && recording.frames != Frames::CutOff;
            // Its result is the last one.
            let can_settle = is_over
                && has_frames
                && (0..self.threads.len()).all(|thread| self.has_written_about(at, thread));
            let is_known = recording.is_judged || recording.frames == Frames::CutOff;
            add(&[
                (!is_over, SwitchOutput(at)),
                (
                    recording.signal == Signal::On && recording.is_good,
                    KeepOutput(at),
                ),
                (is_running && !has_frames, Capture(at)),
                (is_running && can_judge, NamedFault(at)),
                (is_over && has_frames && can_judge, Judge(at)),
                (has_frames && !recording.has_writer, StartWriter(at)),
                (can_settle && is_known && recording.has_writer, Finish(at)),
                (can_settle, FailWriter(at)),
            ]);
        }
        actions
    }

    fn lose_frames(&mut self) {
        self.is_faulty = true;
        if let Some(recording) = self.capture() {
            recording.is_good = false;
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Write(thread) => {
                let event = self.threads[thread].pop_front().unwrap();
                self.write(event);
            }
            Action::Open => {
                self.cameras = Cameras::Open;
                self.post(SESSION, "front-gpio-startup", json!({}));
                self.recorder.emit_startup();
                self.post(SESSION, "hardware-configuration", json!({}));
                self.post(SESSION, "acknowledgement-startup", json!({}));
                self.post(SESSION, "lifecycle", json!({"state": "armed"}));
            }
            Action::Retry => {
                self.post(SESSION, "front-gpio-startup", json!({}));
                self.post(SESSION, "recovery-retry", json!({}));
            }
            Action::FillHistory => {
                self.has_history = true;
                let history = self.recorder.history();
                self.post(SESSION, "recovery-history-ready", history);
            }
            Action::CompleteRecovery => {
                self.recovery = Recovery::None;
                let history = self.recorder.history();
                self.post(SESSION, "recovery-complete", history);
            }
            Action::Accept => {
                self.recordings.push(Recording {
                    accepted: self.recorder.reserve(),
                    slot: self.free_slot().unwrap(),
                    signal: Signal::Off,
                    frames: Frames::Missing,
                    is_good: !self.is_faulty,
                    is_judged: false,
                    has_writer: false,
                    is_settled: false,
                });
                let at = self.recordings.len() - 1;
                self.post_for(REQUESTS, at, "request", json!({"decision": "accepted"}));
            }
            Action::Reject => {
                self.recorder.reject();
                self.post(REQUESTS, "trigger-eligibility", json!({}));
            }
            Action::Measure => self.post(MONITOR, "camera-timing", json!({})),
            Action::SwitchOutput(at) => {
                let (next, phase) = match self.recordings[at].signal {
                    Signal::Off => (Signal::On, "command-issued"),
                    _ => (Signal::Over, "completed"),
                };
                self.recordings[at].signal = next;
                self.post_for(
                    ACKNOWLEDGEMENT,
                    at,
                    "acknowledgement",
                    json!({"phase": phase}),
                );
            }
            Action::KeepOutput(at) => {
                self.recordings[at].is_good = false;
                self.post_for(
                    ACKNOWLEDGEMENT,
                    at,
                    "acknowledgement",
                    json!({"phase": "completed"}),
                );
                let event = self.threads[ACKNOWLEDGEMENT].back_mut().unwrap();
                event["phase"] = json!("low-failed");
            }
            Action::Capture(at) => {
                self.recordings[at].frames = Frames::Whole;
                let counts = self.recorder.whole_window();
                self.post_for(CAPTURE, at, "capture-complete", counts);
            }
            Action::Fault => {
                self.lose_frames();
                self.recorder.emit_unnamed_fault();
                let reason = json!({"reason": "acquisition-integrity-fault"});
                self.post(CAPTURE, "shutdown-requested", reason);
            }
            Action::NamedFault(at) => {
                self.lose_frames();
                self.recordings[at].is_good = false;
                self.post_for(CAPTURE, at, "integrity-fault", json!({}));
            }
            Action::Loss => {
                self.lose_frames();
                self.post(CAPTURE, "frame-loss", json!({"phase": "observed"}));
            }
            Action::Judge(at) => {
                self.recordings[at].is_judged = true;
                let accepted = self.recordings[at].accepted.clone();
                self.recorder.judge(&accepted, self.recordings[at].is_good);
                self.threads[PROOF].append(&mut mem::take(&mut self.recorder.events).into());
            }
            Action::StartWriter(at) => {
                self.recordings[at].has_writer = true;
                let writer = WRITERS + self.recordings[at].slot;
                let path = self.recordings[at].accepted.path.clone();
                self.post_for(writer, at, "writer-start", json!({"path": path}));
                if self.recordings[at].frames == Frames::CutOff {
                    let path = path.replace(".h5", ".incomplete.h5");
                    self.post_for(
                        writer,
                        at,
                        "segment-incomplete-queued",
                        json!({"path": path}),
                    );
                }
            }
            Action::Finish(at) => {
                let recording = &self.recordings[at];
                self.settle(
                    at,
                    match recording.frames {
                        Frames::CutOff => "incomplete",
                        _ if recording.is_good => "valid",
                        _ => "invalid",
                    },
                );
            }
            Action::FailWriter(at) => self.settle(at, "not stored"),
            Action::Tune => {
                self.is_tuning = true;
                self.post(OPERATOR, "lifecycle", json!({"state": "tuning-draining"}));
            }
            Action::ApplySettings => {
                self.is_tuning = false;
                self.recorder
                    .emit_settings([20 + self.log.len() as u64, 30]);
                self.post(SESSION, "tuning-locked", json!({}));
            }
            Action::Recover => {
                self.recovery = Recovery::Stopping;
                self.post(SESSION, "recovery-started", json!({}));
            }
            Action::StopTriggers => {
                self.cameras = Cameras::Stopping;
                if let Some(recording) = self.capture() {
                    recording.frames = Frames::CutOff;
                    recording.is_good = false;
                }
                let state = json!({"state": "frame-triggers-stopped"});
                self.post(SESSION, "lifecycle", state);
            }
            Action::StopCameras => {
                self.cameras = Cameras::Stopped;
                let mut facts = json!({});
                if !self.is_faulty {
                    facts = json!({"integrity_faults": [], "observation_losses": 0});
                }
                self.post(SESSION, "acquisition-stopped", facts);
            }
            Action::Restart => {
                (self.cameras, self.recovery) = (Cameras::Closed, Recovery::Restarted);
                (self.is_faulty, self.has_history) = (false, false);
                self.post(SESSION, "recovery-acquisition-stopped", json!({}));
                let next = json!({"next_acquisition_index": self.recorder.acquisition + 1});
                self.post(SESSION, "recovery-restarting", next);
                self.recorder.acquisition += 1;
            }
            Action::Stop => {
                self.is_stopping = true;
                self.is_cancelled = self.recovery != Recovery::None;
                if self.is_cancelled {
                    self.post(SESSION, "recovery-cancelled", json!({}));
                } else {
                    self.post(OPERATOR, "shutdown-requested", json!({"reason": "ctrl-c"}));
                }
            }
        }
    }

    fn settle(&mut self, at: usize, result: &'static str) {
        self.recordings[at].is_settled = true;
        let accepted = self.recordings[at].accepted.clone();
        self.recorder.store(&accepted, result);
        let events = mem::take(&mut self.recorder.events);
        self.threads[WRITERS + self.recordings[at].slot].extend(events);
    }

    /// Lets `choices` decide what happens, and then brings it to an end. Returns
    /// the log and what is true of it.
    fn run(mut self, choices: &[u16]) -> (Vec<Value>, Option<Outcome>) {
        let mut choices = choices.iter().map(|&choice| usize::from(choice));
        loop {
            let choice = choices.next();
            let mut actions = self.actions();
            // Trouble comes seldom, so that something happens between it.
            if choice.is_none_or(|choice| choice % 16 != 0) {
                actions.retain(|action| !action.is_trouble());
            }
            match choice {
                Some(choice) if !actions.is_empty() => {
                    self.act(actions[choice / 16 % actions.len()])
                }
                Some(_) => {}
                None if !self.is_stopping => self.act(Action::Stop),
                None => match actions.first() {
                    Some(&action) => self.act(action),
                    None => break,
                },
            }
        }
        let mut stopped = json!({"summary": self.recorder.summary});
        if self.cameras == Cameras::Closed && self.recorder.acquisition == 1 {
            stopped["acknowledgement_output"] = json!("not-opened");
            stopped["frame_triggers_stopped"] = Value::Null;
        }
        self.post(SESSION, "shutdown-complete", stopped);
        self.act(Action::Write(SESSION));
        let has_open_fault = self.is_faulty && !self.is_cancelled;
        let summary = self.recorder.summary;
        let outcome = if has_open_fault || summary.publication_failures > 0 {
            None
        } else if summary.saved_valid == self.recordings.len() as u64 {
            Some(Outcome::Ok)
        } else {
            Some(Outcome::CaptureInvalid)
        };
        (self.log, outcome)
    }
}

/// The log in words, for a failure.
fn outline(log: &[Value]) -> String {
    let words = ["event", "phase", "state", "decision", "event_id", "valid"];
    let lines = log.iter().zip(1..).map(|(event, line)| {
        let words = words.iter().filter_map(|&key| event.get(key));
        words.fold(format!("\n{line}"), |line, word| format!("{line} {word}"))
    });
    lines.collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn a_session_is_judged_by_what_happened(
        choices in prop::collection::vec(any::<u16>(), 0..600)
    ) {
        let (log, truth) = Model::new().run(&choices);
        let text = common::text(&log);
        let mut reader = LogReader::new(text.as_bytes());
        reader.by_ref().for_each(drop);
        // Also a session that failed has told the truth.
        let end = reader.session_end();
        prop_assert!(matches!(end, SessionEnd::Stopped(_)), "{:?}{}", end, outline(&log));
        prop_assert_eq!(judge_log(&log), truth, "{}", outline(&log));
        let events: Vec<_> = log.iter().map(|event| read(event).unwrap()).collect();
        prop_assert_eq!(judge(&events), truth, "{}", outline(&log));
    }
}
