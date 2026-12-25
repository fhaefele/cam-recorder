//! Random sessions against rules that hold in every order of events.
//!
//! The simulation knows which pulse exposed a frame. The selector only gets
//! what a pairing check could tell it, one group late where that is needed.

use crate::rig::*;
use cam_recorder_events::{Decision, HostNanos};
use cam_recorder_segments::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Debug)]
enum Step {
    Group(Arrival),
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
    Release(prop::sample::Index),
    CounterFault(AfterFault),
    Unlock,
    Stop,
    /// Ends the acquisition and starts the next one, if the state allows it.
    Restart {
        audited: bool,
        windows: (u32, u32),
    },
    Reopen,
}

#[derive(Clone, Debug)]
struct Arrival {
    what: Incident,
    camera: prop::sample::Index,
    after: AfterFault,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Incident {
    Nothing,
    /// The pairing check is not sure before the next group.
    Delay,
    /// The camera skips a pulse and its frame numbers stay consecutive.
    SkippedPulse,
    Gap,
    Damage,
}

#[derive(Clone, Debug)]
enum Meanwhile {
    Group(Arrival),
    OtherRequest,
    Unlock,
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

/// What the simulation knows about an accepted segment.
struct Expected {
    acquisition: u64,
    windows: Windows,
    boundary_group: u64,
    acknowledgement_failed: bool,
    /// A fault was reported before the window was full.
    fault_while_capturing: bool,
}

struct Session {
    rig: Rig,
    windows: Windows,
    capacity: u64,
    // The acquisition.
    running: bool,
    monitored: bool,
    /// How many pulses every camera has skipped.
    skipped_pulses: Vec<u64>,
    mispaired_from: Option<u64>,
    faults: u64,
    pulses: BTreeMap<(u64, usize, u64), u64>,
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
    writers: Vec<(Slot, Segment<Image>)>,
    recorded: BTreeSet<(u64, usize, u64)>,
    /// Valid, invalid and incomplete segments.
    outcomes: [u64; 3],
}

impl Session {
    fn new(cameras: usize, (pre, post): (u32, u32), capacity: u64) -> Self {
        Self {
            rig: Rig::new(cameras, pre, post, capacity),
            windows: windows(pre, post),
            capacity,
            running: true,
            monitored: true,
            skipped_pulses: vec![0; cameras],
            mispaired_from: None,
            faults: 0,
            pulses: BTreeMap::new(),
            closed: false,
            reopened: HostNanos(0),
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
            outcomes: [0; 3],
        }
    }

    fn step(&mut self, step: Step) {
        match step {
            Step::Group(arrival) => self.group(&arrival),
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
            Step::HandOver => self.hand_over(None),
            Step::Release(index) if !self.writers.is_empty() => {
                let (slot, segment) = self.writers.swap_remove(index.index(self.writers.len()));
                drop(segment);
                self.rig.selector.release(slot);
            }
            Step::Release(_) => {}
            Step::CounterFault(after) => {
                let error = fault(&format!("counter {}", self.faults));
                self.fault(error, Extent::Unknown, after);
            }
            Step::Unlock => self.unlock(),
            Step::Stop => self.stop(),
            Step::Restart { audited, windows } => self.restart(audited, windows),
            Step::Reopen => {
                let now = self.rig.now();
                if self.rig.selector.reopen(now).is_ok() {
                    assert!(!self.stopped);
                    self.reopened = now;
                    let state = self.rig.selector.state();
                    self.closed = matches!(state, State::Draining | State::Tuning);
                    assert!(self.closed || state == State::Armed);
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
        let pre = self.windows.pre_trigger_frames as usize;
        let limit = self.capacity as usize * self.windows.total() + pre;
        for camera in 0..self.rig.cameras {
            assert!(self.rig.ledger.live(camera) <= limit);
        }
        assert_eq!(self.requests, self.accepted_count + self.rejected);
    }

    fn group(&mut self, arrival: &Arrival) {
        let index = self.rig.next_group;
        let camera = arrival.camera.index(self.rig.cameras);
        let skips = arrival.what == Incident::SkippedPulse && self.mispaired_from.is_none();
        if skips && self.running && self.rig.cameras > 1 {
            self.skipped_pulses[camera] += 1;
            self.mispaired_from = Some(index);
        }
        if let Incident::Gap = arrival.what {
            self.rig.skipped[camera] += 1;
        }
        let mut group = self.rig.next();
        for (camera, skipped) in self.skipped_pulses.iter().enumerate() {
            let key = (self.rig.acquisition, camera, index);
            self.pulses.insert(key, index + skipped);
        }
        if let Incident::Damage = arrival.what {
            let received = group.frames[camera].received_ns.0;
            group.frames[camera] = lost(LossKind::Corrupt, Some(index + 1), received);
        }
        let observed = self.rig.selector.observe(group).unwrap();
        let was_capturing = self.capturing;
        if observed == Observed::WindowComplete {
            assert!(self.running && self.capturing);
            self.capturing = false;
        }
        if !self.running {
            return;
        }

        if let Incident::Gap | Incident::Damage = arrival.what {
            if was_capturing {
                self.accepted.back_mut().unwrap().fault_while_capturing = true;
            }
            let error = fault(&format!("frame {index} of camera {camera}"));
            self.fault(error, Extent::From { group: index }, arrival.after);
        }
        if !self.monitored || !self.running {
            return;
        }
        match self.mispaired_from {
            Some(first_group) if first_group < index => {
                let on_time: Vec<bool> = self.skipped_pulses.iter().map(|&n| n == 0).collect();
                let extent = Extent::Pairing {
                    first_group,
                    on_time: vec![on_time; 2],
                };
                let after = match arrival.after {
                    AfterFault::FinishThenStop => AfterFault::Stop,
                    after => after,
                };
                self.fault(fault("different Frame Triggers"), extent, after);
            }
            Some(_) => {}
            None if index == 0 || arrival.what == Incident::Delay => {}
            None => self.rig.selector.confirm_groups(index + 1),
        }
    }

    fn fault(&mut self, error: cam_recorder_events::Fault, extent: Extent, after: AfterFault) {
        assert!(self.rig.selector.fault(error, extent, after) || !self.running);
        self.faults += 1;
        self.closed = true;
        self.stopped |= after != AfterFault::Recover;
        self.monitored = false;
        if self.capturing {
            self.accepted.back_mut().unwrap().fault_while_capturing = true;
        }
        if after != AfterFault::FinishThenStop {
            self.running = false;
            self.capturing = false;
        }
    }

    fn unlock(&mut self) {
        let was_open = !self.closed;
        assert_eq!(self.rig.selector.begin_tuning().is_ok(), was_open);
        self.closed = true;
    }

    fn stop(&mut self) {
        self.rig.selector.stop();
        self.closed = true;
        self.stopped = true;
    }

    fn request(&mut self, old: bool, early: bool, meanwhile: Vec<Meanwhile>, end: DecisionEnd) {
        let mut request = self.rig.key_press();
        let old = old && self.reopened.0 > 0;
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
                Meanwhile::Stop => self.stop(),
            }
        }

        let mut commitment = self.rig.commitment();
        let decided = commitment.decided_ns;
        let decision = match end {
            DecisionEnd::Commit => self.rig.selector.commit(ticket, commitment.clone()),
            DecisionEnd::CommitForOldBoundary => {
                commitment.boundary_group = commitment.boundary_group.wrapping_sub(1);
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
            windows: self.windows,
            boundary_group: self.rig.next_group - 1,
            acknowledgement_failed: false,
            fault_while_capturing: false,
        });
    }

    fn count_rejection(&mut self, detected: HostNanos, decided: HostNanos, decision: &Decision) {
        self.rejected += 1;
        let row = (detected, decided, answer(decision).to_owned());
        self.rejections.push(row);
    }

    /// `audit` is given once the acquisition has ended.
    fn hand_over(&mut self, audit: Option<bool>) {
        let Ok(Handoff { slot, segment }) = self.rig.selector.hand_over() else {
            // At the end there is nothing left to wait for.
            assert!(audit.is_none() || self.accepted.is_empty());
            return;
        };
        let expected = self.accepted.pop_front().unwrap();
        self.handed_over += 1;
        assert_eq!(segment.recording_number, self.handed_over);
        assert_eq!(slot.recording_number(), self.handed_over);
        assert_eq!(segment.trigger.boundary.group, expected.boundary_group);

        self.rejections.sort();
        let rows = segment.rejections.rows.iter();
        let rows: Vec<_> = rows
            .map(|r| (r.detected_ns, r.decided_ns, r.reason.as_str().to_owned()))
            .collect();
        assert_eq!(rows, std::mem::take(&mut self.rejections));

        let pre = u64::from(expected.windows.pre_trigger_frames);
        let first = expected.boundary_group + 1 - pre;
        for (camera, frames) in segment.cameras.iter().enumerate() {
            for (position, frame) in (0..).zip(&frames.frames) {
                let group = first + position;
                if let Some(image) = frame.image() {
                    assert_eq!(image.key, (expected.acquisition, camera, group));
                }
                let key = (expected.acquisition, camera, group);
                assert!(self.recorded.insert(key), "{key:?} is in two segments");
            }
            let missing = &frames.accounting.missing_positions;
            let total = expected.windows.total() as u64;
            let images: Vec<u64> = (0..total).filter(|p| !missing.contains(p)).collect();
            let present = (0..).zip(&frames.frames);
            let present: Vec<u64> = present
                .filter_map(|(p, frame)| frame.image().map(|_| p))
                .collect();
            assert_eq!(images, present);
        }

        let mispaired = segment.cameras.iter().enumerate().any(|(camera, frames)| {
            (first..)
                .take(frames.frames.len())
                .any(|group| self.pulses[&(expected.acquisition, camera, group)] != group)
        });
        let full = segment
            .cameras
            .iter()
            .all(|camera| camera.frames.len() == expected.windows.total());
        match &segment.outcome {
            SegmentOutcome::Valid => {
                self.outcomes[0] += 1;
                assert!(full && !mispaired);
                assert!(!expected.fault_while_capturing && !expected.acknowledgement_failed);
                for (ids, boundary) in frame_ids(&segment)
                    .iter()
                    .zip(&segment.trigger.boundary.frame_ids)
                {
                    assert!(ids.windows(2).all(|pair| pair[1] == pair[0] + 1));
                    assert_eq!(ids[pre as usize], boundary + 1);
                }
            }
            SegmentOutcome::Invalid { .. } => {
                self.outcomes[1] += 1;
                assert!(full);
                let spotless = self.faults == 0
                    && !expected.acknowledgement_failed
                    && audit != Some(false)
                    && self.mispaired_from.is_none();
                assert!(!spotless, "{:?}", loss_texts(&segment));
            }
            SegmentOutcome::Incomplete { .. } => {
                self.outcomes[2] += 1;
                assert!(!full);
                // Without the pairing check, frames of a skipped pulse can only
                // be noticed by the audit.
                let blamed = loss_texts(&segment).join("\n");
                assert!(!mispaired || blamed.contains("Frame Trigger correspondence"));
            }
        }
        self.writers.push((slot, segment));
    }

    fn end_acquisition(&mut self, audited: bool) {
        let audit = match (audited, self.mispaired_from) {
            (false, _) => Audit::Inconclusive("no pulse count".into()),
            (true, Some(_)) => Audit::Mismatch("a camera skipped a pulse".into()),
            (true, None) => Audit::Agreed,
        };
        self.rig.selector.end_acquisition(audit);
        self.running = false;
        self.capturing = false;
        for _ in 0..2 {
            self.step_output();
        }
        while !self.accepted.is_empty() {
            self.hand_over(Some(audited));
        }
    }

    fn step_output(&mut self) {
        let switch = self.rig.switch(None);
        let selector = &mut self.rig.selector;
        let _ = selector
            .acknowledged_high(switch.clone())
            .or_else(|_| selector.acknowledged_low(switch));
    }

    fn restart(&mut self, audited: bool, (pre, post): (u32, u32)) {
        let windows = match self.rig.selector.state() {
            State::Tuning => windows(pre, post),
            State::Recovering => self.windows,
            _ => return,
        };
        self.end_acquisition(audited);
        self.rig.restart(windows).unwrap();
        self.windows = windows;
        self.running = true;
        self.monitored = true;
        self.skipped_pulses.fill(0);
        self.mispaired_from = None;
        self.faults = 0;
        self.rejections.clear();
        assert!(!self.rig.selector.is_eligible());
    }

    fn finish(mut self) -> [u64; 3] {
        self.stop();
        self.end_acquisition(true);
        assert_eq!(self.handed_over, self.accepted_count);
        for (slot, segment) in self.writers.drain(..) {
            drop(segment);
            self.rig.selector.release(slot);
        }
        assert_eq!(self.rig.selector.capacity().outstanding_segments, 0);
        // The selector still exists, but it holds no image.
        assert!(self.rig.ledger.is_empty());
        self.outcomes
    }
}

fn arrival() -> impl Strategy<Value = Arrival> {
    let what = prop_oneof![
        120 => Just(Incident::Nothing),
        20 => Just(Incident::Delay),
        4 => Just(Incident::SkippedPulse),
        1 => Just(Incident::Gap),
        1 => Just(Incident::Damage),
    ];
    (what, any::<prop::sample::Index>(), after_fault()).prop_map(|(what, camera, after)| Arrival {
        what,
        camera,
        after,
    })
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

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        160 => arrival().prop_map(Step::Group),
        50 => request(),
        40 => prop::bool::weighted(0.03).prop_map(|fails| Step::High { fails }),
        40 => prop::bool::weighted(0.03).prop_map(|fails| Step::Low { fails }),
        40 => Just(Step::HandOver),
        40 => any::<prop::sample::Index>().prop_map(Step::Release),
        2 => after_fault().prop_map(Step::CounterFault),
        4 => Just(Step::Unlock),
        1 => Just(Step::Stop),
        30 => (any::<bool>(), (0_u32..4, 1_u32..4))
            .prop_map(|(audited, windows)| Step::Restart { audited, windows }),
        30 => Just(Step::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn no_order_of_events_breaks_a_segment(
        cameras in 1_usize..=4,
        windows in (0_u32..4, 1_u32..4),
        capacity in 1_u64..=3,
        steps in prop::collection::vec(step(), 1..150),
    ) {
        let mut session = Session::new(cameras, windows, capacity);
        for step in steps {
            session.step(step);
        }
        session.finish();
    }
}

/// The rules above would also hold for a recorder that never records.
#[test]
fn random_sessions_produce_every_outcome() {
    use proptest::{strategy::ValueTree, test_runner::TestRunner};
    let mut runner = TestRunner::deterministic();
    let steps = prop::collection::vec(step(), 150);
    let mut total = [0; 3];
    for _ in 0..500 {
        let mut session = Session::new(2, (1, 2), 2);
        for step in steps.new_tree(&mut runner).unwrap().current() {
            session.step(step);
        }
        for (total, count) in total.iter_mut().zip(session.finish()) {
            *total += count;
        }
    }
    let [valid, invalid, incomplete] = total;
    assert!(valid > 200 && invalid > 50 && incomplete > 20, "{total:?}");
}
