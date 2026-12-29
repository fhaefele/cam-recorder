//! Random damage after which every line can still be read. Single lines cannot
//! show it then, only other lines or the files.

use crate::{doubts::*, run::*};
use cam_recorder_run_report::{Outcome, RequestState, RunReport};
use proptest::{prelude::*, sample::Index};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The recorder does not report a fault if only one of these counters rises.
const HINTS: [&str; 2] = ["trigger_ack_missing_count", "missing_camera_response_count"];

/// Facts that no other line and no file repeats, or only at another time. Damage
/// of them can go unnoticed, and none of them says whether a recording is valid.
const TOLD_ONCE: [&str; 23] = [
    "monotonic_ns",
    // About the computer and the run.
    "run_id",
    "node",
    "platform",
    "cpu_count",
    "resident_bytes",
    "preallocated_image_bytes",
    "write_duration_seconds",
    "preview_failure_message",
    "capture_timeout_ms",
    // These change with every request. Another thread can write the line.
    "outstanding_segments",
    "configuration_revision",
    // They count no faults.
    "trigger_input_count",
    "camera_trigger_output_count",
    // The regularity of the frames so far.
    "observed_frames",
    "longest_interval_ns",
    "drift_ns",
    "drift_ppm",
    "clock_source",
    "observed_rate_hz",
    "receive_rate_hz",
    "segment_rate_hz",
    "interval_stddev_ns",
];

#[derive(Clone, Copy, Debug)]
enum Step {
    Record(End),
    Reject,
    ReadCounters,
    HandOver,
    Late,
    Counted,
    Transport,
    Recover,
    Tune,
}

#[derive(Clone, Debug)]
enum Damage {
    /// Another value at some place in a line.
    Changed(Index, Index, Index),
    Repeated(Index, Index),
    Swapped(Index, Index),
    Removed(Index),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => Just(Step::Record(End::Valid)),
        1 => Just(Step::Record(End::Invalid)),
        1 => Just(Step::Record(End::Incomplete)),
        1 => Just(Step::Record(End::Failed)),
        1 => Just(Step::Reject),
        2 => Just(Step::ReadCounters),
        2 => Just(Step::HandOver),
        1 => Just(Step::Late),
        1 => Just(Step::Counted),
        1 => Just(Step::Transport),
        1 => Just(Step::Recover),
        1 => Just(Step::Tune),
    ]
}

/// Without faults, so that only the damage keeps the run from being complete.
fn sound_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(Step::Record(End::Valid)),
        1 => Just(Step::Reject),
        1 => Just(Step::ReadCounters),
        1 => Just(Step::HandOver),
        1 => Just(Step::Tune),
    ]
}

fn damage() -> impl Strategy<Value = Damage> {
    let index = any::<Index>;
    prop_oneof![
        6 => (index(), index(), index()).prop_map(|(line, place, value)| {
            Damage::Changed(line, place, value)
        }),
        2 => (index(), index()).prop_map(|(line, to)| Damage::Repeated(line, to)),
        2 => (index(), index()).prop_map(|(one, other)| Damage::Swapped(one, other)),
        1 => index().prop_map(Damage::Removed),
    ]
}

fn session(steps: &[Step]) -> Run {
    let mut run = Run::start();
    let mut overflows = 0;
    let mut last: Option<String> = None;
    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::Record(end) => {
                let name = format!("r{index}");
                run.record(&name, *end);
                last = matches!(end, End::Valid | End::Invalid).then_some(name);
            }
            Step::Reject => run.reject("writer_busy"),
            Step::ReadCounters => read_counters(&mut run, Value::Null, &[]),
            Step::HandOver => {
                if let Some(name) = last.take() {
                    let count = json!(overflows);
                    let facts = handed_over(&count, &count);
                    run.about(&name, "publication-continuity", facts);
                }
            }
            Step::Late => {
                run.event("integrity-fault", correspondence(41 + index as u64));
            }
            Step::Counted => skipped(&mut run, "SYN-C", 1),
            Step::Transport => {
                let mut fault = transport(1);
                fault["camera_id"] = json!("SYN-C");
                fault["before"]["overflow_count"] = json!(overflows);
                overflows += 1;
                fault["after"]["overflow_count"] = json!(overflows);
                run.event("integrity-fault", fault);
            }
            Step::Recover => {}
            Step::Tune => {
                run.tune();
                (overflows, last) = (0, None);
            }
        }
        // No request is accepted after a fault.
        if matches!(
            step,
            Step::Late | Step::Counted | Step::Transport | Step::Recover
        ) {
            run.recover();
            (overflows, last) = (0, None);
        }
    }
    run.stop();
    run
}

/// The ways to all values in an event, down to the single number.
fn places(value: &Value, way: &str, found: &mut Vec<String>) {
    let mut follow = |key: &str, child: &Value| {
        let way = format!("{way}/{}", key.replace('~', "~0").replace('/', "~1"));
        places(child, &way, found);
        found.push(way);
    };
    match value {
        Value::Object(all) => all.iter().for_each(|(key, child)| follow(key, child)),
        Value::Array(all) => {
            let all = all.iter().enumerate();
            all.for_each(|(index, child)| follow(&index.to_string(), child));
        }
        _ => {}
    }
}

fn other_values(value: &Value) -> Vec<Value> {
    match value {
        Value::Null => vec![json!(1), json!("x"), json!(false)],
        Value::Bool(is) => vec![json!(!is), Value::Null],
        Value::Number(number) => {
            let number = number.as_f64().unwrap();
            let whole = number as i64;
            vec![
                json!(whole + 1),
                json!(whole - 1),
                json!(0),
                json!(whole + 1_000_000_000),
                Value::Null,
            ]
        }
        Value::String(text) => vec![
            json!(format!("{text}x")),
            json!(""),
            json!("SYN-A"),
            json!("SYN-C"),
            Value::Null,
        ],
        Value::Array(_) => vec![json!([]), Value::Null],
        Value::Object(_) => vec![json!({}), Value::Null],
    }
}

/// Whether only the end of the acquisition tells the values of the counters.
fn tells_counters_alone(events: &[Value], line: usize) -> bool {
    let before = events[..line].iter().rev();
    let since =
        before.take_while(|one| one["event"] != "startup" && one["event"] != "tuning-locked");
    events[line]["event"] == "acquisition-stopped"
        && !since
            .into_iter()
            .any(|one| one["event"] == "publication-continuity")
}

/// Replace one value and tell whether the other evidence has to contradict it.
fn change(events: &mut [Value], line: usize, place: &str, new: Value) -> Option<String> {
    let is_alone = tells_counters_alone(events, line);
    let has_recording = events.iter().any(|one| one["decision"] == "accepted");
    let event = &mut events[line];
    let old = event.pointer_mut(place).unwrap();
    let says_something = !matches!(new, Value::Null) && new != json!({});
    let is_other = new != *old && (new.as_f64().is_none() || new.as_f64() != old.as_f64());
    let change = format!("{place} from {old} to {new}");
    let is_rise = new.as_f64() > old.as_f64();
    *old = new;
    let key = place.rsplit('/').next().unwrap();
    // Only recordings have them too.
    let is_requested = place.starts_with("/requested_configuration");
    let can_fall = place.starts_with("/transport_counters_before")
        && ["period_limit_violations", "missing_camera_response_count"].contains(&key);
    // No file has a request that was rejected at the end.
    let is_of_rejected = event["event"] == "request"
        && event["decision"] != "accepted"
        && ["detected_ns", "configured_input", "decision_timestamp_ns"].contains(&key);
    // A rise of these alone is no fault, whatever a later line tells.
    let is_hint = is_rise
        && HINTS.contains(&key)
        && (place.starts_with("/transport_counters_before/")
            || place.starts_with("/transport_counters_after/")
            || place.starts_with("/transport_counters/"));
    // The output was not switched back yet.
    let is_early = event["phase"] == "command-issued" && key.starts_with("low_");
    let is_told_once = TOLD_ONCE.contains(&key)
        || is_of_rejected
        || is_early
        || !has_recording && place.starts_with("/details/")
        || can_fall
        || is_hint
        || is_alone && place.starts_with("/transport_counters/");
    let is_told_twice = says_something && is_other && !is_requested && !is_told_once;
    is_told_twice.then(|| format!("{change} in {event}"))
}

#[test]
fn a_missing_acknowledgement_before_handover_does_not_prove_loss() {
    for (counter, expected) in [
        ("overflow_count", Outcome::Doubtful),
        ("trigger_ack_missing_count", Outcome::Complete),
    ] {
        for value in [1_000_000_000, 1] {
            let mut run = session(&[Step::Tune, Step::Record(End::Valid), Step::HandOver]);
            assert_eq!(run.report().outcome(), Outcome::Complete);
            let line = run
                .events
                .iter()
                .position(|event| event["event"] == "publication-continuity")
                .unwrap();
            let place = format!("/transport_counters_before/SYN-C/{counter}");
            assert_eq!(run.events[line].pointer(&place), Some(&json!(0)));
            let contradiction = change(&mut run.events, line, &place, json!(value));
            let after = &run.events[line]["transport_counters_after"]["SYN-C"];
            assert_eq!(after[counter], json!(0));
            assert_eq!(run.report().outcome(), expected, "{counter} {value}");
            assert_eq!(
                contradiction.is_some(),
                expected == Outcome::Doubtful,
                "{counter} {value}"
            );
        }
    }
}

/// Returns what was changed, if some other line or a file has to contradict it.
fn apply(damage: &Damage, events: &mut Vec<Value>) -> Option<String> {
    match damage {
        Damage::Changed(line, place, value) => {
            let line = line.index(events.len());
            let event = &events[line];
            let mut found = Vec::new();
            places(event, "", &mut found);
            let place = place.get(&found);
            let values = other_values(event.pointer(place).unwrap());
            change(events, line, place, value.get(&values).clone())
        }
        Damage::Repeated(line, to) => {
            let again = line.get(events).clone();
            events.insert(to.index(events.len() + 1), again);
            None
        }
        Damage::Swapped(one, other) => {
            let count = events.len();
            events.swap(one.index(count), other.index(count));
            None
        }
        Damage::Removed(line) => {
            events.remove(line.index(events.len()));
            None
        }
    }
}

fn valid(report: &RunReport) -> BTreeSet<String> {
    let requests = report.requests().iter();
    let valid = requests.filter(|request| request.state == RequestState::Valid);
    valid.map(|request| request.event_id.clone()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn damage_never_makes_a_recording_valid(
        steps in prop::collection::vec(step(), 1..8),
        damages in prop::collection::vec(damage(), 1..3),
    ) {
        let mut run = session(&steps);
        let before = run.report();
        for damage in &damages {
            apply(damage, &mut run.events);
        }
        let after = run.report();
        prop_assert!(valid(&after).is_subset(&valid(&before)), "{}\n{}", after.text(), run.log());
        let was_complete = before.outcome() == Outcome::Complete;
        prop_assert!(was_complete || after.outcome() != Outcome::Complete, "{}", run.log());
    }

    #[test]
    fn a_run_with_a_contradiction_is_not_complete(
        steps in prop::collection::vec(sound_step(), 1..6),
        damage in damage(),
    ) {
        let mut run = session(&steps);
        prop_assert_eq!(run.report().outcome(), Outcome::Complete, "{}", run.report().text());
        if let Some(change) = apply(&damage, &mut run.events) {
            let report = run.report();
            prop_assert_ne!(report.outcome(), Outcome::Complete, "{}", change);
        }
    }
}
