//! Random sessions against rules that hold in every order of events.
//!
//! The simulation knows which pulse exposed a frame. The selector only gets the
//! frames, and the real pairing check and pulse audit judge them.

use crate::rig::*;
use cam_recorder_events::{Decision, HostNanos};
use cam_recorder_model::SegmentWindow;
use cam_recorder_segments::*;
use proptest::prelude::*;
use std::collections::{BTreeSet, VecDeque};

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
    Publish(prop::sample::Index),
    /// A fault that no group shows, with the first group that it may concern,
    /// counted back from the newest one.
    CounterFault {
        groups_ago: u64,
        after: AfterFault,
    },
    Unlock,
    Stop,
    /// Ends the acquisition and starts the next one, if the state allows it.
    Restart {
        audited: bool,
        window: (u32, u32),
        /// The groups of the settling pairing check follow at once.
        settle: bool,
    },
    Reopen,
}

#[derive(Clone, Debug)]
struct Arrival {
    what: Incident,
    camera: prop::sample::Index,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Incident {
    Nothing,
    /// The frame is late and the next one is not.
    Delay,
    /// The camera skips a pulse and its frame numbers stay consecutive.
    SkippedPulse,
    /// The frame comes before its pulse could have caused it.
    TooEarly,
    Gap,
    Damage,
    /// The camera delivers nothing before the deadline.
    Silence,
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
    /// Groups with a damaged or missing frame or a gap.
    losses: Vec<u64>,
    /// The first group with frames of different pulses.
    mispaired_from: Option<u64>,
    /// The camera that skipped a pulse there.
    behind: usize,
    /// The timestamps contradicted each other.
    unclear: bool,
    /// Whether pulses and frames were compared at the end.
    audited: Option<bool>,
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
            published: Published::default(),
        }
    }

    fn incidents(&mut self) -> &mut Incidents {
        self.incidents.last_mut().unwrap()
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
            Step::HandOver => self.hand_over(),
            Step::Publish(index) if !self.writers.is_empty() => {
                self.publish(index.index(self.writers.len()));
            }
            Step::Publish(_) => {}
            Step::CounterFault { groups_ago, after } => {
                let first_group = self.rig.next_group.saturating_sub(groups_ago);
                let error = fault(&format!("counter at {}", self.rig.now().0));
                assert!(self.rig.selector.fault(error, first_group, after));
                self.incidents().outside.push(first_group);
                self.close(after);
            }
            Step::Unlock => self.unlock(),
            Step::Stop => self.stop(),
            Step::Restart {
                audited,
                window,
                settle,
            } => self.restart(audited, window, settle),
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
        let pre = self.window.pre_trigger_frames() as usize;
        // Tuning can make the window of new segments smaller.
        let written = self.writers.iter().map(|w| w.expected.window);
        let waiting = self.accepted.iter().map(|expected| expected.window);
        let segments = written.chain(waiting).map(|w| w.total_frames() as usize);
        assert!(self.rig.ledger.groups() <= segments.sum::<usize>() + pre);
        assert_eq!(self.requests, self.accepted_count + self.rejected);
    }

    fn group(&mut self, arrival: &Arrival) {
        let index = self.rig.next_group;
        let camera = arrival.camera.index(self.rig.cameras);
        // Two of them could cancel each other out, which no check can see.
        let calm = self.incidents().mispaired_from.is_none() && !self.incidents().unclear;
        let mut what = arrival.what;
        match what {
            Incident::SkippedPulse if calm && self.rig.cameras > 1 => {
                self.rig.skipped[camera] += 1;
                self.incidents().mispaired_from = Some(index);
                self.incidents().behind = camera;
            }
            Incident::TooEarly if calm => {
                self.rig.delays[camera].push_back(-60);
                self.incidents().unclear = true;
            }
            Incident::Delay => self.rig.delays[camera].push_back(60),
            // Nothing comes before the first frame.
            Incident::Gap if index > 0 => self.rig.lost_ids[camera] += 1,
            Incident::Damage | Incident::Silence => {}
            _ => what = Incident::Nothing,
        }
        let mut group = self.rig.next();
        match what {
            Incident::Damage => {
                let frame = group.frames[camera].as_mut().unwrap();
                frame.image = Err(damage(DamageKind::Corrupt));
            }
            Incident::Silence => group.frames[camera] = None,
            _ => {}
        }
        let is_loss = matches!(what, Incident::Damage | Incident::Gap | Incident::Silence);
        if is_loss {
            self.incidents().losses.push(index);
        }

        let observed = self.rig.selector.observe(group).unwrap();
        if observed.window_complete {
            assert!(self.usable && self.capturing);
            self.capturing = false;
        }
        // The pairing check names only its first gap. The segment lists all.
        let is_known = !self.usable || what == Incident::Gap && self.incidents().losses.len() > 1;
        assert!(!is_loss || is_known || !observed.faults.is_empty());
        if !observed.faults.is_empty() {
            assert!(is_loss || !calm || what != Incident::Nothing);
            let ends = self.auto_recovery || !matches!(what, Incident::Damage | Incident::Gap);
            // A gap can also end the wait for an explanation of a delay.
            self.close(match (self.auto_recovery, ends) {
                (true, _) => AfterFault::Recover,
                (false, true) => AfterFault::Stop,
                (false, false) if self.rig.selector.is_capturing() == self.capturing => {
                    AfterFault::FinishThenStop
                }
                (false, false) => AfterFault::Stop,
            });
        }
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
        let Ok(handoff) = self.rig.selector.hand_over() else {
            // At the end there is nothing left to wait for.
            assert!(self.incidents().audited.is_none() || self.accepted.is_empty());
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
        for (camera, frames) in segment.cameras.iter().enumerate() {
            let mut images = Vec::new();
            for (position, frame) in (0..).zip(&frames.frames) {
                let group = expected.first_group + position;
                if let Ok(image) = &frame.image {
                    assert_eq!(image.key, (expected.acquisition, group, camera));
                    images.push(position);
                }
                let key = (expected.acquisition, camera, group);
                assert!(self.recorded.insert(key), "{key:?} is in two segments");
            }
            let missing = &frames.accounting.missing_positions;
            assert!((0..total).filter(|p| !missing.contains(p)).eq(images));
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
            Err(NotCleared::Undecided(slot)) => {
                let incidents = &self.incidents[expected.acquisition as usize - 1];
                assert!(incidents.audited.is_none());
                self.writers.push(Writer {
                    handoff: Handoff {
                        slot,
                        segment,
                        provisional_outcome: written.clone(),
                    },
                    written,
                    expected,
                });
                return;
            }
        };
        self.check_outcome(&segment, clearance.outcome(), &expected);
        drop(segment);
        self.rig.selector.release(clearance.into_slot());
    }

    fn check_outcome(
        &mut self,
        segment: &Segment<Image>,
        outcome: &SegmentOutcome,
        expected: &Expected,
    ) {
        let incidents = &self.incidents[expected.acquisition as usize - 1];
        let total = expected.window.total_frames() as usize;
        let end = expected.first_group + total as u64;
        let mut sizes = segment.cameras.iter().map(|camera| camera.frames.len());
        let full = sizes.all(|size| size == total);
        let concerned = |first: &u64| *first < end;
        let is_spotless = full
            && !expected.acknowledgement_failed
            && !incidents.outside.iter().any(concerned)
            && !incidents.losses.iter().any(concerned)
            && !incidents.mispaired_from.iter().any(concerned);
        // The unusual cases in which good groups are given up.
        let is_certain = !incidents.unclear
            && incidents.mispaired_from.is_none()
            && incidents.losses.is_empty()
            && incidents.audited != Some(false);
        match outcome {
            SegmentOutcome::Valid => {
                self.published.valid += 1;
                assert!(is_spotless);
                let pre = expected.window.pre_trigger_frames() as usize;
                for (camera, boundary) in segment
                    .cameras
                    .iter()
                    .zip(&segment.trigger.boundary.frame_ids)
                {
                    let ids: Vec<u64> = camera.frames.iter().map(|f| f.frame_id).collect();
                    assert!(ids.windows(2).all(|pair| pair[1] == pair[0] + 1));
                    assert_eq!(ids[pre], boundary + 1);
                }
            }
            SegmentOutcome::Invalid { .. } => {
                self.published.invalid += 1;
                assert!(full);
                assert!(!is_spotless || !is_certain, "{:?}", loss_texts(outcome));
            }
            SegmentOutcome::Incomplete { losses, .. } => {
                self.published.incomplete += 1;
                assert!(!full);
                // Frames of a skipped pulse are taken away. If that is not
                // possible, the text says so.
                let kept = segment.cameras[incidents.behind].frames.len() as u64;
                let end = expected.first_group + kept;
                let mispaired = kept > 0 && incidents.mispaired_from.is_some_and(|n| n < end);
                let doubts = |loss: &Loss| matches!(loss, Loss::Correspondence(_));
                assert!(!mispaired || losses.iter().any(doubts), "{outcome:?}");
            }
        }
    }

    fn end_acquisition(&mut self, audited: bool) {
        let audit = match audited {
            true => Ok(self.rig.audit()),
            false => Err("no pulse count".into()),
        };
        let _ = self.rig.selector.end_acquisition(audit);
        self.incidents().audited = Some(audited);
        self.usable = false;
        self.capturing = false;
        for _ in 0..2 {
            self.step_output();
        }
        while !self.accepted.is_empty() {
            self.hand_over();
        }
    }

    fn step_output(&mut self) {
        let switch = self.rig.switch(None);
        let selector = &mut self.rig.selector;
        let _ = selector
            .acknowledged_high(switch.clone())
            .or_else(|_| selector.acknowledged_low(switch));
    }

    fn restart(&mut self, audited: bool, (pre, post): (u32, u32), settle: bool) {
        let window = match self.rig.selector.state() {
            State::Tuning => window(pre, post),
            State::Recovering => self.window,
            _ => return,
        };
        self.end_acquisition(audited);
        self.rig.restart(window).unwrap();
        self.window = window;
        self.usable = true;
        self.incidents.push(Incidents::default());
        self.rejections.clear();
        assert!(!self.rig.selector.is_eligible());
        if settle {
            self.rig.settle();
        }
    }

    fn finish(mut self) -> Published {
        self.stop();
        self.end_acquisition(true);
        assert_eq!(self.handed_over, self.accepted_count);
        while !self.writers.is_empty() {
            self.publish(0);
        }
        assert_eq!(self.rig.selector.capacity().outstanding_segments, 0);
        // The selector still exists, but it holds no image.
        assert_eq!(self.rig.ledger.groups(), 0);
        self.published
    }
}

fn arrival() -> impl Strategy<Value = Arrival> {
    let what = prop_oneof![
        150 => Just(Incident::Nothing),
        20 => Just(Incident::Delay),
        4 => Just(Incident::SkippedPulse),
        1 => Just(Incident::TooEarly),
        1 => Just(Incident::Gap),
        1 => Just(Incident::Damage),
        1 => Just(Incident::Silence),
    ];
    let camera = any::<prop::sample::Index>();
    (what, camera).prop_map(|(what, camera)| Arrival { what, camera })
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
        40 => any::<prop::sample::Index>().prop_map(Step::Publish),
        2 => (0_u64..8, after_fault())
            .prop_map(|(groups_ago, after)| Step::CounterFault { groups_ago, after }),
        4 => Just(Step::Unlock),
        1 => Just(Step::Stop),
        30 => (any::<bool>(), (0_u32..4, 1_u32..4), prop::bool::weighted(0.8))
            .prop_map(|(audited, window, settle)| Step::Restart { audited, window, settle }),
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
    ) {
        let mut session = Session::new(cameras, window, capacity, auto_recovery);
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
    let mut total = Published::default();
    for number in 0..500 {
        let mut session = Session::new(2, (1, 2), 2, number % 4 > 0);
        for step in steps.new_tree(&mut runner).unwrap().current() {
            session.step(step);
        }
        let published = session.finish();
        total.valid += published.valid;
        total.invalid += published.invalid;
        total.incomplete += published.incomplete;
        total.changed += published.changed;
    }
    assert!(total.valid > 200 && total.invalid > 50, "{total:?}");
    assert!(total.incomplete > 20 && total.changed > 5, "{total:?}");
}
