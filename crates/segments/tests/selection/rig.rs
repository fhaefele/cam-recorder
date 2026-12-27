//! A selector with simulated cameras, a writer that never finishes by itself
//! and images that know whether they were released.
//!
//! The simulated cameras answer pulses. Only the real pairing check judges their
//! frames.

use cam_recorder_events::{
    Decision, DeviceNanos, ErrorType, EventId, Fault, FaultEvidence, HostNanos, RequestSource,
    SegmentRef,
};
use cam_recorder_model::SegmentWindow;
use cam_recorder_segments::*;
use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CameraTiming, CaptureGroups, CaptureId, FrameRate,
    PulseCountError, PulseReading, PulseRun, QuietBoundary, Refused,
};
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    num::NonZeroU64,
    rc::Rc,
    time::Duration,
};

/// The images that are not released yet, as (acquisition, group, camera).
#[derive(Clone, Default)]
pub struct Ledger(Rc<RefCell<Lent>>);
type Key = (u64, u64, usize);

#[derive(Default)]
struct Lent {
    images: BTreeSet<Key>,
    /// Groups with at least one image. The images of a group share a slot.
    groups: usize,
    most_groups: usize,
}

impl Lent {
    fn has_group(&self, (acquisition, group, _): Key) -> bool {
        let group = (acquisition, group, 0)..(acquisition, group + 1, 0);
        self.images.range(group).next().is_some()
    }
}

impl Ledger {
    pub fn lend(&self, key: Key) -> Image {
        let mut lent = self.0.borrow_mut();
        lent.groups += usize::from(!lent.has_group(key));
        lent.most_groups = lent.most_groups.max(lent.groups);
        assert!(lent.images.insert(key), "{key:?} was lent twice");
        Image {
            key,
            ledger: self.clone(),
        }
    }

    pub fn live(&self, camera: usize) -> usize {
        let lent = self.0.borrow();
        lent.images.iter().filter(|(.., c)| *c == camera).count()
    }

    pub fn groups(&self) -> usize {
        self.0.borrow().groups
    }

    /// The most groups that were held at once, with the one that arrives.
    pub fn most_groups(&self) -> usize {
        self.0.borrow().most_groups
    }
}

/// Counts as released when it is dropped. It cannot be cloned.
pub struct Image {
    pub key: Key,
    ledger: Ledger,
}

impl Drop for Image {
    fn drop(&mut self) {
        let mut lent = self.ledger.0.borrow_mut();
        assert!(lent.images.remove(&self.key), "{:?} came twice", self.key);
        lent.groups -= usize::from(!lent.has_group(self.key));
    }
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.key)
    }
}

pub fn window(pre: u32, post: u32) -> SegmentWindow {
    SegmentWindow::new(pre, post).unwrap()
}

pub fn camera_id(camera: usize) -> String {
    format!("cam-{}", ["red", "green", "blue", "grey"][camera])
}

pub fn damage(kind: DamageKind) -> Damage {
    Damage {
        kind,
        error_code: None,
        error_description: None,
    }
}

/// The frame of a camera, whose image is good.
pub fn good(group: &mut Group<Image>, camera: usize) -> &mut Frame<Image> {
    good_frame(&mut group.frames[camera])
}

pub fn good_frame(slot: &mut Option<Received<Image>>) -> &mut Frame<Image> {
    slot.as_mut().unwrap().as_mut().unwrap()
}

/// Damages the image of a camera. Everything else stays known.
pub fn fail(group: &mut Group<Image>, camera: usize, kind: DamageKind) -> &mut FailedFrame {
    damage_frame(&mut group.frames[camera], kind)
}

pub fn damage_frame(slot: &mut Option<Received<Image>>, kind: DamageKind) -> &mut FailedFrame {
    let frame = slot.take().unwrap().unwrap();
    let failed = FailedFrame {
        frame_id: Some(frame.frame_id),
        timestamp_ns: frame.timestamp_ns,
        received_ns: Some(frame.received_ns),
        damage: damage(kind),
    };
    slot.insert(Err(failed)).as_mut().unwrap_err()
}

/// A fault that the groups do not show. Different reasons are different faults.
pub fn fault(reason: &str) -> Fault {
    Fault {
        reason: reason.into(),
        evidence: FaultEvidence::AcquisitionError {
            error_type: ErrorType::Hardware,
        },
    }
}

/// The identifier of the frame before the first one that can be recorded.
const SETTLED_ID: u64 = 100;

const EXPOSURE_US: f64 = 4000.0;
const READOUT_US: f64 = 4680.0;
/// From a pulse to the end of its transfer.
const FRAME_NS: u64 = 8_680_000;
/// End of the first transfer on the clock of the frame grabber.
const FIRST_TRANSFER_NS: i64 = 7_000_000_000;

pub struct Rig {
    pub selector: Selector<Image>,
    pub ledger: Ledger,
    pub cameras: usize,
    pub acquisition: u64,
    /// Added to the frame numbers of a camera, for gaps.
    pub lost_ids: Vec<u64>,
    /// How many pulses have no frame in any group, because the camera did not
    /// answer them or the driver lost the frame.
    pub skipped: Vec<u64>,
    /// How many groups have no frame of the camera.
    pub silent: Vec<u64>,
    /// How late the next frames of a camera are, in hundredths of a period.
    pub delays: Vec<VecDeque<i64>>,
    /// How far the clock of the timestamps of a camera has gone back.
    pub clock_back_ns: Vec<u64>,
    /// The index of the next group.
    pub next_group: u64,
    /// Read the pulse counter just before every pulse. This proves an undisturbed
    /// group as soon as it is received.
    pub reads: bool,
    /// The last count that was read.
    pub last_count: u64,
    /// The host clock at the first pulse.
    first_pulse: HostNanos,
    rate: FrameRate,
    clock: u64,
    /// Every complete group, in any acquisition.
    pub boundaries: Vec<CaptureGroups>,
    published: Vec<Clearance>,
}

impl Rig {
    /// Settled at 50 Hz, with recovery after a fault.
    pub fn new(cameras: usize, pre: u32, post: u32, capacity: u64) -> Self {
        Self::with(cameras, window(pre, post), capacity, true)
    }

    pub fn without_recovery(cameras: usize, pre: u32, post: u32, capacity: u64) -> Self {
        Self::with(cameras, window(pre, post), capacity, false)
    }

    fn with(cameras: usize, window: SegmentWindow, capacity: u64, auto_recovery: bool) -> Self {
        let mut rig = Self::unsettled(cameras, window, capacity, auto_recovery, 50.0);
        rig.settle();
        rig
    }

    pub fn unsettled(
        cameras: usize,
        window: SegmentWindow,
        capacity: u64,
        auto_recovery: bool,
        hz: f64,
    ) -> Self {
        let rate = FrameRate::from_hz(hz).unwrap();
        let ids = (0..cameras).map(camera_id).collect();
        let capacity = NonZeroU64::new(capacity).unwrap();
        let first_pulse = HostNanos(1_000_000_000);
        let start = start(CaptureId(1), cameras, window, rate, first_pulse);
        let clock = 1000;
        Self {
            selector: Selector::new(ids, capacity, auto_recovery, HostNanos(clock), start).unwrap(),
            ledger: Ledger::default(),
            cameras,
            acquisition: 1,
            lost_ids: vec![0; cameras],
            skipped: vec![0; cameras],
            silent: vec![0; cameras],
            delays: vec![VecDeque::new(); cameras],
            clock_back_ns: vec![0; cameras],
            next_group: 0,
            reads: true,
            last_count: 0,
            first_pulse,
            rate,
            clock,
            boundaries: Vec::new(),
            published: Vec::new(),
        }
    }

    pub fn capture(&self) -> CaptureId {
        CaptureId(self.acquisition)
    }

    /// Reports a fault that no group shows. Returns whether it is new.
    pub fn fault(&mut self, reason: &str, first_group: u64, after: AfterFault) -> bool {
        let capture = self.capture();
        let fault = fault(reason);
        let reported = self.selector.fault(capture, fault, first_group, after);
        reported.unwrap()
    }

    pub fn settling_groups(&self) -> u64 {
        PulseRun::settling_groups(self.rate)
    }

    pub fn settle(&mut self) {
        self.groups(self.settling_groups() as usize);
    }

    pub fn now(&mut self) -> HostNanos {
        self.clock += 10;
        HostNanos(self.clock)
    }

    /// The pulses until all frames of the groups so far were exposed.
    pub fn pulses(&self) -> u64 {
        self.next_group + self.skipped.iter().max().unwrap()
    }

    /// The host clock just before the next pulse.
    pub fn host_now(&self) -> HostNanos {
        HostNanos(self.first_pulse.0 + self.periods(self.pulses()) - 1000)
    }

    fn periods(&self, count: u64) -> u64 {
        count * self.rate.period_ns() as u64
    }

    /// The next group. Cameras are received one nanosecond after another.
    pub fn next(&mut self) -> Group<Image> {
        let index = self.next_group;
        self.next_group += 1;
        let period = self.rate.period_ns();
        let settling = self.settling_groups();
        let frame = |camera: usize| {
            let delay = self.delays[camera].pop_front().unwrap_or(0) * period / 100;
            let pulse = index + self.skipped[camera];
            let transfer = FIRST_TRANSFER_NS + pulse as i64 * period + delay;
            Some(Ok(Frame {
                frame_id: SETTLED_ID + 1 + index + self.lost_ids[camera] - settling,
                timestamp_ns: Some(DeviceNanos(transfer.try_into().unwrap())),
                received_ns: HostNanos(0),
                image: self.ledger.lend((self.acquisition, index, camera)),
            }))
        };
        let mut frames: Vec<_> = (0..self.cameras).map(frame).collect();
        let times = frames
            .iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.timestamp_ns);
        let last = times.max().unwrap().0 + FRAME_NS;
        let received = self.first_pulse.0 + last - FIRST_TRANSFER_NS as u64;
        for (camera, frame) in (0..).zip(frames.iter_mut().flatten().flatten()) {
            frame.received_ns = HostNanos(received + camera);
        }
        for (frame, back_ns) in frames
            .iter_mut()
            .flatten()
            .flatten()
            .zip(&self.clock_back_ns)
        {
            frame.timestamp_ns = frame.timestamp_ns.map(|time| DeviceNanos(time.0 - back_ns));
        }
        self.clock = self.clock.max(received + self.cameras as u64);
        Group {
            capture: CaptureId(self.acquisition),
            frames,
        }
    }

    pub fn observe(&mut self) -> Observed {
        let group = self.next();
        self.observe_group(group)
    }

    pub fn observe_group(&mut self, group: Group<Image>) -> Observed {
        self.count_silent(&group);
        self.observe_counted(group)
    }

    pub fn count_silent(&mut self, group: &Group<Image>) {
        for (silent, frame) in self.silent.iter_mut().zip(&group.frames) {
            *silent += u64::from(frame.is_none());
        }
    }

    /// Observes a group whose missing frames were counted before.
    pub fn observe_counted(&mut self, group: Group<Image>) -> Observed {
        let mut observed = self.selector.observe(group).unwrap();
        if self.reads {
            let fault = self.read_pulses(self.pulses());
            observed.faults.extend(fault);
        }
        let boundary = self.selector.boundary().map(|b| b.group.clone());
        self.boundaries.extend(boundary);
        observed
    }

    /// Reads the counter just before the next pulse.
    pub fn read_pulses(&mut self, pulses: u64) -> Option<Fault> {
        self.last_count = pulses;
        self.try_reading(pulses).unwrap()
    }

    pub fn try_reading(&mut self, pulses: u64) -> Result<Option<Fault>, Refused<PulseCountError>> {
        let now = self.host_now();
        let reading = PulseReading {
            capture: self.capture(),
            pulse_count: pulses % 65_536,
            began: now,
            ended: now,
        };
        self.selector.read_pulses(reading)
    }

    pub fn longest_wait(&self) -> Duration {
        PulseRun::longest_wait(self.rate)
    }

    pub fn hand_over(&mut self) -> Result<Handoff<Image>, Waiting> {
        self.selector.hand_over()
    }

    /// The driver loses frames of a camera before the next group.
    pub fn lose(&mut self, camera: usize, frames: u64) {
        self.lost_ids[camera] += frames;
        self.skipped[camera] += frames;
    }

    /// Observes groups that show no fault.
    pub fn groups(&mut self, count: usize) {
        for _ in 0..count {
            assert_eq!(self.observe().faults, []);
        }
    }

    /// The next group is not proven before the one after it.
    pub fn delay_next(&mut self) {
        self.delays[0].push_back(60);
    }

    /// Stops the pulses. The counts are those that the hardware would show.
    /// Returns whether they are a fault of their own.
    pub fn end(&mut self) -> bool {
        self.end_after(self.pulses()).is_some()
    }

    pub fn end_after(&mut self, pulses: u64) -> Option<Fault> {
        self.end_showing(pulses, pulses)
    }

    /// The counter shows `count` after that many `pulses`.
    pub fn end_showing(&mut self, count: u64, pulses: u64) -> Option<Fault> {
        let missing = self.skipped.iter().zip(&self.silent);
        let received = missing.map(|(skipped, silent)| pulses.saturating_sub(skipped + silent));
        let end = boundary(self.capture(), count, received);
        let read = self.stop_generator();
        self.selector.end_acquisition(Ok(end), read).unwrap()
    }

    /// Returns a time at which the counts are quiet.
    pub fn stop_generator(&mut self) -> HostNanos {
        let now = self.host_now();
        self.selector.stop_generator(now, || ());
        HostNanos(now.0 + self.periods(2))
    }

    /// Stops the pulses, but the counts cannot be read.
    pub fn end_unread(&mut self) -> bool {
        let end = Err(NoFinalCounts::Failed {
            capture: self.capture(),
            error: "no pulse count".into(),
        });
        let read = self.stop_generator();
        let ended = self.selector.end_acquisition(end, read);
        ended.unwrap().is_some()
    }

    pub fn key_press(&mut self) -> TriggerRequest {
        TriggerRequest {
            source: RequestSource::Keyboard,
            detected_ns: self.now(),
            configured_input: "Ctrl+R".into(),
            began_while_filling: false,
            route: None,
        }
    }

    pub fn commitment(&mut self) -> Commitment {
        let number = self.selector.next_recording_number();
        Commitment {
            boundary_group: self.boundaries.last().unwrap().clone(),
            segment: SegmentRef {
                event_id: EventId::new(format!("/data/clip-{number}.h5")).unwrap(),
                capture_acquisition_index: NonZeroU64::new(self.acquisition).unwrap(),
                configuration_revision: 0,
            },
            decided_ns: self.now(),
            committed_ns: self.now(),
        }
    }

    pub fn switch(&mut self, failure: Option<&str>) -> OutputSwitch {
        OutputSwitch {
            started_ns: self.now(),
            completed_ns: self.now(),
            failure: failure.map(Into::into),
        }
    }

    /// Switches the output to high if the request is accepted.
    pub fn commit(&mut self, ticket: Ticket) -> Decision {
        let commitment = self.commitment();
        let decision = self.selector.commit(ticket, commitment).unwrap();
        if let Decision::Accepted { .. } = decision {
            let high = self.switch(None);
            self.selector.acknowledged_high(high).unwrap();
        }
        decision
    }

    pub fn decide(&mut self, request: TriggerRequest) -> Decision {
        let now = self.now();
        match self.selector.request(request, now) {
            Admission::Admitted(ticket) => self.commit(ticket),
            Admission::Refused(decision) => decision,
        }
    }

    pub fn admit(&mut self) -> Ticket {
        let request = self.key_press();
        let now = self.now();
        match self.selector.request(request, now) {
            Admission::Admitted(ticket) => ticket,
            Admission::Refused(decision) => panic!("refused: {}", answer(&decision)),
        }
    }

    pub fn low(&mut self) {
        let low = self.switch(None);
        self.selector.acknowledged_low(low).unwrap();
    }

    /// Accepts a request and finishes its acknowledgement.
    pub fn trigger(&mut self) {
        for clearance in std::mem::take(&mut self.published) {
            if let Err(NotReleased::StillHeld(clearance)) = self.selector.release(clearance) {
                self.published.push(clearance);
            }
        }
        let request = self.key_press();
        assert_eq!(answer(&self.decide(request)), "accepted");
        self.low();
    }

    /// The oldest segment with its final outcome. The next
    /// [`trigger`](Self::trigger) frees its slot if it is dropped by then.
    pub fn publish(&mut self) -> (Segment<Image>, SegmentOutcome) {
        let handoff = self.hand_over().unwrap();
        let written = &handoff.provisional_outcome;
        let cleared = self.selector.clear_for_publication(handoff.slot, written);
        let clearance = cleared.unwrap();
        let outcome = clearance.outcome().clone();
        self.published.push(clearance);
        (handoff.segment, outcome)
    }

    pub fn restart(&mut self, window: SegmentWindow) -> Result<(), RestartRefused> {
        let capture = CaptureId(self.acquisition + 1);
        let first_pulse = later(self.host_now(), Duration::from_secs(1));
        let start = start(capture, self.cameras, window, self.rate, first_pulse);
        self.selector.restart(start)?;
        self.first_pulse = first_pulse;
        self.acquisition += 1;
        self.next_group = 0;
        self.last_count = 0;
        self.lost_ids.fill(0);
        self.skipped.fill(0);
        self.silent.fill(0);
        self.delays.fill(VecDeque::new());
        self.clock_back_ns.fill(0);
        Ok(())
    }
}

pub fn start(
    capture: CaptureId,
    cameras: usize,
    window: SegmentWindow,
    frame_rate: FrameRate,
    first_pulse: HostNanos,
) -> AcquisitionStart {
    let timing = CameraTiming::new(EXPOSURE_US, READOUT_US).unwrap();
    AcquisitionStart {
        capture,
        window,
        frame_rate,
        cameras: vec![timing; cameras],
        baseline: boundary(capture, 0, std::iter::repeat_n(0, cameras)),
        baseline_read: first_pulse,
    }
}

/// How every reason starts that the pulse run gives for a contradiction.
pub const CONTRADICTION: &str = "imaWorx pulses and frames contradict each other: ";

pub fn later(time: HostNanos, by: Duration) -> HostNanos {
    HostNanos(time.0 + by.as_nanos() as u64)
}

pub fn boundary(
    capture: CaptureId,
    pulse_count: u64,
    received: impl Iterator<Item = u64>,
) -> QuietBoundary {
    let reading = BoundaryReading {
        capture,
        pulse_count: pulse_count % 65_536,
        cameras: received
            .map(|received| CameraDeliveries {
                received,
                queued: 0,
            })
            .collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}

pub fn answer(decision: &Decision) -> &str {
    match decision {
        Decision::Accepted { .. } => "accepted",
        Decision::Rejected { reason, .. } => reason.as_str(),
    }
}

pub fn frame_id(frame: &Received<Image>) -> u64 {
    match frame {
        Ok(frame) => frame.frame_id,
        Err(failed) => failed.frame_id.unwrap(),
    }
}

/// By camera. The first frame that can be recorded has number 1.
pub fn frame_ids(segment: &Segment<Image>) -> Vec<Vec<u64>> {
    let ids = |camera: &CameraFrames<Image>| {
        let ids = camera.frames.iter().map(frame_id);
        ids.map(|id| id - SETTLED_ID).collect()
    };
    segment.cameras().iter().map(ids).collect()
}

pub fn loss_texts(outcome: &SegmentOutcome) -> Vec<String> {
    outcome.losses().map(ToString::to_string).collect()
}
