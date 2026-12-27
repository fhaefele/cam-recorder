//! A camera group that answers pulses, for tests of a run.

use std::{
    collections::{BTreeSet, VecDeque},
    ops::{Deref, DerefMut, Range},
    sync::atomic::{AtomicU64, Ordering},
};

use cam_recorder_events::{DeviceNanos, HostNanos};
use cam_recorder_timing::{
    AuditDecision, BoundaryReading, CameraDeliveries, CameraTiming, CaptureGroups, CaptureId,
    Contradiction, Delivery, FrameRate, GroupStatus, InvalidSegment, PairingFault, PulseCountError,
    PulseReading, PulseRun, QuietBoundary, Refused, RunEnd, SegmentProof, StoppedRun, Unsettled,
    UnsettledReason, WrongBoundary,
};

/// Time of the first pulse on the clock of the frame grabber.
pub const FIRST_PULSE_NS: u64 = 10_000_000_000_000;

/// Transfer end of a frame, relative to its pulse, beyond the expected time.
pub type Deviation = i64;

#[derive(Clone, Debug)]
pub struct Camera {
    pub exposure_us: f64,
    pub readout_us: f64,
    /// Pulses that this camera does not answer.
    pub skipped: BTreeSet<usize>,
    /// Deviation of each pulse in ns.
    pub deviations: Vec<Deviation>,
}

impl Camera {
    pub fn steady(pulses: usize) -> Self {
        Self {
            exposure_us: 4000.0,
            readout_us: 4680.0,
            skipped: BTreeSet::new(),
            deviations: vec![0; pulses],
        }
    }

    pub fn skipping(mut self, pulses: &[usize]) -> Self {
        self.skipped.extend(pulses);
        self
    }

    pub fn deviating(mut self, pulse: usize, ns: Deviation) -> Self {
        self.deviations[pulse] = ns;
        self
    }

    /// Delays consecutive pulses, starting with `first`.
    pub fn delayed(mut self, first: usize, delays_ns: impl IntoIterator<Item = Deviation>) -> Self {
        for (deviation, delay) in self.deviations[first..].iter_mut().zip(delays_ns) {
            *deviation = delay;
        }
        self
    }

    pub fn timing(&self) -> CameraTiming {
        CameraTiming::new(self.exposure_us, self.readout_us).unwrap()
    }

    /// Pulse behind each frame, in the order of delivery.
    pub fn answered(&self) -> Vec<usize> {
        (0..self.deviations.len())
            .filter(|pulse| !self.skipped.contains(pulse))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Rig {
    pub capture: CaptureId,
    pub rate_hz: f64,
    /// By how much the rate of the generator is lower than the applied one.
    pub slow_ppm: f64,
    /// A pulse from which on this is different.
    pub later_ppm: Option<(usize, f64)>,
    /// A pulse from which on all come this many ns sooner.
    pub moved_ns: Option<(usize, i64)>,
    /// How long after each pulse the counter shows it.
    pub counter_ns: Vec<i64>,
    pub cameras: Vec<Camera>,
    /// By how much the frames of each pulse end sooner than exposure and readout allow, one
    /// after the other and then from the start again.
    pub early_ns: Vec<u64>,
    pub host: Host,
}

/// What the program does and when, on the clock of the frame grabber.
#[derive(Clone, Debug, Default)]
pub struct Host {
    /// By how much the clock of the host is faster in each period, one after the other and
    /// then from the start again.
    pub fast_ppm: Vec<i64>,
    /// Time from the last transfer of a group until the program has its frames, one
    /// after the other and then from the start again.
    pub latencies_ns: Vec<i64>,
    /// Time from then until it passes the group on, in the same way. Meanwhile it passes on
    /// readings.
    pub waits_ns: Vec<i64>,
    /// In the order in which they are taken. `None` reads just before every pulse.
    pub readings: Option<Vec<Reading>>,
}

/// Times in ns since the first pulse.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    pub began: i64,
    pub counted: i64,
    pub ended: i64,
    /// When the program passes it on.
    pub passed: i64,
    /// What the counter shows instead of the number of pulses.
    pub told: Option<usize>,
}

impl Reading {
    pub const fn at(ns: i64) -> Self {
        Self {
            began: ns,
            counted: ns,
            ended: ns,
            passed: ns,
            told: None,
        }
    }
}

/// A run that is given groups and readings of its own capture, with the readings that the
/// program takes meanwhile.
pub struct Run {
    capture: CaptureId,
    cameras: usize,
    rate_hz: f64,
    /// Empty after the stop.
    running: Option<PulseRun>,
    stopped: Option<StoppedRun>,
    clock: Clock,
    latencies_ns: Vec<i64>,
    waits_ns: Vec<i64>,
    /// With the number of pulses.
    readings: VecDeque<(Reading, usize)>,
    /// When the program had the frames of the last group.
    received: i64,
    now: i64,
    /// What the run has handed out for each group.
    groups: Vec<CaptureGroups>,
    contradictions: Vec<Contradiction>,
    taken: Vec<Taken>,
}

/// A reading that the run did not refuse.
#[derive(Clone, Copy, Debug)]
pub struct Taken {
    pub pulses: usize,
    pub began: HostNanos,
    pub ended: HostNanos,
    /// Groups that the run had received before.
    pub groups: usize,
}

impl Deref for Run {
    type Target = PulseRun;

    fn deref(&self) -> &PulseRun {
        let stopped = self.stopped.as_deref();
        stopped.or(self.running.as_ref()).unwrap()
    }
}

impl DerefMut for Run {
    fn deref_mut(&mut self) -> &mut PulseRun {
        let stopped = self.stopped.as_deref_mut();
        stopped.or(self.running.as_mut()).unwrap()
    }
}

impl Run {
    pub fn observe(
        &mut self,
        deliveries: &[Option<Delivery>],
    ) -> Result<GroupStatus, PairingFault> {
        let ends = deliveries
            .iter()
            .filter_map(|frame| Some((*frame)?.timestamp_ns?.0));
        let ends = ends.map(|end| end.saturating_sub(FIRST_PULSE_NS) as i64);
        let group = self.groups.len();
        let latency = nth(&self.latencies_ns, group);
        self.received = ends.fold(self.received, i64::max) + latency;
        self.now = self.now.max(self.received + nth(&self.waits_ns, group));
        self.pass_readings();
        let (capture, received) = (self.capture, self.clock.at(self.received));
        let received = PulseRun::observe(self, capture, deliveries, received).unwrap();
        let (name, status, contradiction) = received.into_parts();
        self.groups.push(name);
        self.report(contradiction);
        status
    }

    pub fn taken(&self) -> &[Taken] {
        &self.taken
    }

    /// The host clock at a time in ns since the first pulse.
    pub fn host_time(&self, ns: i64) -> HostNanos {
        self.clock.at(ns)
    }

    /// When the program had the frames of the last group.
    pub fn last_received(&self) -> HostNanos {
        self.clock.at(self.received)
    }

    /// Passes on all readings that are left.
    pub fn pass_all_readings(&mut self) {
        self.now = i64::MAX;
        self.pass_readings();
    }

    pub fn received_groups(&self) -> u64 {
        self.groups.len() as u64
    }

    pub fn has_contradiction(&self) -> bool {
        self.contradiction().is_some()
    }

    /// All that the run has returned.
    pub fn contradictions(&self) -> &[Contradiction] {
        &self.contradictions
    }

    fn report(&mut self, found: Option<Contradiction>) {
        self.contradictions.extend(found);
        assert_eq!(self.contradiction(), self.contradictions.last());
        let agrees = matches!(self.audit(), Some(AuditDecision::Agreed { .. }));
        assert!(!agrees || self.contradictions.is_empty());
    }

    /// Groups that this run has received.
    pub fn segment(&self, groups: Range<u64>) -> CaptureGroups {
        let group = |number: u64| &self.groups[number as usize];
        let first = group(groups.start).clone();
        if groups.is_empty() {
            return first.before(groups.start);
        }
        first.through(group(groups.end - 1)).unwrap()
    }

    pub fn judge(&self, groups: Range<u64>) -> Result<SegmentProof, InvalidSegment> {
        PulseRun::judge(self, &self.segment(groups))
    }

    /// The same for groups of any run.
    pub fn judge_segment(&self, segment: &CaptureGroups) -> Result<SegmentProof, InvalidSegment> {
        PulseRun::judge(self, segment)
    }

    /// Everything that another run could pass on by mistake while pulses run.
    pub fn refuse_evidence_of(&mut self, other: &Self, group: Option<&Vec<Option<Delivery>>>) {
        let now = self.clock.at(self.now);
        if let Some(group) = group {
            let cameras = self.cameras;
            let mut group = group.clone();
            group.resize(cameras, None);
            PulseRun::observe(self, other.capture, &group, now).unwrap_err();
        }
        let reading = PulseReading {
            capture: other.capture,
            pulse_count: 7,
            began: now,
            ended: now,
        };
        let refused = self.read_pulses(reading);
        assert!(matches!(refused, Err(Refused::OtherCapture(_))));
    }

    /// The same at the stop.
    pub fn refuse_boundaries_of(&mut self, other: &Self) {
        let received = vec![self.groups.len(); self.cameras];
        self.stop_of(other.capture, self.groups.len(), &received, false)
            .unwrap_err();
        self.give_up_of(other.capture).unwrap_err();
    }

    /// The counts do not settle.
    pub fn stop_unsettled(&mut self) {
        self.give_up_of(self.capture).unwrap();
    }

    fn give_up_of(&mut self, capture: CaptureId) -> Result<(), WrongBoundary> {
        let reason = UnsettledReason::CountsChanged;
        let cameras = self.cameras;
        self.give_up(Unsettled {
            capture,
            cameras,
            reason,
        })
    }

    /// The program stops waiting for quiet counts.
    pub fn give_up(&mut self, unsettled: Unsettled) -> Result<(), WrongBoundary> {
        let read = self.stop_generator();
        let end = self.stopped().stop(Err(unsettled), read)?;
        self.report_end(end);
        Ok(())
    }

    /// Counts of this capture that may not be for its cameras.
    pub fn try_to_stop(&mut self, pulses: usize, received: &[usize]) -> Result<(), WrongBoundary> {
        self.stop_of(self.capture, pulses, received, false)
    }

    /// `unwatched` if so much time passed since the last reading that the counter may
    /// have wrapped any number of times.
    pub fn stop_counted(&mut self, pulses: usize, received: &[usize], unwatched: bool) {
        self.stop_of(self.capture, pulses, received, unwatched)
            .unwrap();
    }

    pub fn stop_of_another_capture(&mut self, pulses: usize, received: &[usize], unwatched: bool) {
        let another = CaptureId(self.capture.0 ^ 1 << 40);
        self.give_up_of(another).unwrap_err();
        let refused = self.stop_of(another, pulses, received, unwatched);
        refused.unwrap_err();
    }

    fn stop_of(
        &mut self,
        capture: CaptureId,
        pulses: usize,
        received: &[usize],
        unwatched: bool,
    ) -> Result<(), WrongBoundary> {
        let mut read = self.stop_generator();
        if unwatched {
            read = self.wait(40_000.0);
        }
        let end = boundary(capture, pulses, received);
        let end = self.stopped().stop(Ok(end), read)?;
        self.report_end(end);
        Ok(())
    }

    fn report_end(&mut self, end: RunEnd) {
        let (audit, contradiction) = end.into_parts();
        assert_eq!(Some(&audit), self.audit());
        self.report(contradiction);
    }

    /// Returns a time after which the program has every reading.
    pub fn stop_generator(&mut self) -> HostNanos {
        let began = self.clock.at(self.now);
        if let Some(run) = self.running.take() {
            self.stopped = Some(run.stop_generator(began, || ()).0);
        }
        self.wait(1000.0)
    }

    fn stopped(&mut self) -> &mut StoppedRun {
        self.stopped.as_mut().unwrap()
    }

    fn wait(&mut self, periods: f64) -> HostNanos {
        self.now += (periods * 1e9 / self.rate_hz) as i64;
        self.pass_readings();
        self.clock.at(self.now)
    }

    fn pass_readings(&mut self) {
        while let Some((reading, pulses)) = self
            .readings
            .pop_front_if(|(reading, _)| reading.passed <= self.now)
        {
            if reading.told.is_some() {
                let _ = self.try_to_read(&reading, pulses);
            } else {
                self.read(&reading, pulses);
            }
        }
    }

    /// Passes on a reading that finds this number of pulses.
    pub fn read(&mut self, reading: &Reading, pulses: usize) {
        self.try_to_read(reading, pulses).unwrap();
    }

    /// The same with a number that may not be possible.
    pub fn try_to_read(&mut self, reading: &Reading, pulses: usize) -> Result<(), PulseCountError> {
        let reading = PulseReading {
            capture: self.capture,
            pulse_count: raw(pulses),
            began: self.clock.at(reading.began),
            ended: self.clock.at(reading.ended),
        };
        let counted = PulseRun::read_pulses(self, reading);
        let counted = counted.map_err(|refused| match refused {
            Refused::Failed(error) => error,
            Refused::OtherCapture(_) => unreachable!("the reading is of this capture"),
        })?;
        let (_, contradiction) = counted.into_parts();
        self.report(contradiction);
        self.taken.push(Taken {
            pulses,
            began: reading.began,
            ended: reading.ended,
            groups: self.groups.len(),
        });
        Ok(())
    }
}

/// An item of a list that starts again at its end, or 0 if there is none.
fn nth<T: Copy + Default>(items: &[T], index: usize) -> T {
    let item = items.get(index % items.len().max(1));
    item.copied().unwrap_or_default()
}

/// The clock of the host.
struct Clock {
    first_pulse: HostNanos,
    period_ns: i64,
    fast_ppm: Vec<i64>,
}

impl Clock {
    /// `ns` is a time since the first pulse.
    fn at(&self, ns: i64) -> HostNanos {
        let (periods, rest) = (ns.div_euclid(self.period_ns), ns.rem_euclid(self.period_ns));
        let count = self.fast_ppm.len().max(1) as i64;
        let (rounds, current) = (
            periods.div_euclid(count),
            periods.rem_euclid(count) as usize,
        );
        let sum = |ppm: &[i64]| ppm.iter().copied().map(i128::from).sum::<i128>();
        let whole = i128::from(rounds) * sum(&self.fast_ppm)
            + sum(self.fast_ppm.get(..current).unwrap_or_default());
        let fast = whole * i128::from(self.period_ns)
            + i128::from(nth(&self.fast_ppm, current)) * i128::from(rest);
        let ns = i128::from(ns) + fast.div_euclid(1_000_000);
        HostNanos(self.first_pulse.0.saturating_add_signed(ns as i64))
    }
}

impl Rig {
    pub fn at(rate_hz: f64, cameras: Vec<Camera>) -> Self {
        static CAPTURES: AtomicU64 = AtomicU64::new(0);
        Self {
            capture: CaptureId(CAPTURES.fetch_add(1, Ordering::Relaxed)),
            rate_hz,
            slow_ppm: 0.0,
            later_ppm: None,
            moved_ns: None,
            counter_ns: Vec::new(),
            cameras,
            early_ns: Vec::new(),
            host: Host::default(),
        }
    }

    pub fn rate(&self) -> FrameRate {
        FrameRate::from_hz(self.rate_hz).unwrap()
    }

    pub fn begin(&self) -> Run {
        let timings: Vec<_> = self.cameras.iter().map(Camera::timing).collect();
        let nothing = vec![0; self.cameras.len()];
        let pulses: Vec<i64> = self.pulses_ns().collect();
        let readings = self.host.readings.clone().unwrap_or_else(|| {
            let mut pulses: Vec<_> = pulses.iter().map(|ns| Reading::at(ns - 1000)).collect();
            pulses.extend(pulses.last().map(|last| Reading::at(last.began + 2000)));
            pulses
        });
        let shown_ns = self.shown_ns();
        let count = |reading: &Reading| shown_ns.partition_point(|&ns| ns <= reading.counted);
        // More than any time before the first pulse.
        let first_pulse = HostNanos(1 << 60);
        let before = HostNanos(first_pulse.0 - 1_000_000);
        let baseline = boundary(self.capture, 0, &nothing);
        Run {
            capture: self.capture,
            cameras: self.cameras.len(),
            rate_hz: self.rate_hz,
            running: PulseRun::begin(self.capture, self.rate(), &timings, baseline, before).ok(),
            stopped: None,
            clock: Clock {
                first_pulse,
                period_ns: self.rate().period_ns(),
                fast_ppm: self.host.fast_ppm.clone(),
            },
            latencies_ns: self.host.latencies_ns.clone(),
            waits_ns: self.host.waits_ns.clone(),
            readings: readings
                .iter()
                .map(|reading| (*reading, reading.told.unwrap_or_else(|| count(reading))))
                .collect(),
            received: 0,
            now: 0,
            groups: Vec::new(),
            contradictions: Vec::new(),
            taken: Vec::new(),
        }
    }

    /// Times of all pulses since the first one, rounded down.
    pub fn pulses_ns(&self) -> impl Iterator<Item = i64> {
        (0..self.cameras[0].deviations.len()).map(|pulse| self.pulse_ns(pulse) as i64)
    }

    fn pulse_ns(&self, pulse: usize) -> i128 {
        // The generator is off by a part of its rate, not of its period.
        let period_fs = |slow_ppm| (1e15 / (self.rate_hz * (1.0 - slow_ppm / 1e6))) as i128;
        let (change, later_ppm) = self.later_ppm.unwrap_or((usize::MAX, 0.0));
        let before = pulse.min(change) as i128 * period_fs(self.slow_ppm);
        let after = pulse.saturating_sub(change) as i128 * period_fs(later_ppm);
        let moved_ns = self.moved_ns.filter(|&(first, _)| pulse >= first);
        (before + after) / 1_000_000 - i128::from(moved_ns.map_or(0, |(_, ns)| ns))
    }

    /// When the counter shows each pulse. It counts one after the other.
    pub fn shown_ns(&self) -> Vec<i64> {
        let delays = self.counter_ns.iter().copied().chain(std::iter::repeat(0));
        let shown = self.pulses_ns().zip(delays);
        shown
            .scan(i64::MIN, |last, (pulse, delay)| {
                *last = (*last).max(pulse + delay);
                Some(*last)
            })
            .collect()
    }

    /// Rounded down, so a frame comes up to 1 ns earlier than its deviation says.
    fn transfer_ns(&self, camera: &Camera, pulse: usize) -> u64 {
        let pulse_ns = self.pulse_ns(pulse);
        // The settings are rounded to 1 ns as well.
        let frame_ns = ((camera.exposure_us + camera.readout_us) * 1000.0).round() as i128;
        (i128::from(FIRST_PULSE_NS) + pulse_ns + frame_ns + i128::from(camera.deviations[pulse]))
            .try_into()
            .unwrap()
    }

    /// A constant part of all transfers, so that no frame ends before exposure and
    /// readout although it may come earlier than expected.
    fn link_ns(&self) -> u64 {
        let deviations = self.cameras.iter().flat_map(|camera| &camera.deviations);
        deviations.min().map_or(0, |least| (-least).max(0) as u64)
    }

    /// Gives the end of a transfer on the clock of the frame grabber.
    pub fn timestamps_ns(&self) -> impl Fn(&Camera, usize) -> DeviceNanos {
        let link_ns = self.link_ns();
        move |camera, pulse| {
            let early_ns = nth(&self.early_ns, pulse);
            DeviceNanos(self.transfer_ns(camera, pulse) + link_ns - early_ns)
        }
    }

    /// Groups as a receiver sees them: the next frame of every camera, with
    /// numbers that hide the skipped pulses.
    pub fn groups(&self) -> Vec<Vec<Option<Delivery>>> {
        let answered: Vec<_> = self.cameras.iter().map(Camera::answered).collect();
        let timestamp_ns = self.timestamps_ns();
        let count = answered.iter().map(Vec::len).min().unwrap_or(0);
        (0..count)
            .map(|group| {
                let frames = self.cameras.iter().zip(&answered);
                frames
                    .map(|(camera, answered)| {
                        Some(Delivery {
                            number: group as u64 + 1,
                            timestamp_ns: Some(timestamp_ns(camera, answered[group])),
                        })
                    })
                    .collect()
            })
            .collect()
    }

    /// Pulse that a camera shows in a group.
    pub fn pulse(&self, camera: usize, group: usize) -> usize {
        self.cameras[camera].answered()[group]
    }

    /// Whether the frames of a group show different pulses.
    pub fn is_torn(&self, group: usize) -> bool {
        (0..self.cameras.len()).any(|camera| self.pulse(camera, group) != self.pulse(0, group))
    }

    /// Compares pulses and frames of the whole run.
    pub fn stop(&self, run: &mut Run) {
        let received: Vec<_> = self.cameras.iter().map(|c| c.answered().len()).collect();
        self.stop_with(run, &received);
    }

    /// The same if this many frames were received. A run of another rig refuses it.
    pub fn stop_with(&self, run: &mut Run, received: &[usize]) {
        let pulses = self.cameras[0].deviations.len();
        let _ = run.stop_of(self.capture, pulses, received, false);
    }
}

/// Raw value of a counter that wraps on the way.
fn raw(pulses: usize) -> u64 {
    (65_530 + pulses as u64) % 65_536
}

fn boundary(capture: CaptureId, pulses: usize, received: &[usize]) -> QuietBoundary {
    let cameras = received.iter().map(|&received| CameraDeliveries {
        received: received as u64,
        queued: 0,
    });
    let reading = BoundaryReading {
        capture,
        pulse_count: raw(pulses),
        cameras: cameras.collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}
