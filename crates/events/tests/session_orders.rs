//! Sessions in every order that the written rules for a recorder allow.
//!
//! [`RULES`] quotes "What a recorder has to write" of the crate and has what each
//! rule says about the order of two events. Nothing else orders the events here.
//! So a sound session is judged wrong if the text lacks a rule that the verdict
//! needs, and a rule is not needed if nothing notices that it is broken.

mod common;

use cam_recorder_events::{LogReader, Outcome, SessionEnd};
use common::{Recorder, judge, judge_log, read};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::{collections::BTreeSet, mem};

/// An event of a session, and what is true of it wherever it is written.
struct Item {
    value: Value,
    name: String,
    acquisition: u64,
    /// The number of a recording. Nothing for one that is rejected.
    recording: Option<usize>,
    /// The settings of a request, or the new ones.
    revision: u64,
    /// It is about a recording that is valid.
    is_good: bool,
    /// When it happened in its acquisition.
    time: usize,
    /// The attempt to open the cameras.
    attempt: usize,
}

impl Item {
    fn is(&self, names: &[&str]) -> bool {
        names.contains(&&*self.name)
    }

    fn needs_cameras(&self) -> bool {
        self.is(FAULTS) || self.is(NEEDS_CAMERAS)
    }

    fn is_fault(&self) -> bool {
        self.is(FAULTS) || self.name == "acquisition-stopped" && self.time != CLEAN
    }

    /// The next step only comes after it.
    fn step(&self) -> Option<(u64, usize)> {
        let step = STEPS.iter().position(|&step| step == self.name)?;
        // The first three are in the acquisition before.
        Some((self.acquisition - u64::from(step >= 3), step))
    }
}

const FAULTS: &[&str] = &[
    "integrity-fault",
    "frame-loss observed",
    "shutdown-requested fault",
];

const NEEDS_CAMERAS: &[&str] = &[
    "front-gpio-startup",
    "startup",
    "hardware-configuration",
    "acknowledgement-startup",
    "camera-timing",
    "integrity-counters",
    "configuration-applied",
    "request accepted",
    "recovery-history-ready",
    "recovery-complete",
];

/// What the hardware is and does.
const MEASURES: &[&str] = &[
    "front-gpio-startup",
    "hardware-configuration",
    "acknowledgement-startup",
    "camera-timing",
    "integrity-counters",
];

const NOTICES: &[&str] = &[
    "lifecycle hardware-ready",
    "lifecycle armed",
    "lifecycle frame-triggers-stopped",
];

const STEPS: &[&str] = &[
    "recovery-started",
    "recovery-acquisition-stopped",
    "recovery-restarting",
    "startup",
    "recovery-history-ready",
    "recovery-complete",
];

const RESULTS: &[&str] = &["writer-complete", "segment-incomplete", "writer-failure"];

/// The time of an `acquisition-stopped` without faults.
const CLEAN: usize = 0;

struct Rule {
    number: usize,
    text: &'static str,
    /// Whether the first event has to come before the second. Nothing for a rule
    /// that says something else.
    orders: Option<fn(&Item, &Item) -> bool>,
}

const RULES: &[Rule] = &[
    Rule {
        number: 1,
        text: "`session-start` is the first event",
        orders: Some(|first, _| first.is(&["session-start"])),
    },
    Rule {
        number: 1,
        text: "and `shutdown-complete` the last.",
        orders: Some(|_, second| second.is(&["shutdown-complete"])),
    },
    // `write` keeps it.
    Rule {
        number: 2,
        text: "that the lines before it lead to",
        orders: None,
    },
    Rule {
        number: 3,
        text: "`startup` comes before the accepted requests of its acquisition.",
        orders: Some(|first, second| {
            first.is(&["startup"])
                && second.is(&["request accepted"])
                && are_together(first, second)
        }),
    },
    Rule {
        number: 4,
        text: "`configuration-applied` comes after `startup`, and after a recovery also after \
               `recovery-complete`.",
        orders: Some(|first, second| {
            first.is(&["startup", "recovery-complete"])
                && second.is(&["configuration-applied"])
                && are_together(first, second)
        }),
    },
    Rule {
        number: 4,
        text: "It comes after the accepted requests with older settings",
        orders: Some(|first, second| {
            first.is(&["request accepted"])
                && second.is(&["configuration-applied"])
                && first.revision < second.revision
        }),
    },
    Rule {
        number: 4,
        text: "and before those with its own,",
        orders: Some(|first, second| {
            first.is(&["configuration-applied"])
                && second.is(&["request accepted"])
                && first.revision == second.revision
        }),
    },
    Rule {
        number: 4,
        text: "and the revisions rise.",
        orders: Some(|first, second| {
            first.is(&["configuration-applied"])
                && second.is(&["configuration-applied"])
                && first.revision < second.revision
        }),
    },
    Rule {
        number: 5,
        text: "What needs the cameras of an acquisition comes before it,",
        orders: Some(|first, second| {
            first.needs_cameras()
                && second.is(&["acquisition-stopped"])
                && are_together(first, second)
        }),
    },
    Rule {
        number: 5,
        text: "and after the `recovery-restarting` that begins the acquisition:",
        orders: Some(|first, second| {
            first.is(&["recovery-restarting"])
                && second.needs_cameras()
                && first.acquisition < second.acquisition
        }),
    },
    // The sessions keep it.
    Rule {
        number: 3,
        text: "`hardware-configuration` has exactly the cameras of the settings,",
        orders: None,
    },
    Rule {
        number: 5,
        text: "It repeats the faults of its acquisition.",
        orders: None,
    },
    Rule {
        number: 5,
        text: NOTICE_ORDER,
        orders: Some(|first, second| {
            first.is(NOTICES)
                && second.is(&["recovery-restarting"])
                && first.acquisition <= second.acquisition
                || first.is(&["recovery-restarting"])
                    && second.is(NOTICES)
                    && first.acquisition < second.acquisition
        }),
    },
    Rule {
        number: 6,
        text: "The accepted `request` is its first event",
        orders: Some(|first, second| {
            first.is(&["request accepted"]) && are_of_one_recording(first, second)
        }),
    },
    Rule {
        number: 7,
        text: "`capture-complete`, the segment summary and `writer-start` come once each, in any \
               order, before `writer-complete`.",
        orders: Some(|first, second| {
            first.is(&[
                "capture-complete",
                "frame-loss segment-summary",
                "writer-start",
            ]) && second.is(&["writer-complete"])
                && are_of_one_recording(first, second)
        }),
    },
    Rule {
        number: 8,
        text: "`segment-incomplete-queued` comes before it.",
        orders: Some(|first, second| {
            first.is(&["segment-incomplete-queued"])
                && second.is(&["segment-incomplete"])
                && are_of_one_recording(first, second)
        }),
    },
    Rule {
        number: 9,
        text: "Both events of the `acknowledgement` come before any result,",
        orders: Some(|first, second| {
            first.is(&[
                "acknowledgement command-issued",
                "acknowledgement completed",
            ]) && second.is(RESULTS)
                && are_of_one_recording(first, second)
        }),
    },
    Rule {
        number: 10,
        text: "After the result come only `capacity-released`, `publication-continuity` and \
               `publication-drained`, and what speaks against a recording that is not valid.",
        orders: Some(|first, second| {
            first.is(&[
                "capture-complete",
                "frame-loss segment-summary",
                "writer-start",
            ]) && second.is(RESULTS)
                && are_of_one_recording(first, second)
        }),
    },
    // The sessions keep it.
    Rule {
        number: 11,
        text: "whichever of the two is written first",
        orders: None,
    },
    Rule {
        number: 12,
        text: "the `capture-complete` of a good recording comes before the faults that happened \
               after its last frame.",
        orders: Some(|first, second| {
            first.is(&["capture-complete"])
                && first.is_good
                && second.is_fault()
                && are_together(first, second)
                && first.time < second.time
        }),
    },
    Rule {
        number: 13,
        text: "The steps of a recovery come in this order: the first fault, `recovery-started`,",
        orders: Some(|first, second| {
            first.is(FAULTS)
                && first.attempt == FIRST
                && second.is(&["recovery-started"])
                && are_together(first, second)
        }),
    },
    Rule {
        number: 13,
        text: STEPS_IN_ORDER,
        orders: Some(|first, second| match (first.step(), second.step()) {
            (Some((recovery, step)), Some((other, next))) => recovery == other && step < next,
            _ => false,
        }),
    },
    Rule {
        number: 13,
        text: "The `acquisition-stopped` comes before `recovery-acquisition-stopped`.",
        orders: Some(|first, second| {
            first.is(&["acquisition-stopped"])
                && second.is(&["recovery-acquisition-stopped"])
                && are_together(first, second)
        }),
    },
    Rule {
        number: 13,
        text: "`recovery-retry` comes after the `front-gpio-startup` of the attempt that it ends,",
        orders: Some(|first, second| {
            first.is(&["front-gpio-startup"])
                && second.is(&["recovery-retry"])
                && are_together(first, second)
                && first.attempt == second.attempt
        }),
    },
    Rule {
        number: 13,
        text: "and before the `recovery-complete` or `recovery-cancelled` of its recovery.",
        orders: Some(|first, second| {
            first.is(&["recovery-retry"])
                && second.is(&["recovery-complete", "recovery-cancelled"])
                && first.acquisition <= second.acquisition
        }),
    },
    // The sessions keep it.
    Rule {
        number: 13,
        text: "An attempt that ends like that has no `startup`.",
        orders: None,
    },
    Rule {
        number: 13,
        text: "all steps come again, after those that the recovery before it still writes.",
        orders: Some(|first, second| match (first.step(), second.step()) {
            (Some((recovery, _)), Some((other, 0))) => recovery < other,
            _ => false,
        }),
    },
    Rule {
        number: 14,
        text: "as the last step of a recovery that is not complete.",
        orders: Some(|first, second| first.step().is_some() && second.is(&["recovery-cancelled"])),
    },
    // The generator models implicit restarts. tuning_restarts.rs exercises the
    // explicit transitions, including incomplete and reordered evidence.
    Rule {
        number: 15,
        text: "Before unlocking, finish every recording and release its capacity.",
        orders: None,
    },
    Rule {
        number: 16,
        text: "An unchanged restart keeps the revision.",
        orders: None,
    },
];

/// A broken rule that can go unnoticed, at least in some sessions. None of them
/// changes the verdict: a session that has failed is no success by that, and no
/// other recording is valid.
struct Unnoticed {
    rule: &'static str,
    /// What comes too early, before what.
    early: &'static [&'static str],
    late: &'static [&'static str],
}

const NOTICE_ORDER: &str =
    "They can follow `acquisition-stopped` but must stay in their acquisition.";

const UNNOTICED: &[Unnoticed] = &[
    // A notice can pass for one of another acquisition that also opened cameras.
    Unnoticed {
        rule: NOTICE_ORDER,
        early: &["recovery-restarting"],
        late: NOTICES,
    },
    Unnoticed {
        rule: NOTICE_ORDER,
        early: NOTICES,
        late: &["recovery-restarting"],
    },
    // The fault counts for the acquisition before. The `acquisition-stopped` of
    // its own repeats it, so it needs its recovery there too.
    Unnoticed {
        rule: "and after the `recovery-restarting` that begins the acquisition:",
        early: FAULTS,
        late: &["recovery-restarting"],
    },
    // They count for the other acquisition, which has open cameras too.
    Unnoticed {
        rule: "and after the `recovery-restarting` that begins the acquisition:",
        early: MEASURES,
        late: &["recovery-restarting"],
    },
    Unnoticed {
        rule: "What needs the cameras of an acquisition comes before it,",
        early: &["acquisition-stopped"],
        late: MEASURES,
    },
    // It spoils the next acquisition instead, which has a fault of its own or is
    // given up. The one before had another fault.
    Unnoticed {
        rule: "What needs the cameras of an acquisition comes before it,",
        early: &["acquisition-stopped"],
        late: FAULTS,
    },
    // Another fault came before.
    Unnoticed {
        rule: "The steps of a recovery come in this order: the first fault, `recovery-started`,",
        early: &["recovery-started"],
        late: FAULTS,
    },
    // A new fault begins another recovery anyway.
    Unnoticed {
        rule: STEPS_IN_ORDER,
        early: &["recovery-complete"],
        late: &["recovery-history-ready"],
    },
    Unnoticed {
        rule: "all steps come again, after those that the recovery before it still writes.",
        early: &["recovery-started"],
        late: &["startup"],
    },
    // The startup itself was good, and the cameras stop after it.
    Unnoticed {
        rule: "as the last step of a recovery that is not complete.",
        early: &["recovery-cancelled"],
        late: &["startup"],
    },
    // The cameras open after it, or in another attempt.
    Unnoticed {
        rule: "`recovery-retry` comes after the `front-gpio-startup` of the attempt that it ends,",
        early: &["recovery-retry"],
        late: &["front-gpio-startup"],
    },
    // It counts for the next recovery, which has an end too.
    Unnoticed {
        rule: "and before the `recovery-complete` or `recovery-cancelled` of its recovery.",
        early: &["recovery-complete"],
        late: &["recovery-retry"],
    },
];

const STEPS_IN_ORDER: &str = "`recovery-started`, `recovery-acquisition-stopped`, \
    `recovery-restarting`, `startup`, `recovery-history-ready` and `recovery-complete`.";

/// The attempt of a fault that a recovery starts for.
const FIRST: usize = 1;

fn are_together(first: &Item, second: &Item) -> bool {
    first.acquisition == second.acquisition
}

fn are_of_one_recording(first: &Item, second: &Item) -> bool {
    first.recording.is_some() && first.recording == second.recording && first.name != second.name
}

/// Decides everything that is left open.
struct Chance(u64);

impl Chance {
    /// Less than `count`.
    fn pick(&mut self, count: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % count
    }

    fn is_one_of(&mut self, count: usize) -> bool {
        self.pick(count) == 0
    }
}

/// What happens to a session, without any order of its events.
struct Story {
    chance: Chance,
    recorder: Recorder,
    items: Vec<Item>,
    revision: u64,
    recordings: usize,
    attempt: usize,
    /// The result that is true, unless a camera fault is left.
    is_perfect: bool,
    is_stored: bool,
}

#[derive(PartialEq)]
enum End {
    Stop,
    Fault,
    Cancel,
    Recover,
}

impl Story {
    fn new(seed: u64) -> Self {
        let mut story = Self {
            chance: Chance(seed | 1),
            recorder: Recorder::new(),
            items: Vec::new(),
            revision: 0,
            recordings: 0,
            attempt: 0,
            is_perfect: true,
            is_stored: true,
        };
        story.collect(None, 0);
        story
    }

    /// Takes what the recorder has made.
    fn collect(&mut self, recording: Option<usize>, time: usize) {
        for value in mem::take(&mut self.recorder.events) {
            let word = ["phase", "state", "decision"];
            let word = word.iter().find_map(|&key| value[key].as_str());
            let mut name = value["event"].as_str().unwrap().to_owned();
            if value["reason"] == "acquisition-integrity-fault" && name == "shutdown-requested" {
                name += " fault";
            } else if let Some(word) = word {
                name = format!("{name} {word}");
            }
            self.items.push(Item {
                value,
                name,
                acquisition: self.recorder.acquisition,
                recording,
                is_good: false,
                revision: self.revision,
                time,
                attempt: self.attempt,
            });
        }
    }

    fn tell(&mut self, name: &str, facts: Value) {
        self.recorder.emit(name, facts);
        self.collect(None, 0);
    }

    /// Returns what is true of the session.
    fn unfold(&mut self) -> Option<Outcome> {
        // A recovery that is on its way when the acquisition begins.
        let mut is_recovering = false;
        loop {
            let end = match self.chance.pick(6) {
                0 | 1 => End::Stop,
                2 => End::Fault,
                3 => End::Cancel,
                _ if self.recorder.acquisition < 4 => End::Recover,
                _ => End::Stop,
            };
            self.open();
            if is_recovering {
                let steps = self.chance.pick(4);
                if steps > 0 {
                    let history = self.recorder.history();
                    self.tell("recovery-history-ready", history);
                }
                if steps > 1 {
                    let history = self.recorder.history();
                    self.tell("recovery-complete", history);
                    is_recovering = false;
                }
            }
            self.work(end != End::Stop, !is_recovering);
            if end == End::Stop || end == End::Fault {
                let is_success = is_recovering || end == End::Stop;
                self.stop(is_recovering);
                return self.outcome(is_success);
            }
            self.tell("recovery-started", json!({}));
            is_recovering = true;
            let is_cancelled = end == End::Cancel;
            if is_cancelled && self.chance.is_one_of(3) {
                self.stop(true);
                return self.outcome(true);
            }
            self.tell("recovery-acquisition-stopped", json!({}));
            let next = json!({"next_acquisition_index": self.recorder.acquisition + 1});
            self.tell("recovery-restarting", next);
            self.recorder.acquisition += 1;
            for attempt in 0..self.chance.pick(3) {
                self.attempt = attempt;
                self.tell("front-gpio-startup", json!({}));
                self.tell("recovery-retry", json!({}));
                self.attempt += 1;
            }
            if is_cancelled {
                self.stop(true);
                return self.outcome(true);
            }
        }
    }

    fn open(&mut self) {
        self.tell("front-gpio-startup", json!({}));
        self.recorder.emit_startup();
        self.collect(None, 0);
        for name in [
            "hardware-configuration",
            "acknowledgement-startup",
            "camera-timing",
            "integrity-counters",
        ] {
            self.tell(name, json!({}));
        }
        for state in ["hardware-ready", "armed", "frame-triggers-stopped"] {
            self.tell("lifecycle", json!({"state": state}));
        }
    }

    /// Records, changes the settings and loses frames.
    fn work(&mut self, has_fault: bool, can_tune: bool) {
        let count = self.chance.pick(4);
        let first = self.recordings;
        self.recordings += count;
        // The last frame of a recording comes at an odd time. A fault at the even
        // one before it spoils it, and all that come later.
        let mut faults = Vec::new();
        if has_fault {
            let spoils = self.chance.pick(count + 1);
            faults.push(2 * spoils);
            for _ in 0..self.chance.pick(3) {
                faults.push(2 * (spoils + self.chance.pick(count + 1 - spoils)));
            }
        }
        let mut named = vec![false; count];
        let mut spoilers = Vec::new();
        for (at, &time) in faults.iter().enumerate() {
            self.attempt = if at == 0 { FIRST } else { 0 };
            match self.chance.pick(4) {
                0 if count > 0 => {
                    let recording = self.chance.pick(count);
                    named[recording] = true;
                    // The request does not have its file yet.
                    spoilers.push((recording, time, self.attempt));
                }
                0 | 1 => {
                    self.recorder.emit_unnamed_fault();
                    self.collect(None, time);
                }
                2 => {
                    let reason = json!({"reason": "acquisition-integrity-fault"});
                    self.recorder.emit("shutdown-requested", reason);
                    self.collect(None, time);
                }
                _ => {
                    let facts = json!({"phase": "observed"});
                    self.recorder.emit("frame-loss", facts);
                    self.collect(None, time);
                }
            }
        }
        for (at, is_named) in named.into_iter().enumerate() {
            while can_tune && self.chance.is_one_of(4) {
                self.revision += 1;
                let frames = 20 + self.chance.pick(30) as u64;
                self.recorder.emit_settings([frames, 30]);
                self.collect(None, 0);
            }
            if self.chance.is_one_of(3) {
                self.recorder.reject();
                self.collect(None, 0);
            }
            let time = 2 * at + 1;
            let is_spoiled = is_named || faults.iter().any(|&fault| fault < time);
            let accepted = self.record(first + at, time, is_spoiled);
            for &(_, time, attempt) in spoilers.iter().filter(|spoiler| spoiler.0 == at) {
                self.attempt = attempt;
                self.recorder
                    .emit_for(&accepted, "integrity-fault", json!({}));
                self.collect(Some(first + at), time);
            }
        }
        self.attempt = 0;
        let mut facts = json!({});
        if faults.is_empty() {
            facts = json!({"integrity_faults": [], "observation_losses": 0});
        }
        self.recorder.emit("acquisition-stopped", facts);
        self.collect(None, if faults.is_empty() { CLEAN } else { usize::MAX });
    }

    fn record(&mut self, number: usize, time: usize, is_spoiled: bool) -> common::Accepted {
        let accepted = self.recorder.reserve();
        let path = accepted.path.clone();
        let unfinished = json!({"path": path.replace(".h5", ".incomplete.h5")});
        let mut events = vec![
            ("request", json!({"decision": "accepted"})),
            ("acknowledgement", json!({"phase": "command-issued"})),
            ("acknowledgement", json!({"phase": "completed"})),
        ];
        let is_low_late = self.chance.is_one_of(8);
        let is_good = !is_spoiled && !is_low_late;
        // It can also be cut off by the end of the session.
        let is_cut_off = self.chance.is_one_of(if is_spoiled { 2 } else { 12 });
        let has_failed = self.chance.is_one_of(20);
        let has_writer = !has_failed && !is_cut_off || self.chance.is_one_of(2);
        if has_writer {
            events.push(("writer-start", json!({"path": path})));
        }
        if is_cut_off && has_writer && !has_failed {
            events.push(("segment-incomplete-queued", unfinished));
        }
        if !is_cut_off {
            events.push(("capture-complete", self.recorder.whole_window()));
        }
        for (name, facts) in events {
            self.recorder.emit_for(&accepted, name, facts);
        }
        if is_low_late {
            let completed = json!({"phase": "completed"});
            self.recorder
                .emit_for(&accepted, "acknowledgement", completed);
            self.recorder.events.last_mut().unwrap()["phase"] = json!("low-failed");
        }
        if !is_cut_off && (!has_failed || self.chance.is_one_of(2)) {
            self.recorder.judge(&accepted, is_good);
        }
        let result = match (has_failed, is_cut_off, is_good) {
            (true, _, _) => "not stored",
            (_, true, _) => "incomplete",
            (_, _, true) => "valid",
            (_, _, false) => "invalid",
        };
        self.is_stored &= !has_failed;
        self.is_perfect &= result == "valid";
        self.recorder.store(&accepted, result);
        let begin = self.items.len();
        self.collect(Some(number), time);
        for item in &mut self.items[begin..] {
            item.is_good = is_good;
        }
        accepted
    }

    fn stop(&mut self, is_recovering: bool) {
        if is_recovering {
            self.tell("recovery-cancelled", json!({}));
        } else {
            self.tell("shutdown-requested", json!({"reason": "ctrl-c"}));
        }
        let summary = self.recorder.summary;
        self.tell("shutdown-complete", json!({"summary": summary}));
    }

    fn outcome(&self, has_no_fault: bool) -> Option<Outcome> {
        let outcome = if self.is_perfect {
            Outcome::Ok
        } else {
            Outcome::CaptureInvalid
        };
        (has_no_fault && self.is_stored).then_some(outcome)
    }

    /// Which rule wants which event before which.
    fn orders(&self) -> Vec<(usize, usize, usize)> {
        let mut orders = Vec::new();
        for (rule, Rule { orders: is_due, .. }) in RULES.iter().enumerate() {
            let Some(is_due) = is_due else {
                continue;
            };
            for (first, before) in self.items.iter().enumerate() {
                for (second, after) in self.items.iter().enumerate() {
                    if first != second && is_due(before, after) {
                        orders.push((rule, first, second));
                    }
                }
            }
        }
        orders
    }

    /// Any order that `orders` allows, or nothing if there is none.
    fn arrange(&mut self, orders: &[(usize, usize, usize)]) -> Option<Vec<usize>> {
        let count = self.items.len();
        let mut waits_for = vec![0; count];
        let mut releases = vec![Vec::new(); count];
        for &(_, first, second) in orders {
            waits_for[second] += 1;
            releases[first].push(second);
        }
        let mut ready: Vec<_> = (0..count).filter(|&at| waits_for[at] == 0).collect();
        let mut order = Vec::with_capacity(count);
        while !ready.is_empty() {
            let next = ready.swap_remove(self.chance.pick(ready.len()));
            order.push(next);
            for &other in &releases[next] {
                waits_for[other] -= 1;
                if waits_for[other] == 0 {
                    ready.push(other);
                }
            }
        }
        (order.len() == count).then_some(order)
    }

    /// Rule 2: every line has the acquisition and the settings to which the lines
    /// before it lead.
    fn write(&self, order: &[usize]) -> Vec<Value> {
        let (mut acquisition, mut revision) = (json!(1), json!(0));
        let lines = order.iter().map(|&at| {
            let mut event = self.items[at].value.clone();
            event["acquisition_index"] = acquisition.clone();
            if event["event"] == "configuration-applied" {
                revision = event["configuration_revision"].clone();
            } else if event.get("capture_acquisition_index").is_none() {
                event["configuration_revision"] = revision.clone();
            }
            if event["event"] == "recovery-restarting" {
                acquisition = event["next_acquisition_index"].clone();
            }
            event
        });
        lines.collect()
    }

    fn outline(&self, order: &[usize]) -> String {
        let lines = order.iter().zip(1..).map(|(&at, line)| {
            let Item {
                name,
                acquisition,
                recording,
                ..
            } = &self.items[at];
            let recording = recording.map_or(String::new(), |number| format!(" of {number}"));
            format!("\n{line} {name}{recording} ({acquisition})")
        });
        lines.collect()
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 500,
        failure_persistence: None,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_session_that_keeps_the_rules_is_judged_by_what_happened(seed: u64) {
        let mut story = Story::new(seed);
        let truth = story.unfold();
        let orders = story.orders();
        let order = story.arrange(&orders).expect("rules that agree with each other");
        let log = story.write(&order);
        let text = common::text(&log);
        let mut reader = LogReader::new(text.as_bytes());
        reader.by_ref().for_each(drop);
        // Also a session that failed has told the truth.
        let end = reader.session_end();
        prop_assert!(matches!(end, SessionEnd::Stopped(_)), "{:?}{}", end, story.outline(&order));
        prop_assert_eq!(judge_log(&log), truth, "{}", story.outline(&order));
        let events: Vec<_> = log.iter().map(|event| read(event).unwrap()).collect();
        prop_assert_eq!(judge(&events), truth, "{}", story.outline(&order));
    }
}

#[test]
fn every_rule_is_in_the_text_and_here() {
    let text = include_str!("../src/lib.rs");
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let section = text.split("# What a recorder has to write").nth(1).unwrap();
    let lines = section
        .lines()
        .skip(1)
        .map_while(|line| line.strip_prefix("//!"));
    let section = words(&lines.collect::<Vec<_>>().join("\n"));
    let mut place = 0;
    for number in 1.. {
        let Some(begin) = section.find(&format!(" {number}. ")) else {
            assert_eq!(number, RULES.last().unwrap().number + 1);
            break;
        };
        assert!(begin > place);
        place = begin;
        let next = section.find(&format!(" {}. ", number + 1));
        let rule = &section[begin..next.unwrap_or(section.len())];
        let quotes: Vec<_> = RULES.iter().filter(|rule| rule.number == number).collect();
        assert!(!quotes.is_empty(), "{rule}");
        for quote in quotes {
            assert!(
                rule.contains(&words(quote.text)),
                "{} in {rule}",
                quote.text
            );
        }
    }
}

/// Breaks one rule for two events and keeps all others.
#[test]
fn a_broken_rule_is_noticed_or_listed() {
    let mut unlisted = BTreeSet::new();
    let mut listed = BTreeSet::new();
    let mut needed = BTreeSet::new();
    for seed in 1..1200 {
        let mut story = Story::new(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed));
        let truth = story.unfold();
        let orders = story.orders();
        for attempt in 0..40 {
            let mut due = orders.clone();
            if attempt % 2 == 0 {
                // Some rules order far fewer events than others.
                let rules: BTreeSet<_> = orders.iter().map(|order| order.0).collect();
                let rule = rules.iter().nth(story.chance.pick(rules.len()));
                due.retain(|order| Some(&order.0) == rule);
            }
            let (rule, first, second) = due[story.chance.pick(due.len())];
            let is_other = |order: &&(usize, usize, usize)| (order.1, order.2) != (first, second);
            let mut broken: Vec<_> = orders.iter().filter(is_other).copied().collect();
            broken.push((rule, second, first));
            // Other rules can want the same order in steps.
            let Some(order) = story.arrange(&broken) else {
                continue;
            };
            let Some(outcome) = judge_log(&story.write(&order)) else {
                if truth.is_some() {
                    needed.insert(RULES[rule].text);
                }
                continue;
            };
            let [first, second] = [first, second].map(|at| &story.items[at]);
            let is_known = |entry: &&Unnoticed| {
                entry.rule == RULES[rule].text
                    && second.is(entry.early)
                    && first.is(entry.late)
                    && truth == Some(outcome)
            };
            match UNNOTICED.iter().position(|entry| is_known(&entry)) {
                Some(entry) => {
                    listed.insert(entry);
                }
                None => {
                    let [first, second] = [&first.name, &second.name];
                    let rule = RULES[rule].text;
                    unlisted.insert(format!("{second} before {first}, {truth:?}: {rule}"));
                }
            }
        }
    }
    assert!(unlisted.is_empty(), "{unlisted:#?}");
    let unused = (0..UNNOTICED.len()).filter(|entry| !listed.contains(entry));
    assert_eq!(unused.count(), 0, "{listed:?}");
    let rules = RULES.iter().filter(|rule| rule.orders.is_some());
    let unneeded: Vec<_> = rules
        .map(|rule| rule.text)
        .filter(|text| !needed.contains(text))
        .collect();
    assert!(unneeded.is_empty(), "{unneeded:#?}");
}
