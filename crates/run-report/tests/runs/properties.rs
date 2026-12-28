//! Random runs with random damage, compared with a model that knows what was
//! done to them. The model never looks at the log or at the files.

use crate::{doubts::corroborated, run::*};
use cam_recorder_run_report::{FileRole, Outcome, RequestState, RunReport};
use proptest::{prelude::*, sample::select};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

/// What happens to the file of one recording.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Damage {
    None,
    Removed,
    CutOff,
    Moved,
    /// Another recording has its name.
    Exchanged,
    /// It has the name of an unfinished one.
    Unpublished,
    Copied,
    /// It tells of another input than the log.
    Altered,
    /// Something that is no recording has the other name of its request.
    Accompanied,
}

#[derive(Clone, Copy, Debug)]
enum LogDamage {
    None,
    /// Only this part of the lines is left.
    Cut(f64),
    /// This line is no JSON.
    Garbled(f64),
}

/// What the log tells of after a recording.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// A camera delivered too few frames since the start of its acquisition.
    Counted(u64),
    /// A camera skipped one Frame Trigger in a known group of frames.
    Located,
}

#[derive(Clone, Debug)]
struct Step {
    end: End,
    damage: Damage,
    /// The cameras are started again after them.
    faults: Vec<Fault>,
    /// The cameras are started again in any case.
    recovers: bool,
    tunes: bool,
}

fn step() -> impl Strategy<Value = Step> {
    let ends = vec![
        End::Valid,
        End::Valid,
        End::Invalid,
        End::Incomplete,
        End::Failed,
    ];
    let damages = vec![
        Damage::None,
        Damage::None,
        Damage::None,
        Damage::None,
        Damage::Removed,
        Damage::CutOff,
        Damage::Moved,
        Damage::Exchanged,
        Damage::Unpublished,
        Damage::Copied,
        Damage::Altered,
        Damage::Accompanied,
    ];
    let rarely = || prop::bool::weighted(0.15);
    let fault = prop_oneof![(1..3_u64).prop_map(Fault::Counted), Just(Fault::Located)];
    let faults = prop_oneof![3 => Just(Vec::new()), 1 => prop::collection::vec(fault, 1..4)];
    (select(ends), select(damages), faults, rarely(), rarely()).prop_map(
        |(end, damage, faults, recovers, tunes)| Step {
            end,
            damage,
            faults,
            recovers,
            tunes,
        },
    )
}

fn log_damage() -> impl Strategy<Value = LogDamage> {
    prop_oneof![
        3 => Just(LogDamage::None),
        1 => (0.0..1.0).prop_map(LogDamage::Cut),
        2 => (0.0..1.0).prop_map(LogDamage::Garbled),
    ]
}

/// The lines of the log that the state of one recording depends on.
struct Lines {
    all: std::ops::Range<usize>,
    acceptance: usize,
    /// Everything else that has to be there besides the result.
    proof: Vec<usize>,
    result: usize,
    acquisition: u64,
}

/// What the model expects of one accepted recording, or nothing if no intact
/// line mentions it.
fn expected(
    step: &Step,
    lines: &Lines,
    intact: &dyn Fn(usize) -> bool,
    is_cut: bool,
    is_doubtful: bool,
) -> Option<RequestState> {
    use RequestState as State;
    if !lines.all.clone().any(intact) {
        return None;
    }
    let has_result = intact(lines.result);
    let has_proof = intact(lines.acceptance) && lines.proof.iter().all(|&line| intact(line));
    let has_unfinished_name = step.damage == Damage::Unpublished
        || step.end == End::Incomplete && step.damage != Damage::Accompanied;
    Some(match (step.end, step.damage) {
        (End::Failed, _) if has_result => State::Failed,
        (End::Failed, _) | (_, Damage::Removed) if is_cut && !has_result => State::Pending,
        (End::Failed, _) | (_, Damage::Removed) => State::Missing,
        (_, Damage::Exchanged) => State::Replaced,
        (_, Damage::Moved) => State::Renamed,
        _ if has_unfinished_name && !has_result => State::Unfinished,
        (_, Damage::CutOff) => State::Damaged,
        // Without a result the finished name counts more.
        (End::Incomplete, Damage::Accompanied) if !has_result => State::Damaged,
        (_, Damage::Altered) if intact(lines.acceptance) => State::Contradictory,
        (End::Valid | End::Invalid, Damage::Unpublished) => State::Unpublished,
        _ if !has_result || !has_proof => State::Unconfirmed,
        (End::Valid, _) if is_doubtful => State::Doubtful,
        (End::Valid, _) => State::Valid,
        (End::Invalid, _) => State::Invalid,
        (End::Incomplete, _) => State::Incomplete,
    })
}

/// The last line with an event.
fn line_of(run: &Run, event: &str) -> Option<usize> {
    run.events.iter().rposition(|one| one["event"] == event)
}

fn harm(run: &Run, name: &str, step: &Step) {
    let file = match step.end {
        End::Failed => return,
        End::Incomplete => format!("{name}.incomplete.h5"),
        _ => format!("{name}.h5"),
    };
    match step.damage {
        Damage::None => {}
        Damage::Removed => run.remove(&file),
        Damage::CutOff => {
            let content = fs::read(run.file(&file)).unwrap();
            run.write(&file, &content[..content.len() / 2]);
        }
        Damage::Moved => run.rename(&file, &format!("moved-{name}.h5")),
        Damage::Exchanged => run.write(&file, &recording("valid.h5", "stranger", 0)),
        Damage::Unpublished => {
            // An incomplete recording already has such a name.
            if step.end != End::Incomplete {
                run.rename(&file, &format!("{name}.incomplete.h5"));
            }
        }
        Damage::Altered => {
            let content = fs::read(run.file(&file)).unwrap();
            let altered = changed(&content, |video| {
                let recording = video.group("recording").unwrap();
                text(
                    &recording.group("recording_trigger").unwrap(),
                    "configured_input",
                    "F9",
                );
            });
            run.write(&file, &altered);
        }
        Damage::Accompanied => {
            let other = match step.end {
                End::Incomplete => format!("{name}.h5"),
                _ => format!("{name}.incomplete.h5"),
            };
            run.write(&other, b"synthetic");
        }
        Damage::Copied => {
            fs::copy(run.file(&file), run.file(&format!("copy-{name}.h5"))).unwrap();
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn every_request_and_file_is_accounted_for_once(
        steps in prop::collection::vec(step(), 0..6),
        log_damage in log_damage(),
        stranger in prop::bool::weighted(0.1),
    ) {
        let mut run = Run::start();
        let mut lines = Vec::new();
        // In each acquisition the lines with a count that the skips before it do
        // not explain.
        let mut unexplained: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (index, step) in steps.iter().enumerate() {
            let name = format!("r{index}");
            let first = run.events.len();
            let acquisition = run.acquisition;
            run.record(&name, step.end);
            let proof = ["acknowledgement", "capture-complete", "frame-loss", "writer-start"];
            // A capture that is cut off can end before the writer begins, and its
            // result says enough about the reason.
            let proof = if step.end == End::Incomplete { &proof[..1] } else { &proof[..] };
            let is_proof = |line: &usize| proof.iter().any(|name| run.events[*line]["event"] == *name);
            let own = (first..run.events.len()).filter(|line| run.events[*line]["event_id"] == id(&name));
            let end = own.max().unwrap() + 1;
            lines.push(Lines {
                all: first..end,
                acceptance: first,
                proof: (first..end).filter(is_proof).collect(),
                result: ["writer-complete", "writer-failure", "segment-incomplete"]
                    .iter()
                    .filter_map(|event| line_of(&run, event))
                    .max()
                    .unwrap(),
                acquisition,
            });
            harm(&run, &name, step);
            let mut located = 0;
            let mut counted = false;
            for (number, fault) in (0..).zip(&step.faults) {
                match fault {
                    Fault::Counted(missing) => {
                        if counted || *missing > located {
                            let line = run.events.len();
                            unexplained.entry(run.acquisition).or_default().push(line);
                        }
                        // Distinct totals in the same acquisition conflict.
                        counted = true;
                        let generated = 901 + number;
                        run.event("integrity-fault", json!({"kind": "skipped-frame-triggers",
                            "reason": "fewer frames than Frame Triggers", "camera_id": "SYN-C",
                            "generated_frame_triggers": generated,
                            "delivered_frames": generated - missing}));
                    }
                    Fault::Located => {
                        located += 1;
                        // Only the first group can be corroborated before the restart.
                        if located > 1 {
                            unexplained.entry(run.acquisition).or_default().push(run.events.len());
                        }
                        run.event("integrity-fault", corroborated(10 + number));
                    }
                }
            }
            if step.recovers || !step.faults.is_empty() {
                run.recover();
            }
            if step.tunes {
                run.tune();
            }
        }
        if stranger {
            run.store("stranger", End::Valid);
        }
        run.stop();

        let mut log: Vec<_> = run.events.iter().map(ToString::to_string).collect();
        let count = log.len();
        let at = |part: f64| (part * count as f64) as usize;
        match log_damage {
            LogDamage::None => {}
            LogDamage::Cut(part) => log.truncate(at(part)),
            LogDamage::Garbled(part) => log[at(part)].insert(0, '#'),
        }
        let intact = |line: usize| match log_damage {
            LogDamage::None => true,
            LogDamage::Cut(part) => line < at(part),
            LogDamage::Garbled(part) => line != at(part),
        };
        let log: String = log.iter().map(|line| format!("{line}\n")).collect();
        run.write("runtime.jsonl", log.as_bytes());
        let report = RunReport::new(run.path());

        // The requests.
        let mut model = Vec::new();
        for (index, (step, lines)) in steps.iter().zip(&lines).enumerate() {
            // A line that cannot be read can tell of a fault.
            let is_doubtful = matches!(log_damage, LogDamage::Garbled(_))
                || unexplained.get(&lines.acquisition).into_iter().flatten().any(|line| intact(*line));
            let is_cut = matches!(log_damage, LogDamage::Cut(_));
            if let Some(state) = expected(step, lines, &intact, is_cut, is_doubtful) {
                model.push((format!("r{index}"), state));
            }
        }
        let found = states(&report);
        let mut found: Vec<_> = found.iter().map(|(name, state)| (name.to_string(), *state)).collect();
        // Whether a request could be accepted follows from the lines before it, so
        // a damaged one also leaves the recordings after it without a proof.
        if let LogDamage::Garbled(part) = log_damage {
            for ((_, state), (name, model)) in found.iter_mut().zip(&model) {
                let index: usize = name[1..].parse().unwrap();
                let has_less = matches!(model, RequestState::Doubtful | RequestState::Invalid | RequestState::Incomplete);
                if at(part) < lines[index].acceptance && has_less && *state == RequestState::Unconfirmed {
                    *state = *model;
                }
            }
        }
        prop_assert_eq!(&found, &model, "{}", report.text());

        // The files: each one once, and each request has at most one.
        let there: BTreeSet<_> = fs::read_dir(run.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let recordings = report.recordings().iter().map(|file| file.name.clone());
        let others = report.other_files().iter().map(|file| file.name.clone());
        let listed: Vec<_> = recordings.chain(others).collect();
        prop_assert_eq!(listed.len(), there.len());
        prop_assert_eq!(listed.into_iter().collect::<BTreeSet<_>>(), there);
        for (index, request) in report.requests().iter().enumerate() {
            let owned = report.recordings().iter();
            let owned = owned.enumerate().filter(|(_, file)| file.role == FileRole::OfRequest(index));
            let owned: Vec<_> = owned.map(|(file, _)| file).collect();
            prop_assert_eq!(owned, request.file.into_iter().collect::<Vec<_>>());
        }

        // The outcome.
        let is_good = |step: &Step| step.end == End::Failed || step.damage == Damage::None
            || step.end == End::Incomplete && step.damage == Damage::Unpublished;
        let is_doubtful = found.iter().any(|(_, state)| *state == RequestState::Doubtful);
        let outcome = if !matches!(log_damage, LogDamage::None) {
            Outcome::Unknown
        } else if stranger || !steps.iter().all(is_good) {
            Outcome::Inconsistent
        } else if is_doubtful {
            Outcome::Doubtful
        } else if steps.iter().any(|step| {
            step.recovers || !step.faults.is_empty() || step.end != End::Valid
        }) {
            Outcome::Explained
        } else {
            Outcome::Complete
        };
        prop_assert_eq!(report.outcome(), outcome, "{}", report.text());
    }

    /// Only bytes that leave every line a JSON object can go unnoticed, such as
    /// letters in a text that no other line repeats.
    #[test]
    fn random_bytes_in_a_log_make_the_outcome_unknown(
        at in 0.0..1.0,
        bytes in prop::collection::vec(any::<u8>(), 1..40),
    ) {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        let log = run.log().into_bytes();
        let at = (at * log.len() as f64) as usize;
        let mut damaged = log[..at].to_vec();
        damaged.extend(&bytes);
        damaged.extend(&log[at..]);
        run.write("runtime.jsonl", &damaged);
        let report = RunReport::new(run.path());
        if report.outcome() != Outcome::Unknown {
            let text = String::from_utf8(damaged).unwrap();
            let events = text.lines().map(serde_json::from_str::<serde_json::Value>);
            prop_assert!(events.clone().all(|event| event.is_ok()));
            prop_assert_eq!(events.count(), run.events.len());
        }
        let has_control_characters = report.text().replace('\n', "").contains(char::is_control);
        prop_assert!(!has_control_characters);
    }
}
