//! A camera group that answers pulses, for tests of the pairing monitor.

use std::{
    collections::BTreeSet,
    ops::{Deref, Range},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use cam_recorder_timing::{
    AuditDecision, BoundaryReading, CameraDeliveries, CameraTiming, CaptureGroups, CaptureId,
    Delivery, FrameRate, GroupStatus, InvalidSegment, PairingFault, PulseRun, QuietBoundary,
    Refused, SegmentProof, Unsettled, UnsettledReason, WrongBoundary,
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

/// A run that is given groups and readings of its own capture.
pub struct Run {
    capture: CaptureId,
    rate_hz: f64,
    run: PulseRun,
    /// What the run has handed out for each group.
    groups: Vec<CaptureGroups>,
}

impl Deref for Run {
    type Target = PulseRun;

    fn deref(&self) -> &PulseRun {
        &self.run
    }
}

impl Run {
    pub fn observe(
        &mut self,
        deliveries: &[Option<Delivery>],
    ) -> Result<GroupStatus, PairingFault> {
        let received = self.run.observe(self.capture, deliveries).unwrap();
        self.groups.push(received.group);
        received.status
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
        self.run.judge(&self.segment(groups))
    }

    /// The same for groups of any run.
    pub fn judge_segment(&self, segment: &CaptureGroups) -> Result<SegmentProof, InvalidSegment> {
        self.run.judge(segment)
    }

    /// Everything that another run could pass on by mistake.
    pub fn refuse_evidence_of(&mut self, other: &Self, group: Option<&Vec<Option<Delivery>>>) {
        if let Some(group) = group {
            let cameras = self.pairing().camera_count();
            let mut group = group.clone();
            group.resize(cameras, None);
            self.run.observe(other.capture, &group).unwrap_err();
        }
        let sample = self.run.sample_pulses(other.capture, 7, Duration::ZERO);
        assert!(matches!(sample, Err(Refused::OtherCapture(_))));
        let received = vec![self.groups.len(); self.pairing().camera_count()];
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
        self.give_up(Unsettled { capture, reason })
    }

    /// The program stops waiting for quiet counts.
    pub fn give_up(&mut self, unsettled: Unsettled) -> Result<(), WrongBoundary> {
        let stopped = self.run.stop(Err(unsettled), Duration::from_secs(1));
        stopped.map(drop)
    }

    /// Counts of this capture that may not be for its cameras.
    pub fn try_to_stop(&mut self, pulses: usize, received: &[usize]) -> Result<(), WrongBoundary> {
        let stopped = self.stop_of(self.capture, pulses, received, false);
        stopped.map(drop)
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
    ) -> Result<&AuditDecision, WrongBoundary> {
        let periods = if unwatched { 40_000 } else { pulses };
        let elapsed = Duration::from_secs_f64(periods as f64 / self.rate_hz);
        self.run
            .stop(Ok(boundary(capture, pulses, received)), elapsed)
    }
}

#[derive(Clone, Debug)]
pub struct Rig {
    pub capture: CaptureId,
    pub rate_hz: f64,
    /// By how much the rate of the generator is lower than the applied one.
    pub slow_ppm: f64,
    pub cameras: Vec<Camera>,
}

impl Rig {
    pub fn at(rate_hz: f64, cameras: Vec<Camera>) -> Self {
        static CAPTURES: AtomicU64 = AtomicU64::new(0);
        Self {
            capture: CaptureId(CAPTURES.fetch_add(1, Ordering::Relaxed)),
            rate_hz,
            slow_ppm: 0.0,
            cameras,
        }
    }

    pub fn rate(&self) -> FrameRate {
        FrameRate::from_hz(self.rate_hz).unwrap()
    }

    pub fn begin(&self) -> Run {
        let timings: Vec<_> = self.cameras.iter().map(Camera::timing).collect();
        let nothing = vec![0; self.cameras.len()];
        let baseline = boundary(self.capture, 0, &nothing);
        Run {
            capture: self.capture,
            rate_hz: self.rate_hz,
            run: PulseRun::begin(self.capture, self.rate(), &timings, baseline).unwrap(),
            groups: Vec::new(),
        }
    }

    /// Rounded down, so a frame comes up to 1 ns earlier than its deviation says.
    pub fn transfer_ns(&self, camera: &Camera, pulse: usize) -> u64 {
        // The generator is off by a part of its rate, not of its period.
        let real_hz = self.rate_hz * (1.0 - self.slow_ppm / 1e6);
        let pulse_ns = pulse as i128 * (1e15 / real_hz) as i128 / 1_000_000;
        // The settings are rounded to 1 ns as well.
        let frame_ns = ((camera.exposure_us + camera.readout_us) * 1000.0).round() as i128;
        (i128::from(FIRST_PULSE_NS) + pulse_ns + frame_ns + i128::from(camera.deviations[pulse]))
            .try_into()
            .unwrap()
    }

    /// Groups as a receiver sees them: the next frame of every camera, with
    /// numbers that hide the skipped pulses.
    pub fn groups(&self) -> Vec<Vec<Option<Delivery>>> {
        let answered: Vec<_> = self.cameras.iter().map(Camera::answered).collect();
        let count = answered.iter().map(Vec::len).min().unwrap_or(0);
        (0..count)
            .map(|group| {
                let frames = self.cameras.iter().zip(&answered);
                frames
                    .map(|(camera, answered)| {
                        Some(Delivery {
                            number: group as u64 + 1,
                            timestamp_ns: Some(self.transfer_ns(camera, answered[group])),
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

/// Readings of a counter that wraps on the way.
fn boundary(capture: CaptureId, pulses: usize, received: &[usize]) -> QuietBoundary {
    let cameras = received.iter().map(|&received| CameraDeliveries {
        received: received as u64,
        queued: 0,
    });
    let reading = BoundaryReading {
        capture,
        pulse_count: (65_530 + pulses as u64) % 65_536,
        cameras: cameras.collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}
