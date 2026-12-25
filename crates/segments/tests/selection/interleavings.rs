//! Orders of requests, groups, writers and closing that decide the answer.

use crate::rig::*;
use cam_recorder_events::HostNanos;
use cam_recorder_segments::*;

/// Runs a script on two cameras and returns the answers to all requests and
/// the outcomes of all segments.
///
/// | Word | Meaning |
/// | --- | --- |
/// | `group`, `unsure` | a group arrives, with confirmed or unconfirmed pairing |
/// | `request` | a request that is committed at once if admitted, with the output high |
/// | `admit`, `commit`, `timeout`, `no-name` | the steps of one slow request |
/// | `old`, `early` | a request detected before the last reopening, or begun while filling |
/// | `low`, `low-fails` | the output is switched back |
/// | `write`, `release`, `release-newest` | a segment goes to a writer, a writer finishes |
/// | `error`, `fatal`, `evidence` | a fault from the next group on that is recovered from, stops, or stops after the capture |
/// | `pulses-off` | the acquisition ends with an agreeing audit |
/// | `restart`, `reopen` | the next acquisition |
/// | `unlock`, `stop` | camera tuning is requested, the session stops |
struct Script {
    rig: Rig,
    windows: Windows,
    ticket: Option<Ticket>,
    slots: Vec<Slot>,
    reopened_ns: HostNanos,
    answers: Vec<String>,
    outcomes: Vec<&'static str>,
}

impl Script {
    fn step(&mut self, word: &str) {
        let rig = &mut self.rig;
        let decision = match word {
            "group" => return rig.groups(1),
            "unsure" => {
                rig.observe();
                return;
            }
            "request" => {
                let request = rig.key_press();
                rig.decide(request)
            }
            "old" => {
                let mut request = rig.key_press();
                request.detected_ns.0 = self.reopened_ns.0 - 1;
                rig.decide(request)
            }
            "early" => {
                let mut request = rig.key_press();
                request.began_while_filling = true;
                rig.decide(request)
            }
            "admit" => {
                let request = rig.key_press();
                let now = rig.now();
                match rig.selector.request(request, now) {
                    Admission::Admitted(ticket) => {
                        self.ticket = Some(ticket);
                        return;
                    }
                    Admission::Refused(decision) => decision,
                }
            }
            "commit" => rig.commit(self.ticket.take().unwrap()),
            "timeout" | "no-name" => {
                let obstacle = match word {
                    "timeout" => Obstacle::BoundaryUnavailable,
                    _ => Obstacle::FilenameUnavailable("taken".into()),
                };
                let now = rig.now();
                let ticket = self.ticket.take().unwrap();
                rig.selector.refuse(ticket, obstacle, now)
            }
            "low" => return rig.low(),
            "low-fails" => {
                let low = rig.switch(Some("stuck"));
                return rig.selector.acknowledged_low(low).unwrap();
            }
            "write" => {
                let Handoff { slot, segment } = rig.selector.hand_over().unwrap();
                assert_eq!(slot.recording_number(), segment.recording_number);
                self.slots.push(slot);
                self.outcomes.push(match segment.outcome {
                    SegmentOutcome::Valid => "valid",
                    SegmentOutcome::Invalid { .. } => "invalid",
                    SegmentOutcome::Incomplete { .. } => "incomplete",
                });
                return;
            }
            "release" => return rig.selector.release(self.slots.remove(0)),
            "release-newest" => return rig.selector.release(self.slots.pop().unwrap()),
            "error" | "fatal" | "evidence" => {
                let after = match word {
                    "error" => AfterFault::Recover,
                    "fatal" => AfterFault::Stop,
                    _ => AfterFault::FinishThenStop,
                };
                let group = rig.next_group;
                let extent = Extent::From { group };
                rig.selector.fault(fault("camera error"), extent, after);
                return;
            }
            "pulses-off" => return rig.selector.end_acquisition(Audit::Agreed),
            "restart" => return rig.restart(self.windows).unwrap(),
            "reopen" => {
                self.reopened_ns = rig.now();
                return rig.selector.reopen(self.reopened_ns).unwrap();
            }
            "unlock" => return rig.selector.begin_tuning().unwrap(),
            "stop" => return rig.selector.stop(),
            _ => panic!("unknown word {word}"),
        };
        self.answers.push(answer(&decision).into());
    }
}

struct Case {
    name: &'static str,
    /// Pre-trigger frames, post-trigger frames and recording capacity.
    settings: (u32, u32, u64),
    script: &'static str,
    answers: &'static str,
    outcomes: &'static str,
    state: State,
}

const fn case(
    name: &'static str,
    settings: (u32, u32, u64),
    script: &'static str,
    answers: &'static str,
    outcomes: &'static str,
    state: State,
) -> Case {
    Case {
        name,
        settings,
        script,
        answers,
        outcomes,
        state,
    }
}

#[rustfmt::skip]
const CASES: &[Case] = &[
    // Requests against groups.
    case("before the history is full", (2, 1, 1), "group request",
        "not_armed", "", State::Filling),
    case("queued groups are observed first", (1, 1, 1), "group admit group group commit low group write",
        "accepted", "valid", State::Filling),
    case("the queue cannot be emptied in time", (1, 1, 1), "group admit timeout request",
        "trigger-boundary-unavailable accepted", "", State::Capturing),
    case("no file name is free", (1, 1, 1), "group admit no-name request",
        "recording-filename-unavailable accepted", "", State::Capturing),
    case("an error while the queue is emptied", (1, 1, 1), "group admit error timeout",
        "trigger-boundary-unavailable", "", State::Recovering),
    case("evidence of a fault while the queue is emptied", (1, 1, 1), "group admit error commit",
        "shutting-down", "", State::Recovering),
    case("a second request during a decision", (1, 1, 2), "group admit request commit request",
        "trigger-boundary-processing accepted capturing_post", "", State::Capturing),
    case("around the last group of a segment", (1, 2, 2), "group request low group request group request",
        "accepted capturing_post not_armed", "", State::Filling),
    case("directly after a segment without a pre-trigger window", (0, 1, 2), "group request low group request",
        "accepted accepted", "", State::Capturing),
    case("directly after a segment while the output is high", (0, 1, 2), "group request group request low request",
        "accepted acknowledgement-output-busy accepted", "", State::Capturing),
    case("directly after a segment that uses the only slot", (0, 1, 1), "group request low group request",
        "accepted writer_busy", "", State::Armed),
    case("the history does not reach into the last segment", (3, 1, 2), "group group group request low group group group request group request",
        "accepted not_armed accepted", "", State::Capturing),
    case("a key sequence that began while filling", (1, 1, 1), "group early request",
        "not_armed accepted", "", State::Capturing),

    // Recording slots.
    case("all slots are used", (1, 1, 1), "group request low group write group request release request",
        "accepted writer_busy accepted", "valid", State::Capturing),
    case("all slots are used, one by the open capture", (1, 1, 1), "group request request",
        "accepted capturing_post", "", State::Capturing),
    case("a key sequence that began while filling, without a slot", (1, 1, 1), "group request low group write group early",
        "accepted writer_busy", "valid", State::Armed),
    case("the third request exceeds two slots", (0, 1, 2), "group request low group request low group request",
        "accepted accepted writer_busy", "", State::Armed),
    case("writers finish in the opposite order", (0, 1, 2),
        "group request low group write request low group write release-newest request low group release write",
        "accepted accepted accepted", "valid valid valid", State::Armed),

    // Faults and recovery.
    case("a fault while another segment is written", (1, 2, 2),
        "group request low group group write group request low group error pulses-off write",
        "accepted accepted", "valid incomplete", State::Recovering),
    case("a fault that ends the session", (1, 2, 1), "group request low group fatal pulses-off write request",
        "accepted shutting-down", "incomplete", State::Stopping),
    case("a fault that lets the capture finish", (1, 2, 1), "group request low group evidence request group pulses-off write",
        "accepted shutting-down", "invalid", State::Stopping),
    case("while the history fills after a recovery", (2, 1, 1), "group error pulses-off restart group request",
        "not_armed", "", State::Recovering),
    case("the history is full, the recovery is not complete", (1, 1, 1), "group error pulses-off restart group request",
        "not_armed", "", State::Recovering),
    case("a writer from before the recovery holds the slot", (1, 1, 1),
        "group request low group write error pulses-off restart group request release reopen request",
        "accepted writer_busy accepted", "valid", State::Capturing),
    case("an edge from before the end of the recovery", (1, 1, 1),
        "group error pulses-off restart group reopen old request",
        "not_armed accepted", "", State::Capturing),
    case("a second fault before the recovery is complete", (1, 1, 1),
        "group error pulses-off restart group error request pulses-off restart group reopen request",
        "not_armed accepted", "", State::Capturing),

    // Stopping.
    case("a request after the stop", (1, 1, 1), "group stop request",
        "shutting-down", "", State::Stopping),
    case("a stop during a capture", (1, 2, 1), "group request low stop group stop group write",
        "accepted", "valid", State::Stopping),
    case("a stop during a decision", (1, 1, 1), "group admit stop commit",
        "shutting-down", "", State::Stopping),
    case("a fault while the last capture finishes", (1, 2, 1), "group request low stop group error pulses-off write",
        "accepted", "incomplete", State::Stopping),
    case("a stop during a recovery", (1, 1, 1), "group error stop request",
        "shutting-down", "", State::Stopping),

    // Camera tuning.
    case("tuning waits for the writer", (1, 2, 1), "group request low group unlock request group write request",
        "accepted tuning tuning", "valid", State::Draining),
    case("tuning begins when the last segment is written", (1, 2, 1), "group request low unlock group group write release",
        "accepted", "valid", State::Tuning),
    case("tuning is requested during a decision", (1, 1, 1), "group admit unlock commit",
        "tuning", "", State::Tuning),
    case("an edge from before the end of tuning", (1, 1, 1),
        "group unlock pulses-off restart group request reopen old request",
        "tuning tuning accepted", "", State::Capturing),
    case("a fault while tuning waits", (1, 2, 1),
        "group request low group unlock error request pulses-off write restart group request release reopen request",
        "accepted tuning tuning tuning", "incomplete", State::Tuning),
    case("a stop while tuning waits", (1, 1, 1), "group request low unlock stop group write release request",
        "accepted shutting-down", "valid", State::Stopping),

    // The acknowledgement output.
    case("the output cannot be switched back", (0, 1, 2), "group request low-fails group write request",
        "accepted acknowledgement-output-busy", "invalid", State::Armed),
    case("a recovery proves the output again", (0, 1, 2),
        "group request low-fails group write error pulses-off restart group reopen request",
        "accepted accepted", "invalid", State::Capturing),
];

#[test]
fn every_order_has_its_own_answer() {
    for case in CASES {
        let (pre, post, capacity) = case.settings;
        let mut script = Script {
            rig: Rig::new(2, pre, post, capacity),
            windows: windows(pre, post),
            ticket: None,
            slots: Vec::new(),
            reopened_ns: HostNanos(0),
            answers: Vec::new(),
            outcomes: Vec::new(),
        };
        for word in case.script.split_whitespace() {
            script.step(word);
            let capacity = script.rig.selector.capacity();
            assert!(
                capacity.outstanding_segments <= capacity.recording_capacity.get(),
                "{} after {word}",
                case.name
            );
        }
        assert_eq!(script.answers.join(" "), case.answers, "{}", case.name);
        assert_eq!(script.outcomes.join(" "), case.outcomes, "{}", case.name);
        assert_eq!(script.rig.selector.state(), case.state, "{}", case.name);
    }
}

#[test]
fn an_acquisition_cannot_be_replaced_too_early() {
    let mut rig = Rig::new(2, 1, 2, 2);
    rig.groups(1);
    let now = rig.now();
    assert_eq!(rig.restart(windows(1, 2)), Err(RestartRefused::NotClosed));
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NotClosed));

    let request = rig.key_press();
    let Admission::Admitted(ticket) = rig.selector.request(request, now) else {
        panic!("refused");
    };
    rig.selector.begin_tuning().unwrap();
    assert_eq!(rig.selector.begin_tuning(), Err(NotRecording));
    let pending = Err(RestartRefused::RequestPending);
    assert_eq!(rig.restart(windows(1, 2)), pending);
    let _ = rig.commit(ticket);
    rig.restart(windows(2, 1)).unwrap();
    rig.groups(1);
    let not_full = Err(NotReady::HistoryNotFull);
    assert_eq!(rig.selector.reopen(now), not_full);
    rig.groups(1);
    rig.selector.reopen(now).unwrap();

    // The new windows are used.
    rig.trigger();
    let group = rig.next_group;
    let error = fault("cable");
    let extent = Extent::From { group };
    assert!(
        rig.selector
            .fault(error.clone(), extent.clone(), AfterFault::Recover)
    );
    assert!(!rig.selector.fault(error, extent, AfterFault::Recover));
    let pending = Err(RestartRefused::SegmentPending);
    assert_eq!(rig.restart(windows(2, 1)), pending);
    rig.selector.end_acquisition(Audit::Agreed);
    assert_eq!(frame_ids(&rig.segment()), [[1, 2], [1, 2]]);
    rig.restart(windows(2, 1)).unwrap();
}

#[test]
fn a_recovery_ends_only_with_a_free_slot() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let Handoff { slot, .. } = rig.selector.hand_over().unwrap();
    let error = fault("cable");
    rig.selector
        .fault(error, Extent::Unknown, AfterFault::Recover);
    rig.restart(windows(1, 1)).unwrap();
    rig.groups(1);
    let now = rig.now();
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NoFreeSlot));
    rig.selector.release(slot);
    rig.selector.reopen(now).unwrap();
    assert!(rig.selector.is_eligible());
}

#[test]
fn only_an_accepted_request_is_acknowledged_and_only_once() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let switch = rig.switch(None);
    let unexpected = Err(NoAcknowledgementExpected);
    assert_eq!(rig.selector.acknowledged_high(switch.clone()), unexpected);
    rig.groups(1);
    let request = rig.key_press();
    assert_eq!(answer(&rig.decide(request)), "accepted");
    assert_eq!(rig.selector.acknowledged_high(switch.clone()), unexpected);
    rig.groups(1);
    assert_eq!(
        rig.selector.hand_over().unwrap_err(),
        Waiting::ForAcknowledgement
    );
    rig.low();
    assert_eq!(rig.selector.acknowledged_low(switch), unexpected);
    assert!(rig.segment().outcome.is_valid());
}
