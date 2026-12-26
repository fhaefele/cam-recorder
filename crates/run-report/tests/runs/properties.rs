//! Random runs with random damage, compared with a model that knows what was
//! done to them. The model never looks at the log or at the files.

use crate::run::*;
use cam_recorder_run_report::{FileRole, Outcome, RequestState, RunReport};
use proptest::{prelude::*, sample::select};
use serde_json::json;
use std::{collections::BTreeSet, fs};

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

#[derive(Clone, Copy, Debug)]
struct Step {
    end: End,
    damage: Damage,
    /// A camera skips a Frame Trigger after the recording.
    skips: bool,
    /// The recorder starts the next acquisition after it.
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
    (select(ends), select(damages), rarely(), rarely(), rarely()).prop_map(
        |(end, damage, skips, recovers, tunes)| Step {
            end,
            damage,
            skips,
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
    verdict: Option<usize>,
    result: usize,
    acquisition: u64,
}

/// What the model expects of one accepted recording, or nothing if no intact
/// line mentions it.
fn expected(
    step: Step,
    lines: &Lines,
    intact: &dyn Fn(usize) -> bool,
    is_doubtful: bool,
) -> Option<RequestState> {
    use RequestState as State;
    if !lines.all.clone().any(intact) {
        return None;
    }
    let has_result = intact(lines.result);
    let has_proof = intact(lines.acceptance) && lines.verdict.is_none_or(intact);
    let has_unfinished_name = step.damage == Damage::Unpublished
        || step.end == End::Incomplete && step.damage != Damage::Accompanied;
    Some(match (step.end, step.damage) {
        (End::Failed, _) if has_result => State::Failed,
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

fn harm(run: &Run, name: &str, step: Step) {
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
        let mut skips = Vec::new();
        for (index, step) in steps.iter().enumerate() {
            let name = format!("r{index}");
            let first = run.events.len();
            run.record(&name, step.end);
            let has_verdict = matches!(step.end, End::Valid | End::Invalid);
            lines.push(Lines {
                all: first..run.events.len(),
                acceptance: first,
                verdict: has_verdict.then_some(first + 1),
                result: run.events.len() - 1,
                acquisition: run.acquisition,
            });
            harm(&run, &name, *step);
            if step.skips {
                skips.push((run.events.len(), run.acquisition));
                run.event("integrity-fault", json!({"kind": "skipped-frame-triggers",
                    "reason": "fewer frames than Frame Triggers", "camera_id": "SYN-C",
                    "generated_frame_triggers": 90 + index, "delivered_frames": 89}));
            }
            if step.recovers {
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
        for (index, (&step, lines)) in steps.iter().zip(&lines).enumerate() {
            let is_doubtful = skips
                .iter()
                .any(|&(line, acquisition)| intact(line) && acquisition == lines.acquisition);
            if let Some(state) = expected(step, lines, &intact, is_doubtful) {
                model.push((format!("r{index}"), state));
            }
        }
        let found = states(&report);
        let found: Vec<_> = found.iter().map(|(name, state)| (name.to_string(), *state)).collect();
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
        } else if stranger || is_doubtful || !steps.iter().all(is_good) {
            Outcome::Inconsistent
        } else if !skips.is_empty() || steps.iter().any(|step| step.end != End::Valid) {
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
