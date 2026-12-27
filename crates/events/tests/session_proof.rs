//! What a single change does to the verdict on a sound session.
//!
//! A session is a success only if its events prove it. So every change of a
//! single event has to make it a failure, unless a list here says why not:
//! [`INFORMATION`] or [`HARMLESS`]. Its events can come
//! in any order, but none before one that causes it, see [`CAUSES`].

mod common;

use cam_recorder_events::{
    AcknowledgementOutput, AcknowledgementPhase, Event, EventBody, HostNanos, Outcome,
};
use common::{Recorder, SESSION, judge, judge_log, read};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// These events only inform the operator. Nothing follows from them, so they can
/// be missing, come more than once and say anything. Only the first three may not
/// come after the cameras have stopped, and the last one only during a recovery.
const INFORMATION: &[&str] = &[
    // What the cameras and the computer can do and measure.
    "front-gpio-startup",
    "camera-timing",
    "integrity-counters",
    "resource-preflight",
    "publication-monitor",
    // What the operator sees and can do.
    "preview-ready",
    "trigger-eligibility",
    "tuning-unlocked",
    "tuning-locked",
    "lifecycle hardware-ready",
    "lifecycle armed",
    "lifecycle tuning-draining",
    // Another attempt to open the cameras. Only the last one counts.
    "recovery-retry",
];

/// Changes of other events that leave a success as it is, and why.
///
/// A change is "removed", "repeated" or a field that gets another value, with
/// everything in it. The name of an event has the word that tells its kind, and
/// "doubtful" if it is about a recording that is not valid.
const HARMLESS: &[(&[&str], &[&str], &str)] = &[
    (
        &["any"],
        &["/monotonic_ns"],
        "Threads report side by side. Only a time before the start is impossible.",
    ),
    (
        &["shutdown-requested"],
        &["removed", "repeated", "/reason"],
        "It is only a wish. The end itself has to be proven.",
    ),
    (
        &["session-start"],
        &["/run_directory", "/configuration_path"],
        "Without cameras, no event repeats them.",
    ),
    (
        &["startup"],
        &["/run_id"],
        "Without a recovery, no event repeats it.",
    ),
    (
        &["startup", "configuration-applied"],
        &["/effective_configuration_path", "/snapshot"],
        "Any file in the run directory can have the settings.",
    ),
    (
        &["startup", "configuration-applied"],
        &[
            "/requested_configuration",
            "/requested_configuration_sha256",
            "/configuration_sha256",
            "/resolved_configuration/camera1/gain_db",
            "/resolved_configuration/camera2/gain_db",
            "/frame_rate_hz",
            "/filename_template",
            "/keyboard_binding",
            "/front_gpio_enabled",
            "/machine",
        ],
        "No camera and no number of frames depends on them.",
    ),
    (
        &["hardware-configuration", "acknowledgement-startup"],
        &["removed", "repeated"],
        "`startup` says already that the cameras are open, and which.",
    ),
    (
        &["hardware-configuration", "acknowledgement-startup"],
        &["/board", "/ports", "/cameras", "/grab_strategy", "/details"],
        "They describe the hardware.",
    ),
    (
        &["lifecycle frame-triggers-stopped"],
        &["removed", "repeated", "/request_gate"],
        "`acquisition-stopped` has to prove it.",
    ),
    (
        &["request accepted", "request rejected"],
        &[
            "/source",
            "/configured_input",
            "/detected_ns",
            "/decision_timestamp_ns",
            "/boundary_committed_ns",
            "/acknowledgement_route_startup",
            "/rejection_limit",
        ],
        "They describe a request whose decision is known.",
    ),
    (
        &["request rejected"],
        &["/configuration_revision"],
        "Another thread can report it while the settings change.",
    ),
    (
        &[
            "startup",
            "request accepted",
            "request rejected",
            "writer-start",
            "capacity-released",
            "acquisition-stopped",
            "recovery-acquisition-stopped",
            "recovery-history-ready",
            "recovery-complete",
        ],
        &["/recording_capacity", "/outstanding_segments"],
        "The slots in use are counted at the end. Each recording proves its own.",
    ),
    (
        &[
            "acknowledgement command-issued",
            "acknowledgement completed",
        ],
        &[
            "/high_started_ns",
            "/high_completed_ns",
            "/low_started_ns",
            "/low_completed_ns",
        ],
        "The length of the pulse. That it is over has to be there.",
    ),
    (
        &["writer-complete"],
        &["/uncompressed_bytes", "/write_duration_seconds"],
        "They measure the writer.",
    ),
    (
        &["capacity-released"],
        &["removed", "repeated"],
        "The recording has its result already.",
    ),
    (
        &["doubtful"],
        &[
            "/failure",
            "/repeated_failure",
            "/frame_counts",
            "/losses",
            "/failure_cause",
            "/camera_timing",
        ],
        "They tell why a recording is not valid, and it stays so.",
    ),
    (
        &["segment-incomplete-queued"],
        &["removed", "repeated"],
        "It announces the file that `segment-incomplete` has to name.",
    ),
    (
        &["integrity-fault"],
        &[
            "/kind",
            "/reason",
            "/frame_ids",
            "/frame_intervals_ns",
            "/frame_period_ns",
            "/frame_timestamps_ns",
        ],
        "Every fault needs a recovery, whatever and how many there are.",
    ),
    (
        &[
            "recovery-started",
            "recovery-complete",
            "recovery-cancelled",
        ],
        &["/fault", "/episode_attempts", "/elapsed_ns"],
        "They tell again what the recovery is for, and how long it takes.",
    ),
    (
        &["acquisition-stopped"],
        &["repeated"],
        "Nothing can use the cameras after the first one.",
    ),
    (
        &["writer-start doubtful"],
        &["removed"],
        "An unfinished file is known by its own event.",
    ),
    (
        &["recovery-cancelled"],
        &["repeated"],
        "Before the recovery has started, it changes nothing.",
    ),
    (
        &["integrity-fault", "frame-loss observed"],
        &["removed", "repeated"],
        "Each of them tells of the fault, and the reason to stop does too.",
    ),
    (
        &["frame-loss observed"],
        &[
            "/camera_id",
            "/error_code",
            "/error_description",
            "/frame_id",
            "/source",
            "/status",
            "/timestamp_ns",
        ],
        "Every loss is one.",
    ),
    (
        &["recovery-complete"],
        &["/trigger_gate_open", "/trigger_eligible"],
        "The session can go on in tuning, without requests.",
    ),
    (
        &["acquisition-stopped"],
        &["/integrity_faults", "/observation_losses"],
        "They repeat faults that have a recovery.",
    ),
    (
        &["acquisition-stopped"],
        &[
            "/camera_timing",
            "/capture_timeout_ms",
            "/frame_id_sources",
            "/frame_ids",
            "/observed_counts",
            "/preallocated_image_bytes",
            "/preview_failure_message",
            "/processes",
            "/ready_frame_count_error",
            "/ready_frame_counts",
            "/resident_bytes",
            "/transport_counter_error",
            "/trigger_eligible",
        ],
        "They measure the acquisition.",
    ),
];

/// Events that others need before them. All others can come in any order, because
/// several threads report them.
///
/// Those of one recording count only for each other.
const CAUSES: &[(&[&str], &[&str])] = &[
    (&["session-start"], &["any"]),
    (&["any"], &["shutdown-complete"]),
    (
        &["startup"],
        &[
            "configuration-applied",
            "request accepted",
            "acquisition-stopped",
            "recovery-history-ready",
        ],
    ),
    (&["configuration-applied"], &["request accepted"]),
    (
        &["request accepted"],
        &[
            "acknowledgement command-issued",
            "acknowledgement completed",
            "capture-complete",
            "frame-loss segment-summary",
            "writer-start",
            "segment-incomplete-queued",
            "acquisition-stopped",
        ],
    ),
    (
        &[
            "acknowledgement command-issued",
            "acknowledgement completed",
            "capture-complete",
            "frame-loss segment-summary",
            "writer-start",
        ],
        &["writer-complete"],
    ),
    (
        &[
            "acknowledgement command-issued",
            "acknowledgement completed",
            "writer-start",
        ],
        &["segment-incomplete"],
    ),
    (
        &[
            "camera-timing",
            "integrity-counters",
            "front-gpio-startup",
            "hardware-configuration",
            "acknowledgement-startup",
        ],
        &["acquisition-stopped"],
    ),
    (
        &["acquisition-stopped", "recovery-started"],
        &["recovery-acquisition-stopped"],
    ),
    (&["recovery-started"], &["recovery-cancelled"]),
    (&["recovery-acquisition-stopped"], &["recovery-restarting"]),
    (&["recovery-restarting"], &["startup"]),
    (&["recovery-history-ready"], &["recovery-complete"]),
];

fn sound_sessions() -> [(&'static str, Recorder); 5] {
    let mut recordings = Recorder::new();
    recordings.open();
    recordings.accept();
    recordings.reject();
    recordings.capture(true);
    recordings.finish(None);
    recordings.accept();
    recordings.capture(false);
    recordings.finish(None);
    recordings.accept();

    let mut recovery = Recorder::new();
    recovery.open();
    recovery.accept();
    recovery.recover();
    recovery.finish(None);
    recovery.accept();

    let mut settings = Recorder::new();
    settings.open();
    settings.apply_settings([20, 30]);
    settings.reject();
    settings.accept();

    let mut cancelled = Recorder::new();
    cancelled.open();
    cancelled.accept();
    cancelled.fail();
    cancelled.emit("recovery-cancelled", json!({}));
    cancelled.finish(None);

    let unused = json!({"acknowledgement_output": "not-opened", "frame_triggers_stopped": null});
    [
        ("recordings", recordings.stop()),
        ("a recovery", recovery.stop()),
        ("other settings", settings.stop()),
        ("a cancelled recovery", cancelled.end(json!({}))),
        ("no cameras", Recorder::new().end(unused)),
    ]
}

/// Several threads report what happens. Each of these sessions has another order
/// than [`sound_sessions`] that comes from that, and is as good.
fn unusual_sessions() -> [(&'static str, Outcome, Recorder); 16] {
    use Outcome::{CaptureInvalid, Ok};
    let opened = || {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder
    };
    let recorded = || {
        let mut recorder = opened();
        recorder.accept();
        recorder.capture(true);
        recorder.finish(None);
        recorder
    };

    let mut next_request = opened();
    let first = next_request.accept();
    next_request.deliver();
    next_request.accept();
    next_request.judge(&first, true);
    next_request.start_writing(first, "valid");

    let mut late_proof = recorded();
    late_proof.move_before("frame-loss", "writer-complete");

    let mut final_counts = opened();
    let last = final_counts.accept();
    final_counts.deliver();
    final_counts.close(false);
    final_counts.judge(&last, true);
    final_counts.start_writing(last, "valid");
    final_counts.finish(None);

    let mut later_fault = opened();
    let whole = later_fault.accept();
    later_fault.deliver();
    later_fault.fail();
    later_fault.judge(&whole, true);
    later_fault.start_writing(whole, "valid");
    later_fault.restart();
    later_fault.open();

    let mut short_pulse = recorded();
    short_pulse.move_before("acknowledgement", "capture-complete");

    let mut late_cancel = opened();
    late_cancel.fail();
    late_cancel.restart();
    late_cancel.events.pop();
    late_cancel.emit("front-gpio-startup", json!({}));
    late_cancel.emit("recovery-retry", json!({}));
    late_cancel.emit("recovery-cancelled", json!({}));

    let mut late_writer = opened();
    late_writer.accept();
    late_writer.recover();
    late_writer.accept();
    late_writer.finish(None);
    let accepted = late_writer.place("request");
    let start = late_writer.place("writer-start");
    let mut start = late_writer.events.remove(start);
    start["acquisition_index"] = json!(2);
    late_writer.events.insert(accepted, start);

    let mut stop_and_request = recorded();
    let stop = json!({"reason": "ctrl-c"});
    stop_and_request.emit("shutdown-requested", stop);
    stop_and_request.move_before("shutdown-requested", "request");

    let mut tuning_and_request = opened();
    tuning_and_request.emit("lifecycle", json!({"state": "tuning-draining"}));
    tuning_and_request.accept();

    let mut early_request = opened();
    early_request.fail();
    early_request.restart();
    early_request.open();
    early_request.accept();
    early_request.move_before("request", "recovery-complete");

    let mut second_fault = opened();
    second_fault.accept();
    second_fault.fail();
    second_fault.emit_unnamed_fault();
    second_fault.move_before("integrity-fault", "acquisition-stopped");
    second_fault.restart();
    second_fault.open();
    second_fault.finish(None);

    let mut early_fault = Recorder::new();
    early_fault.open();
    early_fault.fail();
    early_fault.move_before("integrity-fault", "startup");
    early_fault.restart();
    early_fault.open();
    early_fault.accept();

    let mut cut_off = opened();
    let last = cut_off.interrupt();
    cut_off.close(false);
    cut_off.start_writing(last, "incomplete");

    let mut fault_while_writing = opened();
    fault_while_writing.accept();
    fault_while_writing.capture(false);
    let named = fault_while_writing.last("writer-start");
    let named = json!({"event_id": named["event_id"], "capture_acquisition_index": 1});
    fault_while_writing.emit("integrity-fault", named);
    fault_while_writing.fail();
    fault_while_writing.finish(None);
    fault_while_writing.restart();
    fault_while_writing.open();

    let mut late_triggers = recorded();
    late_triggers.close(false);
    late_triggers.move_before("acquisition-stopped", "lifecycle");

    let mut later_words = recorded();
    let word = |mut event: Value, key: &str| {
        event[key] = json!("warming-up");
        event
    };
    let state = word(later_words.last("lifecycle"), "state");
    let phase = word(later_words.last("acknowledgement"), "phase");
    later_words.events.extend([state, phase]);

    [
        (
            "the next request before the summary",
            Ok,
            next_request.stop(),
        ),
        ("the summary after the writer began", Ok, late_proof.stop()),
        (
            "the summary after the last frame",
            Ok,
            final_counts.end_closed(),
        ),
        ("a fault after a whole capture", Ok, later_fault.stop()),
        ("a pulse shorter than the capture", Ok, short_pulse.stop()),
        ("cancelled after a retry", Ok, late_cancel.end(json!({}))),
        ("a late writer", CaptureInvalid, late_writer.stop()),
        ("a stop before a request", Ok, stop_and_request.stop()),
        ("tuning before a request", Ok, tuning_and_request.stop()),
        (
            "a request before the end of a recovery",
            Ok,
            early_request.stop(),
        ),
        ("a second fault", CaptureInvalid, second_fault.stop()),
        ("a fault before the startup", Ok, early_fault.stop()),
        (
            "a capture that the stop cut off",
            CaptureInvalid,
            cut_off.end_closed(),
        ),
        (
            "a named fault while writing",
            CaptureInvalid,
            fault_while_writing.stop(),
        ),
        (
            "the triggers after the cameras",
            Ok,
            late_triggers.end_closed(),
        ),
        ("words of a later version", Ok, later_words.stop()),
    ]
}

/// A sound session and the changes that it survived.
struct Trial {
    values: Vec<Value>,
    events: Vec<Event>,
    names: Vec<String>,
    outcome: Outcome,
    /// The entries of the lists that were needed.
    used: BTreeSet<String>,
    unexpected: BTreeSet<String>,
}

impl Trial {
    fn new(values: Vec<Value>) -> Self {
        let valid: Vec<_> = values
            .iter()
            .filter(|event| event["event"] == "writer-complete" && event["valid"] == true)
            .map(|event| event["event_id"].clone())
            .collect();
        let name = |event: &Value| {
            let mut name = event["event"].as_str().unwrap().to_owned();
            let word = ["phase", "state", "decision"]
                .iter()
                .find_map(|&key| event[key].as_str());
            if let Some(word) = word {
                let is_refused = name == "request" && word != "accepted";
                name = format!("{name} {}", if is_refused { "rejected" } else { word });
            }
            let id = &event["event_id"];
            if id.as_str().is_some_and(|id| !id.is_empty()) && !valid.contains(id) {
                name.push_str(" doubtful");
            }
            name
        };
        let events: Vec<_> = values.iter().map(|event| read(event).unwrap()).collect();
        let outcome = judge(&events).expect("a sound session");
        assert_eq!(judge_log(&values), Some(outcome));
        Self {
            names: values.iter().map(name).collect(),
            values,
            events,
            outcome,
            used: BTreeSet::new(),
            unexpected: BTreeSet::new(),
        }
    }

    fn is_information(&self, at: usize) -> bool {
        INFORMATION.contains(&&*self.names[at])
    }

    /// Allows a change that the session survived only if a list has it.
    fn survive(&mut self, at: usize, change: &str) {
        let may_miss = HARMLESS.iter().any(|(names, changes, _)| {
            changes.contains(&"removed") && names.iter().any(|it| is_named(&self.names[at], it))
        });
        // As another event, or about something else, it is missing where it was.
        let change = match change {
            "/event" | "/event_id" | "/state" if may_miss => "removed",
            change => change,
        };
        let name = &self.names[at];
        if self.is_information(at) {
            self.used.insert(name.clone());
            return;
        }
        let allowed = HARMLESS.iter().filter(|(names, changes, _)| {
            let is_within = |field: &&str| {
                let rest = change.strip_prefix(*field);
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            names.iter().any(|&other| is_named(name, other)) && changes.iter().any(is_within)
        });
        let reasons: Vec<_> = allowed.map(|(_, _, reason)| reason.to_string()).collect();
        if reasons.is_empty() {
            self.unexpected.insert(format!("{name}: {change}"));
        }
        self.used.extend(reasons);
    }

    /// Allows any order but an effect before its cause.
    fn survive_order(&mut self, first: usize, second: usize) {
        let id = |at: usize| self.values[at]["event_id"].as_str();
        let [effect, cause] = [first, second].map(|at| &self.names[at]);
        let is_one_of = |names: &[&str], name: &str| names.iter().any(|it| is_named(name, it));
        let is_wrong = CAUSES
            .iter()
            .any(|(causes, effects)| is_one_of(causes, cause) && is_one_of(effects, effect));
        let is_unrelated = id(first).is_some() && id(second).is_some() && id(first) != id(second);
        if is_wrong && !is_unrelated {
            self.unexpected.insert(format!("{effect} before {cause}"));
        }
    }

    /// Takes the verdict after a change. Not even a harmless one makes it better.
    fn compare(&mut self, at: usize, change: &str, outcome: Option<Outcome>) {
        match outcome {
            None => {}
            Some(outcome) if outcome == self.outcome => self.survive(at, change),
            Some(other) => {
                let name = &self.names[at];
                self.unexpected
                    .insert(format!("{name}: {change} makes it {other:?}"));
            }
        }
    }

    fn change_places(&mut self) {
        for at in 0..self.events.len() {
            let mut others = self.events.clone();
            let event = others.remove(at);
            self.compare(at, "removed", judge(&others));
            for place in 0..=self.events.len() {
                let mut twice = self.events.clone();
                twice.insert(place, event.clone());
                self.compare(at, "repeated", judge(&twice));
            }
            for place in 0..self.events.len() {
                let mut moved = others.clone();
                moved.insert(place, event.clone());
                let outcome = judge(&moved);
                if outcome.is_some_and(|outcome| outcome != self.outcome) {
                    self.compare(at, "moved", outcome);
                } else if outcome.is_some() {
                    (place..at).for_each(|passed| self.survive_order(at, passed));
                    (at + 1..=place).for_each(|passed| self.survive_order(passed, at));
                }
            }
        }
    }

    fn change_fields(&mut self) {
        let example = SESSION
            .lines()
            .map(|line| serde_json::from_str(line).unwrap());
        let known: Vec<Value> = self.values.iter().cloned().chain(example).collect();
        for at in 0..self.values.len() {
            let mut fields = Vec::new();
            visit(&self.values[at], "", &mut fields);
            for (field, value) in fields {
                let mut changes = Vec::new();
                for other in others(&field, &value, &known) {
                    let mut event = self.values[at].clone();
                    *event.pointer_mut(&field).unwrap() = other;
                    changes.push(event);
                }
                let (parent, key) = field.rsplit_once('/').unwrap();
                let mut event = self.values[at].clone();
                if let Some(parent) = event.pointer_mut(parent).unwrap().as_object_mut() {
                    parent.remove(key);
                    changes.push(event);
                }
                let mut is_new = true;
                for event in changes {
                    is_new &= !self.change(at, &field, event, is_new);
                }
            }
        }
    }

    /// Returns whether the session survived it. The first time, its log is judged
    /// too.
    fn change(&mut self, at: usize, field: &str, event: Value, is_new: bool) -> bool {
        let Some(read) = read(&event) else {
            // Only an event that this version does not know can be no harm.
            let mut values = self.values.clone();
            values[at] = event;
            let has_survived = judge_log(&values).is_some();
            if has_survived {
                self.survive(at, field);
            }
            return has_survived;
        };
        let before = std::mem::replace(&mut self.events[at], read);
        let outcome = judge(&self.events);
        self.events[at] = before;
        if outcome.is_some() && is_new {
            let mut values = self.values.clone();
            values[at] = event;
            assert_eq!(judge_log(&values), outcome);
        }
        self.compare(at, field, outcome);
        outcome.is_some()
    }
}

/// Whether an entry means the event. "doubtful" alone means all events about a
/// recording that is not valid.
fn is_named(name: &str, entry: &str) -> bool {
    entry == "any"
        || entry == "doubtful" && name.ends_with(" doubtful")
        || name == entry
        || name.strip_suffix(" doubtful") == Some(entry)
}

/// Every value within a value, by its pointer.
fn visit(value: &Value, place: &str, found: &mut Vec<(String, Value)>) {
    if !place.is_empty() {
        found.push((place.to_owned(), value.clone()));
    }
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                visit(value, &format!("{place}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (at, value) in items.iter().enumerate() {
                visit(value, &format!("{place}/{at}"), found);
            }
        }
        _ => {}
    }
}

/// Other values for a field: some of the same type, and those that the field has in
/// other events.
fn others(field: &str, value: &Value, known: &[Value]) -> Vec<Value> {
    let mut others = match value {
        Value::Null => vec![json!(1), json!("other"), json!(true)],
        Value::Bool(value) => vec![json!(!value)],
        Value::Number(number) => match number.as_u64() {
            Some(number) => vec![json!(number + 1), json!(number.saturating_sub(1)), json!(0)],
            None => vec![json!(number.as_f64().unwrap() + 1.0), json!(0.0)],
        },
        Value::String(text) => vec![json!(format!("{text}~")), json!("")],
        Value::Array(_) => vec![json!([])],
        Value::Object(_) => vec![json!({})],
    };
    others.push(Value::Null);
    // Every event has a time of its own, so there is nothing to mix up.
    if field != "/monotonic_ns" {
        let elsewhere = known.iter().filter_map(|event| event.pointer(field));
        others.extend(elsewhere.filter(|other| !other.is_object()).cloned());
    }
    others.sort_by_key(Value::to_string);
    others.dedup();
    others.retain(|other| other != value);
    others
}

#[test]
fn a_session_can_have_every_order_that_its_threads_make() {
    for (name, outcome, session) in unusual_sessions() {
        let events: Vec<_> = session.events.iter().filter_map(read).collect();
        assert_eq!(judge(&events), Some(outcome), "{name}, live");
        assert_eq!(judge_log(&session.events), Some(outcome), "{name}, log");
    }
}

/// Also if the request comes after the fault, and whatever tells of it. The
/// session itself recovers.
#[test]
fn a_fault_spoils_what_is_being_captured() {
    let mut recorder = Recorder::new();
    recorder.open();
    let recording = recorder.accept();
    recorder.capture(true);
    let mut faults = Recorder::new();
    faults.emit_unnamed_fault();
    faults.emit("frame-loss", json!({"phase": "observed"}));
    faults.emit_for(&recording, "integrity-fault", json!({}));
    let faults = faults.events.split_off(1);
    let [request, whole, summary] =
        ["request", "capture-complete", "frame-loss"].map(|name| recorder.place(name));
    recorder.recover();
    let session = recorder.stop().events;
    for (fault, is_named) in faults.iter().zip([false, false, true]) {
        // One that names the recording speaks against it at any time.
        for place in request..=summary {
            let mut events = session.clone();
            events.insert(place, fault.clone());
            let outcome = (place > whole && !is_named).then_some(Outcome::Ok);
            assert_eq!(judge_log(&events), outcome, "{place} {fault}");
            let events: Vec<_> = events.iter().filter_map(read).collect();
            assert_eq!(judge(&events), outcome, "{place} {fault}, live");
        }
    }
}

/// Of a recorder that does one thing or another right.
type Session = fn([bool; 2]) -> Recorder;

/// Broken rules that make something false a success, with the warning of the
/// crate's documentation. Each is noticed if only one thing about it is right.
const UNNOTICED: &[(&str, Session)] = &[
    (
        "If a summary says valid although a frame was lost, and the fault is written after \
         `capture-complete` without naming the recording, a bad recording is valid.",
        |[is_named, is_early]| {
            let mut recorder = Recorder::new();
            recorder.open();
            let recording = recorder.accept();
            recorder.capture(true);
            if is_named {
                recorder.emit_for(&recording, "integrity-fault", json!({}));
            } else {
                recorder.emit_unnamed_fault();
            }
            let next = ["frame-loss", "capture-complete"][usize::from(is_early)];
            recorder.move_before("integrity-fault", next);
            recorder.recover();
            recorder.stop()
        },
    ),
    (
        "If a fault is written before the `acquisition-stopped` of the acquisition before, and \
         that of its own does not repeat it, a session is a success that did not recover from \
         its last fault.",
        |[is_repeated, is_later]| {
            let mut recorder = Recorder::new();
            recorder.open();
            recorder.fail();
            recorder.emit_unnamed_fault();
            if !is_later {
                recorder.move_before("integrity-fault", "acquisition-stopped");
            }
            recorder.restart();
            recorder.open();
            recorder.close(is_repeated);
            recorder.end_closed()
        },
    ),
];

#[test]
fn the_documentation_warns_of_what_goes_unnoticed() {
    let text = include_str!("../src/lib.rs")
        .replace("//!", "")
        .replace("**", "");
    let text: Vec<_> = text.split_whitespace().collect();
    let text = text.join(" ");
    for (warning, session) in UNNOTICED {
        assert!(text.contains(warning), "{warning}");
        let judge = |right| judge_log(&session(right).events);
        assert_eq!(judge([false, false]), Some(Outcome::Ok), "{warning}");
        for right in [[true, false], [false, true], [true, true]] {
            assert_eq!(judge(right), None, "{right:?}: {warning}");
        }
    }
}

/// Sessions that look whole and are not, each with the reason. Both verdicts have
/// to say so.
#[test]
fn a_session_that_lacks_a_proof_is_no_success() {
    let opened = || {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder
    };
    let set = |mut recorder: Recorder, name: &str, key: &str, value: Value| {
        let place = recorder.place(name);
        recorder.events[place][key] = value;
        recorder
    };
    let unused = || json!({"acknowledgement_output": "not-opened", "frame_triggers_stopped": null});
    let by_fault = || json!({"reason": "acquisition-integrity-fault"});

    let twice = json!(["SYN-LEFT", "SYN-LEFT"]);
    let mut same_camera = set(opened(), "hardware-configuration", "camera_ids", twice);
    same_camera.accept();

    let mut recovered = opened();
    recovered.fail();
    recovered.emit("recovery-cancelled", by_fault());
    recovered.restart();
    recovered.open();

    let mut cancelled = opened();
    cancelled.fail();
    cancelled.emit("recovery-cancelled", by_fault());
    cancelled.emit("recovery-cancelled", json!({}));

    let only = |name: &str, facts: Value| {
        let mut recorder = Recorder::new();
        recorder.emit(name, facts);
        recorder.end(unused())
    };
    let mut cancelled_loss = Recorder::new();
    cancelled_loss.emit("frame-loss", json!({"phase": "observed"}));
    cancelled_loss.emit("recovery-started", json!({}));
    cancelled_loss.emit("recovery-cancelled", json!({}));

    let mut retry = opened();
    retry.emit("recovery-retry", json!({}));
    let mut late_retry = opened();
    late_retry.recover();
    late_retry.emit("recovery-retry", json!({}));

    let mut less_history = opened();
    less_history.fail();
    less_history.restart();
    less_history.emit_startup();
    less_history.emit_settings([0, 200]);
    let history = less_history.history();
    less_history.emit("recovery-history-ready", history.clone());
    less_history.emit("recovery-complete", history);
    less_history.accept();

    let window = |window| {
        let mut recorder = opened();
        recorder.emit_settings(window);
        recorder.accept();
        recorder
    };

    let mut rejected = opened();
    rejected.reject();
    let rejected = set(rejected, "request", "configuration_revision", json!(1));

    // The revisions go from 0 to 2.
    let mut never_applied = opened();
    never_applied.emit_settings([20, 30]);
    never_applied.reject();
    let mut never_applied = never_applied.stop();
    for event in &mut never_applied.events {
        if event["configuration_revision"] == 1 && event["event"] != "request" {
            event["configuration_revision"] = json!(2);
        }
    }

    let mut section_twice = opened();
    let place = section_twice.place("startup");
    section_twice.events[place]["resolved_configuration"]["camera3"] =
        json!({"hardware_id": "SYN-LEFT"});
    section_twice.accept();

    // They say that a camera was opened, and nothing says that its acquisition ended.
    let not_stopped = |name: &str, facts: Value| {
        let mut recorder = Recorder::new();
        recorder.emit(name, facts);
        recorder.end(json!({}))
    };

    let mut two_startups = opened();
    two_startups.fail();
    two_startups.restart();
    two_startups.emit_startup();
    two_startups.emit("recovery-retry", json!({}));
    two_startups.open();

    for (reason, session) in [
        ("one camera twice", same_camera.stop()),
        ("a fault ended the recovery", recovered.stop()),
        (
            "a fault and the operator ended it",
            cancelled.end(json!({})),
        ),
        ("read back", only("hardware-configuration", json!({}))),
        ("a route", only("acknowledgement-startup", json!({}))),
        (
            "ready",
            only("lifecycle", json!({"state": "hardware-ready"})),
        ),
        ("armed", only("lifecycle", json!({"state": "armed"}))),
        (
            "eligible",
            only("trigger-eligibility", json!({"eligible": true})),
        ),
        ("a frame", cancelled_loss.end(unused())),
        ("a retry without a recovery", retry.stop()),
        ("a retry after its recovery", late_retry.stop()),
        ("less history", less_history.stop()),
        ("no frame after the trigger", window([200, 0]).stop()),
        ("too many frames", window([0, 100_001]).stop()),
        ("later settings", rejected.stop()),
        ("settings that never were", never_applied),
        ("a camera with two sections", section_twice.stop()),
        (
            "ready and not stopped",
            not_stopped("lifecycle", json!({"state": "hardware-ready"})),
        ),
        (
            "triggers stopped and nothing else",
            not_stopped("lifecycle", json!({"state": "frame-triggers-stopped"})),
        ),
        (
            "eligible and not stopped",
            not_stopped("trigger-eligibility", json!({"eligible": true})),
        ),
        ("two startups of one acquisition", two_startups.stop()),
    ] {
        assert_eq!(judge_log(&session.events), None, "{reason}");
        let events: Vec<_> = session.events.iter().filter_map(read).collect();
        assert_eq!(judge(&events), None, "{reason}, live");
    }
    assert_eq!(
        judge_log(&window([0, 100_000]).stop().events),
        Some(Outcome::Ok)
    );
}

#[test]
fn a_retry_cannot_erase_evidence_that_cameras_were_used() {
    let mut lost = Recorder::new();
    lost.emit("frame-loss", json!({"phase": "observed"}));
    lost.emit("recovery-started", json!({}));

    let mut timed = Recorder::new();
    timed.open();
    timed.fail();
    timed.restart();
    timed.emit("camera-timing", json!({}));

    for (name, mut recorder) in [("frame loss", lost), ("replacement timing", timed)] {
        recorder.emit("recovery-retry", json!({}));
        recorder.emit("recovery-cancelled", json!({}));
        let log = recorder.end_closed().events;
        assert_eq!(judge_log(&log), None, "{name}");
        let events: Vec<_> = log.iter().map(|event| read(event).unwrap()).collect();
        assert_eq!(judge(&events), None, "{name}, live");
    }
}

#[test]
fn a_notice_in_a_cancelled_recovery_needs_its_own_stop() {
    for (name, facts) in [
        ("lifecycle", json!({"state": "hardware-ready"})),
        ("trigger-eligibility", json!({"eligible": true})),
    ] {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder.fail();
        recorder.restart();
        recorder.emit(name, facts);
        recorder.emit("recovery-cancelled", json!({}));
        let events = recorder.end_closed().events;
        assert_eq!(judge_log(&events), None, "{name}");
        let events: Vec<_> = events.iter().filter_map(read).collect();
        assert_eq!(judge(&events), None, "{name}, live");
    }
}

/// Another thread can tell the operator later what the cameras did.
#[test]
fn a_late_notice_that_cameras_were_used_is_no_harm() {
    for (name, facts) in [
        ("lifecycle", json!({"state": "hardware-ready"})),
        ("lifecycle", json!({"state": "armed"})),
        ("trigger-eligibility", json!({"eligible": true})),
    ] {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder.close(false);
        recorder.emit(name, facts);
        let events = recorder.end_closed().events;
        assert_eq!(judge_log(&events), Some(Outcome::Ok), "{name}");
    }
}

/// The hardware can list its cameras in any order.
#[test]
fn the_order_of_the_cameras_does_not_matter() {
    let mut recorder = Recorder::new();
    let turned = json!({"camera_ids": ["SYN-RIGHT", "SYN-LEFT"]});
    recorder.emit("hardware-configuration", json!({}));
    recorder.emit("hardware-configuration", turned.clone());
    recorder.emit_startup();
    recorder.emit("hardware-configuration", turned);
    assert_eq!(judge_log(&recorder.stop().events), Some(Outcome::Ok));
}

/// These events were not read from a log, where the same value can mean something
/// else.
#[test]
fn an_event_means_the_same_live_and_in_the_log() {
    let sound = common::events(&common::log_with(&["valid", "incomplete"]));
    let change = |change: &dyn Fn(&mut EventBody)| {
        let mut events = sound.clone();
        events.iter_mut().for_each(|event| change(&mut event.body));
        assert_ne!(events, sound);
        let lines = events.iter().map(Event::to_json);
        let log: Vec<Value> = lines
            .map(|line| serde_json::from_str(&line).unwrap())
            .collect();
        (judge(&events), judge_log(&log))
    };
    let no_time = change(&|body| {
        if let EventBody::Acknowledgement(event) = body {
            event.low_completed_ns = event.low_completed_ns.map(|_| HostNanos(0));
        }
    });
    assert_eq!(no_time, (None, None));
    // A word that this version knows, although it is not given as one.
    let words = change(&|body| match body {
        EventBody::Acknowledgement(event) => {
            event.phase = AcknowledgementPhase::Other(event.phase.to_string());
        }
        EventBody::ShutdownComplete(event) => {
            let output = &mut event.stopped.acknowledgement_output;
            *output = AcknowledgementOutput::Other(output.to_string());
        }
        _ => {}
    });
    assert_eq!(
        words,
        (Some(Outcome::CaptureInvalid), Some(Outcome::CaptureInvalid))
    );
}

/// An earlier recovery does not make it one that the operator could give up.
#[test]
fn a_fault_after_a_recovery_is_not_over() {
    for is_early in [false, true] {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder.recover();
        recorder.emit_unnamed_fault();
        if is_early {
            recorder.move_before("integrity-fault", "recovery-complete");
        }
        recorder.emit("recovery-cancelled", json!({}));
        recorder.close(true);
        let events = recorder.end(json!({})).events;
        assert_eq!(judge_log(&events), None, "{is_early}");
        let events: Vec<_> = events.iter().filter_map(read).collect();
        assert_eq!(judge(&events), None, "{is_early}, live");
    }
}

#[test]
fn every_change_of_a_sound_session_is_a_failure_or_is_listed() {
    let trials = std::thread::scope(|scope| {
        let threads = sound_sessions().map(|(_, session)| {
            scope.spawn(|| {
                let mut trial = Trial::new(session.events);
                trial.change_places();
                trial.change_fields();
                trial
            })
        });
        threads.map(|thread| thread.join().unwrap())
    });
    let mut unexpected: BTreeSet<_> = BTreeSet::new();
    let mut used = BTreeSet::new();
    for trial in trials {
        unexpected.extend(trial.unexpected);
        used.extend(trial.used);
    }
    let reasons = HARMLESS.iter().map(|(_, _, reason)| *reason);
    let unused: Vec<_> = reasons
        .chain(INFORMATION.iter().copied())
        .filter(|entry| !used.contains(*entry))
        .collect();
    assert!(
        unexpected.is_empty() && unused.is_empty(),
        "survived: {unexpected:#?}\nnot needed: {unused:#?}"
    );
}
