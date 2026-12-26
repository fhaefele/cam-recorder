//! Several things fail at once: cameras skip pulses, the driver loses frames, clocks
//! fail, cameras fall silent, and readings are missing or belong to another capture.
//! Whatever a fault says about missing frames must be what really happened, and only
//! evidence that cannot be true may contradict it.

use std::collections::BTreeSet;

use cam_recorder_timing::{
    AuditDecision, Delivery, Inconclusive, InvalidSegment, MissingFrames, PairingFault,
    PairingMonitor, SegmentProof,
};
use proptest::{prelude::*, sample::Index};

use crate::{
    properties::{limits, rig},
    simulator::{Camera, Reading, Rig, Run},
};

/// What is wrong with the timestamp of a frame.
#[derive(Clone, Copy, Debug)]
enum Clock {
    Missing,
    Zero,
    /// The same as in the frame before.
    Frozen,
    Backward,
}

#[derive(Clone, Debug)]
struct Trouble {
    /// Camera 0 answers every pulse, because skips of all cameras while settling cannot
    /// be told from the start of the pulses.
    rig: Rig,
    /// Pulses whose frame the driver loses, for each camera.
    lost: Vec<BTreeSet<usize>>,
    /// Camera and group.
    clocks: Vec<(usize, usize, Clock)>,
    /// A camera that delivers nothing from this group on.
    silent: Option<(usize, usize)>,
    /// The program stops after this many groups.
    groups: usize,
}

/// Up to the last group that was observed.
struct Truth {
    pulses: usize,
    /// Per camera, up to the pulse of its last frame.
    delivered: Vec<usize>,
    missing: Vec<usize>,
    /// Deliveries that the last frame shows to be lost.
    lost: Vec<usize>,
}

impl Trouble {
    /// Pulse and delivery number of each frame that reaches the program.
    fn frames(&self, camera: usize) -> Vec<(usize, u64)> {
        let answered = self.rig.cameras[camera].answered().into_iter();
        let numbered = answered.zip(1..);
        numbered
            .filter(|(pulse, _)| !self.lost[camera].contains(pulse))
            .collect()
    }

    fn deliveries(&self) -> Vec<Vec<Option<Delivery>>> {
        let timestamp_ns = self.rig.timestamps_ns();
        let frames: Vec<_> = (0..self.lost.len())
            .map(|camera| self.frames(camera))
            .collect();
        let count = frames.iter().map(Vec::len).min().unwrap_or(0);
        let mut groups: Vec<Vec<Option<Delivery>>> = (0..count.min(self.groups))
            .map(|group| {
                let frames = frames.iter().enumerate();
                let frames = frames.map(|(camera, frames)| {
                    let (pulse, number) = frames[group];
                    let timestamp_ns = Some(timestamp_ns(&self.rig.cameras[camera], pulse));
                    Some(Delivery {
                        number,
                        timestamp_ns,
                    })
                });
                frames.collect()
            })
            .collect();
        for &(camera, group, clock) in &self.clocks {
            if group == 0 || group >= groups.len() {
                continue;
            }
            let before = groups[group - 1][camera].and_then(|frame| frame.timestamp_ns);
            let frame = groups[group][camera].as_mut().unwrap();
            frame.timestamp_ns = match clock {
                Clock::Missing => None,
                Clock::Zero => Some(0),
                Clock::Frozen => before,
                Clock::Backward => before.map(|ns| ns.saturating_sub(12_345)),
            };
        }
        if let Some((camera, from)) = self.silent {
            for group in groups.iter_mut().skip(from) {
                group[camera] = None;
            }
        }
        groups
    }

    /// The readings of the pulse counter end with the pulses of the observed groups,
    /// because the generator stops there.
    fn play(&self) -> (Run, Option<PairingFault>) {
        self.play_with(|_, _| {})
    }

    /// Calls `before` with the number of every group before it is received.
    fn play_with(&self, before: impl FnMut(&mut Run, usize)) -> (Run, Option<PairingFault>) {
        let mut rig = self.rig.clone();
        rig.host.readings = Some(vec![]);
        let (run, _) = self.play_on(&rig, |_, _| {});
        let pulses = self.truth(run.pairing().received_groups() as usize).pulses;
        let before_pulses = rig.pulses_ns().take(pulses);
        rig.host.readings = Some(before_pulses.map(|ns| Reading::at(ns - 1000)).collect());
        self.play_on(&rig, before)
    }

    fn play_on(
        &self,
        rig: &Rig,
        mut before: impl FnMut(&mut Run, usize),
    ) -> (Run, Option<PairingFault>) {
        let mut run = rig.begin();
        for (index, group) in self.deliveries().into_iter().enumerate() {
            before(&mut run, index);
            if let Err(fault) = run.observe(&group) {
                return (run, Some(fault));
            }
        }
        (run, None)
    }

    fn truth(&self, observed: usize) -> Truth {
        let mut truth = Truth {
            pulses: 0,
            delivered: vec![],
            missing: vec![],
            lost: vec![],
        };
        for camera in 0..self.lost.len() {
            let silent = self.silent.filter(|&(silent, _)| silent == camera);
            let delivered = silent.map_or(observed, |(_, from)| from.min(observed));
            let frames = &self.frames(camera)[..delivered];
            let shown = frames.last().map_or(0, |&(pulse, _)| pulse + 1);
            // Only a frame of the last group can show a loss, because it ends the run.
            let lost = match frames {
                [.., (_, before), (_, last)] if delivered == observed => last - before - 1,
                _ => 0,
            };
            truth.pulses = truth.pulses.max(shown);
            truth.delivered.push(delivered);
            truth.missing.push(shown - delivered);
            truth.lost.push(lost as usize);
        }
        truth
    }

    /// Whether a frame of the camera around the fault was later by half a period than its
    /// last one. Then its pause looks shorter than it was, and the fault may state one
    /// frame too few.
    fn hides_a_part(&self, fault: &PairingFault, camera: usize, observed: usize) -> bool {
        let first = (fault.first_group() as usize).saturating_sub(1);
        let frames = &self.frames(camera)[first..observed];
        let deviations = &self.rig.cameras[camera].deviations;
        let deviation = |&(pulse, _): &(usize, u64)| deviations[pulse];
        let latest = frames.iter().map(deviation).max();
        let fell = latest.zip(frames.last().map(deviation));
        // Drift and rounding.
        let least = 49 * self.rig.rate().period_ns() / 100;
        fell.is_some_and(|(latest, last)| latest - last > least)
    }

    /// Whether the last frame of the camera came without a usable timestamp. Then the
    /// fault excuses no more than the frames that are proven to be missing.
    fn clock_failed(fault: &PairingFault, camera: usize) -> bool {
        let last = &fault.groups.last().unwrap().frames[camera];
        let has_time = |frame: Delivery| frame.timestamp_ns.is_some_and(|ns| ns > 0);
        let went_on = last.interval_ns.is_none_or(|ns| ns > 0);
        last.delivery
            .is_some_and(|frame| !has_time(frame) || !went_on)
    }

    /// Frames that must be missing, because two usable timestamps in a row are further
    /// apart than any delay and jitter explain.
    fn proven_by_a_pause(&self, camera: usize, observed: usize) -> u64 {
        let period = 1e9 / self.rig.rate_hz * (1.0 + 201e-6);
        let delay = PairingMonitor::longest_delay(self.rig.rate()) as f64;
        let deliveries = self.deliveries();
        let times = deliveries[..observed]
            .iter()
            .map(|group| group[camera]?.timestamp_ns);
        let times: Vec<_> = times.map(|ns| ns.unwrap_or(0)).collect();
        let pauses = times
            .windows(2)
            .filter(|pair| pair[0] > 0 && pair[1] > pair[0]);
        let proven = pauses.map(|pair| (pair[1] - pair[0]) as f64 / period - 1.5 - delay);
        proven.fold(0.0, f64::max).ceil() as u64
    }

    fn is_torn(&self, group: usize) -> bool {
        let shown: BTreeSet<_> = (0..self.lost.len())
            .map(|camera| self.frames(camera)[group].0)
            .collect();
        shown.len() > 1
    }
}

fn clock() -> impl Strategy<Value = Clock> {
    prop_oneof![
        Just(Clock::Missing),
        Just(Clock::Zero),
        Just(Clock::Frozen),
        Just(Clock::Backward)
    ]
}

/// Failures come at most a few groups apart, so that several often meet in one group.
fn trouble() -> impl Strategy<Value = Trouble> {
    let near = || prop_oneof![3 => 0..2_usize, 1 => 0..8_usize];
    // Consecutive skips, also more than the longest delay has periods.
    let burst = prop_oneof![3 => Just(1_usize), 1 => 1..40_usize];
    (
        (rig(2..=4, 24, 2), any::<Index>(), any::<bool>()),
        prop::collection::vec((any::<Index>(), near(), burst), 0..4),
        prop::collection::vec((any::<Index>(), near()), 0..3),
        prop::collection::vec((any::<Index>(), near(), clock()), 0..3),
        prop::option::weighted(0.2, (any::<Index>(), near())),
        prop_oneof![1 => 0..4_usize, 2 => Just(usize::MAX)],
    )
        .prop_map(
            |((mut rig, place, settling), skips, losses, clocks, silent, end)| {
                let cameras = rig.cameras.len();
                let start = limits(rig.rate_hz).start;
                let pulses = rig.cameras[0].deviations.len();
                let place = if settling {
                    place.index(start)
                } else {
                    place.index(pulses)
                };
                let longest = skips.iter().map(|&(.., burst)| burst).sum::<usize>();
                for camera in &mut rig.cameras {
                    // Frames without a deviation, so that some come after the skips.
                    camera.deviations.resize(pulses + longest, 0);
                }
                for (camera, after, burst) in skips {
                    let camera = &mut rig.cameras[1 + camera.index(cameras - 1)];
                    let first = place + after;
                    camera.skipped.extend(first..first + burst);
                }
                let mut lost = vec![BTreeSet::new(); cameras];
                for (camera, after) in losses {
                    // The first frame of a camera has nothing before it that shows a loss.
                    lost[camera.index(cameras)].insert(place + after + pulses / 8 + 1);
                }
                let after = |after: usize| place + after + 1;
                let clocks = clocks.into_iter();
                Trouble {
                    clocks: clocks
                        .map(|(camera, group, clock)| (camera.index(cameras), after(group), clock))
                        .collect(),
                    silent: silent.map(|(camera, group)| (camera.index(cameras), after(group))),
                    groups: end.saturating_add(after(0)),
                    rig,
                    lost,
                }
            },
        )
}

/// All cameras but one are a period late from the start on, which hides that this one has
/// skipped a pulse. All groups after that are wrong. Later something else fails.
fn hidden_skip() -> impl Strategy<Value = Trouble> {
    let failure = || (any::<Index>(), 0..2_usize);
    (
        (5.0..700.0_f64, 2..=4_usize, any::<Index>(), 0..3_usize),
        prop::collection::vec(prop::collection::vec(0.0..0.02_f64, 60), 4),
        1..20_usize,
        prop::collection::vec((failure(), clock()), 0..3),
        prop::collection::vec(failure(), 0..2),
        prop::collection::vec(failure(), 0..2),
    )
        .prop_map(|(shape, jitter, place, clocks, losses, skips)| {
            let (rate_hz, cameras, hidden, skipped) = shape;
            let period = 1e9 / rate_hz;
            let hidden = hidden.index(cameras);
            let place = limits(rate_hz).start + place;
            let camera = |index: usize| {
                let late = if index == hidden { 0.0 } else { 1.0 };
                let jitter = jitter[index].iter().cycle();
                let deviations = jitter.map(|part| ((late + part) * period) as i64);
                Camera::steady(place + 8).delayed(0, deviations.take(place + 8))
            };
            let mut rig = Rig::at(rate_hz, (0..cameras).map(camera).collect());
            rig.cameras[hidden].skipped.insert(skipped);
            for (camera, after) in skips {
                let camera = &mut rig.cameras[camera.index(cameras)];
                camera.skipped.insert(place + after);
            }
            let mut lost = vec![BTreeSet::new(); cameras];
            for (camera, after) in losses {
                lost[camera.index(cameras)].insert(place + after);
            }
            let clocks = clocks.into_iter();
            let clocks = clocks
                .map(|((camera, after), clock)| (camera.index(cameras), place + after, clock));
            Trouble {
                clocks: clocks.collect(),
                silent: None,
                groups: usize::MAX,
                rig,
                lost,
            }
        })
}

fn range(fault: &PairingFault, camera: usize) -> MissingFrames {
    let none = MissingFrames {
        camera,
        at_least: 0,
        at_most: Some(0),
    };
    let mut stated = fault
        .missing
        .iter()
        .filter(|missing| missing.camera == camera);
    stated.next().copied().unwrap_or(none)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn a_fault_states_what_really_is_missing(trouble in trouble()) {
        let (run, Some(fault)) = trouble.play() else { return Ok(()) };
        let observed = run.pairing().received_groups() as usize;
        let truth = trouble.truth(observed);
        for (camera, &missing) in truth.missing.iter().enumerate() {
            let range = range(&fault, camera);
            prop_assert!(range.at_least >= truth.lost[camera] as u64, "{range:?}, {fault:?}");
            let proven = trouble.proven_by_a_pause(camera, observed);
            prop_assert!(range.at_least >= proven, "{range:?}, not {proven}, {fault:?}");
            prop_assert!(range.at_least <= missing as u64, "{range:?}, not {missing}, {fault:?}");
            let hidden = trouble.hides_a_part(&fault, camera, observed);
            let most = range.at_most.is_none_or(|most| most + u64::from(hidden) >= missing as u64);
            let clock_failed = Trouble::clock_failed(&fault, camera);
            prop_assert!(most || clock_failed, "{range:?}, not {missing}, {fault:?}");
            // Where the number can refute something, only silence excuses any number.
            if fault.keeps_confirmed && !run.pairing().confirmed().is_empty() {
                let last = &fault.groups.last().unwrap().frames[camera];
                prop_assert_eq!(range.at_most.is_none(), last.delivery.is_none(), "{:?}", fault);
                if clock_failed {
                    prop_assert_eq!(range.at_most, Some(range.at_least), "{:?}", fault);
                }
            }
        }
    }

    #[test]
    fn only_counts_that_cannot_be_true_contradict(
        trouble in trouble(),
        // Nobody followed the counter, so it may have wrapped.
        unwatched in any::<bool>(),
        wrong in any::<Index>(),
    ) {
        let (mut run, fault) = trouble.play();
        let truth = trouble.truth(run.pairing().received_groups() as usize);
        let confirmed = run.pairing().confirmed();
        let lost_proof = fault.as_ref().is_some_and(|fault| !fault.keeps_confirmed);
        let any_missing = truth.missing.iter().any(|&missing| missing > 0);
        let received = |missing: &[usize]| -> Vec<usize> {
            missing.iter().map(|missing| truth.pulses - missing).collect()
        };
        // Nothing explains a missing frame without a fault.
        let unexplained = any_missing
            && (fault.is_none()
                || lost_proof && !confirmed.is_empty() && run.compared_groups() < confirmed.end);
        run.stop_counted(truth.pulses, &received(&truth.missing), unwatched);
        let hidden = fault.as_ref().is_some_and(|fault| {
            let observed = run.pairing().received_groups() as usize;
            (0..truth.missing.len()).any(|camera| {
                trouble.hides_a_part(fault, camera, observed) || Trouble::clock_failed(fault, camera)
            })
        });
        prop_assert!(unexplained <= run.has_contradiction());
        prop_assert!(run.has_contradiction() <= (unexplained || hidden), "{:?}", fault);
        for group in confirmed.clone().filter(|_| !lost_proof) {
            let proof = run.judge(group..group + 1);
            if group < run.compared_groups() {
                // Whatever is missing was missed later.
                prop_assert_eq!(proof, Ok(SegmentProof::Proven));
            } else if !run.has_contradiction() {
                // It waited for a sharper reading.
                prop_assert_ne!(proof, Ok(SegmentProof::Refuted));
            }
        }

        // One camera claims to have delivered a frame that the driver has lost. A wrap
        // that nobody saw would explain that too, if no camera sets a limit or if the
        // pulses may have come after all proven groups.
        let cameras = truth.missing.len();
        let camera = wrong.index(cameras);
        let limited = fault.as_ref().is_some_and(|fault| {
            (0..cameras).any(|camera| range(fault, camera).at_most.is_some())
        });
        let limited = limited && run.compared_groups() < confirmed.end;
        // At the highest rates it may wrap while the last frame is transferred, too.
        let wraps_unknown = matches!(
            run.audit(),
            Some(AuditDecision::Inconclusive(Inconclusive::PulseCount(_)))
        );
        if truth.lost[camera] > 0 && (limited || !wraps_unknown) {
            let mut claimed = truth.missing.clone();
            claimed[camera] = truth.lost[camera] - 1;
            let (mut run, _) = trouble.play();
            run.stop_counted(truth.pulses, &received(&claimed), unwatched);
            prop_assert!(run.has_contradiction(), "{:?}", fault);
        }
        // Every camera misses a frame that no fault explains.
        if fault.is_none() {
            let (mut run, _) = trouble.play();
            run.stop_counted(truth.pulses + 1, &received(&truth.missing), unwatched);
            prop_assert!(run.has_contradiction());
        }
    }

    /// Without silence every later failure excuses its own frames only.
    #[test]
    fn no_later_failure_excuses_a_skip_that_was_hidden(trouble in hidden_skip()) {
        let (mut run, fault) = trouble.play();
        let mut confirmed = run.pairing().confirmed();
        let torn = confirmed.find(|&group| trouble.is_torn(group as usize));
        trouble.stop_truthfully(&mut run);
        if let Some(torn) = torn {
            prop_assert!(run.has_contradiction(), "{fault:?}");
            prop_assert_eq!(run.judge(torn..torn + 1), Ok(SegmentProof::Refuted));
        }
    }

    #[test]
    fn two_runs_cannot_exchange_any_evidence(one in trouble(), other in trouble()) {
        let (alone, fault) = one.play();
        let (mut other_run, _) = other.play();
        other.stop_truthfully(&mut other_run);
        let foreign = other.deliveries();
        let (mut mixed, mixed_fault) = one.play_with(|run, group| {
            run.refuse_evidence_of(&other_run, foreign.get(group));
        });
        mixed.refuse_evidence_of(&other_run, foreign.last());
        prop_assert_eq!(mixed_fault, fault);
        let received = mixed.pairing().received_groups();
        prop_assert_eq!(received, alone.pairing().received_groups());
        prop_assert_eq!(mixed.compared_groups(), alone.compared_groups());
        let judged = |run: &Run| -> Vec<_> {
            (0..received).map(|group| run.judge(group..group + 1)).collect()
        };
        prop_assert_eq!(judged(&mixed), judged(&alone));
        mixed.stop_generator();
        let before = judged(&mixed);
        mixed.refuse_boundaries_of(&other_run);
        prop_assert_eq!(mixed.audit(), None);
        prop_assert_eq!(judged(&mixed), before);
        for group in 0..other_run.pairing().received_groups() {
            let segment = other_run.segment(group..group + 1);
            let judged = mixed.judge_segment(&segment);
            prop_assert!(matches!(judged, Err(InvalidSegment::OtherCapture(_))));
        }
    }

    #[test]
    fn readings_of_another_capture_prove_and_refute_nothing(
        trouble in trouble(),
        more in 0..3_usize,
        unwatched in any::<bool>(),
    ) {
        let (mut run, fault) = trouble.play();
        let observed = run.pairing().received_groups() as usize;
        let judged = |run: &Run| -> Vec<_> {
            (0..observed as u64).map(|group| run.judge(group..group + 1)).collect()
        };
        let before = judged(&run);
        // They agree with each other, and often with what this run has observed.
        let counts = vec![observed + more; trouble.lost.len()];
        run.stop_of_another_capture(observed + more, &counts, unwatched);
        prop_assert_eq!(&judged(&run), &before);
        for (group, proof) in before.iter().enumerate() {
            prop_assert!(*proof != Ok(SegmentProof::Proven) || !trouble.is_torn(group));
        }
        // The right ones still count afterwards.
        let truth = trouble.truth(observed);
        if fault.is_none() && truth.missing.iter().any(|&missing| missing > 0) {
            trouble.stop_truthfully(&mut run);
            prop_assert!(run.has_contradiction());
        }
    }
}

impl Trouble {
    fn stop_truthfully(&self, run: &mut Run) {
        let truth = self.truth(run.pairing().received_groups() as usize);
        let received: Vec<_> = truth
            .missing
            .iter()
            .map(|missing| truth.pulses - missing)
            .collect();
        run.stop_counted(truth.pulses, &received, false);
    }
}
