//! Random sessions against rules that hold in every order of events.
//!
//! The simulation knows which pulse exposed a frame. The selector only gets the
//! frames, and the real pairing check judges them. Every camera can have an
//! incident in every group, also after earlier ones.

use crate::rig::*;
use cam_recorder_events::{Decision, DeviceNanos, Fault, FaultEvidence, HostNanos};
use cam_recorder_model::SegmentWindow;
use cam_recorder_segments::*;
use cam_recorder_timing::{CaptureId, PulseCountError, PulseReading, Refused};
use proptest::prelude::*;
use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

#[derive(Clone, Debug)]
enum Step {
    /// Longer than a segment waits for its proof, at 50 Hz.
    SomeSeconds,
    Group(Arrival),
    /// A group with a frame too few or too many.
    WrongGroup(WrongGroup),
    Request {
        old: bool,
        early: bool,
        meanwhile: Vec<Meanwhile>,
        end: DecisionEnd,
    },
    High {
        fails: bool,
    },
    Low {
        fails: bool,
    },
    HandOver,
    Publish(prop::sample::Index),
    /// A fault that no group shows, with the first group that it may concern,
    /// counted back from the newest one.
    CounterFault {
        groups_ago: u64,
        after: AfterFault,
    },
    /// Whether the pulse counter is read before every pulse from now on.
    Reads(bool),
    /// The counter is read once and still shows the last count.
    StuckCounter,
    /// The counter is read once and shows a count that cannot be true.
    ImpossibleCount {
        is_low: bool,
    },
    /// The clock of the timestamps goes back before the next group in which a frame shows it.
    ClockStep(ClockStep),
    /// The generator is stopped before anything else is.
    StopGenerator,
    /// Data of the last acquisition that was still on its way.
    Late,
    Unlock,
    Stop,
    /// Ends the acquisition and starts the next one, if the state allows it.
    Restart {
        counts: Counts,
        window: (u32, u32),
        reads: bool,
        /// The groups of the settling pairing check follow at once.
        settle: bool,
        last: LastData,
    },
    Reopen,
}

/// What comes after the generator was told to stop.
#[derive(Clone, Debug, Default)]
struct LastData {
    groups: Vec<Arrival>,
    /// The counter is read again. It may still show the count of the last reading.
    reading: Option<StillOld>,
    /// The program passes a group on after the counts of the end.
    late: Option<(Arrival, LateGroup)>,
}

type StillOld = bool;

#[derive(Clone, Copy, Debug, PartialEq)]
enum LateGroup {
    Counted,
    /// The counts are wrong, because its frames are not in them.
    NotCounted,
}

/// The counts after the pulses have stopped.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Counts {
    Right,
    /// They cannot be read.
    Unread,
    /// The driver has delivered fewer frames than the program has got.
    TooFewFrames,
    /// The number of pulses cannot be true.
    ImpossiblePulses,
}

#[derive(Clone, Copy, Debug)]
struct ClockStep {
    cameras: [bool; 4],
    back_ns: u64,
}

/// What happens to each camera in a group.
type Arrival = [Incident; 4];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Incident {
    Nothing,
    /// The frame is late and the next one is not.
    Delay,
    /// The camera skips pulses and its frame numbers stay consecutive.
    SkippedPulse,
    /// The frame comes before its pulse could have caused it.
    TooEarly,
    /// The driver loses frames without a report.
    Gap,
    /// The driver reports the frame as damaged and may not tell everything about it.
    Damage {
        has_number: bool,
        has_time: bool,
        has_receive_time: bool,
    },
    /// The image is good, but its time is unknown or before the last one.
    NoUsableTime {
        went_back: bool,
        gap: bool,
    },
    /// The camera delivers nothing before the deadline.
    Silence,
    /// The frame seems to have been received before the last one of the camera or together
    /// with it.
    OldReceiveTime {
        is_far: bool,
    },
}

#[derive(Clone, Debug)]
enum Meanwhile {
    Group(Arrival),
    OtherRequest,
    Unlock,
    Reopen,
    Stop,
}

#[derive(Clone, Copy, Debug)]
enum DecisionEnd {
    Commit,
    /// The boundary is the group before the newest one.
    CommitForOldBoundary,
    Timeout,
    NoName,
}

/// The camera whose frame is missing, or before whose frame another one is put.
#[derive(Clone, Copy, Debug)]
enum WrongGroup {
    Without(prop::sample::Index),
    /// It has the next number of that camera and comes in time.
    WithAnother(prop::sample::Index),
}

/// What the simulation knows about an accepted segment.
struct Expected {
    acquisition: u64,
    window: SegmentWindow,
    first_group: u64,
    acknowledgement_failed: bool,
}

/// A segment at a writer.
struct Writer {
    handoff: Handoff<Image>,
    /// The outcome in the file.
    written: SegmentOutcome,
    expected: Expected,
}

/// What happened in an acquisition that can speak against its segments.
#[derive(Default)]
struct Incidents {
    /// The first groups of the faults that no group shows.
    outside: Vec<u64>,
    /// Groups with a gap or with a frame that is damaged, missing or without a
    /// usable time.
    losses: Vec<u64>,
    /// By group and camera, the pulse that caused the frame.
    pulses: Vec<Vec<u64>>,
    /// The groups in which the camera was last late.
    late: [Option<u64>; 4],
    /// Receive time of the last frame of each camera.
    received: [u64; 4],
    /// The latest known timestamp of each camera.
    latest_time: [Option<DeviceNanos>; 4],
    /// The clock will go back.
    clock_step: Option<ClockStep>,
    has_clock_step: bool,
    /// Cameras with a frame that had a number.
    has_number: [bool; 4],
    /// A failed frame had none.
    is_unnumbered: bool,
    /// A camera did not answer a pulse, but numbers its frames as if it had.
    /// The first group with such a frame.
    skipped: Option<u64>,
    /// The timestamps contradicted each other.
    unclear: bool,
    /// The pulse counter was not always read.
    unread: bool,
    /// It has shown a wrong count.
    stuck: bool,
    /// The last count could not be true.
    refused: bool,
    /// The counter is lost after two impossible counts or a full comparison queue.
    lost: bool,
    /// The counter has shown a count that can be true.
    was_read: bool,
    /// A reversed receipt makes all later receipt times unknown to pairing.
    reversed_receipt: bool,
    /// A receive time went back before that, so no reading can prove anything.
    unprovable: bool,
    /// Pulses and frames cannot both be right.
    impossible: bool,
    /// The contradictions that were reported.
    contradictions: Vec<String>,
    /// The program could not use the frames of a group that the driver has counted.
    has_wrong_group: bool,
    /// The generator was told to stop.
    is_stopped: bool,
    /// Camera tuning has begun since the start.
    is_outdated: bool,
    /// How the acquisition ended, if it is over.
    ended: Option<Counts>,
    /// Cameras whose number of frames is known since the end. It does not contain
    /// those of later groups.
    counted: [bool; 4],
}

struct Session {
    rig: Rig,
    window: SegmentWindow,
    capacity: u64,
    auto_recovery: bool,
    /// Its frames can still become part of a segment.
    usable: bool,
    /// By acquisition, from 1.
    incidents: Vec<Incidents>,
    // Admission.
    closed: bool,
    reopened: HostNanos,
    stopped: bool,
    requests: u64,
    rejected: u64,
    rejections: Vec<(HostNanos, HostNanos, String)>,
    // Segments.
    accepted: VecDeque<Expected>,
    capturing: bool,
    accepted_count: u64,
    handed_over: u64,
    writers: Vec<Writer>,
    recorded: BTreeSet<(u64, usize, u64)>,
    published: Published,
}

/// How many segments were published with each outcome.
#[derive(Debug, Default)]
struct Published {
    valid: u64,
    invalid: u64,
    incomplete: u64,
    /// The outcome had changed since the handoff.
    changed: u64,
    /// Nothing had proven them in time.
    given_up: u64,
    /// Valid ones of an acquisition whose clock went back.
    valid_with_clock_step: u64,
    /// How many acquisitions had one contradiction, and how many had two.
    contradicted: [u64; 2],
}

impl Session {
    fn new(cameras: usize, (pre, post): (u32, u32), capacity: u64, auto_recovery: bool) -> Self {
        let window = window(pre, post);
        Self {
            rig: Rig::unsettled(cameras, window, capacity, auto_recovery, 50.0),
            window,
            capacity,
            auto_recovery,
            usable: true,
            incidents: vec![Incidents::default()],
            closed: false,
            // The rig starts then.
            reopened: HostNanos(1000),
            stopped: false,
            requests: 0,
            rejected: 0,
            rejections: Vec::new(),
            accepted: VecDeque::new(),
            capturing: false,
            accepted_count: 0,
            handed_over: 0,
            writers: Vec::new(),
            recorded: BTreeSet::new(),
            published: Published::default(),
        }
    }

    fn incidents(&mut self) -> &mut Incidents {
        self.incidents.last_mut().unwrap()
    }

    fn step(&mut self, step: Step) {
        let is_reading = matches!(step, Step::StuckCounter | Step::ImpossibleCount { .. });
        if is_reading && self.incidents().is_stopped {
            return;
        }
        match step {
            Step::Group(arrival) => self.group(&arrival),
            Step::WrongGroup(wrong) => {
                self.group_after(&[Incident::Nothing; 4], Some(wrong), |_| {});
            }
            Step::Request {
                old,
                early,
                meanwhile,
                end,
            } => self.request(old, early, meanwhile, end),
            Step::High { fails } => {
                let switch = self.rig.switch(fails.then_some("no readback"));
                if self.rig.selector.acknowledged_high(switch).is_ok() && fails {
                    self.accepted.back_mut().unwrap().acknowledgement_failed = true;
                }
            }
            Step::Low { fails } => {
                let switch = self.rig.switch(fails.then_some("stuck"));
                if self.rig.selector.acknowledged_low(switch).is_ok() && fails {
                    self.accepted.back_mut().unwrap().acknowledgement_failed = true;
                }
            }
            Step::HandOver => self.hand_over(),
            Step::Publish(index) if !self.writers.is_empty() => {
                self.publish(index.index(self.writers.len()));
            }
            Step::Publish(_) => {}
            Step::CounterFault { groups_ago, after } => {
                let first_group = self.rig.next_group.saturating_sub(groups_ago);
                let reason = format!("counter at {}", self.rig.now().0);
                assert!(self.rig.fault(&reason, first_group, after));
                self.incidents().outside.push(first_group);
                self.close(after);
            }
            Step::Reads(reads) => {
                let incidents = self.incidents();
                let may_read = !incidents.stuck && !incidents.is_stopped;
                self.rig.reads = reads && may_read;
                self.incidents().unread |= !reads;
            }
            Step::StuckCounter => self.stuck_counter(),
            Step::ImpossibleCount { is_low } => self.impossible_count(is_low),
            Step::ClockStep(step) => self.incidents().clock_step = Some(step),
            Step::StopGenerator => self.stop_generator(),
            Step::Late => self.late(),
            Step::SomeSeconds => {
                for _ in 0..265 {
                    self.group(&[Incident::Nothing; 4]);
                }
            }
            Step::Unlock => self.unlock(),
            Step::Stop => self.stop(),
            Step::Restart {
                counts,
                window,
                reads,
                settle,
                last,
            } => self.restart(counts, window, reads, settle, last),
            Step::Reopen => {
                let now = self.rig.now();
                if self.rig.selector.reopen(now).is_ok() {
                    let incidents = self.incidents();
                    assert!(!incidents.is_stopped && !incidents.is_outdated);
                    assert!(!self.stopped);
                    self.reopened = now;
                    let state = self.rig.selector.state();
                    self.closed = matches!(state, State::Draining | State::Tuning);
                    // The settings may change again.
                    self.incidents().is_outdated = self.closed;
                    assert!(self.closed || self.rig.selector.is_eligible());
                }
            }
        }
        self.check();
    }

    fn check(&self) {
        let selector = &self.rig.selector;
        let outstanding = selector.capacity().outstanding_segments;
        assert!(outstanding <= self.capacity);
        assert_eq!(
            outstanding,
            (self.accepted.len() + self.writers.len()) as u64
        );
        assert_eq!(selector.is_capturing(), self.capturing);
        let pre = self.window.pre_trigger_frames() as usize;
        // Tuning can make the window of new segments smaller.
        let written = self.writers.iter().map(|w| w.expected.window);
        let waiting = self.accepted.iter().map(|expected| expected.window);
        let segments = written.chain(waiting).map(|w| w.total_frames() as usize);
        assert!(self.rig.ledger.groups() <= segments.sum::<usize>() + pre);
        assert_eq!(self.requests, self.accepted_count + self.rejected);
    }

    fn group(&mut self, arrival: &Arrival) {
        self.group_after(arrival, None, |_| {});
    }

    /// `before` happens after the frames were delivered and before the group is
    /// observed.
    fn group_after(
        &mut self,
        arrival: &Arrival,
        wrong: Option<WrongGroup>,
        before: impl FnOnce(&mut Self),
    ) {
        let index = self.rig.next_group;
        // Late, lost or damaged in this group.
        let mut local = 0;
        let mut silent = Vec::new();
        let mut untimed = Vec::new();
        let mut went_back = Vec::new();
        for (camera, &what) in arrival.iter().enumerate().take(self.rig.cameras) {
            let incidents = self.incidents.last_mut().unwrap();
            let was_late = incidents.late[camera].is_some_and(|late| late + 1 == index);
            match what {
                Incident::SkippedPulse => {
                    self.rig.skipped[camera] += 1;
                    incidents.skipped.get_or_insert(index);
                }
                // Such a frame can make a skipped pulse look like a delay. No camera
                // sends one, so it only shows what a wrong clock does.
                Incident::TooEarly if incidents.skipped.is_none() => {
                    self.rig.delays[camera].push_back(-60);
                    incidents.unclear = true;
                }
                // Two late frames in a row have to come closer to their pulses.
                Incident::Delay if !was_late => {
                    self.rig.delays[camera].push_back(60);
                    incidents.late[camera] = Some(index);
                }
                // Nothing can be seen before the first number.
                Incident::Gap | Incident::NoUsableTime { gap: true, .. }
                    if incidents.has_number[camera] =>
                {
                    self.rig.lose(camera, 1);
                    local += 1;
                }
                Incident::Damage { .. } => local += 1,
                Incident::Silence => silent.push(camera_id(camera)),
                Incident::Nothing
                | Incident::TooEarly
                | Incident::OldReceiveTime { .. }
                | Incident::Delay
                | Incident::Gap
                | Incident::NoUsableTime { .. } => {}
            }
        }
        let mut group = self.rig.next();
        let incidents = self.incidents.last_mut().unwrap();
        for (camera, slot) in group.frames.iter_mut().enumerate() {
            let what = arrival[camera];
            if let Some(Ok(frame)) = slot {
                // The program gets every third group together with the next one.
                if comes_with_next(index) {
                    frame.received_ns = later(frame.received_ns, Duration::from_millis(20));
                }
                frame.received_ns.0 = frame.received_ns.0.max(incidents.received[camera] + 1);
            }
            match what {
                Incident::Damage {
                    has_number,
                    has_time,
                    has_receive_time,
                } => {
                    let failed = damage_frame(slot, DamageKind::Corrupt);
                    failed.frame_id = failed.frame_id.filter(|_| has_number);
                    failed.timestamp_ns = failed.timestamp_ns.filter(|_| has_time);
                    failed.received_ns = failed.received_ns.filter(|_| has_receive_time);
                }
                Incident::NoUsableTime { went_back, .. } => {
                    let time = went_back && incidents.latest_time[camera].is_some();
                    let time = time.then_some(DeviceNanos(1));
                    good_frame(slot).timestamp_ns = time;
                }
                Incident::OldReceiveTime { is_far } if incidents.received[camera] > 0 => {
                    let time = if is_far {
                        1
                    } else {
                        incidents.received[camera]
                    };
                    good_frame(slot).received_ns = HostNanos(time);
                    went_back.push(camera_id(camera));
                }
                Incident::Silence => *slot = None,
                _ => {}
            }
        }
        // Nobody looks at the times in a group with a wrong number of frames.
        if let Some(step) = incidents.clock_step
            && wrong.is_none()
            && step.is_shown_by(&group.frames, &incidents.latest_time)
        {
            incidents.clock_step = None;
            incidents.has_clock_step = true;
            for (camera, slot) in group.frames.iter_mut().enumerate() {
                if step.cameras[camera] {
                    self.rig.clock_back_ns[camera] += step.back_ns;
                    let time = match slot {
                        Some(Ok(frame)) => &mut frame.timestamp_ns,
                        Some(Err(failed)) => &mut failed.timestamp_ns,
                        None => continue,
                    };
                    *time =
                        time.map(|time| DeviceNanos(time.0.saturating_sub(step.back_ns).max(1)));
                }
            }
        }
        for (camera, slot) in group.frames.iter().enumerate() {
            let (number, time, received) = match slot {
                Some(Ok(frame)) => (
                    Some(frame.frame_id),
                    frame.timestamp_ns,
                    Some(frame.received_ns),
                ),
                Some(Err(failed)) => (failed.frame_id, failed.timestamp_ns, failed.received_ns),
                None => (None, None, None),
            };
            incidents.has_number[camera] |= number.is_some();
            incidents.is_unnumbered |= slot.is_some() && number.is_none();
            let latest = &mut incidents.latest_time[camera];
            if matches!(slot, Some(Ok(_))) && (time.is_none() || time <= *latest) {
                untimed.push(camera_id(camera));
            }
            *latest = time.max(*latest);
            if let Some(HostNanos(time)) = received {
                incidents.received[camera] = time;
            }
        }
        if let Some(wrong) = wrong {
            incidents.has_wrong_group = true;
            incidents.losses.push(index);
            wrong.apply(&mut group.frames);
        }
        let pulses = self.rig.skipped.iter().map(|skipped| index + skipped);
        let pulses = pulses.collect();
        let incidents = self.incidents();
        incidents.pulses.push(pulses);
        // Only the readings before it can still prove something while pulses run.
        incidents.reversed_receipt |= !went_back.is_empty();
        incidents.unread |= !went_back.is_empty();
        incidents.unprovable |= !went_back.is_empty() && !incidents.was_read;
        if local > 0 || !silent.is_empty() || !untimed.is_empty() || !went_back.is_empty() {
            incidents.losses.push(index);
        }
        // Only these can make the timestamps contradict each other.
        let may_mispair = incidents.skipped.is_some() || incidents.unclear;

        self.incidents().unread |= !self.rig.reads;
        self.rig.count_silent(&group);
        let mut counted = self.incidents().counted.iter().zip(&group.frames);
        let is_uncounted = counted.any(|(counted, frame)| *counted && frame.is_some());
        let is_uncounted = is_uncounted && !self.incidents().has_wrong_group;
        before(self);
        let observed = self.rig.observe_counted(group);
        self.incidents().refused &= !self.rig.reads;
        self.incidents().was_read |= self.rig.reads;
        let is_impossible = self.note_contradictions(&observed.faults);
        // Only a frame that came too early can contradict its own reading. A wrong count is
        // also compared with the groups that come later.
        let incidents = self.incidents();
        let may_be_uncounted =
            is_uncounted || incidents.has_wrong_group && incidents.ended.is_some();
        assert!(!is_impossible || incidents.unclear || may_be_uncounted || incidents.stuck);
        assert!(incidents.impossible || !is_uncounted);
        if observed.window_complete {
            assert!(self.usable && self.capturing);
            self.capturing = false;
        }
        let is_local = |fault: &&Fault| {
            matches!(
                fault.evidence,
                FaultEvidence::FailedObservation(_) | FaultEvidence::DeliveryIdDiscontinuity(_)
            )
        };
        let faults = &observed.faults;
        let found = faults.iter().filter(is_local).count();
        let mut others = faults.len() - found - usize::from(is_impossible);
        // After a receipt goes back the selector closes admission. The simulation
        // can keep feeding it groups whose receipt times no longer resolve readings.
        if others > 0 && self.incidents().reversed_receipt {
            let full = PulseCountError::GroupsTooFarBehind { readings: 1024 };
            if faults
                .iter()
                .any(|fault| fault.reason.ends_with(&full.to_string()))
            {
                assert!(self.closed && !self.usable && self.rig.reads && index >= 1024);
                assert!(!self.incidents().lost);
                self.lose_counter();
                others -= 1;
            }
        }
        if self.usable {
            assert_eq!(found, local, "{faults:?}");
            for camera in &silent {
                assert!(faults.iter().any(|fault| fault.reason.contains(camera)));
            }
            let clock = |fault: &&Fault| fault.reason.starts_with("the receive time of frames");
            let clock: Vec<_> = faults.iter().filter(clock).collect();
            assert_eq!(clock.len(), usize::from(!went_back.is_empty()));
            for camera in &went_back {
                assert!(clock[0].reason.contains(camera));
            }
            let count = |fault: &&Fault| fault.reason.starts_with("expected frames of");
            let count = faults.iter().filter(count).count();
            assert_eq!(count, usize::from(wrong.is_some()));
            for camera in &untimed {
                let names = |fault: &Fault| {
                    fault.reason.contains("FG timestamp") && fault.reason.contains(camera)
                };
                assert_eq!(faults.iter().filter(|fault| names(fault)).count(), 1);
            }
        }
        let is_expected = !silent.is_empty()
            || !untimed.is_empty()
            || !went_back.is_empty()
            || wrong.is_some()
            || may_mispair;
        assert!(others == 0 || is_expected, "{faults:?}");
        // The end has closed admission, and the next acquisition starts afresh.
        if !faults.is_empty() && self.incidents().ended.is_none() {
            let is_impossible_group = !went_back.is_empty() || wrong.is_some();
            self.close(if self.usable && is_impossible_group {
                AfterFault::Stop
            } else if self.auto_recovery {
                AfterFault::Recover
            } else if others == 0 && !is_impossible {
                AfterFault::FinishThenStop
            } else {
                AfterFault::Stop
            });
        }
    }

    fn stuck_counter(&mut self) {
        // The next reading of the right count would look like a jump.
        self.rig.reads = false;
        self.incidents().stuck = true;
        self.incidents().unread = true;
        let has_fault = self.closed;
        let count = self.rig.last_count;
        if self.incidents().lost {
            return self.refused_count(count);
        }
        self.incidents().refused = false;
        self.incidents().was_read = true;
        let fault = self.rig.read_pulses(count);
        if self.note_contradictions(fault.as_slice()) {
            self.close(if self.auto_recovery {
                AfterFault::Recover
            } else {
                AfterFault::Stop
            });
        }
        let newest = self.rig.next_group.checked_sub(1);
        let incidents = self.incidents();
        // Such a group is received only after the reading.
        let is_late = newest.is_some_and(|newest| {
            incidents.late.contains(&Some(newest)) || comes_with_next(newest)
        });
        // The counter may show the first pulse only after its frames have ended.
        let must_contradict = newest >= Some(count.max(1)) && !is_late && !has_fault;
        assert!(incidents.impossible || !must_contradict);
    }

    /// One changes nothing, and the next reading counts again. After two, none does.
    fn impossible_count(&mut self, is_low: bool) {
        let count = match is_low {
            true if self.rig.last_count > 0 => self.rig.last_count - 1,
            _ => self.rig.pulses() + 1000,
        };
        // The rig reads a right count with every group.
        let is_second = std::mem::replace(&mut self.incidents().refused, true);
        if self.incidents().lost || !is_second {
            return self.refused_count(count);
        }
        let fault = self.rig.try_reading(count).unwrap().unwrap();
        assert!(fault.reason.contains("can no longer be counted"));
        self.lose_counter();
    }

    fn lose_counter(&mut self) {
        self.rig.reads = false;
        let incidents = self.incidents();
        (incidents.lost, incidents.stuck, incidents.unread) = (true, true, true);
        self.close(if self.auto_recovery {
            AfterFault::Recover
        } else {
            AfterFault::Stop
        });
    }

    fn refused_count(&mut self, count: u64) {
        let refused = self.rig.try_reading(count);
        assert!(matches!(refused, Err(Refused::Failed(_))));
    }

    /// Returns whether there is a new one. Only missing frames leave room for a
    /// second one, and that is worse.
    fn note_contradictions(&mut self, faults: &[Fault]) -> bool {
        let found: Vec<_> = faults.iter().filter(|fault| contradicts(fault)).collect();
        for fault in &found {
            assert!(fault.reason.contains("cam-") || fault.reason.contains("groups were received"));
            let incidents = self.incidents();
            assert!(!incidents.impossible, "{fault:?} is too much");
            let is_worst = !fault.reason.ends_with("no timestamp shows why");
            assert!(is_worst || incidents.contradictions.is_empty());
            incidents.impossible = is_worst;
            incidents.contradictions.push(fault.reason.clone());
        }
        !found.is_empty()
    }

    /// Nothing of this may count now. The later steps would show it.
    fn late(&mut self) {
        let old = CaptureId(self.rig.acquisition - 1);
        let mut group = self.rig.next();
        // It is not a group of this acquisition.
        self.rig.next_group -= 1;
        self.rig.delays.iter_mut().for_each(VecDeque::clear);
        group.capture = old;
        // The clock goes on during a restart, so its times are older than all others.
        for frame in group.frames.iter_mut().flatten().flatten() {
            frame.timestamp_ns = Some(DeviceNanos(1));
        }
        let now = self.rig.host_now();
        let reading = PulseReading {
            capture: old,
            pulse_count: 1,
            began: now,
            ended: now,
        };
        let selector = &mut self.rig.selector;
        assert!(selector.observe(group).is_err());
        assert!(
            selector
                .read_pulses(reading)
                .is_err_and(|error| matches!(error, Refused::OtherCapture(_)))
        );
        let error = fault("late");
        assert!(selector.fault(old, error, 0, AfterFault::Stop).is_err());
        let counts = boundary(old, 1, std::iter::repeat_n(1, self.rig.cameras));
        let ended = selector.end_acquisition(Ok(counts), now);
        assert!(ended.is_err());
    }

    fn close(&mut self, after: AfterFault) {
        self.closed = true;
        self.stopped |= after != AfterFault::Recover;
        if after != AfterFault::FinishThenStop {
            self.usable = false;
            self.capturing = false;
        }
    }

    fn unlock(&mut self) {
        let was_open = !self.closed;
        assert_eq!(self.rig.selector.begin_tuning().is_ok(), was_open);
        self.incidents().is_outdated |= was_open;
        self.closed = true;
    }

    fn stop(&mut self) {
        self.rig.selector.stop();
        self.closed = true;
        self.stopped = true;
    }

    fn request(&mut self, old: bool, early: bool, meanwhile: Vec<Meanwhile>, end: DecisionEnd) {
        let mut request = self.rig.key_press();
        if old {
            request.detected_ns.0 = self.reopened.0 - 1;
        }
        request.began_while_filling = early;
        let detected = request.detected_ns;
        let eligible = self.rig.selector.is_eligible();
        let now = self.rig.now();
        self.requests += 1;
        let ticket = match self.rig.selector.request(request, now) {
            Admission::Admitted(ticket) => ticket,
            Admission::Refused(decision) => {
                assert!(!eligible || old || early);
                return self.count_rejection(detected, now, &decision);
            }
        };
        assert!(eligible && !old && !early && !self.closed);
        assert!(!self.incidents().is_stopped);
        assert_eq!(self.rig.selector.state(), State::Armed);

        for event in meanwhile {
            match event {
                Meanwhile::Group(arrival) => self.group(&arrival),
                Meanwhile::OtherRequest => {
                    let other = self.rig.key_press();
                    let detected = other.detected_ns;
                    let now = self.rig.now();
                    self.requests += 1;
                    let Admission::Refused(decision) = self.rig.selector.request(other, now) else {
                        panic!("two requests are decided at once");
                    };
                    assert_eq!(answer(&decision), "trigger-boundary-processing");
                    self.count_rejection(detected, now, &decision);
                }
                Meanwhile::Unlock => self.unlock(),
                // The request would come from before the reopening.
                Meanwhile::Reopen => {
                    let now = self.rig.now();
                    assert!(self.rig.selector.reopen(now).is_err());
                }
                Meanwhile::Stop => self.stop(),
            }
        }

        let mut commitment = self.rig.commitment();
        let decided = commitment.decided_ns;
        let decision = match end {
            DecisionEnd::Commit => self.rig.selector.commit(ticket, commitment.clone()),
            DecisionEnd::CommitForOldBoundary => {
                let boundaries = &self.rig.boundaries;
                commitment.boundary_group = boundaries[boundaries.len() - 2].clone();
                self.rig.selector.commit(ticket, commitment.clone())
            }
            DecisionEnd::Timeout => {
                let obstacle = Obstacle::BoundaryUnavailable;
                self.rig.selector.refuse(ticket, obstacle, decided)
            }
            DecisionEnd::NoName => {
                let obstacle = Obstacle::FilenameUnavailable("taken".into());
                self.rig.selector.refuse(ticket, obstacle, decided)
            }
        };
        let decision = decision.unwrap();
        if let Decision::Rejected { .. } = decision {
            assert!(
                self.closed
                    || !matches!(end, DecisionEnd::Commit)
                    || !self.rig.selector.is_eligible()
            );
            return self.count_rejection(detected, decided, &decision);
        }
        assert!(!self.closed && matches!(end, DecisionEnd::Commit));
        self.accepted_count += 1;
        self.capturing = true;
        self.accepted.push_back(Expected {
            acquisition: self.rig.acquisition,
            window: self.window,
            first_group: self.rig.next_group - u64::from(self.window.pre_trigger_frames()),
            acknowledgement_failed: false,
        });
    }

    fn count_rejection(&mut self, detected: HostNanos, decided: HostNanos, decision: &Decision) {
        self.rejected += 1;
        let row = (detected, decided, answer(decision).to_owned());
        self.rejections.push(row);
    }

    fn hand_over(&mut self) {
        let Ok(handoff) = self.rig.hand_over() else {
            // At the end there is nothing left to wait for.
            assert!(self.incidents().ended.is_none() || self.accepted.is_empty());
            return;
        };
        let expected = self.accepted.pop_front().unwrap();
        let segment = &handoff.segment;
        self.handed_over += 1;
        assert_eq!(segment.recording_number, self.handed_over);
        assert_eq!(handoff.slot.recording_number(), self.handed_over);

        self.rejections.sort();
        let rows = segment.rejections.rows.iter();
        let rows: Vec<_> = rows
            .map(|r| (r.detected_ns, r.decided_ns, r.reason.as_str().to_owned()))
            .collect();
        assert_eq!(rows, std::mem::take(&mut self.rejections));

        let total = u64::from(expected.window.total_frames());
        for (camera, frames) in segment.cameras().iter().enumerate() {
            let mut images = Vec::new();
            for (position, frame) in (0..).zip(&frames.frames) {
                let group = expected.first_group + position;
                if let Ok(frame) = frame {
                    assert_eq!(frame.image.key, (expected.acquisition, group, camera));
                    images.push(position);
                }
                let key = (expected.acquisition, camera, group);
                assert!(self.recorded.insert(key), "{key:?} is in two segments");
            }
            let missing = &frames.accounting.missing_positions;
            assert!((0..total).filter(|p| !missing.contains(p)).eq(images));
        }
        let incidents = self.incidents();
        let is_valid = handoff.provisional_outcome.is_valid();
        assert!(!is_valid || !incidents.unprovable || incidents.ended.is_some());
        // Every segment that waits when they contradict each other says so.
        if let Some(reason) = self.incidents().contradictions.last().cloned() {
            let losses = loss_texts(&handoff.provisional_outcome);
            let count = losses.iter().filter(|loss| **loss == reason).count();
            let is_proven = handoff
                .provisional_outcome
                .losses()
                .all(|loss| !matches!(loss, Loss::Correspondence(_)));
            assert!(
                count == 1 || is_proven && !self.incidents().impossible,
                "{losses:?}"
            );
        }
        self.writers.push(Writer {
            written: handoff.provisional_outcome.clone(),
            handoff,
            expected,
        });
    }

    /// Writes an outcome until it is still true, then compares it with what
    /// happened.
    fn publish(&mut self, index: usize) {
        let Writer {
            handoff,
            mut written,
            expected,
        } = self.writers.swap_remove(index);
        let Handoff { slot, segment, .. } = handoff;
        let clear = |slot, written: &_| self.rig.selector.clear_for_publication(slot, written);
        let clearance = match clear(slot, &written) {
            Ok(clearance) => clearance,
            Err(NotCleared::Changed { slot, outcome }) => {
                // It only gets worse.
                assert!(!outcome.is_valid());
                self.published.changed += 1;
                written = outcome;
                clear(slot, &written).unwrap()
            }
            Err(NotCleared::Unknown(_)) => panic!("the slot is one of this selector"),
        };
        self.check_outcome(&segment, clearance.outcome(), &expected);
        let refusal = self.rig.selector.release(clearance).unwrap_err();
        let NotReleased::StillHeld(clearance) = refusal else {
            panic!("the slot is one of this selector");
        };
        drop(segment);
        self.rig.selector.release(clearance).unwrap();
    }

    fn check_outcome(
        &mut self,
        segment: &Segment<Image>,
        outcome: &SegmentOutcome,
        expected: &Expected,
    ) {
        let incidents = &self.incidents[expected.acquisition as usize - 1];
        if incidents.impossible {
            let reason = incidents.contradictions.last().unwrap();
            assert_eq!(
                loss_texts(outcome)
                    .iter()
                    .filter(|loss| *loss == reason)
                    .count(),
                1
            );
        }
        let total = expected.window.total_frames() as usize;
        let end = expected.first_group + total as u64;
        let mut sizes = segment.cameras().iter().map(|camera| camera.frames.len());
        let full = sizes.all(|size| size == total);
        // Whether all frames that are here come from the pulses of their positions.
        let cameras = segment.cameras().iter().enumerate();
        let mut first_pulses = cameras.flat_map(|(camera, frames)| {
            let positions = 0..frames.frames.len() as u64;
            positions.map(move |position| {
                let group = (expected.first_group + position) as usize;
                incidents.pulses[group][camera].checked_sub(position)
            })
        });
        let first_pulse = first_pulses.next();
        let is_paired = first_pulses.all(|pulse| Some(pulse) == first_pulse);
        let doubts = |loss: &Loss| matches!(loss, Loss::Correspondence(_));
        assert!(
            is_paired || outcome.losses().any(doubts),
            "{outcome:?} hides wrong pairs"
        );
        let concerned = |first: &u64| *first < end;
        let is_spotless = full
            && is_paired
            && !expected.acknowledgement_failed
            && !incidents.impossible
            && !incidents.outside.iter().any(concerned)
            && !incidents.losses.iter().any(concerned);
        // A camera that is late in the last group is on time in the next one. Nothing
        // that comes later speaks against a segment.
        let mut troubles = incidents.losses.iter().chain(&incidents.skipped);
        let was_late = incidents.late.contains(&Some(end - 1));
        let is_followed = incidents.pulses.len() as u64 > end;
        let is_certain = !incidents.unclear
            && !incidents.unread
            && !troubles.any(|&group| group <= end)
            && (!was_late || is_followed || incidents.ended == Some(Counts::Right));
        let gave_up = |loss: &Loss| loss.to_string().contains("nothing proved it");
        let gave_up = outcome.losses().any(gave_up);
        assert!(!gave_up || !is_certain);
        self.published.given_up += u64::from(gave_up);
        match outcome {
            SegmentOutcome::Valid => {
                self.published.valid += 1;
                self.published.valid_with_clock_step += u64::from(incidents.has_clock_step);
                assert!(is_spotless);
                // The counts of the end alone prove nothing then.
                assert!(incidents.was_read || !incidents.is_unnumbered);
                let pre = expected.window.pre_trigger_frames() as usize;
                for (camera, boundary) in segment
                    .cameras()
                    .iter()
                    .zip(&segment.trigger.boundary.frame_ids)
                {
                    let ids: Vec<u64> = camera.frames.iter().map(frame_id).collect();
                    assert!(ids.windows(2).all(|pair| pair[1] == pair[0] + 1));
                    assert_eq!(ids[pre], boundary + 1);
                }
            }
            SegmentOutcome::Invalid { .. } => {
                self.published.invalid += 1;
                assert!(full);
                assert!(!is_spotless || !is_certain, "{:?}", loss_texts(outcome));
            }
            SegmentOutcome::Incomplete { .. } => {
                self.published.incomplete += 1;
                assert!(!full);
            }
        }
    }

    fn stop_generator(&mut self) {
        self.rig.stop_generator();
        self.incidents().is_stopped = true;
        // A reading that began after that is not compared.
        self.rig.reads = false;
    }

    fn end_acquisition(&mut self, counts: Counts, last: LastData) {
        let LastData {
            groups,
            reading,
            late,
        } = last;
        self.stop_generator();
        for arrival in &groups {
            self.group(arrival);
        }
        if let Some(is_old) = reading {
            // After a wrong count the right one would look like a jump.
            let is_old = is_old || self.incidents().stuck;
            let pulses = self.rig.pulses();
            let count = if is_old { self.rig.last_count } else { pulses };
            self.incidents().stuck |= count != pulses;
            self.incidents().unread |= count != pulses;
            if self.incidents().lost {
                self.refused_count(count);
            } else {
                self.incidents().refused = false;
                self.incidents().was_read = true;
                assert_eq!(self.rig.read_pulses(count), None);
            }
        }
        match late {
            None => self.end(counts, false),
            Some((arrival, LateGroup::Counted)) if counts != Counts::TooFewFrames => {
                self.group_after(&arrival, None, |session| session.end(counts, true));
            }
            Some((arrival, _)) => {
                self.end(counts, false);
                self.group(&arrival);
            }
        }
        for _ in 0..2 {
            self.step_output();
        }
        while !self.accepted.is_empty() {
            self.hand_over();
        }
    }

    /// The counts of the end. If a group is still to come, its frames seem to be missing.
    fn end(&mut self, counts: Counts, is_early: bool) {
        let pulses = self.rig.pulses();
        let is_short = counts == Counts::TooFewFrames;
        let has_too_few = is_short
            && self.rig.next_group > self.rig.silent[0]
            && !self.incidents().has_wrong_group;
        let fault = match counts {
            Counts::Right => self.rig.end_after(pulses),
            Counts::Unread => {
                assert!(!self.rig.end_unread());
                None
            }
            Counts::TooFewFrames => {
                // Those of the pulses that only other cameras skipped are still queued.
                let most = self.rig.skipped.iter().max().unwrap();
                self.rig.silent[0] += most - self.rig.skipped[0] + 1;
                self.rig.end_after(pulses)
            }
            Counts::ImpossiblePulses => self.rig.end_showing(pulses + 1000, pulses),
        };
        let has_new = self.note_contradictions(fault.as_slice());
        // It is the second count in a row that cannot be true. After a stuck one the right
        // one may be such a count too.
        let may_be_lost = self.incidents().refused && !self.incidents().lost;
        let finds_loss = fault.is_some_and(|fault| fault.reason.contains("no longer be counted"));
        assert!(!finds_loss || may_be_lost);
        let is_impossible = counts == Counts::ImpossiblePulses;
        assert!(finds_loss || has_new || !may_be_lost || !is_impossible);
        let incidents = self.incidents.last_mut().unwrap();
        assert!(!has_new || incidents.skipped.is_some() || is_short || is_early);
        assert!(incidents.impossible || !has_too_few);
        incidents.ended = Some(counts);
        if counts != Counts::Unread {
            // A frame is still queued for a pulse that only another camera skipped.
            let most = self.rig.skipped.iter().max().unwrap();
            for (counted, skipped) in incidents.counted.iter_mut().zip(&self.rig.skipped) {
                *counted = skipped == most;
            }
        }
        self.usable = false;
        self.capturing = false;
    }

    fn step_output(&mut self) {
        let switch = self.rig.switch(None);
        let selector = &mut self.rig.selector;
        let _ = selector
            .acknowledged_high(switch.clone())
            .or_else(|_| selector.acknowledged_low(switch));
    }

    fn restart(
        &mut self,
        counts: Counts,
        (pre, post): (u32, u32),
        reads: bool,
        settle: bool,
        last: LastData,
    ) {
        if !matches!(self.rig.selector.state(), State::Tuning | State::Recovering) {
            return;
        }
        self.end_acquisition(counts, last);
        if self.stopped {
            // The last groups have shown a fault.
            assert_eq!(self.rig.selector.state(), State::Stopping);
            return;
        }
        let mut window = window(pre, post);
        // The end can have interrupted the tuning.
        if self.rig.selector.state() == State::Recovering && window != self.window {
            let refused = self.rig.restart(window);
            assert_eq!(refused, Err(RestartRefused::OtherWindow));
            window = self.window;
        }
        self.rig.restart(window).unwrap();
        self.rig.reads = reads;
        self.window = window;
        self.usable = true;
        self.incidents.push(Incidents::default());
        self.rejections.clear();
        assert!(!self.rig.selector.is_eligible());
        if settle {
            for _ in 0..self.rig.settling_groups() {
                self.group(&[Incident::Nothing; 4]);
            }
        }
    }

    fn finish(mut self, last: LastData) -> Published {
        self.stop();
        if self.incidents().ended.is_none() {
            self.end_acquisition(Counts::Right, last);
        }
        assert_eq!(self.handed_over, self.accepted_count);
        while !self.writers.is_empty() {
            self.publish(0);
        }
        assert_eq!(self.rig.selector.capacity().outstanding_segments, 0);
        for incidents in &self.incidents {
            if let Some(more) = incidents.contradictions.len().checked_sub(1) {
                self.published.contradicted[more] += 1;
            }
        }
        // The selector still exists, but it holds no image.
        assert_eq!(self.rig.ledger.groups(), 0);
        self.published
    }
}

impl ClockStep {
    /// Whether the frame of a camera then has no later time than the one before. Nothing else
    /// tells it from a frame that came too early.
    fn is_shown_by(
        self,
        frames: &[Option<Received<Image>>],
        latest: &[Option<DeviceNanos>; 4],
    ) -> bool {
        let mut frames = frames.iter().zip(latest).zip(self.cameras);
        frames.any(|((slot, latest), is_stepped)| {
            let times = slot.as_ref().and_then(timestamp).zip(*latest);
            is_stepped && times.is_some_and(|(time, latest)| time.0 <= latest.0 + self.back_ns)
        })
    }
}

fn timestamp(frame: &Received<Image>) -> Option<DeviceNanos> {
    match frame {
        Ok(frame) => frame.timestamp_ns,
        Err(failed) => failed.timestamp_ns,
    }
}

impl WrongGroup {
    fn apply(self, frames: &mut Vec<Option<Received<Image>>>) {
        match self {
            Self::Without(index) => drop(frames.remove(index.index(frames.len()))),
            Self::WithAnother(index) => {
                let camera = index.index(frames.len());
                let good = frames.iter().flatten().flatten();
                let first = good.filter_map(|frame| frame.timestamp_ns);
                let DeviceNanos(first) = first.min().unwrap();
                let own = good_frame(&mut frames[camera]);
                let another = FailedFrame {
                    frame_id: Some(own.frame_id),
                    timestamp_ns: Some(DeviceNanos(first + 10_000)),
                    received_ns: Some(own.received_ns),
                    damage: damage(DamageKind::Corrupt),
                };
                frames.insert(camera, Some(Err(another)));
            }
        }
    }
}

/// The program gets some groups only together with the next one.
const fn comes_with_next(group: u64) -> bool {
    group % 3 == 1
}

fn contradicts(fault: &Fault) -> bool {
    fault.reason.starts_with(CONTRADICTION)
}

fn no_usable_time() -> impl Strategy<Value = Incident> {
    any::<(bool, bool)>().prop_map(|(went_back, gap)| Incident::NoUsableTime { went_back, gap })
}

fn damaged() -> impl Strategy<Value = Incident> {
    any::<[bool; 3]>().prop_map(
        |[has_number, has_time, has_receive_time]| Incident::Damage {
            has_number,
            has_time,
            has_receive_time,
        },
    )
}

fn old_receive_time() -> impl Strategy<Value = Incident> {
    any::<bool>().prop_map(|is_far| Incident::OldReceiveTime { is_far })
}

/// Often on all cameras, because they share one clock.
fn clock_step() -> impl Strategy<Value = ClockStep> {
    let cameras = prop_oneof![Just([true; 4]), any::<[bool; 4]>()];
    let back_ns = prop_oneof![20_000_001_u64..45_000_000, 45_000_000_u64..200_000_000];
    (cameras, back_ns).prop_map(|(cameras, back_ns)| ClockStep { cameras, back_ns })
}

/// Boxed, because the values of the nested strategies would fill the stack of a test.
fn arrival() -> BoxedStrategy<Arrival> {
    let incident = || {
        prop_oneof![
            300 => Just(Incident::Nothing),
            20 => Just(Incident::Delay),
            4 => Just(Incident::SkippedPulse),
            1 => Just(Incident::TooEarly),
            2 => Just(Incident::Gap),
            2 => damaged(),
            1 => no_usable_time(),
            1 => Just(Incident::Silence),
            1 => old_receive_time(),
        ]
    };
    // Incidents rarely come alone.
    let busy = prop_oneof![
        5 => Just(Incident::Nothing),
        1 => Just(Incident::Delay),
        1 => Just(Incident::SkippedPulse),
        1 => Just(Incident::Gap),
        1 => damaged(),
        1 => no_usable_time(),
        1 => Just(Incident::Silence),
        1 => old_receive_time(),
    ];
    prop_oneof![
        30 => prop::array::uniform4(incident()),
        1 => prop::array::uniform4(busy),
    ]
    .boxed()
}

fn wrong_group() -> impl Strategy<Value = WrongGroup> {
    let index = any::<prop::sample::Index>;
    prop_oneof![
        index().prop_map(WrongGroup::Without),
        index().prop_map(WrongGroup::WithAnother),
    ]
}

fn after_fault() -> impl Strategy<Value = AfterFault> {
    prop_oneof![
        10 => Just(AfterFault::Recover),
        1 => Just(AfterFault::Stop),
        1 => Just(AfterFault::FinishThenStop),
    ]
}

fn request() -> impl Strategy<Value = Step> {
    let event = prop_oneof![
        20 => arrival().prop_map(Meanwhile::Group),
        3 => Just(Meanwhile::OtherRequest),
        1 => Just(Meanwhile::Unlock),
        1 => Just(Meanwhile::Reopen),
        1 => Just(Meanwhile::Stop),
    ];
    let end = prop_oneof![
        12 => Just(DecisionEnd::Commit),
        1 => Just(DecisionEnd::CommitForOldBoundary),
        1 => Just(DecisionEnd::Timeout),
        1 => Just(DecisionEnd::NoName),
    ];
    let meanwhile = prop::collection::vec(event, 0..3);
    (
        prop::bool::weighted(0.1),
        prop::bool::weighted(0.1),
        meanwhile,
        end,
    )
        .prop_map(|(old, early, meanwhile, end)| Step::Request {
            old,
            early,
            meanwhile,
            end,
        })
}

fn counts() -> impl Strategy<Value = Counts> {
    prop_oneof![
        5 => Just(Counts::Right),
        5 => Just(Counts::Unread),
        1 => Just(Counts::TooFewFrames),
        1 => Just(Counts::ImpossiblePulses),
    ]
}

fn restart() -> impl Strategy<Value = Step> {
    let window = (0_u32..4, 1_u32..4);
    let (reads, settle) = (prop::bool::weighted(0.7), prop::bool::weighted(0.8));
    (counts(), window, reads, settle, last_data()).prop_map(
        |(counts, window, reads, settle, last)| Step::Restart {
            counts,
            window,
            reads,
            settle,
            last,
        },
    )
}

fn last_data() -> BoxedStrategy<LastData> {
    let late = prop_oneof![Just(LateGroup::Counted), Just(LateGroup::NotCounted)];
    (
        prop::collection::vec(arrival(), 0..3),
        prop::option::weighted(0.3, any::<StillOld>()),
        prop::option::weighted(0.3, (arrival(), late)),
    )
        .prop_map(|(groups, reading, late)| LastData {
            groups,
            reading,
            late,
        })
        .boxed()
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        160 => arrival().prop_map(Step::Group),
        2 => wrong_group().prop_map(Step::WrongGroup),
        50 => request(),
        40 => prop::bool::weighted(0.03).prop_map(|fails| Step::High { fails }),
        40 => prop::bool::weighted(0.03).prop_map(|fails| Step::Low { fails }),
        40 => Just(Step::HandOver),
        40 => any::<prop::sample::Index>().prop_map(Step::Publish),
        2 => (0_u64..8, after_fault())
            .prop_map(|(groups_ago, after)| Step::CounterFault { groups_ago, after }),
        2 => prop::bool::weighted(0.8).prop_map(Step::Reads),
        1 => Just(Step::StuckCounter),
        4 => any::<bool>().prop_map(|is_low| Step::ImpossibleCount { is_low }),
        4 => Just(Step::Late),
        4 => Just(Step::Unlock),
        2 => clock_step().prop_map(Step::ClockStep),
        3 => Just(Step::SomeSeconds),
        1 => Just(Step::StopGenerator),
        1 => Just(Step::Stop),
        30 => restart(),
        30 => Just(Step::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn no_order_of_events_breaks_a_segment(
        cameras in 1_usize..=4,
        window in (0_u32..4, 1_u32..4),
        capacity in 1_u64..=3,
        auto_recovery in prop::bool::weighted(0.8),
        steps in prop::collection::vec(step(), 1..150),
        last in last_data(),
    ) {
        let mut session = Session::new(cameras, window, capacity, auto_recovery);
        for step in steps {
            session.step(step);
        }
        session.finish(last);
    }
}

#[test]
fn readings_can_fill_up_after_receive_times_go_back() {
    let mut session = Session::new(1, (0, 1), 1, false);
    let ordinary = [Incident::Nothing; 4];
    session.group(&ordinary);
    let mut old = ordinary;
    old[0] = Incident::OldReceiveTime { is_far: false };
    session.group(&old);
    assert!(session.closed && !session.usable);
    // The first two readings still await a trustworthy receipt.
    for _ in 2..1024 {
        session.group(&ordinary);
    }
    assert!(!session.incidents().lost);
    session.group(&ordinary);
    assert!(session.incidents().lost);
    for _ in 0..75 {
        session.group(&ordinary);
    }
    session.stuck_counter();
    assert!(!session.rig.selector.is_eligible());
}

/// The rules above would also hold for a recorder that never records.
#[test]
fn random_sessions_produce_every_outcome() {
    use proptest::{strategy::ValueTree, test_runner::TestRunner};
    let mut runner = TestRunner::deterministic();
    let steps = (prop::collection::vec(step(), 150), last_data());
    let mut total = Published::default();
    for number in 0..1600 {
        let mut session = Session::new(2, (1, 2), 2, number % 4 > 0);
        let (steps, last) = steps.new_tree(&mut runner).unwrap().current();
        for step in steps {
            session.step(step);
        }
        let published = session.finish(last);
        total.valid += published.valid;
        total.invalid += published.invalid;
        total.incomplete += published.incomplete;
        total.changed += published.changed;
        total.given_up += published.given_up;
        total.valid_with_clock_step += published.valid_with_clock_step;
        total.contradicted[0] += published.contradicted[0];
        total.contradicted[1] += published.contradicted[1];
    }
    assert!(total.valid > 200 && total.invalid > 30, "{total:?}");
    assert!(total.incomplete > 20 && total.changed > 1, "{total:?}");
    assert!(total.given_up > 1, "{total:?}");
    assert!(total.valid_with_clock_step > 20, "{total:?}");
    let [once, twice] = total.contradicted;
    assert!(once > 30 && twice > 0, "{total:?}");
}
