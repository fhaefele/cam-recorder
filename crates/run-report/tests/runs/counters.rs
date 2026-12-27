//! What the transport counters say about recordings. Random sessions in which they
//! rise are compared with a model that knows when they really did.

use crate::{doubts, run::*};
use cam_recorder_run_report::{Outcome, RequestState, RequestState::*};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

const CAMERAS: [&str; 2] = ["SYN-A", "SYN-C"];
/// The last one can fall again.
const COUNTERS: [&str; 3] = [
    "overflow_count",
    "camera_frame_lost_count",
    "period_limit_violations",
];
const ALL: usize = CAMERAS.len() * COUNTERS.len();

/// One value for each counter of each camera.
type Values<T> = [T; ALL];

/// What the log leaves out of the faults that a reading finds.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hidden {
    Nothing,
    Lines,
    /// Only the increment of one counter, and its value before.
    Increment,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Record,
    Rise(usize),
    /// The counters that can fall are cleared.
    Fall,
    Read {
        /// The counters without a value, one bit for each.
        missing: u8,
        hidden: Hidden,
        /// The faults have a time before the end of the last recording.
        is_early: bool,
    },
    /// The line about a recording comes after so many newer ones.
    HandOver(usize),
    Recover,
    Tune {
        /// A counter rises while the last recordings are written.
        rise: Option<usize>,
        is_end_told: bool,
    },
}

fn missing() -> impl Strategy<Value = u8> {
    prop_oneof![3 => Just(0), 1 => 0..1_u8 << ALL]
}

fn step(hidden: impl Strategy<Value = Hidden> + 'static) -> impl Strategy<Value = Step> {
    let read = (missing(), hidden, prop::bool::weighted(0.2));
    let read = read.prop_map(|(missing, hidden, is_early)| Step::Read {
        missing,
        hidden,
        is_early,
    });
    let rise = prop::option::of(0..ALL);
    let tune = (rise, prop::bool::weighted(0.7));
    let tune = tune.prop_map(|(rise, is_end_told)| Step::Tune { rise, is_end_told });
    prop_oneof![
        4 => Just(Step::Record),
        3 => (0..ALL).prop_map(Step::Rise),
        1 => Just(Step::Fall),
        4 => read,
        4 => (0..3_usize).prop_map(Step::HandOver),
        1 => Just(Step::Recover),
        1 => tune,
    ]
}

struct Recording {
    name: String,
    acquisition: u64,
    revision: u64,
    ended: u64,
    start: usize,
    /// The last reading before the line about it was put into the queue.
    before: Values<Option<u64>>,
    is_doubtful: bool,
}

/// A rise that no line explains.
struct Rise {
    counter: usize,
    time: u64,
    start: usize,
    acquisition: u64,
}

struct Told {
    counter: usize,
    value: u64,
    time: u64,
    start: usize,
}

struct Session {
    run: Run,
    /// How often the counters began again.
    start: usize,
    values: Values<u64>,
    /// When the counter rose since the recorder last saw its value.
    risen: Values<Vec<u64>>,
    /// The last value that the recorder saw.
    seen: Values<Option<u64>>,
    /// The last reading, without what was missing in it.
    latest: Values<Option<u64>>,
    latest_time: u64,
    read: Values<Option<u64>>,
    recordings: Vec<Recording>,
    waiting: Vec<usize>,
    hidden: Vec<Rise>,
    told: Vec<Told>,
    has_fault: bool,
    lacks_value: bool,
}

impl Session {
    fn new() -> Self {
        let run = Run::start();
        let time = run.events.last().unwrap()["monotonic_ns"].as_u64();
        Self {
            run,
            start: 0,
            values: [0; ALL],
            risen: Default::default(),
            seen: [Some(0); ALL],
            latest: [Some(0); ALL],
            latest_time: time.unwrap(),
            read: [time; ALL],
            recordings: Vec::new(),
            waiting: Vec::new(),
            hidden: Vec::new(),
            told: Vec::new(),
            has_fault: false,
            lacks_value: false,
        }
    }

    fn now(&self) -> u64 {
        self.run.events.last().unwrap()["monotonic_ns"]
            .as_u64()
            .unwrap()
    }

    fn rise(&mut self, counter: usize) {
        self.values[counter] += 1;
        let time = self.now() + 5;
        self.risen[counter].push(time);
    }

    fn restart(&mut self) {
        self.start += 1;
        self.values = [0; ALL];
        self.risen = Default::default();
        self.seen = [Some(0); ALL];
        self.latest = [Some(0); ALL];
        self.latest_time = self.now();
    }

    /// The facts of a line with values of all cameras.
    fn tell(&mut self, values: &Values<Option<u64>>, time: u64, start: usize) -> Value {
        let mut cameras = json!({"SYN-A": no_faults(), "SYN-C": no_faults()});
        for (counter, value) in values.iter().enumerate() {
            let (camera, name) = place(counter);
            cameras[camera][name] = json!(value);
            self.lacks_value |= value.is_none();
            self.told.extend(value.map(|value| Told {
                counter,
                value,
                time,
                start,
            }));
        }
        cameras
    }

    fn record(&mut self) {
        let name = format!("r{}", self.recordings.len());
        self.run.record(&name, End::Valid);
        let mut lines = self.run.events.iter().rev();
        let end = lines.find(|line| line["event"] == "capture-complete");
        self.waiting.push(self.recordings.len());
        self.recordings.push(Recording {
            name,
            acquisition: self.run.acquisition,
            revision: self.run.revision,
            ended: end.unwrap()["monotonic_ns"].as_u64().unwrap(),
            start: self.start,
            before: self.latest,
            is_doubtful: false,
        });
    }

    /// The recorder writes the faults that it finds before the reading, and starts
    /// the cameras again.
    fn read(&mut self, missing: u8, hidden: Hidden, is_early: bool) {
        let found = self.values;
        let is_missing = |counter: usize| missing >> counter & 1 == 1;
        self.latest = std::array::from_fn(|one| (!is_missing(one)).then_some(found[one]));
        let has_risen = |one: usize| {
            self.latest[one]
                .zip(self.seen[one])
                .is_some_and(|(b, a)| b > a)
        };
        let risen: Vec<_> = (0..ALL).filter(|one| has_risen(*one)).collect();
        let mut shown = risen.clone();
        match hidden {
            Hidden::Nothing => {}
            Hidden::Increment if risen.len() > 1 => {
                shown.remove(0);
            }
            Hidden::Lines | Hidden::Increment => shown.clear(),
        }
        let last_end = self.recordings.last().map(|one| one.ended);
        for (index, camera) in CAMERAS.iter().enumerate() {
            let own = index * COUNTERS.len()..(index + 1) * COUNTERS.len();
            if !shown.iter().any(|one| own.contains(one)) {
                continue;
            }
            let (mut before, mut after) = (no_faults(), no_faults());
            let mut increments = Map::new();
            for counter in own {
                let name = place(counter).1;
                let is_left_out = risen.contains(&counter) && !shown.contains(&counter);
                let known = self.seen[counter].filter(|_| !is_left_out);
                before[name] = json!(known);
                after[name] = json!(self.latest[counter]);
                if shown.contains(&counter) {
                    let by = self.values[counter] - self.seen[counter].unwrap();
                    increments.insert(name.into(), json!(by));
                }
            }
            let fault = json!({"kind": "transport", "reason": "transport fault evidence increased",
                "camera_id": camera, "increments": increments, "before": before, "after": after});
            self.run.event("integrity-fault", fault);
            let mut time = self.now();
            if is_early && let Some(end) = last_end {
                time = time.min(end - 1);
                self.run.events.last_mut().unwrap()["monotonic_ns"] = json!(time);
            }
            for (values, key) in [(&before, "before"), (&after, "after")] {
                for counter in 0..COUNTERS.len() {
                    let value = values[COUNTERS[counter]].as_u64();
                    self.told.extend(value.map(|value| Told {
                        counter: index * COUNTERS.len() + counter,
                        value,
                        time: if key == "after" {
                            u64::MAX
                        } else {
                            self.latest_time
                        },
                        start: self.start,
                    }));
                }
            }
            for recording in &mut self.recordings {
                let of_this = recording.acquisition == self.run.acquisition;
                let mut own = shown.iter().filter(|one| **one / COUNTERS.len() == index);
                // A reading with a later time does not tell what was before the fault.
                let is_after = own.any(|one| {
                    let read = self.read[*one].filter(|read| *read < time);
                    read.is_none_or(|read| recording.ended > read)
                });
                recording.is_doubtful |= of_this && is_after || recording.ended > time;
            }
        }
        for counter in risen {
            let times = std::mem::take(&mut self.risen[counter]);
            if !shown.contains(&counter) {
                self.hidden.extend(times.into_iter().map(|time| Rise {
                    counter,
                    time,
                    start: self.start,
                    acquisition: self.run.acquisition,
                }));
            }
        }
        for (seen, latest) in self.seen.iter_mut().zip(self.latest) {
            *seen = latest.or(*seen);
        }
        let mut unavailable = json!({"SYN-A": [], "SYN-C": []});
        for counter in (0..ALL).filter(|one| is_missing(*one)) {
            let (camera, name) = place(counter);
            unavailable[camera]
                .as_array_mut()
                .unwrap()
                .push(json!(name));
        }
        self.run.read_counters()["unavailable"] = unavailable;
        self.lacks_value |= missing != 0;
        self.latest_time = self.now();
        for counter in (0..ALL).filter(|one| !is_missing(*one)) {
            self.read[counter] = Some(self.latest_time);
        }
        if !shown.is_empty() {
            self.recover();
        }
    }

    fn recover(&mut self) {
        self.has_fault = true;
        let lines = self.run.events.len();
        self.run.recover();
        let (values, time) = (self.latest, self.latest_time);
        let cameras = self.tell(&values, time, self.start);
        let mut new = self.run.events[lines..].iter_mut();
        let stopped = new.find(|event| event["event"] == "acquisition-stopped");
        stopped.unwrap()["transport_counters"] = cameras;
        self.restart();
        self.read = [None; ALL];
    }

    fn hand_over(&mut self, newer: usize) {
        let Some(place) = self.waiting.len().checked_sub(newer + 1) else {
            return;
        };
        let recording = self.waiting.remove(place);
        let Recording {
            ref name,
            acquisition,
            revision,
            ended,
            start,
            before,
            ..
        } = self.recordings[recording];
        let name = name.clone();
        // The cameras can have been started again since then.
        let (after, time) = if start == self.start {
            (self.latest, self.latest_time.max(ended))
        } else {
            (before, ended)
        };
        let facts = json!({"frame_ids_before": {}, "frame_id_sources": {}, "frame_ids_after": {},
            "transport_counters_before": self.tell(&before, ended, start),
            "transport_counters_after": self.tell(&after, time, start),
            "recorder_state": "armed", "transport_counter_errors": {"before": null, "after": null}});
        let line = self.run.about(&name, "publication-continuity", facts);
        line["capture_acquisition_index"] = json!(acquisition);
        line["configuration_revision"] = json!(revision);
    }

    fn tune(&mut self, rise: Option<usize>, is_end_told: bool) {
        let draining = json!({"state": "tuning-draining", "request_gate": "closed"});
        self.run.event("lifecycle", draining);
        if let Some(counter) = rise {
            self.rise(counter);
            self.read(0, Hidden::Lines, false);
            self.hand_over(0);
        }
        self.run.tune();
        if !is_end_told {
            let mut lines = self.run.events.iter();
            let end = lines.rposition(|line| line["event"] == "tuning-locked");
            self.run.events.remove(end.unwrap());
        }
        self.restart();
    }

    fn step(&mut self, step: Step) {
        match step {
            Step::Record => self.record(),
            Step::Rise(counter) => self.rise(counter),
            // Such a line would have values from before and after it.
            Step::Fall if self.waiting.is_empty() => {
                for counter in (0..ALL).filter(|one| can_fall(*one)) {
                    self.values[counter] = 0;
                    self.risen[counter].clear();
                }
            }
            Step::Fall => {}
            Step::Read {
                missing,
                hidden,
                is_early,
            } => self.read(missing, hidden, is_early),
            Step::HandOver(newer) => self.hand_over(newer),
            Step::Recover => self.recover(),
            Step::Tune { rise, is_end_told } => self.tune(rise, is_end_told),
        }
    }

    fn stop(&mut self) {
        self.read(0, Hidden::Nothing, false);
        let (values, time) = (self.latest, self.latest_time);
        let cameras = self.tell(&values, time, self.start);
        self.run.stop_acquisition()["transport_counters"] = cameras;
        self.run.shut_down();
    }

    /// Whether the lines show that the counter rose although none explains it.
    fn shows(&self, rise: &Rise) -> bool {
        let told = self.told.iter();
        let own = told.filter(|one| (one.counter, one.start) == (rise.counter, rise.start));
        let (before, after): (Vec<_>, Vec<_>) = own.partition(|one| one.time < rise.time);
        let highest = after.iter().map(|one| one.value).max();
        before.iter().any(|one| highest > Some(one.value))
    }
}

fn place(counter: usize) -> (&'static str, &'static str) {
    let count = COUNTERS.len();
    (CAMERAS[counter / count], COUNTERS[counter % count])
}

fn can_fall(counter: usize) -> bool {
    place(counter).1 == "period_limit_violations"
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn faults_of_the_counters_concern_the_recordings_since_the_last_reading(
        steps in prop::collection::vec(step(Just(Hidden::Nothing)), 1..14),
    ) {
        let mut session = Session::new();
        steps.into_iter().for_each(|step| session.step(match step {
            Step::Tune { is_end_told, .. } => Step::Tune { rise: None, is_end_told },
            step => step,
        }));
        session.stop();
        let report = session.run.report();
        let expected: Vec<_> = session.recordings.iter().map(|one| {
            let state = if one.is_doubtful { RequestState::Doubtful } else { RequestState::Valid };
            (&*one.name, state)
        }).collect();
        prop_assert_eq!(states(&report), expected, "{}\n{}", report.text(), session.run.log());
        let is_complete = !session.has_fault && !session.lacks_value;
        let outcome = report.outcome();
        prop_assert_eq!(outcome == Outcome::Complete, is_complete, "{}", session.run.log());
    }

    #[test]
    fn a_rise_that_no_line_explains_is_noticed(
        steps in prop::collection::vec(step(prop_oneof![
            Just(Hidden::Nothing), Just(Hidden::Lines), Just(Hidden::Increment),
        ]), 1..14),
    ) {
        let mut session = Session::new();
        steps.into_iter().for_each(|step| session.step(step));
        session.stop();
        let report = session.run.report();
        for rise in session.hidden.iter().filter(|rise| session.shows(rise)) {
            prop_assert_ne!(report.outcome(), Outcome::Complete, "{}", session.run.log());
            for (recording, (_, state)) in session.recordings.iter().zip(states(&report)) {
                let is_concerned = recording.acquisition == rise.acquisition && recording.ended > rise.time;
                prop_assert!(!is_concerned || state != RequestState::Valid,
                    "{} {} at {}\n{}\n{}", recording.name, place(rise.counter).1, rise.time,
                    report.text(), session.run.log());
            }
        }
    }
}

fn handed_over(run: &mut Run, name: &str, before: &Value, after: &Value) {
    let facts = doubts::handed_over(before, after);
    run.about(name, "publication-continuity", facts);
}

fn line_of(run: &Run, name: &str) -> usize {
    let mut events = run.events.iter();
    events.rposition(|event| event["event"] == name).unwrap()
}

/// Moves the last line to before or behind the last one with this event, with a
/// time that differs so much from its time.
fn move_last(run: &mut Run, name: &str, is_before: bool, difference: i64) {
    let mut event = run.events.pop().unwrap();
    let at = line_of(run, name);
    let time = run.events[at]["monotonic_ns"].as_i64().unwrap();
    event["monotonic_ns"] = json!(time + difference);
    run.events.insert(at + usize::from(!is_before), event);
}

/// Nobody could read the counter before the second hand-over, but its value was
/// known from the first.
#[test]
fn a_missing_value_explains_no_rise_and_forgets_no_value() {
    let mut run = Run::start();
    let (none, missing) = (json!(0), Value::Null);
    run.record("one", End::Valid);
    handed_over(&mut run, "one", &none, &none);
    run.record("two", End::Valid);
    handed_over(&mut run, "two", &missing, &missing);
    run.record("three", End::Valid);
    handed_over(&mut run, "three", &missing, &json!(7));
    run.record("four", End::Valid);
    run.stop();
    let report = run.report();
    let found = states(&report);
    assert!(
        found[1..].iter().all(|(_, state)| *state == Doubtful),
        "{found:?}"
    );
    assert_eq!(report.outcome(), Outcome::Doubtful);
}

/// A fault with an earlier time takes some recordings out of the list before.
#[test]
fn a_rise_counts_for_the_recordings_after_an_earlier_fault_too() {
    let mut run = Run::start();
    for name in ["r0", "r1", "r2", "r3"] {
        run.record(name, End::Valid);
    }
    run.event("integrity-fault", acquisition_error());
    move_last(&mut run, "capture-complete", false, -200);
    run.read_counters();
    handed_over(&mut run, "r2", &json!(0), &json!(5));
    run.stop();
    let all = ["r0", "r1", "r2", "r3"].map(|name| (name, Doubtful));
    assert_eq!(states(&run.report()), all);
}

/// The cameras run until the settings are unlocked.
#[test]
fn counters_are_compared_while_the_last_recordings_before_tuning_are_written() {
    for (last, state) in [(0, Valid), (3, Doubtful)] {
        let mut run = Run::start();
        for name in ["one", "two"] {
            run.record(name, End::Valid);
        }
        handed_over(&mut run, "one", &json!(0), &json!(0));
        let draining = json!({"state": "tuning-draining", "request_gate": "closed"});
        run.event("lifecycle", draining);
        handed_over(&mut run, "two", &json!(last), &json!(last));
        run.tune();
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", state), ("two", state)]);
        let is_complete = report.outcome() == Outcome::Complete;
        assert_eq!(is_complete, state == Valid, "{:?}", report.warnings());
    }
}

#[test]
fn an_accepted_request_ends_the_tuning_too() {
    for (last, state) in [(0, Valid), (4, Doubtful)] {
        let mut run = Run::start();
        run.tune();
        let locked = line_of(&run, "tuning-locked");
        run.events.remove(locked);
        for name in ["one", "two"] {
            run.record(name, End::Valid);
            handed_over(&mut run, name, &json!(0), &json!(0));
        }
        let stopped = run.stop_acquisition();
        stopped["transport_counters"]["SYN-C"]["overflow_count"] = json!(last);
        run.shut_down();
        assert_eq!(states(&run.report())[1], ("two", state), "{last}");
    }
}

/// Two threads write these lines, so any of them can be the first.
#[test]
fn a_fault_before_the_end_of_a_capture_counts_wherever_its_line_is() {
    let lost = json!({"phase": "observed", "camera_id": "SYN-A", "frame_id": 7,
        "timestamp_ns": null, "status": "dropped", "source": "framegrabber_sdk",
        "error_code": null, "error_description": null});
    for (event, facts) in [
        ("integrity-fault", acquisition_error()),
        ("frame-loss", lost),
    ] {
        for (is_before, difference, state) in [
            (true, -1, Contradictory),
            (false, -1, Doubtful),
            (false, 0, Valid),
            (false, 1, Valid),
        ] {
            let mut run = Run::start();
            run.record("one", End::Valid);
            run.event(event, facts.clone());
            move_last(&mut run, "capture-complete", is_before, difference);
            run.stop();
            let state_now = states(&run.report())[0].1;
            assert_eq!(state_now, state, "{event} {is_before} {difference}");
        }
    }
}

/// The fault tells of another counter, or of another camera.
#[test]
fn only_its_own_increment_explains_a_rise() {
    for (camera, other) in CAMERAS.iter().zip([Value::Null, json!(0)]) {
        let mut run = Run::start();
        run.record("one", End::Valid);
        handed_over(&mut run, "one", &json!(7), &json!(7));
        run.record("two", End::Valid);
        run.read_counters();
        let mut fault = doubts::transport(1);
        fault["camera_id"] = json!(camera);
        fault["before"]["overflow_count"] = json!(7);
        fault["after"]["overflow_count"] = json!(8);
        fault["before"]["camera_frame_lost_count"] = Value::Null;
        fault["after"]["camera_frame_lost_count"] = json!(5);
        if !other.is_null() {
            fault["increments"]["camera_frame_lost_count"] = other;
        }
        run.event("integrity-fault", fault);
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful), ("two", Doubtful)]);
        let sentence = format!("the value 5 for camera_frame_lost_count of camera {camera}");
        assert!(report.warnings().iter().any(|one| one.contains(&sentence)));
    }
}

/// They count what happened in the last moments. Every other counter that falls
/// was started again without a line about it.
#[test]
fn only_two_counters_can_fall() {
    let names = ["period_limit_violations", "missing_camera_response_count"];
    for name in ["overflow_count", "camera_frame_corrupt_count"]
        .iter()
        .chain(&names)
    {
        // In one line and between two.
        for values in [[1, 0, 0, 0], [1, 1, 0, 0]] {
            let mut run = Run::start();
            for (recording, both) in ["one", "two"].iter().zip(values.chunks(2)) {
                run.record(recording, End::Valid);
                let mut facts = doubts::handed_over(&json!(0), &json!(0));
                facts["transport_counters_before"]["SYN-C"][name] = json!(both[0]);
                facts["transport_counters_after"]["SYN-C"][name] = json!(both[1]);
                run.about(recording, "publication-continuity", facts);
            }
            let stopped = run.stop_acquisition();
            stopped["transport_counters"]["SYN-C"][name] = json!(0);
            run.shut_down();
            let expected = if names.contains(name) {
                Outcome::Complete
            } else {
                Outcome::Doubtful
            };
            let report = run.report();
            assert_eq!(
                report.outcome(),
                expected,
                "{name} {values:?} {:?}",
                report.warnings()
            );
        }
    }
}

#[test]
fn an_absent_camera_explains_only_its_own_gap() {
    for (observed, state) in [("SYN-A", Valid), ("SYN-C", Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let absent = json!({"kind": "missing-group-member", "reason": "synthetic",
            "expected": CAMERAS, "observed": [observed]});
        run.event("integrity-fault", absent);
        let timing = doubts::timing(&json!({"frame_id_gaps": 1, "observed_frames": 900}));
        let stopped = run.stop_acquisition();
        stopped["camera_timing"] = json!({"SYN-C": timing["SYN-A"]});
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{observed}");
    }
}

/// The lost frame of one camera does not explain a gap of the other.
#[test]
fn a_gap_needs_a_line_about_its_own_camera() {
    for (camera, state) in [("SYN-A", Doubtful), ("SYN-C", Valid)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event(
            "frame-loss",
            json!({"phase": "observed", "camera_id": camera, "frame_id": 7,
            "timestamp_ns": null, "status": "dropped", "source": "framegrabber_sdk",
            "error_code": null, "error_description": null}),
        );
        let timing = doubts::timing(&json!({"frame_id_gaps": 1, "observed_frames": 900}));
        let stopped = run.stop_acquisition();
        stopped["camera_timing"] = json!({"SYN-C": timing["SYN-A"]});
        stopped["observation_losses"] = json!(1);
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{camera}");
    }
}

#[test]
fn a_value_that_nobody_could_read_prevents_complete() {
    type Change = fn(&mut Run);
    let changes: [(&str, Change); 7] = [
        ("a reason", |run| {
            let line = line_of(run, "integrity-counters");
            let reading = &mut run.events[line];
            reading["unavailable"]["SYN-C"] = json!(["overflow_count"]);
            reading["unavailable_reasons"] = json!({"SYN-C": {"overflow_count": "synthetic"}});
        }),
        ("a value", |run| {
            let line = line_of(run, "publication-continuity");
            run.events[line]["transport_counters_after"]["SYN-A"]["overflow_count"] = Value::Null;
        }),
        ("a camera", |run| {
            let line = line_of(run, "publication-continuity");
            let before = run.events[line]["transport_counters_before"].as_object_mut();
            before.unwrap().remove("SYN-C");
        }),
        ("all cameras", |run| {
            let line = line_of(run, "publication-continuity");
            run.events[line]["transport_counters_after"] = json!({});
        }),
        ("a camera at the stop", |run| {
            let line = line_of(run, "acquisition-stopped");
            run.events[line]["transport_counters"] = json!({});
        }),
        ("a value at the stop", |run| {
            let line = line_of(run, "acquisition-stopped");
            let counters = &mut run.events[line]["transport_counters"]["SYN-C"];
            counters["frame_trigger_missed_count"] = Value::Null;
        }),
        ("a number of frames", |run| {
            let line = line_of(run, "acquisition-stopped");
            run.events[line]["observed_counts"] = json!({"SYN-A": 900});
        }),
    ];
    let session = || {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.about(
            "one",
            "publication-continuity",
            doubts::handed_over(&json!(0), &json!(0)),
        );
        run.read_counters();
        run.stop_acquisition();
        run
    };
    for (what, change) in changes {
        let mut run = session();
        change(&mut run);
        run.shut_down();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)], "{what}");
        assert_eq!(report.outcome(), Outcome::Explained, "{what}");
    }

    // A camera that follows another one has no events of the generator.
    let mut run = session();
    let reasons = json!({"frame_trigger_missed_count": FOLLOWS,
        "missing_camera_response_count": FOLLOWS});
    for event in &mut run.events {
        if event["event"] == "integrity-counters" {
            event["unavailable"]["SYN-C"] = json!([
                "frame_trigger_missed_count",
                "missing_camera_response_count"
            ]);
            event["unavailable_reasons"] = json!({"SYN-C": reasons});
        }
        for key in [
            "transport_counters",
            "transport_counters_before",
            "transport_counters_after",
        ] {
            if let Some(counters) = event.get_mut(key) {
                counters["SYN-C"]["frame_trigger_missed_count"] = Value::Null;
                counters["SYN-C"]["missing_camera_response_count"] = Value::Null;
                counters["SYN-C"]["unavailable_reasons"] = reasons.clone();
            }
        }
    }
    run.shut_down();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());
}

/// The second summary has an earlier time than the first.
#[test]
fn the_order_of_the_lines_does_not_spare_a_recording() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    let last = line_of(&run, "capture-complete");
    let first = run
        .events
        .iter()
        .position(|event| event["event"] == "capture-complete")
        .unwrap();
    let times = [first, last].map(|line| run.events[line]["monotonic_ns"].clone());
    // They end in the opposite order.
    run.events[first]["monotonic_ns"] = times[1].clone();
    run.events[last]["monotonic_ns"] = times[0].clone();
    let end = times[1].as_u64().unwrap();
    run.read_counters()["monotonic_ns"] = json!(end - 1);
    run.event("integrity-fault", doubts::transport(1));
    run.stop();
    assert_eq!(states(&run.report())[0], ("one", Doubtful));
}

/// The lines about the ends can come after that of the next reading.
#[test]
fn a_later_reading_does_not_hide_which_recording_ended_first() {
    for (violations, state) in [([4, 4], Valid), ([4, 5], Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.record("two", End::Valid);
        run.read_counters();
        let reading = run.events.pop().unwrap();
        let is_end = |event: &Value| event["event"] == "capture-complete";
        let first = run.events.iter().position(is_end).unwrap();
        run.events.insert(first, reading);
        for (name, violations) in ["one", "two"].iter().zip(violations) {
            let mut facts = doubts::handed_over(&json!(0), &json!(0));
            facts["transport_counters_before"]["SYN-C"]["period_limit_violations"] =
                json!(violations);
            facts["transport_counters_after"] = Value::Null;
            run.about(name, "publication-continuity", facts);
        }
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report)[1],
            ("two", state),
            "{:?}",
            report.warnings()
        );
    }
}

/// The cameras are started again for each of the settings that somebody tries.
#[test]
fn counters_can_begin_again_from_the_start_of_the_tuning() {
    for (is_tuning, state) in [(true, Valid), (false, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        handed_over(&mut run, "one", &json!(5), &json!(5));
        if is_tuning {
            run.wait(10);
            run.read_counters();
            run.event("tuning-unlocked", json!({}));
        }
        run.reject("rejected-not-armed");
        if is_tuning {
            let mut fault = doubts::transport(1);
            fault["camera_id"] = json!("SYN-C");
            run.event("integrity-fault", fault);
            run.read_counters();
        }
        let stopped = run.stop_acquisition();
        stopped["transport_counters"]["SYN-C"]["overflow_count"] = json!(0);
        run.shut_down();
        let report = run.report();
        assert_eq!(states(&report), [("one", state)]);
        let is_untold = |one: &String| one.contains("no line before it tells of a change");
        assert_eq!(report.warnings().iter().any(is_untold), !is_tuning);
    }
}

/// The recording that a fault spoils does not tell when the counters were read.
#[test]
fn the_values_of_a_fault_are_from_its_own_time() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    handed_over(&mut run, "one", &json!(5), &json!(5));
    run.tune();
    run.read_counters();
    run.accept("two");
    let mut fault = doubts::transport(1);
    fault["camera_id"] = json!("SYN-C");
    run.about("two", "integrity-fault", fault);
    run.finish("two", End::Invalid);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report)[0], ("one", Valid), "{}", report.text());
}

/// A value after the hand-over is newer than the recording, and can be newer
/// than the last known one.
#[test]
fn a_rise_until_a_late_hand_over_is_noticed() {
    for (after, state) in [(1, Valid), (3, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.wait(10);
        run.read_counters();
        run.record("two", End::Valid);
        for (name, after) in [("two", Value::Null), ("one", json!(after))] {
            let mut facts = doubts::handed_over(&json!(0), &json!(0));
            let violations = |facts: &mut Value, key: &str, value| {
                facts[key]["SYN-C"]["period_limit_violations"] = value;
            };
            violations(&mut facts, "transport_counters_before", json!(1));
            if after.is_null() {
                facts["transport_counters_after"] = Value::Null;
            } else {
                violations(&mut facts, "transport_counters_after", after);
            }
            run.about(name, "publication-continuity", facts);
        }
        let stopped = run.stop_acquisition();
        stopped["transport_counters"]["SYN-C"]["period_limit_violations"] = json!(1);
        run.shut_down();
        let report = run.report();
        assert_eq!(states(&report)[1], ("two", state));
        let is_named = report.text().contains(", and the link of camera SYN-C\n");
        assert_eq!(is_named, state == Doubtful, "{}", report.text());
    }
}

#[test]
fn an_unknown_increase_still_casts_doubt_on_recordings() {
    for (overflow, legacy) in [(false, false), (true, false), (true, true)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut fault = doubts::transport(0);
        let name = "camera_frame_lost_count";
        fault["before"][name] = if overflow { json!(0) } else { json!(42) };
        if overflow {
            fault["after"][name] = Value::Null;
            fault["after"]["unavailable_reasons"][name] = json!("the counter overflowed");
        }
        fault["increments"] = json!({});
        if !legacy {
            fault["unknown_increments"] = json!([name]);
        }
        run.event("integrity-fault", fault);
        // Zero again at stop. Only the overflow report proves the loss.
        run.stop_acquisition();
        run.shut_down();
        let report = run.report();
        assert_eq!(report.outcome(), Outcome::Doubtful, "{}", report.text());
        assert_eq!(report.errors().len(), 1, "{}", report.text());
        assert_eq!(states(&report), [("one", Doubtful)], "{}", report.text());
        assert!(
            report
                .text()
                .contains("camera_frame_lost_count increased by an unknown amount"),
            "{}",
            report.text()
        );
    }
}

/// Another version of the recorder can have more counters.
#[test]
fn a_rise_of_an_unknown_counter_concerns_every_recording_before_it() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.wait(10);
    run.read_counters();
    let mut fault = doubts::transport(0);
    fault["increments"] = json!({"synthetic_count": 1});
    run.event("integrity-fault", fault);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Doubtful)]);
}

/// The lines of an earlier acquisition can have later times.
#[test]
fn a_fault_counts_for_the_recordings_of_every_acquisition() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let end = run.events[line_of(&run, "capture-complete")]["monotonic_ns"].clone();
    let end = end.as_u64().unwrap();
    run.recover();
    run.record("two", End::Valid);
    let last = line_of(&run, "capture-complete");
    run.events[last]["monotonic_ns"] = json!(end - 2);
    let mut fault = acquisition_error();
    fault["reason"] = json!("another one");
    run.event("integrity-fault", fault)["monotonic_ns"] = json!(end - 1);
    run.stop();
    let report = run.report();
    let expected = [("one", Doubtful), ("two", Valid)];
    assert_eq!(states(&report), expected, "{}", report.text());
}

/// Every event that tells of a fault speaks against the recordings that ended
/// after it, wherever its line is.
#[test]
fn a_stop_for_a_fault_counts_like_the_fault() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let reason = json!({"reason": "acquisition-integrity-fault"});
    run.event("shutdown-requested", reason.clone());
    move_last(&mut run, "capture-complete", false, -1);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Doubtful)]);

    // The fault before it is known to be harmless.
    for (difference, state) in [(-1, Doubtful), (5, Valid)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", acquisition_error());
        run.event("shutdown-requested", reason.clone());
        move_last(&mut run, "capture-complete", false, difference);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{difference}");

        let mut run = Run::start();
        run.record("one", End::Valid);
        run.recover();
        let at = line_of(&run, "recovery-started");
        let ended = line_of(&run, "capture-complete");
        let time = run.events[ended]["monotonic_ns"].as_i64().unwrap();
        run.events[at]["monotonic_ns"] = json!(time + difference);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{difference}");
    }
}

/// Nothing tells what it was and when.
#[test]
fn a_stop_for_a_fault_that_no_line_tells_raises_doubt() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let reason = json!({"reason": "acquisition-integrity-fault"});
    run.event("shutdown-requested", reason.clone());
    run.stop();
    assert_eq!(states(&run.report()), [("one", Doubtful)]);

    // Another thread can write the line of the fault later.
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("shutdown-requested", reason);
    run.event("integrity-fault", acquisition_error());
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid)]);
}
