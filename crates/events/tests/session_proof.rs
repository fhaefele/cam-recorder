//! What a single change does to the verdict on a sound session.
//!
//! A session is a success only if its events prove it. So every change of a
//! single event has to make it a failure, unless a list here says why not:
//! [`INFORMATION`], [`HARMLESS`] or [`UNORDERED`].

mod common;

use cam_recorder_events::{
    Decision, Event, EventBody, EventRenderer, LogReader, Outcome, RecordStatus, SessionEnd,
    StatusStream, Style,
};
use common::{Recorder, SESSION, text};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// These events only inform the operator. Nothing follows from them, so they can
/// be missing, come more than once and in any order, and say anything.
const INFORMATION: &[&str] = &[
    // What the cameras and the computer can do and measure.
    "resource-preflight",
    "front-gpio-startup",
    "camera-timing",
    "integrity-counters",
    "publication-monitor",
    // What the operator sees and can do.
    "preview-ready",
    "trigger-eligibility",
    "tuning-unlocked",
    // Every loss comes with an `integrity-fault`, which is needed.
    "frame-loss observed",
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
        &[
            "hardware-configuration",
            "acknowledgement-startup",
            "lifecycle hardware-ready",
        ],
        &["removed", "repeated"],
        "`startup` says already that the cameras are open, and which.",
    ),
    (
        &["hardware-configuration", "acknowledgement-startup"],
        &["/board", "/ports", "/cameras", "/grab_strategy", "/details"],
        "They describe the hardware.",
    ),
    (
        &["lifecycle armed"],
        &["removed"],
        "It is needed only before a request that is accepted.",
    ),
    (
        &[
            "lifecycle armed",
            "lifecycle tuning-draining",
            "tuning-locked",
        ],
        &["repeated", "/request_gate"],
        "It says again what the state or the event before says.",
    ),
    (
        &["lifecycle tuning-draining"],
        &["/state"],
        "Other states close the gate too.",
    ),
    (
        &["lifecycle frame-triggers-stopped"],
        &["removed", "/request_gate"],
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
            "tuning-locked",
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
            "repeated",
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
        &["recovery-started"],
        &["removed"],
        "The operator can cancel a recovery before it starts.",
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

/// Pairs of events of which either can come first, and why.
///
/// Other events have an order if both are about the cameras or both about the
/// same recording. A writer stores a recording while the cameras go on.
const UNORDERED: &[(&[&str], &[&str], &str)] = &[
    (
        &[
            "hardware-configuration",
            "acknowledgement-startup",
            "lifecycle hardware-ready",
        ],
        &[
            "hardware-configuration",
            "acknowledgement-startup",
            "lifecycle hardware-ready",
            "lifecycle armed",
            "lifecycle tuning-draining",
            "recovery-history-ready",
            "recovery-complete",
        ],
        "They describe open cameras while no request can be accepted.",
    ),
    (
        &["lifecycle armed"],
        &["recovery-history-ready", "recovery-complete"],
        "A request can be accepted only after all of them.",
    ),
    (
        &["integrity-fault"],
        &["acknowledgement command-issued"],
        "A frame can be lost before the acknowledgement is reported.",
    ),
    (
        &["integrity-fault"],
        &["recovery-started"],
        "The observed loss before it needs the recovery too.",
    ),
    (
        &["integrity-fault", "recovery-started", "recovery-cancelled"],
        &["lifecycle frame-triggers-stopped", "acquisition-stopped"],
        "The cameras stop while the reason is reported.",
    ),
];

const CAMERAS: &[&str] = &[
    "startup",
    "hardware-configuration",
    "acknowledgement-startup",
    "lifecycle",
    "configuration-applied",
    "tuning-locked",
    "request accepted",
    "capture-complete",
    "frame-loss segment-summary",
    "integrity-fault",
    "acquisition-stopped",
    "recovery",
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

/// The verdict on the log. `CaptureInvalid` is a success too.
fn judge_log(events: &[Value]) -> Option<Outcome> {
    let log = text(events);
    let mut reader = LogReader::new(log.as_bytes());
    reader.by_ref().for_each(drop);
    match reader.session_end() {
        SessionEnd::Stopped(summary) if reader.reported_trouble().is_none() => {
            Some(Outcome::of_session(&summary))
        }
        _ => None,
    }
}

/// The same verdict while the session runs, which needs no text.
fn judge(events: &[Event]) -> Option<Outcome> {
    let (mut run, mut accepted, mut stored) = (None, Vec::new(), Vec::new());
    let [output, errors] = [(); 2].map(|()| StatusStream::disabled());
    let renderer = EventRenderer::new(Style::PLAIN, false);
    let mut status = RecordStatus::text(output, errors, renderer, Style::PLAIN);
    for event in events {
        status.event(event);
        match &event.body {
            EventBody::SessionStart(start) => run = Some(start.run_directory.clone()),
            EventBody::Request(request) => {
                if let Decision::Accepted { segment, .. } = &request.decision {
                    accepted.push(segment.event_id.to_string());
                }
            }
            EventBody::WriterComplete(complete) => stored.push(complete.path.clone()),
            _ => {}
        }
    }
    accepted.retain(|path| stored.contains(path));
    let outcome = status.finished(run.as_deref(), &accepted);
    matches!(outcome, Outcome::Ok | Outcome::CaptureInvalid).then_some(outcome)
}

/// Nothing if this version knows no such event or cannot read its facts.
fn read(event: &Value) -> Option<Event> {
    let line = format!("{event}\n");
    let record = LogReader::new(line.as_bytes()).next()?.content.ok()?;
    record.into_event()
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

    /// Allows another order only of events that have none.
    fn survive_order(&mut self, moved: usize, passed: usize) {
        let has_order =
            |at: usize| !self.is_information(at) && self.names[at] != "request rejected";
        let is_about_cameras =
            |at: usize| CAMERAS.iter().any(|name| self.names[at].starts_with(name));
        let id = |at: usize| self.values[at]["event_id"].as_str();
        let is_ordered = has_order(moved)
            && has_order(passed)
            && (is_about_cameras(moved) && is_about_cameras(passed)
                || id(moved).is_some() && id(moved) == id(passed));
        if !is_ordered {
            return;
        }
        let [moved, passed] = [moved, passed].map(|at| self.names[at].clone());
        let is_one_of = |names: &[&str], name: &str| names.iter().any(|it| is_named(name, it));
        let reason = UNORDERED.iter().find(|(some, others, _)| {
            is_one_of(some, &moved) && is_one_of(others, &passed)
                || is_one_of(some, &passed) && is_one_of(others, &moved)
        });
        if let Some((_, _, reason)) = reason {
            self.used.insert(reason.to_string());
        } else {
            self.unexpected.insert(format!("{moved} past {passed}"));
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
                    let passed = if place < at {
                        place..at
                    } else {
                        at + 1..place + 1
                    };
                    passed.for_each(|passed| self.survive_order(at, passed));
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
    let lists = HARMLESS
        .iter()
        .chain(UNORDERED)
        .map(|(_, _, reason)| *reason);
    let unused: Vec<_> = lists
        .chain(INFORMATION.iter().copied())
        .filter(|entry| !used.contains(*entry))
        .collect();
    assert!(
        unexpected.is_empty() && unused.is_empty(),
        "survived: {unexpected:#?}\nnot needed: {unused:#?}"
    );
}
