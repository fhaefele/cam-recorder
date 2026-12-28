//! The guarantees stated on `PulseRun`, on simulated camera groups that
//! use the documented bounds in full.

use std::{
    collections::{BTreeSet, VecDeque},
    ops::RangeInclusive,
    time::Duration,
};

use cam_recorder_events::DeviceNanos;
use cam_recorder_timing::{
    Delivery, FrameRate, PairingFaultCause, PulseRun, SegmentProof, capture_deadline,
};
use proptest::prelude::*;

use crate::simulator::{Camera, FIRST_PULSE_NS, Host, Reading, Rig, Run};

/// Largest value of `longest_delay` at any rate.
const MOST_LATE: usize = 16;

/// Most by which the counter shows one pulse later than another, except for the first.
pub const COUNTER_SPREAD_NS: i64 = 10_000;

/// The documented limits at one rate, in ns where they are times.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub start: usize,
    longest_delay: usize,
    period: i64,
    /// Widest window of whole deviations. The simulated frames come up to 1 ns
    /// earlier, which just stays below the bound.
    spread: i64,
    /// Least by which a delay shrinks from frame to frame.
    least_step: i64,
    /// Largest lag of a frame that still arrives before the next one, if that is
    /// exactly on time and the generator runs as fast as allowed. A delay cannot
    /// shrink faster either, because frames arrive in order.
    before_next: i64,
}

pub fn limits(rate_hz: f64) -> Limits {
    let rate = FrameRate::from_hz(rate_hz).unwrap();
    let period = rate.period_ns();
    Limits {
        start: PulseRun::settling_groups(rate) as usize,
        longest_delay: PulseRun::longest_delay(rate) as usize,
        period,
        spread: PulseRun::jitter_bound_ns(rate) - 1,
        least_step: period.unsigned_abs().div_ceil(20) as i64,
        before_next: (1e9 / (rate_hz * (1.0 + 200e-6))) as i64 - 1,
    }
}

/// A part of a range, often one of its ends.
pub fn part() -> impl Strategy<Value = f64> {
    (-0.25..=1.25_f64).prop_map(|part| part.clamp(0.0, 1.0))
}

pub fn within(range: RangeInclusive<i64>, part: f64) -> i64 {
    range.start() + (part * (range.end() - range.start()) as f64) as i64
}

/// Every rate that can be applied. Those with different numbers of settling groups
/// are more frequent.
fn rates() -> impl Strategy<Value = f64> {
    prop_oneof![
        1.0..50.0_f64,
        50.0..200.0_f64,
        200.0..700.0_f64,
        (-3.55..=6.0_f64).prop_map(|exponent| 10.0_f64.powf(exponent)),
    ]
}

fn slow_ppm() -> impl Strategy<Value = f64> {
    part().prop_map(|part| 400.0 * part - 200.0)
}

/// How much later than the pulses the counter shows them. The first pulse is shown later than
/// all others.
pub fn counter_ns(pulses: usize, period: i64) -> impl Strategy<Value = Vec<i64>> {
    let later = prop::collection::vec(part(), pulses);
    (part(), part(), later).prop_map(move |(all, first, later)| {
        let all = within(0..=(period / 8).min(180_000), all);
        let later = later
            .into_iter()
            .map(|part| all + within(0..=COUNTER_SPREAD_NS, part));
        let first = all + within(0..=(period / 2).min(150_000), first);
        std::iter::once(first).chain(later.skip(1)).collect()
    })
}

/// What happens to the frames of a camera, one item after the other.
#[derive(Clone, Debug)]
enum Stretch {
    /// Position within the window of regular deviations.
    Regular(f64),
    /// Position of the last frame between the earliest regular one and the
    /// latest that still arrives before its successor, and how much closer it
    /// came than the frame before it, for every earlier frame.
    Delay { last: f64, steps: Vec<f64> },
}

/// There are `regular` frames without delay for every delay on average.
fn stretch(longest_delay: usize, regular: u32) -> impl Strategy<Value = Stretch> {
    // Small steps give long delays that stay near one level.
    let step = prop_oneof![part(), (0.0..0.2_f64)];
    let steps = prop::collection::vec(step, 0..longest_delay);
    prop_oneof![
        regular => part().prop_map(Stretch::Regular),
        1 => (part(), steps).prop_map(|(last, steps)| Stretch::Delay { last, steps }),
    ]
}

/// Deviations of consecutive pulses, whether they are skipped later or not. Every
/// delay ends in time for the frame after it, which is a regular one.
fn deviations(stretches: Vec<Stretch>, pulses: usize, earliest: i64, limits: Limits) -> Vec<i64> {
    let regular = |part| within(earliest..=earliest + limits.spread, part);
    // From the last pulse to the first, because a delay depends on what follows.
    let mut deviations = Vec::with_capacity(pulses + MOST_LATE);
    let mut next = Some(earliest);
    for stretch in stretches {
        next = match (stretch, next) {
            (Stretch::Delay { last, steps }, Some(next)) => {
                let mut lag = within(earliest..=next + limits.before_next, last);
                deviations.push(lag);
                for step in steps {
                    lag += within(limits.least_step..=limits.before_next, step);
                    deviations.push(lag);
                }
                None
            }
            (Stretch::Regular(part) | Stretch::Delay { last: part, .. }, _) => {
                deviations.push(regular(part));
                deviations.last().copied()
            }
        };
    }
    deviations.truncate(pulses);
    deviations.reverse();
    deviations
}

/// A group of cameras without skips. All regular deviations of a run lie
/// within a window as wide as the bound, and delays last up to the longest one.
fn jittering_rig(cameras: RangeInclusive<usize>) -> impl Strategy<Value = Rig> {
    rig(cameras, 73, 9)
}

/// The same with up to `recorded` groups after settling and this many `regular`
/// frames for every delay.
pub fn rig(
    cameras: RangeInclusive<usize>,
    recorded: usize,
    regular: u32,
) -> impl Strategy<Value = Rig> {
    let shape = (cameras, 1..=recorded, rates());
    shape.prop_flat_map(move |(cameras, recorded, rate_hz)| {
        let limits = limits(rate_hz);
        let pulses = limits.start + recorded;
        let camera = (
            // Exposure and readout in ns.
            1_u32..20_000_000,
            1_u32..20_000_000,
            prop::collection::vec(stretch(limits.longest_delay, regular), pulses),
        );
        (
            // Part of the window that lies before the expected time.
            part(),
            slow_ppm(),
            prop::option::weighted(0.3, (0..pulses, slow_ppm())),
            counter_ns(pulses, limits.period),
            prop::collection::vec(camera, cameras),
        )
            .prop_map(move |(early, slow_ppm, later_ppm, counter_ns, cameras)| {
                let earliest = -within(0..=limits.spread, early);
                let cameras = cameras
                    .into_iter()
                    .map(|(exposure, readout, stretches)| Camera {
                        exposure_us: f64::from(exposure) / 1000.0,
                        readout_us: f64::from(readout) / 1000.0,
                        skipped: BTreeSet::new(),
                        deviations: deviations(stretches, pulses, earliest, limits),
                    });
                Rig {
                    slow_ppm,
                    later_ppm,
                    counter_ns,
                    ..Rig::at(rate_hz, cameras.collect())
                }
            })
    })
}

/// A rig on which anything happens that the comparison of counts allows for: any
/// delays and skips, a clock that changes its speed, slow calls, readings at any moment that
/// are passed on late or not at all, and groups that are passed on late.
fn counting_rig() -> impl Strategy<Value = Rig> {
    let time = || prop_oneof![4 => Just(0.0), 1 => 0.0..0.05_f64, 1 => 0.0..3.0_f64];
    let reading = (any::<prop::sample::Index>(), time(), time(), time(), time());
    (
        rig(1..=3, 24, 1),
        prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        prop::collection::vec(reading, 0..30),
        prop::collection::vec(time(), 1..20),
        prop::collection::vec(time(), 1..20),
        prop::collection::vec(part(), 1..6),
        part(),
    )
        .prop_map(
            |(mut rig, skips, readings, latencies, waits, fast, early)| {
                for skip in skips {
                    let camera = skip.index(rig.cameras.len());
                    let pulse = skip.index(rig.cameras[camera].deviations.len());
                    rig.cameras[camera].skipped.insert(pulse);
                }
                let period = 1e9 / rig.rate_hz;
                let ns = |periods: f64| (periods * period) as i64;
                let mut pulses = rig.shown_ns();
                // The generator may stop by itself, and the program reads on.
                let last = pulses[pulses.len() - 1];
                pulses.extend((1..=4).map(|pulse| last + ns(f64::from(pulse))));
                let mut readings: Vec<_> = readings
                    .into_iter()
                    .map(|(pulse, before, call, rest, wait)| {
                        // Just before the counter shows a pulse a reading says the most.
                        (
                            pulses[pulse.index(pulses.len())] - 1 - ns(before),
                            call,
                            rest,
                            wait,
                        )
                    })
                    .collect();
                readings.sort_by_key(|reading| reading.0);
                let (mut free, mut passed) = (i64::MIN, i64::MIN);
                let readings = readings.into_iter().map(|(began, call, rest, wait)| {
                    let began = began.max(free);
                    let counted = began + ns(call);
                    let ended = counted + ns(rest);
                    (free, passed) = (ended, passed.max(ended + ns(wait)));
                    Reading {
                        began,
                        counted,
                        ended,
                        passed,
                        told: None,
                    }
                });
                rig.host = Host {
                    fast_ppm: fast
                        .into_iter()
                        .map(|part| within(-111_000..=142_000, part))
                        .collect(),
                    readings: Some(readings.collect()),
                    latencies_ns: latencies.into_iter().map(ns).collect(),
                    waits_ns: waits.into_iter().map(ns).collect(),
                };
                rig.early_ns = earliest_ends(&rig, within(0..=199_998, early));
                rig
            },
        )
}

/// By how much the frames of each pulse end sooner: `early`, or less where that is not allowed.
/// The limit counts from the moment at which the counter shows the pulse, but not for the first
/// one. Pulses and frames are rounded to 1 ns.
pub fn earliest_ends(rig: &Rig, early: i64) -> Vec<u64> {
    let shown = rig.pulses_ns().zip(rig.shown_ns()).skip(1);
    let others = shown.map(|(pulse, shown)| early.min(199_998 - (shown - pulse)).max(0));
    std::iter::once(early)
        .chain(others)
        .map(|ns| ns as u64)
        .collect()
}

/// What the driver gives instead of the frame of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Defect {
    /// Nothing. The frame comes in the next group.
    Nothing,
    /// The frame before once more.
    Again,
    /// The next frame. This one is lost, which the numbers show.
    NextFrame,
    NoTime,
    ZeroTime,
    /// The last time that was known.
    SameTime,
    EarlierTime,
}

fn defect() -> impl Strategy<Value = Defect> {
    prop_oneof![
        Just(Defect::NoTime),
        Just(Defect::ZeroTime),
        Just(Defect::SameTime),
        Just(Defect::EarlierTime),
        Just(Defect::Nothing),
        Just(Defect::Again),
        Just(Defect::NextFrame),
    ]
}

/// The groups that a program receives if the driver fails at these cameras and groups, with
/// the pulse behind each frame. A wrong time is always one that can be recognised.
fn failing(
    rig: &Rig,
    mut defects: Vec<(prop::sample::Index, prop::sample::Index, Defect)>,
) -> Vec<Vec<(Option<usize>, Option<Delivery>)>> {
    let groups = rig.groups();
    let mut cameras: Vec<Vec<_>> = (0..rig.cameras.len())
        .map(|camera| {
            let frames = groups.iter().enumerate();
            frames
                .map(|(group, frames)| (Some(rig.pulse(camera, group)), frames[camera]))
                .collect()
        })
        .collect();
    defects.sort_by_key(|&(.., defect)| defect);
    for (camera, group, defect) in defects {
        let frames = &mut cameras[camera.index(rig.cameras.len())];
        if frames.is_empty() {
            continue;
        }
        let group = group.index(frames.len());
        let before = frames[..group].last().copied();
        let mut known = frames[..group]
            .iter()
            .rev()
            .filter_map(|(_, frame)| (*frame)?.timestamp_ns);
        let known = known.find(|ns| ns.0 > 0);
        let mut time = |ns| {
            if let Some(frame) = &mut frames[group].1 {
                frame.timestamp_ns = ns;
            }
        };
        match defect {
            Defect::NoTime => time(None),
            Defect::ZeroTime => time(Some(DeviceNanos(0))),
            // The first frame has none before it.
            Defect::SameTime if known.is_some() => time(known),
            Defect::EarlierTime if known.is_some() => {
                time(known.map(|ns| DeviceNanos(ns.0.saturating_sub(1000))));
            }
            Defect::SameTime | Defect::EarlierTime => {}
            Defect::Nothing => frames.insert(group, (None, None)),
            Defect::Again => {
                if let Some(before) = before {
                    frames.insert(group, before);
                }
            }
            Defect::NextFrame => drop(frames.remove(group)),
        }
    }
    let count = cameras.iter().map(Vec::len).min().unwrap_or(0);
    let group = |group: usize| cameras.iter().map(|frames| frames[group]).collect();
    (0..count).map(group).collect()
}

/// Feeds a rig and checks after every group that nothing false is confirmed or
/// called on time. Returns the run and the group at which it stopped.
fn check_claims(rig: &Rig) -> Result<(Run, Option<usize>), TestCaseError> {
    let mut run = rig.begin();
    let Limits {
        start,
        longest_delay,
        ..
    } = limits(rig.rate_hz);
    let mut resolved = start;
    for (index, group) in rig.groups().iter().enumerate() {
        let result = run.observe(group);
        let confirmed = run.confirmed();
        prop_assert_eq!(confirmed.start as usize, start);
        let end = confirmed.end as usize;
        for group in resolved..end {
            prop_assert!(!rig.is_torn(group), "confirmed torn group {}", group);
        }
        prop_assert!(end >= resolved);
        resolved = end;
        match result {
            Ok(status) => {
                prop_assert_eq!(&status.confirmed, &confirmed);
                prop_assert!(index < end + longest_delay);
                if index >= start {
                    prop_assert_eq!(end > index, status.late.is_empty());
                }
            }
            Err(fault) => {
                prop_assert!(fault.first_group() as usize >= end || confirmed.is_empty());
                prop_assert!(fault.groups.len() <= longest_delay + 1);
                for evidence in &fault.groups {
                    let group = evidence.group as usize;
                    let frames = evidence.frames.iter().enumerate();
                    let on_time = frames.filter(|(_, frame)| frame.on_time);
                    for (camera, _) in on_time {
                        prop_assert_eq!(rig.pulse(camera, group), group);
                    }
                }
                return Ok((run, Some(index)));
            }
        }
    }
    Ok((run, None))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn jitter_and_delays_within_the_bounds_are_never_reported(rig in jittering_rig(1..=4)) {
        let (_, stopped) = check_claims(&rig)?;
        prop_assert_eq!(stopped, None);
    }

    #[test]
    fn the_capture_deadline_outlasts_every_tolerated_delay(rig in jittering_rig(1..=4)) {
        let cameras: Vec<_> = rig.cameras.iter().map(Camera::timing).collect();
        let scheduling = Duration::from_millis(25);
        let wait = (capture_deadline(rig.rate(), &cameras) - scheduling).as_nanos();
        let mut waiting_since = FIRST_PULSE_NS;
        for group in rig.groups() {
            let complete = group.iter().flatten().filter_map(|frame| Some(frame.timestamp_ns?.0)).max();
            let complete = complete.unwrap();
            prop_assert!(u128::from(complete.saturating_sub(waiting_since)) <= wait);
            waiting_since = complete;
        }
    }

    #[test]
    fn a_single_skip_is_always_reported_and_never_confirmed(
        mut rig in jittering_rig(2..=4),
        camera in any::<prop::sample::Index>(),
        pulse in any::<prop::sample::Index>(),
    ) {
        let camera = camera.index(rig.cameras.len());
        let pulse = pulse.index(rig.cameras[camera].deviations.len());
        rig.cameras[camera].skipped.insert(pulse);
        let groups = rig.groups().len();
        let Limits { start, longest_delay, .. } = limits(rig.rate_hz);
        let (run, stopped) = check_claims(&rig)?;
        prop_assert!(run.confirmed().end as usize <= pulse.max(start));
        let latest = pulse.max(start) + longest_delay;
        if latest < groups {
            prop_assert!(stopped.is_some_and(|group| group <= latest));
        }
        if let Some(fault) = run.fault() {
            prop_assert!(fault.first_group() as usize <= pulse.max(start));
            prop_assert!(fault.first_group() as usize + longest_delay >= pulse);
            // If all others are late as well, they may have skipped the pulse too. At the start
            // they may have skipped it even if they are on time, because the expected time can
            // come from late frames.
            let period = rig.rate().period_ns();
            let late = |camera: usize| {
                let lag_ns = fault.groups.last().and_then(|group| group.frames[camera].lag_ns);
                lag_ns.is_some_and(|lag_ns| 2 * lag_ns >= period)
            };
            // Whether a frame at half a period is late depends on the real rate.
            let lags = fault.groups.iter().flat_map(|group| &group.frames);
            let is_close = lags.filter_map(|frame| frame.lag_ns).any(|lag_ns| {
                (lag_ns.rem_euclid(period) - period / 2).abs() <= lag_ns.abs() / 5000 + 2
            });
            let different = PairingFaultCause::DifferentFrameTriggers { cameras: vec![camera] };
            if fault.cause != different {
                let is_start = fault.first_group() < longest_delay as u64;
                prop_assert_eq!(&fault.cause, &PairingFaultCause::UnexplainedInterval);
                prop_assert!(is_start || is_close || (0..rig.cameras.len()).all(late));
            }
        }
    }

    #[test]
    fn a_skip_that_all_cameras_share_is_never_the_fault_of_some(
        mut rig in rig(2..=4, 24, 2),
        skips in prop::collection::vec(any::<prop::sample::Index>(), 1..4),
    ) {
        // Before that the expected time can come from a late frame.
        let start = limits(rig.rate_hz).start;
        for camera in &mut rig.cameras {
            let pulses = camera.deviations.len() - start;
            camera.skipped = skips.iter().map(|skip| start + skip.index(pulses)).collect();
        }
        let (run, _) = check_claims(&rig)?;
        let cause = run.fault().map(|fault| &fault.cause);
        let blames_some = matches!(cause, Some(PairingFaultCause::DifferentFrameTriggers { .. }));
        prop_assert!(!blames_some, "{:?}", cause);
    }

    #[test]
    fn any_skips_are_reported_and_never_confirmed(
        mut rig in jittering_rig(2..=4),
        skips in prop::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>()), 1..6),
    ) {
        let cameras = rig.cameras.len();
        for (camera, pulse) in skips {
            let camera = &mut rig.cameras[camera.index(cameras)];
            let pulse = pulse.index(camera.deviations.len());
            camera.skipped.insert(pulse);
        }
        let groups = rig.groups().len();
        let Limits { start, longest_delay, .. } = limits(rig.rate_hz);
        let (mut run, stopped) = check_claims(&rig)?;
        let torn = (start..groups).find(|&group| rig.is_torn(group));
        if let Some(torn) = torn && torn + longest_delay < groups {
            prop_assert!(stopped.is_some_and(|group| group <= torn + longest_delay));
        }
        // With the audit nothing torn is ever published.
        rig.stop(&mut run);
        for group in start..run.received_groups() as usize {
            let proof = run.judge(group as u64..group as u64 + 1);
            prop_assert!(proof != Ok(SegmentProof::Proven) || !rig.is_torn(group));
        }
    }

    /// Delays and skips follow each other closely while the time is not known yet,
    /// so that long stretches pass without a frame that could correct it.
    #[test]
    fn a_start_full_of_delays_and_skips_confirms_no_wrong_group(
        mut rig in rig(2..=3, 24, 1),
        share in 0.0..0.6_f64,
        skips in prop::collection::vec(0.0..1.0_f64, 3 * (MOST_LATE + 25)),
    ) {
        let Limits { start, longest_delay, .. } = limits(rig.rate_hz);
        for (camera, skips) in rig.cameras.iter_mut().zip(skips.chunks(MOST_LATE + 25)) {
            let skipped = (0..start + 2).filter(|&pulse| skips[pulse] < share);
            camera.skipped = skipped.collect();
        }
        let (_, stopped) = check_claims(&rig)?;
        let groups = rig.groups().len();
        let torn = (start..groups).find(|&group| rig.is_torn(group));
        if let Some(torn) = torn && torn + longest_delay < groups {
            prop_assert!(stopped.is_some_and(|group| group <= torn + longest_delay));
        }
    }

    /// The hardest start: every camera may begin with a delay of any tolerated
    /// length, and up to two pulses are skipped before or shortly after it ends.
    #[test]
    fn a_delayed_start_is_tolerated_and_hides_no_skip_at_any_rate(
        rate_hz in rates(),
        slow_ppm in slow_ppm(),
        delays in prop::collection::vec(
            (part(), prop_oneof![part(), 0.0..0.5_f64], part()), 2..=4),
        skips in prop::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>()), 0..=2),
    ) {
        let limits = limits(rate_hz);
        let start = limits.start;
        let pulses = start + 2 * limits.longest_delay + 4;
        let mut cameras: Vec<Camera> = delays
            .into_iter()
            .map(|(length, step, last)| {
                let frames = within(0..=limits.longest_delay as i64, length);
                let step = within(limits.least_step..=limits.before_next, step);
                let last = within(0..=limits.before_next, last);
                Camera::steady(pulses).delayed(0, (0..frames).rev().map(|n| last + n * step))
            })
            .collect();
        let count = cameras.len();
        for (camera, pulse) in &skips {
            cameras[camera.index(count)].skipped.insert(pulse.index(start + 2));
        }
        let rig = Rig { slow_ppm, ..Rig::at(rate_hz, cameras) };
        let (_, stopped) = check_claims(&rig)?;
        // Cameras that skip equally many pulses while settling belong together
        // again afterwards. Only the counts show that.
        let torn = (start..rig.groups().len()).any(|group| rig.is_torn(group));
        prop_assert!(!torn || stopped.is_some());
        prop_assert!(!skips.is_empty() || stopped.is_none());
    }

    /// The first frames may be delayed in any way, even without coming closer,
    /// as long as that ends in time. It may be reported as a fault, but it never
    /// makes a wrong group look right.
    #[test]
    fn one_skip_never_confirms_a_wrong_group_whatever_the_first_delays(
        rate_hz in rates(),
        slow_ppm in slow_ppm(),
        delays in prop::collection::vec(
            // Cameras that all stay near one level hide a skip best.
            (part(), part(), prop::collection::vec(part(), MOST_LATE)), 2..=4),
        camera in any::<prop::sample::Index>(),
        pulse in any::<prop::sample::Index>(),
    ) {
        let limits = limits(rate_hz);
        let pulse = pulse.index(limits.start + 3);
        let pulses = pulse + limits.start + limits.longest_delay;
        let mut cameras: Vec<Camera> = delays
            .into_iter()
            .map(|(length, least, above)| {
                let frames = within(0..=limits.longest_delay as i64, length) as usize;
                let least = within(0..=limits.before_next, least);
                let delay = above.into_iter().map(|above| within(least..=limits.before_next, above));
                Camera::steady(pulses).delayed(0, delay.take(frames))
            })
            .collect();
        let camera = camera.index(cameras.len());
        cameras[camera].skipped.insert(pulse);
        let (run, stopped) = check_claims(&Rig { slow_ppm, ..Rig::at(rate_hz, cameras) })?;
        prop_assert!(run.confirmed().end as usize <= pulse.max(limits.start));
        prop_assert!(stopped.is_some());
    }

    #[test]
    fn no_comparison_passes_a_camera_that_has_skipped_a_pulse(
        rig in counting_rig(),
        defects in prop::collection::vec((any::<prop::sample::Index>(), any::<prop::sample::Index>(), defect()), 0..3),
    ) {
        let groups = failing(&rig, defects);
        let is_right = |group: usize| groups[group].iter().all(|&(pulse, _)| pulse == Some(group));
        let first_wrong = (0..groups.len()).find(|&group| !is_right(group));
        let mut run = rig.begin();
        let mut had_fault = false;
        for group in &groups {
            let frames: Vec<_> = group.iter().map(|&(_, frame)| frame).collect();
            let observed = run.observe(&frames);
            let shown = run.compared_groups() as usize;
            prop_assert!(first_wrong.is_none_or(|wrong| shown <= wrong), "{} groups", shown);
            prop_assert!(!run.has_contradiction());
            if let Err(fault) = observed && !std::mem::replace(&mut had_fault, true) {
                for evidence in &fault.groups {
                    let group = evidence.group as usize;
                    for (frame, (pulse, _)) in evidence.frames.iter().zip(&groups[group]) {
                        prop_assert!(!frame.on_time || *pulse == Some(group));
                    }
                }
            }
        }
        let shown = run.compared_groups();
        let has_fault = run.fault().is_some();
        rig.stop(&mut run);
        prop_assert!(!has_fault || run.compared_groups() == shown);
        for group in limits(rig.rate_hz).start..run.received_groups() as usize {
            let proof = run.judge(group as u64..group as u64 + 1);
            prop_assert!(proof != Ok(SegmentProof::Proven) || is_right(group));
        }
    }

    /// The latencies are those of images on real hardware. Transfer and jitter take up to
    /// a quarter of a period. At higher rates the first proof may come some groups later.
    #[test]
    fn undisturbed_cameras_are_compared_as_soon_as_they_are_received(
        rate_hz in 1.0..=500.0_f64,
        slow_ppm in slow_ppm(),
        fast in part(),
        first in part(),
        cameras in prop::collection::vec(prop::collection::vec(part(), 60), 1..=4),
        late in prop::collection::vec(part(), 200),
        latencies in prop::collection::vec(part(), 60),
    ) {
        let start = limits(rate_hz).start;
        let quarter = limits(rate_hz).period / 4;
        let cameras = cameras.into_iter().map(|deviations| {
            Camera::steady(60).delayed(0, deviations.iter().map(|&part| within(0..=quarter, part)))
        });
        let mut rig = Rig::at(rate_hz, cameras.collect());
        rig.slow_ppm = slow_ppm;
        let interval = PulseRun::reading_interval(rig.rate()).as_nanos() as i64;
        let end = rig.pulses_ns().last().unwrap();
        // The loop is a little late every time.
        let readings = late.iter().scan(within(0..=interval, first), |began, &late| {
            let reading = Reading::at(*began);
            *began += interval + within(10_000..=50_000, late);
            Some(reading)
        });
        rig.host = Host {
            fast_ppm: vec![within(-500..=500, fast)],
            readings: Some(readings.take_while(|reading| reading.began < end).collect()),
            latencies_ns: latencies.iter().map(|&part| within(160_000..=680_000, part)).collect(),
            ..Host::default()
        };
        let mut run = rig.begin();
        for (index, group) in rig.groups().iter().enumerate() {
            prop_assert!(run.observe(group).is_ok());
            prop_assert!(!run.has_contradiction());
            prop_assert!(index < start || run.compared_groups() as usize == index + 1);
        }
    }

    /// One camera is delayed again and again, for as long as is permitted. If a reading just
    /// before a pulse is sharp, every group is proven within the stated time.
    #[test]
    fn no_segment_waits_longer_than_stated(
        rate_hz in 1.0..=500.0_f64,
        slow_ppm in slow_ppm(),
        delays in prop::collection::vec((0..6_usize, 0..=MOST_LATE, part()), 1..6),
        jitter in prop::collection::vec(part(), 200),
        first in part(),
        latency in part(),
    ) {
        let limits = limits(rate_hz);
        // Keep the readings and frames coming past the last segment's deadline.
        let measured = 8 * limits.start;
        let pulses = measured + 3 * limits.start;
        let quiet = |phase: usize| {
            let jitter = jitter.iter().cycle().skip(phase * 7);
            jitter.map(|&part| within(0..=limits.period / 5, part)).take(pulses)
        };
        let mut late: Vec<_> = quiet(0).collect();
        let mut from = 0;
        for (pause, length, last) in delays {
            from += pause;
            // Finish any delay already under way, but start no new one in the tail.
            if from >= measured {
                break;
            }
            let length = length.min(limits.longest_delay);
            let last = within(0..=limits.before_next, last);
            for n in (0..length as i64).rev() {
                late[from] = last + n * limits.least_step;
                from += 1;
            }
            from += 1;
        }
        let cameras = vec![
            Camera::steady(pulses).delayed(0, late),
            Camera::steady(pulses).delayed(0, quiet(1)),
        ];
        let mut rig = Rig { slow_ppm, ..Rig::at(rate_hz, cameras) };
        let interval = PulseRun::reading_interval(rig.rate()).as_nanos() as i64;
        let end = rig.pulses_ns().last().unwrap();
        let readings = (0..).map(|n| within(0..=interval, first) + n * (interval + 20_000));
        rig.host.readings = Some(readings.take_while(|&ns| ns < end).map(Reading::at).collect());
        rig.host.latencies_ns = vec![within(100_000..=500_000, latency)];
        let longest = PulseRun::longest_wait(rig.rate());
        let wait = longest.as_secs_f64() * rate_hz;
        let mut segments = VecDeque::new();
        let mut run = rig.begin();
        for (index, group) in rig.groups().iter().enumerate() {
            prop_assert!(run.observe(group).is_ok());
            let waiting = (index as u64 + 1).saturating_sub(run.compared_groups());
            prop_assert!(waiting as f64 <= wait, "{} groups wait after {}", waiting, index);

            // Each recordable group ends a segment. Even if several are proven at
            // once, each has waited since its own last frame reached the program.
            let now = run.last_received();
            if (limits.start..measured).contains(&index) {
                segments.push_back((index as u64, now));
            }
            while let Some(&(last, received)) = segments.front() {
                let elapsed = Duration::from_nanos(now.0 - received.0);
                prop_assert!(elapsed <= longest, "segment ending at {} waited {:?}", last, elapsed);
                let proof = run.judge(limits.start as u64..last + 1);
                if proof == Ok(SegmentProof::Open) {
                    break;
                }
                prop_assert_eq!(proof, Ok(SegmentProof::Proven));
                segments.pop_front();
            }
        }
        prop_assert!(segments.is_empty());
    }

    /// Every regular frame is as early or as late as allowed, which moves the
    /// expected time as far as possible.
    #[test]
    fn skips_with_deviations_at_the_ends_of_the_bound_are_never_confirmed(
        rate_hz in rates(),
        slow_ppm in prop_oneof![Just(-200.0), Just(200.0)],
        early in prop_oneof![Just(0.0), Just(0.5), Just(1.0)],
        cameras in prop::collection::vec(
            (
                // Late frames until here, early ones afterwards.
                any::<prop::sample::Index>(),
                0_usize..3,
                0_usize..2,
                any::<bool>(),
                prop_oneof![part(), Just(0.17), Just(0.42), Just(0.501)],
            ),
            2..=3),
    ) {
        let limits = limits(rate_hz);
        let Limits { start, longest_delay, spread, .. } = limits;
        let earliest = -within(0..=spread, early);
        let pulses = 4 * start + 4;
        let cameras = cameras.into_iter().map(|(switch, on_time, gap, two_delays, last)| {
            let switch = switch.index(start + 2);
            let skip = on_time + longest_delay + gap;
            let last = within(earliest..=earliest + limits.before_next, last);
            let delay = (0..longest_delay as i64).rev().map(|n| last + n * limits.least_step);
            let regular = (0..pulses)
                .map(|pulse| if pulse < switch { earliest + spread } else { earliest });
            let camera = Camera::steady(pulses)
                .delayed(0, regular)
                .delayed(on_time, delay.clone())
                .skipping(&[skip]);
            if two_delays { camera.delayed(skip + 1, delay) } else { camera }
        });
        let rig = Rig { slow_ppm, ..Rig::at(rate_hz, cameras.collect()) };
        let (_, stopped) = check_claims(&rig)?;
        let torn = (start..rig.groups().len()).any(|group| rig.is_torn(group));
        prop_assert!(!torn || stopped.is_some());
    }

    #[test]
    fn a_skip_refutes_no_group_before_it(
        rate_hz in rates(),
        slow_ppm in slow_ppm(),
        cameras in 2_usize..=4,
        everyone in any::<bool>(),
        recorded in 1_usize..30,
        noise in prop::collection::vec(part(), 4 * 90),
    ) {
        let limits = limits(rate_hz);
        let skip = limits.start + recorded;
        let cameras = noise.chunks(90).take(cameras).enumerate().map(|(camera, noise)| {
            let noise = noise.iter().map(|&part| within(0..=limits.period * 14 / 100, part));
            let skips: &[usize] = if everyone || camera == 1 { &[skip] } else { &[] };
            Camera::steady(90).delayed(0, noise).skipping(skips)
        });
        let rig = Rig { slow_ppm, ..Rig::at(rate_hz, cameras.collect()) };
        let (mut run, stopped) = check_claims(&rig)?;
        prop_assert!(stopped.is_some());
        let segment = limits.start as u64..skip as u64;
        // Beyond the rates in use a period can be too short to compare the counts.
        let expected = if rate_hz <= 700.0 { SegmentProof::Proven } else { SegmentProof::Refuted };
        for proof in [run.judge(segment.clone()), { rig.stop(&mut run); run.judge(segment) }] {
            prop_assert!([Ok(expected), Ok(SegmentProof::Proven)].contains(&proof));
        }
    }

    #[test]
    fn a_skip_without_delays_is_reported_one_group_later(
        rate_hz in rates(),
        slow_ppm in slow_ppm(),
        cameras in 2_usize..=4,
        skip in 0_usize..40,
        noise in prop::collection::vec(part(), 4 * 60),
    ) {
        // Less jitter than the recovery that every frame of a delay must show.
        let width = limits(rate_hz).period * 45 / 1000;
        let mut cameras: Vec<Camera> = noise
            .chunks(60)
            .take(cameras)
            .map(|noise| {
                Camera::steady(60).delayed(0, noise.iter().map(|&part| within(0..=width, part)))
            })
            .collect();
        cameras[1].skipped.insert(skip);
        let (run, stopped) = check_claims(&Rig { slow_ppm, ..Rig::at(rate_hz, cameras) })?;
        let fault = run.fault();
        prop_assert_eq!(stopped, Some(skip + 1));
        prop_assert_eq!(fault.map(|fault| fault.first_group() as usize), Some(skip));
    }
}

#[test]
fn the_bound_leaves_room_for_the_measured_jitter() {
    let bound = |hz| PulseRun::jitter_bound_ns(FrameRate::from_hz(hz).unwrap());
    assert_eq!(bound(200.0), 2_432_933);
    assert_eq!(bound(50.0), 9_923_962);
    assert_eq!(bound(700.0), 695_056);
}

#[test]
fn a_generator_at_the_edge_of_the_tolerance_is_followed() {
    // Everything that is rounded in the wrong direction adds up in long runs. The
    // first frame is as early and all others are as late as allowed.
    for (rate_hz, groups) in [
        (200.0, 20_000),
        (700.0, 70_000),
        (10.0, 200_000),
        (1.0, 20_000),
        (1.0 / 3600.0, 1_000),
    ] {
        let mut late = vec![limits(rate_hz).spread; groups];
        late[0] = 0;
        let camera = Camera::steady(groups).delayed(0, late);
        for slow_ppm in [-200.0, 200.0] {
            let mut rig = Rig::at(rate_hz, vec![camera.clone(); 2]);
            rig.slow_ppm = slow_ppm;
            let mut run = rig.begin();
            for group in rig.groups() {
                assert!(run.observe(&group).unwrap().late.is_empty(), "{rate_hz} Hz");
            }
            assert_eq!(run.confirmed().end as usize, groups);
        }
    }
}
