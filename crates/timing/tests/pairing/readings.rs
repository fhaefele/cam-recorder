//! Readings of the pulse counter that are not true, and groups that are passed on late.
//!
//! A generator that stops by itself is not told to the run, and the counter can then show
//! anything. Whether readings can be true together is decided here by comparing every pair of
//! them, with whole rates so that all numbers are exact.

use cam_recorder_events::HostNanos;
use cam_recorder_timing::Delivery;
use proptest::prelude::*;

use crate::{
    properties::{COUNTER_SPREAD_NS, counter_ns, earliest_ends, part, within},
    simulator::{Camera, FIRST_PULSE_NS, Host, Reading, Rig, Run, Taken},
};

const RATES_HZ: [i64; 7] = [1, 20, 50, 100, 200, 400, 700];

/// What the counter shows once it is wrong, compared with the reading before.
#[derive(Clone, Copy, Debug)]
enum Tale {
    /// The same count after a part of a period.
    Nothing(f64),
    /// This many pulses more after a part of a period.
    More(usize, f64),
    /// This many pulses more, but this many ns sooner than they can come.
    TooFast(usize, i64),
    /// This many pulses more, but this many ns after the next one must have come.
    TooSlow(usize, i64),
    /// So often one pulse more after the shortest tolerated period and this many ns.
    Fastest(usize, i64),
    /// The same after the longest one.
    Slowest(usize, i64),
}

#[derive(Clone, Debug)]
struct Story {
    hz: i64,
    rig: Rig,
}

fn tale() -> impl Strategy<Value = Tale> {
    let pulses = || prop_oneof![4 => 1..4_usize, 1 => 1..30_000_usize];
    prop_oneof![
        (0.0..2.0_f64).prop_map(Tale::Nothing),
        (1..4_usize, 0.0..4.0_f64).prop_map(|(pulses, wait)| Tale::More(pulses, wait)),
        (pulses(), -40..60_i64).prop_map(|(pulses, ns)| Tale::TooFast(pulses, ns)),
        (pulses(), -40..60_i64).prop_map(|(pulses, ns)| Tale::TooSlow(pulses, ns)),
        (1..30_usize, -1..=1_i64).prop_map(|(times, ns)| Tale::Fastest(times, ns)),
        (1..30_usize, -1..=1_i64).prop_map(|(times, ns)| Tale::Slowest(times, ns)),
    ]
}

/// What a program reads that sometimes looks this many periods before a pulse. The readings
/// are true up to some pulse. Then the counter tells tales.
fn readings(
    rig: &Rig,
    looks: Vec<Option<f64>>,
    true_until: usize,
    tales: Vec<Tale>,
) -> Vec<Reading> {
    let (hz, period) = (rig.rate_hz as i64, rig.rate().period_ns());
    let ns = |periods: f64| (periods * period as f64) as i64;
    let shown = rig.shown_ns();
    // One period after the last pulse there is none, but the program reads on.
    let due = shown
        .iter()
        .copied()
        .chain([shown[shown.len() - 1] + period]);
    let due = due.take(true_until + 1).zip(looks);
    let truths = due.filter_map(|(due, before)| Some(Reading::at(due - 1 - ns(before?))));
    let mut readings: Vec<_> = truths.collect();
    readings.sort_by_key(|reading| reading.began);
    let mut told = true_until;
    let mut now = shown[true_until - 1].max(readings.last().map_or(0, |last| last.began));
    for tale in tales {
        let (times, more, wait) = match tale {
            Tale::Nothing(wait) => (1, 0, ns(wait)),
            Tale::More(more, wait) => (1, more, ns(wait)),
            Tale::TooFast(more, ns) => (1, more, soonest(hz, more) - ns),
            Tale::TooSlow(more, ns) => (1, more, latest(hz, more) + ns),
            Tale::Fastest(times, ns) => {
                (times, 1, 8 * 5_000 * 1_000_000_000 / (9 * hz * 5_001) + ns)
            }
            Tale::Slowest(times, ns) => {
                (times, 1, 8 * 5_000 * 1_000_000_000 / (7 * hz * 4_999) + ns)
            }
        };
        for _ in 0..times {
            told += more;
            now += wait.max(0);
            readings.push(Reading {
                told: Some(told),
                ..Reading::at(now)
            });
        }
    }
    readings
}

/// A generator that stops by itself after a few pulses, and a counter that is wrong from some
/// pulse on. Groups can be passed on late, so that readings come before them.
fn story() -> impl Strategy<Value = Story> {
    let shape = (prop::sample::select(&RATES_HZ[..]), 3..24_usize);
    shape.prop_flat_map(|(hz, pulses)| {
        let period = 1_000_000_000 / hz;
        let ns = move |periods: f64| (periods * period as f64) as i64;
        let us = move |periods: f64| (periods * period as f64 / 1000.0).max(1.0);
        let times = || {
            let time = prop_oneof![3 => Just(0.0), 1 => 0.0..0.1_f64, 1 => 0.0..3.0_f64];
            let times = prop::collection::vec(time, 1..8);
            times.prop_map(move |times| times.into_iter().map(ns).collect::<Vec<_>>())
        };
        let camera = (
            (0.0..0.4_f64, 0.0..0.4_f64),
            prop::option::weighted(0.7, 0..pulses),
            // A camera that is late all the time hides the skip of another one.
            prop_oneof![2 => Just(0.0), 1 => Just(1.0)],
            prop::collection::vec(prop_oneof![2 => Just(0.0), 1 => 0.0..0.1_f64], pulses),
        );
        let camera = camera.prop_map(move |((exposure, readout), skipped, late, jitter)| Camera {
            exposure_us: us(exposure),
            readout_us: us(readout),
            skipped: skipped.into_iter().collect(),
            deviations: jitter.into_iter().map(|part| ns(late + part)).collect(),
        });
        let look = prop_oneof![1 => Just(0.0), 1 => 0.0..1.0_f64];
        let looks = prop::collection::vec(prop::option::weighted(0.6, look), pulses + 1);
        let fast = prop_oneof![2 => Just(0), 1 => -111_000..142_000_i64];
        (
            prop::collection::vec(camera, 1..=2),
            (counter_ns(pulses, period), part()),
            (looks, 1..=pulses, prop::collection::vec(tale(), 0..5)),
            (fast, times(), times()),
        )
            .prop_map(
                move |(cameras, counter, told, (fast, latencies_ns, waits_ns))| {
                    let mut rig = Rig::at(hz as f64, cameras);
                    let (counter_ns, early) = counter;
                    rig.counter_ns = counter_ns;
                    rig.early_ns = earliest_ends(&rig, within(0..=199_998, early));
                    let (looks, true_until, tales) = told;
                    rig.host = Host {
                        fast_ppm: vec![fast],
                        readings: Some(readings(&rig, looks, true_until, tales)),
                        latencies_ns,
                        waits_ns,
                    };
                    Story { hz, rig }
                },
            )
    })
}

/// Least time on the host clock between two readings of which the second finds this many
/// pulses more.
fn soonest(hz: i64, more: usize) -> i64 {
    let periods = (more as i128 - 1) * 8 * 5_000 * 1_000_000_000 / (i128::from(hz) * 5_001);
    ((periods - i128::from(8 * COUNTER_SPREAD_NS)) / 9) as i64
}

/// Most time in the same way.
fn latest(hz: i64, more: usize) -> i64 {
    let periods = (more as i128 + 1) * 8 * 5_000 * 1_000_000_000 / (i128::from(hz) * 4_999);
    ((periods + i128::from(8 * COUNTER_SPREAD_NS)) / 7) as i64
}

fn between(from: HostNanos, to: HostNanos) -> i128 {
    i128::from(to.0) - i128::from(from.0)
}

/// Why two readings cannot both be true while the generator runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Untrue {
    TooFast,
    TooSlow,
}

/// The counter shows two pulses at most 10 us further apart or closer together than they are.
/// Of the first pulse only the order is known, and that it does not come a whole period too
/// soon. The clock of the host is off by at most an eighth. `rounding_ns` is added to what is
/// allowed.
fn untrue(hz: i64, one: &Taken, other: &Taken, rounding_ns: i64) -> Option<Untrue> {
    let room = i128::from(8 * (COUNTER_SPREAD_NS + rounding_ns));
    let period = 8 * 5_000 * 1_000_000_000_i128;
    let hz = i128::from(hz);
    // From the first pulse after one reading to the last one before the other.
    let periods = other.pulses as i128 - 1 - one.pulses.max(1) as i128;
    if periods * period > (9 * between(one.began, other.ended) + room) * hz * 5_001 {
        return Some(Untrue::TooFast);
    }
    // From the last pulse before one reading to the first one after the other.
    let last = if one.pulses == 1 {
        0
    } else {
        one.pulses as i128
    };
    let periods = other.pulses as i128 + 1 - last;
    let least = 7 * between(one.ended, other.began) - room;
    (one.pulses > 0 && least * hz * 4_999 > periods * period).then_some(Untrue::TooSlow)
}

/// What a run gets wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Wrong {
    /// More groups are compared than the readings allow that can be true together, and why the
    /// first other one cannot be.
    proves_with: Option<Untrue>,
    /// Such a group shows different pulses.
    is_torn: bool,
    /// The number of a group that needed a pulse which a reading had not counted afterwards.
    overlooks: Option<usize>,
    /// True readings contradict true frames.
    contradicts_truth: bool,
}

fn check(story: &Story) -> Wrong {
    let (run, overlooked) = play(&story.rig);
    let mut rig = story.rig.clone();
    let readings = rig.host.readings.take().unwrap_or_default();

    let truth = readings.iter().filter(|reading| reading.told.is_none());
    rig.host.readings = Some(truth.copied().collect());
    let mut wrong = Wrong {
        // After a loss of the counter nothing is compared any more.
        overlooks: overlooked.filter(|_| !run.has_contradiction() && !run.is_counter_lost()),
        contradicts_truth: play(&rig).0.has_contradiction(),
        ..Wrong::default()
    };

    let (possible, why) = possible(story, &run, &readings, 10);
    // Nothing can be said if it depends on the rounding.
    if possible == self::possible(story, &run, &readings, -10).0 {
        let mut possible = possible.into_iter();
        let mut readings = readings;
        readings.retain(|_| possible.next() == Some(true));
        rig.host.readings = Some(readings);
        let mut proven = play(&rig).0.compared_groups()..run.compared_groups();
        wrong.proves_with = why.filter(|_| !proven.is_empty());
        wrong.is_torn = proven.any(|group| rig.is_torn(group as usize));
    }
    wrong
}

/// Which readings can be true together with all before them, and why the first other one cannot.
fn possible(
    story: &Story,
    run: &Run,
    readings: &[Reading],
    rounding_ns: i64,
) -> (Vec<bool>, Option<Untrue>) {
    let shown = story.rig.shown_ns();
    // The simulator takes the baseline at this time, whatever the speed of the host clock.
    let start = HostNanos(run.host_time(0).0 - 1_000_000);
    let mut kept = vec![Taken {
        pulses: 0,
        began: start,
        ended: start,
        groups: 0,
    }];
    let mut first = None;
    let mut has_ended = false;
    let mut refused = 0;
    let is_possible = readings.iter().map(|reading| {
        let counted = shown.partition_point(|&ns| ns <= reading.counted);
        let taken = Taken {
            pulses: reading.told.unwrap_or(counted),
            began: run.host_time(reading.began),
            ended: run.host_time(reading.ended),
            groups: 0,
        };
        let problems = kept
            .iter()
            .filter_map(|one| untrue(story.hz, one, &taken, rounding_ns));
        let problems: Vec<_> = problems.collect();
        first = first.or(problems.first().copied());
        // Too few pulses show that the generator has stopped. Too many are only wrong
        // themselves, but after two such readings in a row the counter may have started again.
        let has_too_many = problems.contains(&Untrue::TooFast);
        refused = if has_too_many { refused + 1 } else { 0 };
        has_ended |= refused == 2 || !problems.is_empty() && !has_too_many;
        let is_possible = !has_ended && problems.is_empty();
        if is_possible {
            kept.push(taken);
        }
        is_possible
    });
    (is_possible.collect(), first)
}

/// Also returns a group that contradicts a reading.
fn play(rig: &Rig) -> (Run, Option<usize>) {
    let mut run = rig.begin();
    let mut groups = Vec::new();
    for group in rig.groups() {
        let _ = run.observe(&group);
        let frames = group
            .iter()
            .zip(&rig.cameras)
            .filter_map(|(frame, camera)| {
                let ended = i128::from((*frame)?.timestamp_ns?.0) - i128::from(FIRST_PULSE_NS);
                let frame_ns = ((camera.exposure_us + camera.readout_us) * 1000.0).round() as i128;
                Some((ended, ended - frame_ns + 200_000))
            });
        let (ended, shown): (Vec<_>, Vec<_>) = frames.unzip();
        // How long after the last transfer the counter had shown the pulse at the latest.
        groups.extend(
            ended
                .iter()
                .max()
                .zip(shown.iter().min())
                .map(|(ended, shown)| (run.last_received(), shown - ended)),
        );
    }
    run.pass_all_readings();
    let misses = |&(received, shown): &(HostNanos, i128), taken: &Taken| {
        let since = between(received, taken.began);
        shown + 10 <= since - since.abs() / 8
    };
    let overlooked = (1..groups.len()).find(|&group| {
        let mut missing = run.taken().iter().filter(|taken| taken.pulses <= group);
        missing.any(|taken| misses(&groups[group], taken))
    });
    (run, overlooked)
}

/// Whether a frame ended before its pulse by all that the readings say. Each reading counts
/// once a later one finds more pulses, and for the groups since the one before it.
fn ends_too_early(rig: &Rig) -> (bool, Run) {
    let mut run = rig.begin();
    // When the program had a group, the latest end of a transfer, and the earliest time by which
    // a pulse was shown.
    let mut groups: Vec<(HostNanos, i128, i128)> = Vec::new();
    for group in rig.groups() {
        let _ = run.observe(&group);
        let ended = |frame: &Option<Delivery>| i128::from(frame.unwrap().timestamp_ns.unwrap().0);
        let shown = group.iter().zip(&rig.cameras).map(|(frame, camera)| {
            let frame_ns = ((camera.exposure_us + camera.readout_us) * 1000.0).round() as i128;
            ended(frame) - frame_ns + 200_000
        });
        let last_end = group.iter().map(ended).max().unwrap();
        groups.push((run.last_received(), last_end, shown.min().unwrap()));
    }
    run.pass_all_readings();
    let taken = run
        .taken()
        .iter()
        .filter(|taken| taken.pulses > 0 && taken.groups > 0);
    let taken: Vec<_> = taken.collect();
    let same_count: Vec<_> = taken.chunk_by(|a, b| a.pulses == b.pulses).collect();
    let hz = i128::from(rig.rate_hz as i64);
    let is_early = same_count.windows(2).enumerate().any(|(index, readings)| {
        let number = readings[0][0].pulses as i128;
        // The next pulse was not shown before this time.
        let shown = readings[0].iter().map(|taken| {
            let (received, last_end, _) = groups[taken.groups - 1];
            let since = between(received, taken.began);
            last_end + since - since.abs() / 8 - i128::from(COUNTER_SPREAD_NS)
        });
        let not_before = shown.max().unwrap();
        let since = index
            .checked_sub(1)
            .map_or(1, |before| same_count[before][0].groups);
        let compared = (since - 1).max(1)..readings[1][0].groups;
        compared.into_iter().any(|group| {
            let periods = group as i128 - number;
            let slack = if periods < 0 { 4_999 } else { 5_001 };
            groups[group].2 + 20 < not_before + periods * 1_000_000_000 * 5_000 / (hz * slack)
        })
    });
    (is_early, run)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn a_frame_that_ended_too_early_is_found(
        story in story(),
        (at, early_ns) in (any::<prop::sample::Index>(), 0..3_000_000_u64),
    ) {
        let mut rig = story.rig;
        rig.host.readings.as_mut().unwrap().retain(|reading| reading.told.is_none());
        let at = at.index(rig.early_ns.len());
        rig.early_ns[at] += early_ns;
        let groups = rig.groups();
        let is_late = |groups: &[Vec<Option<Delivery>>]| {
            let mut cameras = groups[0].iter().zip(&groups[1]);
            cameras.all(|(one, next)| one.unwrap().timestamp_ns < next.unwrap().timestamp_ns)
        };
        // Times that go back say nothing.
        prop_assume!(groups.windows(2).all(is_late));
        let (is_early, run) = ends_too_early(&rig);
        prop_assert!(!is_early || run.has_contradiction());
    }

    #[test]
    fn only_readings_that_can_be_true_together_prove_anything(story in story()) {
        prop_assert_eq!(check(&story), Wrong::default());
    }
}
