//! Random sessions against a model that knows which images belong together.

use std::{collections::BTreeMap, path::Path};

use cam_recorder_events::{
    AcknowledgementPhase, Decision, EventBody, FaultEvidence, RejectionReason,
};
use cam_recorder_run_report::{Outcome as RunOutcome, RequestState};
use proptest::{collection::vec, prelude::*};

use super::{
    bench::{Accepted, DiskTurn, Done, Fate, LIMIT_MS, Story, WRITER_WAIT_MS, play, pulses},
    camera::{MS, Trouble},
};

fn trouble() -> impl Strategy<Value = Trouble> {
    let place = || (0_usize..2, 1_u64..500);
    prop_oneof![
        place().prop_map(|(camera, pulse)| Trouble::Skip { camera, pulse }),
        place().prop_map(|(camera, pulse)| Trouble::Lose { camera, pulse }),
        place().prop_map(|(camera, pulse)| Trouble::LoseUnnumbered { camera, pulse }),
        place().prop_map(|(camera, pulse)| Trouble::Corrupt { camera, pulse }),
        (1_u64..500).prop_map(|pulse| Trouble::CorruptAll { pulse }),
        place().prop_map(|(camera, pulse)| Trouble::Silent { camera, pulse }),
        place().prop_map(|(camera, pulse)| Trouble::HalfRate { camera, pulse }),
        (place(), 0_u64..3000).prop_map(|((camera, pulse), us)| Trouble::Late {
            camera,
            pulse,
            us
        }),
        (0_usize..2, 1_u64..2500).prop_map(|(camera, ms)| Trouble::BoardLoss { camera, ms }),
        (0_usize..2, 0_u64..2500, 1_u64..1500).prop_map(|(camera, ms, length)| {
            // Some never had a value.
            let ms = if ms < 400 { 0 } else { ms };
            Trouble::Unreadable {
                camera,
                ms,
                until_ms: ms + length * if ms == 0 { 10 } else { 1 },
            }
        }),
        (1_u64..2500).prop_map(|ms| Trouble::NoPulseReadings { ms }),
        (1_u64..2500).prop_map(|ms| Trouble::NoReports { ms }),
        (1_u64..2500).prop_map(|ms| Trouble::Alternating { ms }),
        (1_u64..2500, 1_u64..1500).prop_map(|(ms, length)| Trouble::Away {
            ms,
            until_ms: ms + length,
        }),
        (1_u64..2500).prop_map(|ms| Trouble::Dies { ms }),
        (1_u64..500, 1_u64..30_000).prop_map(|(pulse, us)| Trouble::SlowCopy { pulse, us }),
        (0_u64..2500, 1_u64..1500).prop_map(|(ms, length)| {
            // Often from the start on.
            let ms = ms.saturating_sub(800);
            let until_ms = ms + length;
            Trouble::NoInput { ms, until_ms }
        }),
        (0_usize..2, 1_u64..2500).prop_map(|(camera, ms)| Trouble::NoAnswers { camera, ms }),
        (1_u64..2500).prop_map(|ms| Trouble::NoResponse { ms }),
        Just(Trouble::NoBoundary),
        Just(Trouble::Unsettled),
        Just(Trouble::LossesUnknown),
        Just(Trouble::UnsettledStart { starts: 1 }),
    ]
}

fn disk() -> impl Strategy<Value = DiskTurn> {
    let delay = || prop_oneof![4 => 0_u64..5, 2 => 5_u64..60, 1 => 60_u64..900];
    let fate = prop_oneof![
        24 => Just(Fate::Written),
        1 => Just(Fate::Fails),
        1 => Just(Fate::Panics),
    ];
    (delay(), delay(), fate).prop_map(|(before_ms, after_ms, fate)| DiskTurn {
        before_ms,
        after_ms,
        fate,
    })
}

fn story() -> impl Strategy<Value = Story> {
    let size = (
        2_usize..=3,
        1_u64..=3,
        1_u64..8,
        1_u64..40,
        100_000_u64..600_000,
    );
    // Many requests come shortly before something goes wrong, where the mistakes are.
    let request = (1_u64..2500, prop::option::of(0_u64..400));
    // Some take so long that the session is in another state when they are complete.
    let key = prop_oneof![3 => Just(0_u64), 1 => 1_u64..80];
    let time = (vec(request, 0..14), vec(key, 1..6), 1_u64..2800);
    let troubles = prop_oneof![2 => Just(vec![]), 3 => vec(trouble(), 1..3)];
    let pauses = vec(
        prop_oneof![8 => 200_u64..3000, 1 => 3000_u64..40_000],
        1..40,
    );
    let hangs = prop::option::weighted(0.08, 1_u64..2800);
    let log_fails = prop::option::weighted(0.05, 1_u64..2800);
    let accused = prop::option::weighted(0.15, 1_u64..2800);
    (
        size,
        time,
        troubles,
        pauses,
        (
            vec(disk(), 1..20),
            prop_oneof![4 => Just(8_u64), 1 => 1_u64..80],
        ),
        hangs,
        (log_fails, accused),
        (
            any::<bool>(),
            any::<bool>(),
            prop_oneof![3 => Just(0_u64), 1 => 1_u64..1500],
        ),
    )
        .prop_map(
            |(
                size,
                time,
                troubles,
                pauses_us,
                (disk, acknowledgement_ms),
                disk_hangs_ms,
                (log_fails_ms, accused_ms),
                (front, auto_recovery, busy_ms),
            )| {
                Story {
                    cameras: size.0,
                    capacity: size.1,
                    pre: size.2,
                    post: size.3,
                    acknowledgement_ms,
                    report_every_us: size.4,
                    late_us: 0,
                    busy_ms,
                    boundary_timeout_ms: 1000,
                    front,
                    auto_recovery,
                    requests_ms: requests(&time.0, &troubles),
                    tuning: vec![],
                    keys_ms: time.1,
                    stop_ms: time.2,
                    troubles,
                    replacements: vec![],
                    restart_pauses_ms: vec![],
                    retries: 0,
                    pauses_us,
                    disk,
                    disk_hangs_ms,
                    log_fails_ms,
                    accused_ms,
                }
            },
        )
}

/// The times of the requests, some of them this long before the first trouble.
fn requests(times: &[(u64, Option<u64>)], troubles: &[Trouble]) -> Vec<u64> {
    let first = troubles.iter().filter_map(|trouble| trouble.begins()).min();
    let time = |&(ms, before): &(u64, Option<u64>)| match (first, before) {
        (Some(first), Some(before)) => (first / MS + 20).saturating_sub(before),
        _ => ms,
    };
    times.iter().map(time).collect()
}

/// The disk did not find a name for a recording within a second.
fn waited_in_vain(event: &EventBody) -> bool {
    use RejectionReason::{BoundaryUnavailable, FilenameUnavailable};
    let EventBody::Request(request) = event else {
        return false;
    };
    let Decision::Rejected { reason, .. } = &request.decision else {
        return false;
    };
    matches!(reason, BoundaryUnavailable | FilenameUnavailable)
}

/// Only overflow can rise as a transport fault on this bench. The session can
/// publish without a counter it has never seen. At the first rise, inspect
/// needs a baseline on every camera. The sample that found the rise follows
/// the fault in the log and cannot supply that baseline.
fn missing_overflow_baseline(done: &Done, accepted: &Accepted) -> bool {
    let mut last = BTreeMap::new();
    let mut capture = None;
    for event in &done.events {
        if event.acquisition_index.get() != accepted.acquisition {
            continue;
        }
        match &event.body {
            EventBody::IntegrityCounters(report) => {
                assert!(report.error.is_none());
                let at = report.sampled_at_ns.unwrap();
                for (camera, missing) in &report.unavailable {
                    if !missing.iter().any(|name| name == "overflow_count") {
                        last.insert(camera, at);
                    }
                }
            }
            EventBody::CaptureComplete(end) if end.segment.event_id.as_str() == accepted.path => {
                capture = Some(end);
            }
            EventBody::IntegrityFault(fault) => {
                let FaultEvidence::Transport(rise) = &fault.fault.evidence else {
                    continue;
                };
                let Some(end) = capture else { return false };
                let received = end.last_received_ns.unwrap();
                return rise
                    .increments
                    .get("overflow_count")
                    .is_some_and(|&n| n > 0)
                    && last.get(&rise.camera_id).is_some_and(|&at| at > received)
                    && end
                        .frame_counts
                        .keys()
                        .any(|camera| !last.contains_key(camera));
            }
            _ => {}
        }
    }
    false
}

/// What has to be true for every session.
pub fn check(story: &Story, done: &Done) {
    let show = || format!("{story:?}\n{}\n{}", done.report.text(), done.log());
    let summary = done.outcome.summary;
    assert_eq!(summary.accepted(), done.accepted.len() as u64, "{}", show());
    assert_eq!(done.usage.retained, 0, "{}", show());

    // The end of the log.
    let names: Vec<_> = done.events.iter().map(|event| event.body.name()).collect();
    let end = names.iter().position(|name| *name == "shutdown-complete");
    assert_eq!(end, Some(names.len() - 1), "{}", show());
    assert!(done.events.is_sorted_by_key(|event| event.monotonic_ns));

    // Each file against the images that the cameras made.
    let window = usize::try_from(story.pre + story.post).unwrap();
    let begins = story.troubles.iter().filter_map(|trouble| trouble.begins());
    let begins = begins.min().unwrap_or(u64::MAX);
    // A counter that began without a value cannot tell what happened before it had one.
    let is_blind = |camera: usize| {
        let mut troubles = story.troubles.iter();
        troubles.any(|trouble| {
            matches!(trouble, Trouble::Unreadable { camera: of, ms: 0, .. } if *of == camera)
        })
    };
    let board_loss = story.troubles.iter().find_map(|trouble| match trouble {
        Trouble::BoardLoss { camera, ms } if !is_blind(*camera) => Some(ms * MS),
        _ => None,
    });
    let mut stored_valid = Vec::new();
    for accepted in &done.accepted {
        let path = Path::new(&accepted.path);
        // An accepted recording is followed by its images after the boundary.
        let last = accepted.boundary + story.post;
        if !path.exists() {
            continue;
        }
        let (is_valid, pulses) = pulses(path, accepted);
        if is_valid != Some(true) {
            continue;
        }
        // If the disk hangs, the session cannot know that it has finished one after all.
        let incomplete = accepted.path.replace(".h5", ".incomplete.h5");
        if !done.outcome.unfinished.contains(&incomplete) {
            stored_valid.push(accepted);
        }
        let right: Vec<_> = (last + 1 - window as u64..=last).collect();
        assert_eq!(pulses.len(), story.cameras);
        for pulses in pulses {
            assert_eq!(pulses, right, "{}", show());
        }
        if let Some(loss) = board_loss {
            assert!(Done::received(last) <= loss, "a lost image\n{}", show());
        }
    }
    // A later fault can refute the file's verdict without changing its contents.
    let expected_valid = if done.was_accused {
        0
    } else {
        stored_valid.len() as u64
    };
    assert_eq!(summary.saved_valid, expected_valid, "{}", show());

    if done.has_died {
        assert!(done.outcome.problem.is_some(), "{}", show());
    }
    if done.had_late_work {
        // Only a disk that really hung excuses it.
        let (first, last) = (&done.events[0], done.events.last().unwrap());
        let lasted = last.monotonic_ns.0 - first.monotonic_ns.0;
        let has_hung = story.disk_hangs_ms.is_some_and(|ms| ms * MS <= lasted);
        assert!(has_hung, "{}", show());
        assert!(!done.outcome.unfinished.is_empty());
        assert!(done.outcome.problem.is_some());
        return;
    }
    assert!(done.outcome.unfinished.is_empty());
    // Recordings that were published before keep their names, but the operator and the log say
    // which they are.
    let contradicted = stored_valid.len() as u64 - expected_valid;
    if contradicted > 0 {
        assert!(done.outcome.problem.is_some());
        let is_named = |path: &str| done.outcome.notices.iter().any(|one| one.contains(path));
        let named = done.accepted.iter().filter(|one| is_named(&one.path));
        assert_eq!(named.count() as u64, contradicted, "{}", show());
    }
    assert_eq!(
        done.report.count(RequestState::Invalid) + contradicted,
        summary.saved_invalid,
        "{}",
        show()
    );
    let mut doubtful = 0;
    for accepted in stored_valid {
        let expected = if done.was_accused {
            RequestState::Contradictory
        } else if missing_overflow_baseline(done, accepted) {
            doubtful += 1;
            RequestState::Doubtful
        } else {
            RequestState::Valid
        };
        let mut requests = done.report.requests().iter();
        let request = requests.find(|one| one.event_id == accepted.path).unwrap();
        assert_eq!(request.state, expected, "{}\n{}", accepted.path, show());
    }
    let states = [
        (RequestState::Valid, summary.saved_valid - doubtful),
        (RequestState::Doubtful, doubtful),
        (RequestState::Contradictory, contradicted),
        (RequestState::Incomplete, summary.incomplete),
        (RequestState::Failed, summary.publication_failures),
    ];
    for (state, count) in states {
        assert_eq!(done.report.count(state), count, "{state:?}\n{}", show());
    }

    let has_disk_trouble = story.disk_hangs_ms.is_some()
        || story.log_fails_ms.is_some()
        || summary.publication_failures > 0
        || done.events.iter().any(|event| waited_in_vain(&event.body));
    // What was proven and written long before anything went wrong is valid.
    let margin = story.report_every_us * 1000 + 400 * MS;
    if !has_disk_trouble && !done.was_accused {
        let early = done.accepted.iter().filter(|accepted| {
            let last = Done::received(accepted.boundary + story.post);
            last.saturating_add(margin) < begins
        });
        let is_harmless = !story.troubles.contains(&Trouble::Unsettled);
        for accepted in early.filter(|_| is_harmless) {
            assert!(
                Path::new(&accepted.path).exists(),
                "{} is missing\n{}",
                accepted.path,
                show()
            );
        }
    }
    // A reading that does not come any more ends the session in time, whatever else comes.
    let report = story.report_every_us / 1000;
    let away = story.troubles.iter().map(|trouble| match trouble {
        Trouble::Away { ms, until_ms } => until_ms - ms,
        _ => 0,
    });
    // The longest pause of the bench and some images come on top.
    let slack = away.sum::<u64>() + 100;
    let mut events = done.events.iter();
    let end = events.find(|event| {
        let name = event.body.name();
        name == "shutdown-requested" || name == "acquisition-stopped"
    });
    let end = end.zip(done.first_pulse);
    let before_pulses = end.is_some_and(|(end, first)| end.monotonic_ns.0 < first);
    let end = end.map_or(0, |(end, first)| {
        end.monotonic_ns.0.saturating_sub(first) / MS
    });
    for trouble in &story.troubles {
        let last_good = match trouble {
            Trouble::NoPulseReadings { ms } => *ms,
            Trouble::NoReports { ms } => ms + report,
            // Each counter has a value in every second report.
            Trouble::Alternating { ms } if 2 * report > LIMIT_MS + 20 => ms + 2 * report,
            _ => continue,
        };
        assert!(end <= last_good + LIMIT_MS + slack, "{end} ms\n{}", show());
    }
    let is_healthy = |trouble: &Trouble| match trouble {
        Trouble::Alternating { .. } => 2 * report < LIMIT_MS - 20,
        // Its readings are not missed, although some were left out.
        Trouble::Away { .. } => true,
        Trouble::NoInput { ms, until_ms } => !story.front || until_ms - ms < LIMIT_MS - 100,
        _ => matches!(
            trouble,
            Trouble::Late { .. }
                | Trouble::UnsettledStart { .. }
                | Trouble::SlowCopy { .. }
                | Trouble::NoBoundary
                | Trouble::NoAnswers { .. }
                | Trouble::NoResponse { .. }
        ),
    };
    if doubtful > 0 {
        assert_eq!(done.report.outcome(), RunOutcome::Doubtful, "{}", show());
    } else if !has_disk_trouble && !done.was_accused && story.troubles.iter().all(is_healthy) {
        assert_eq!(summary.saved_valid, summary.accepted(), "{}", show());
        assert_eq!(done.outcome.problem, None, "{}", show());
        // The report mentions values that are missing in between.
        let is_partial = |trouble: &Trouble| matches!(trouble, Trouble::Alternating { .. });
        // An interrupted baseline never ran the generator. There is no final
        // count for inspect to verify, even after a successful release.
        let interrupted = story.troubles.iter().any(|trouble| {
            matches!(trouble, Trouble::UnsettledStart { starts } if done.starts <= *starts)
        });
        if before_pulses || interrupted {
            assert_eq!(summary.accepted(), 0, "{}", show());
            assert_eq!(done.report.outcome(), RunOutcome::Explained, "{}", show());
        } else if !story.troubles.iter().any(is_partial) {
            assert_eq!(done.report.outcome(), RunOutcome::Complete, "{}", show());
        }
    } else if !done.was_accused {
        let outcome = done.report.outcome();
        let is_good = matches!(outcome, RunOutcome::Complete | RunOutcome::Explained);
        assert!(is_good, "{outcome:?}\n{}", show());
    }
    let highs = done.events.iter().filter(|event| {
        matches!(&event.body, EventBody::Acknowledgement(event) if event.phase == AcknowledgementPhase::CommandIssued)
    });
    assert_eq!(highs.count() as u64, summary.accepted(), "{}", show());
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn no_session_publishes_a_wrong_recording_as_a_valid_one(story in story()) {
        check(&story, &play(&story));
    }
}

fn replacements() -> impl Strategy<Value = Story> {
    let fault = (0..5usize, 0..2usize, 60..145u64).prop_map(|(kind, camera, pulse)| match kind {
        0 => Trouble::Skip { camera, pulse },
        1 => Trouble::Lose { camera, pulse },
        2 => Trouble::HalfRate { camera, pulse },
        3 => Trouble::Corrupt { camera, pulse },
        _ => Trouble::Silent { camera, pulse },
    });
    (story(), vec(fault, 1..=4), any::<bool>(), any::<bool>()).prop_map(
        |(base, faults, four, zero)| {
            let slow = faults
                .iter()
                .filter(|fault| {
                    matches!(
                        fault,
                        Trouble::Silent { .. } | Trouble::Skip { .. } | Trouble::HalfRate { .. }
                    )
                })
                .count();
            let stop_ms = faults.len() as u64 * 850 + slow as u64 * 650 + 900;
            let mut replacements: Vec<_> = faults[1..].iter().map(|one| vec![*one]).collect();
            replacements.push(vec![]);
            Story {
                cameras: if four { 4 } else { 2 },
                pre: if zero { 0 } else { base.pre },
                auto_recovery: true,
                troubles: vec![faults[0]],
                replacements,
                report_every_us: base.report_every_us / 3,
                requests_ms: (160..stop_ms).step_by(115).collect(),
                stop_ms,
                busy_ms: base.busy_ms % 50,
                disk: base
                    .disk
                    .into_iter()
                    .map(|turn| DiskTurn {
                        fate: Fate::Written,
                        before_ms: turn.before_ms % 350,
                        ..turn
                    })
                    .collect(),
                disk_hangs_ms: None,
                log_fails_ms: None,
                accused_ms: None,
                ..base
            }
        },
    )
}

/// A writer can finish during a later acquisition. Even then every event must
/// refer to the acquisition that accepted the request.
fn check_recovery(story: &Story, done: &Done) {
    let summary = done.outcome.summary;
    assert_eq!(summary.accepted(), done.accepted.len() as u64);
    assert_eq!(done.usage.retained, 0);
    assert_eq!(done.count("shutdown-complete"), 1);
    let last = done.events.last().unwrap();
    let EventBody::ShutdownComplete(end) = &last.body else {
        panic!("no shutdown summary");
    };
    assert_eq!(end.summary, summary);
    assert_eq!(
        end.stopped.outstanding_segments,
        done.outcome.unfinished.len() as u64
    );
    let elapsed = last.monotonic_ns.0 - done.events[0].monotonic_ns.0;
    // Allow a recorder pause, the remaining frames, final counts and writer
    // turns. A hung disk also consumes the writer wait after the cameras close.
    let drain = if done.had_late_work {
        WRITER_WAIT_MS
    } else {
        0
    };
    assert!(elapsed <= (story.stop_ms + 6_000 + drain) * MS, "{story:?}");

    for event in &done.events {
        if let Some(segment) = event.body.segment() {
            let accepted = done
                .accepted
                .iter()
                .find(|one| one.path == segment.event_id.as_str())
                .unwrap();
            assert_eq!(
                segment.capture_acquisition_index.get(),
                accepted.acquisition
            );
            assert!(event.acquisition_index.get() >= accepted.acquisition);
        }
    }
    assert_eq!(done.had_late_work, story.disk_hangs_ms.is_some());
    if done.had_late_work {
        assert!(done.outcome.problem.is_some());
        assert_eq!(done.outcome.unfinished.len(), 1);
        return;
    }
    assert!(done.outcome.unfinished.is_empty());
    assert_eq!(done.count("capacity-released"), done.accepted.len());
    use RequestState::{Contradictory, Failed, Incomplete, Invalid, Unconfirmed, Valid};
    let count = |state| done.report.count(state);
    let states = [
        (count(Valid), summary.saved_valid),
        (count(Invalid) + count(Contradictory), summary.saved_invalid),
        (count(Incomplete), summary.incomplete),
        (
            count(Failed) + count(Unconfirmed),
            summary.publication_failures,
        ),
    ];
    for (reported, expected) in states {
        assert_eq!(reported, expected, "{summary:?}\n{}", done.report.text());
    }
}

fn check_images(story: &Story, done: &Done) {
    for accepted in &done.accepted {
        let mut path = Path::new(&accepted.path).to_owned();
        let complete = path.exists();
        if !complete {
            path.set_extension("incomplete.h5");
        }
        let (_, images) = pulses(&path, accepted);
        assert_eq!(images.len(), story.cameras);
        let first = accepted.boundary + 1 - story.pre;
        for camera in images {
            let length = camera.len() as u64;
            assert!(length <= story.pre + story.post);
            if complete {
                assert_eq!(length, story.pre + story.post);
            }
            assert_eq!(
                camera,
                (first..first + length).collect::<Vec<_>>(),
                "{accepted:?}"
            );
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum AfterDeath {
    Camera(Trouble),
    Writer(Fate),
    Hang,
    Log,
    Refute,
}

fn after_death() -> impl Strategy<Value = AfterDeath> {
    prop_oneof![
        9 => trouble().prop_map(AfterDeath::Camera),
        1 => Just(AfterDeath::Camera(Trouble::ImageUncounted)),
        1 => Just(AfterDeath::Writer(Fate::Written)),
        1 => Just(AfterDeath::Writer(Fate::Fails)),
        1 => Just(AfterDeath::Writer(Fate::Panics)),
        1 => Just(AfterDeath::Writer(Fate::SyncFails)),
        1 => Just(AfterDeath::Hang),
        2 => Just(AfterDeath::Log),
        1 => Just(AfterDeath::Refute),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn every_image_belongs_to_its_acquisition_camera_and_pulse(story in replacements()) {
        let done = play(&story);
        assert_eq!(done.outcome.problem, None, "{story:?}");
        assert_eq!(done.count("startup"), story.replacements.len() + 1, "{}", done.report.text());
        assert_eq!(done.report.outcome(), RunOutcome::Explained, "{}", done.report.text());
        check_recovery(&story, &done);
        check_images(&story, &done);
    }

    #[test]
    fn replacement_evidence_cannot_change_an_old_recording(
        next in after_death(), request in 300..370u64, death in 620..720u64,
        delay in 700..800u64, fault in 40..200u64, pre in 0..8u64, post in 1..16u64,
        retries in 0..3usize, front in any::<bool>(),
    ) {
        // The first window is full when the process dies. Normally no pulse
        // reading has proved it. In the converse case the old proof is good
        // and a later accusation must stop at the acquisition boundary.
        let mut story = Story {
            pre, post, front, retries,
            requests_ms: vec![request, death + 950],
            stop_ms: death + 1_300,
            report_every_us: 100_000,
            troubles: vec![Trouble::Dies { ms: death }],
            replacements: vec![vec![]],
            ..Story::default()
        };
        if !matches!(next, AfterDeath::Refute) {
            story.troubles.push(Trouble::NoPulseReadings { ms: 0 });
        }
        let at = Some(death + fault);
        let mut turn = DiskTurn::PROMPT;
        match next {
            AfterDeath::Camera(trouble) => {
                story.replacements.insert(0, vec![trouble]);
                story.requests_ms.extend([death + 390, death + 1_650, death + 2_400]);
                story.stop_ms = death + 3_300;
            }
            AfterDeath::Writer(fate) => turn.fate = fate,
            AfterDeath::Log => story.log_fails_ms = at,
            AfterDeath::Hang => story.disk_hangs_ms = at,
            AfterDeath::Refute => story.accused_ms = at,
        }
        // Reservation, delayed write and publication. The delay carries the
        // old recording past the restart and any injected output failure.
        story.disk = vec![turn; 3 * story.requests_ms.len()];
        story.disk[1].before_ms = delay;
        let done = play(&story);
        check_recovery(&story, &done);
        assert!(done.count("startup") >= 2, "{}", done.report.text());
        assert_eq!(done.accepted[0].acquisition, 1);
        let summary = done.outcome.summary;
        let old = &done.report.requests()[0];
        assert_eq!(old.event_id, done.accepted[0].path);
        if !done.had_late_work {
            let result = done.events.iter().find(|event| {
                matches!(&event.body, EventBody::WriterComplete(_) | EventBody::WriterFailure(_))
                    && event.body.segment().unwrap().event_id.as_str() == old.event_id
            }).unwrap();
            assert!(result.acquisition_index.get() > 1);
        }
        match next {
            AfterDeath::Hang => {
                assert_eq!(summary.publication_failures, 1);
                assert_eq!(done.outcome.unfinished[0], old.event_id.replace(".h5", ".incomplete.h5"));
            }
            AfterDeath::Writer(Fate::Fails | Fate::Panics) => {
                assert_eq!(old.state, RequestState::Failed);
                assert!(!Path::new(&old.event_id).exists());
            }
            AfterDeath::Writer(Fate::SyncFails) => {
                assert_eq!(old.state, RequestState::Unconfirmed);
                assert!(Path::new(&old.event_id).exists());
            }
            AfterDeath::Refute => {
                assert!(done.was_accused && done.outcome.problem.is_some());
                assert_eq!(old.state, RequestState::Valid);
            }
            AfterDeath::Log => {
                assert!(done.outcome.problem.as_ref().unwrap().message.contains("session log"));
                assert_eq!(old.state, RequestState::Invalid);
            }
            AfterDeath::Writer(Fate::Written) => {
                assert_eq!(old.state, RequestState::Invalid);
                assert_eq!(summary.saved_valid, 1);
                assert_eq!(done.outcome.problem, None);
            }
            AfterDeath::Camera(_) => {
                assert_eq!(old.state, RequestState::Invalid, "{}", done.report.text());
            }
        }
        // Only a full disk prevented the write. A panicking or hung writer
        // leaves the images under the temporary name.
        if !matches!(next, AfterDeath::Writer(Fate::Fails)) {
            check_images(&story, &done);
        }
    }
}
