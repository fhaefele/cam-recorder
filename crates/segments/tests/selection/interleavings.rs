//! Orders of requests, groups, writers and closing that decide the answer.

use crate::rig::*;
use cam_recorder_events::{DeviceNanos, HostNanos};
use cam_recorder_model::SegmentWindow;
use cam_recorder_segments::*;
use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CaptureId, FrameRate, OtherCapture, PulseCountError,
    PulseReading, QuietBoundary, Refused, WrongBoundary,
};
use std::num::NonZeroU64;

/// Runs a script on two cameras and returns the answers to all requests and
/// the outcomes of all segments.
///
/// | Word | Meaning |
/// | --- | --- |
/// | `group`, `late` | a group arrives, whose pairing is known at once or only one group later |
/// | `request` | a request that is committed at once if admitted, with the output high |
/// | `admit`, `commit`, `timeout`, `no-name` | the steps of one slow request |
/// | `old`, `early` | a request detected before the start or the last reopening, or begun while filling |
/// | `low`, `low-fails` | the output is switched back |
/// | `write`, `release`, `release-newest` | a segment goes to a writer, a writer publishes it |
/// | `open` | the finished segment waits for its proof |
/// | `error`, `fatal`, `evidence` | a fault from the next group on that is recovered from, stops, or stops after the capture |
/// | `pulses-off` | the acquisition ends with an agreeing audit |
/// | `restart`, `reopen` | the next acquisition, already settled |
/// | `unlock`, `stop` | camera tuning is requested, the session stops |
struct Script {
    rig: Rig,
    window: SegmentWindow,
    ticket: Option<Ticket>,
    writers: Vec<(Slot, SegmentOutcome)>,
    reopened_ns: HostNanos,
    answers: Vec<String>,
    outcomes: Vec<&'static str>,
}

impl Script {
    fn step(&mut self, word: &str) {
        let rig = &mut self.rig;
        let decision = match word {
            "group" => return rig.groups(1),
            "late" => {
                rig.delay_next();
                return rig.groups(1);
            }
            "open" => {
                assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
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
                rig.selector.refuse(ticket, obstacle, now).unwrap()
            }
            "low" => return rig.low(),
            "low-fails" => {
                let low = rig.switch(Some("stuck"));
                return rig.selector.acknowledged_low(low).unwrap();
            }
            "write" => {
                let handoff = rig.hand_over().unwrap();
                let number = handoff.segment.recording_number;
                assert_eq!(handoff.slot.recording_number(), number);
                self.outcomes.push(match handoff.provisional_outcome {
                    SegmentOutcome::Valid => "valid",
                    SegmentOutcome::Invalid { .. } => "invalid",
                    SegmentOutcome::Incomplete { .. } => "incomplete",
                });
                self.writers
                    .push((handoff.slot, handoff.provisional_outcome));
                return;
            }
            "release" | "release-newest" => {
                let newest = self.writers.len() - 1;
                let index = if word == "release" { 0 } else { newest };
                let (slot, outcome) = self.writers.remove(index);
                let cleared = rig.selector.clear_for_publication(slot, &outcome);
                return rig.selector.release(cleared.unwrap()).unwrap();
            }
            "error" | "fatal" | "evidence" => {
                let after = match word {
                    "error" => AfterFault::Recover,
                    "fatal" => AfterFault::Stop,
                    _ => AfterFault::FinishThenStop,
                };
                let group = rig.next_group;
                rig.fault("camera error", group, after);
                return;
            }
            "pulses-off" => return assert!(!rig.end()),
            "restart" => {
                rig.restart(self.window).unwrap();
                return rig.settle();
            }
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
    case("an edge from before the first group", (1, 1, 1), "group old request",
        "not_armed accepted", "", State::Capturing),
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

    // Late proof.
    case("a request while the last segment is open", (0, 1, 2),
        "group request low late open request low open group write write",
        "accepted accepted", "valid valid", State::Armed),
    case("an open segment needs its slot", (0, 1, 1), "group request low late open request group request write release request",
        "accepted writer_busy writer_busy accepted", "valid", State::Capturing),
    case("the pulses end while a segment is open", (1, 1, 1), "group request low late open pulses-off write",
        "accepted", "valid", State::Filling),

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
            window: window(pre, post),
            ticket: None,
            writers: Vec::new(),
            // The rig starts then.
            reopened_ns: HostNanos(1000),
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
    let refused = |rig: &mut Rig, reason| {
        assert_eq!(rig.restart(window(2, 1)), Err(reason));
    };
    refused(&mut rig, RestartRefused::NotClosed);
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NotClosed));

    let ticket = rig.admit();
    rig.selector.begin_tuning().unwrap();
    assert_eq!(rig.selector.begin_tuning(), Err(NotRecording));
    refused(&mut rig, RestartRefused::RequestPending);
    let _ = rig.commit(ticket);
    refused(&mut rig, RestartRefused::NotEnded);
    assert!(!rig.end());
    rig.restart(window(2, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let not_full = Err(NotReady::HistoryNotFull);
    assert_eq!(rig.selector.reopen(now), not_full);
    rig.groups(1);
    rig.selector.reopen(now).unwrap();

    // The new window is used.
    rig.trigger();
    let group = rig.next_group;
    assert!(rig.fault("cable", group, AfterFault::Recover));
    assert!(!rig.fault("cable", group, AfterFault::Recover));
    assert!(!rig.end());
    refused(&mut rig, RestartRefused::SegmentPending);
    assert_eq!(frame_ids(&rig.publish().0), [[1, 2], [1, 2]]);
    rig.restart(window(2, 1)).unwrap();
}

#[test]
fn a_recovery_ends_only_with_a_free_slot() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let slot = rig.hand_over().unwrap().slot;
    rig.fault("cable", 0, AfterFault::Recover);
    assert!(!rig.end());
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NoFreeSlot));
    rig.selector.abandon(slot).unwrap();
    rig.selector.reopen(now).unwrap();
    assert!(rig.selector.is_eligible());
}

/// Without a history the window of the first session could begin at any time.
#[test]
fn a_ticket_of_another_session_changes_nothing() {
    let mut rig = Rig::new(2, 0, 2, 1);
    let mut other = Rig::new(2, 0, 2, 1);
    let own = rig.admit();
    let ticket = other.admit();
    let (commitment, now) = (rig.commitment(), rig.now());
    let refused = rig.selector.commit(ticket, commitment.clone());
    let UnknownTicket(ticket) = refused.unwrap_err();
    let obstacle = Obstacle::BoundaryUnavailable;
    let refused = rig.selector.refuse(ticket, obstacle.clone(), now);
    let UnknownTicket(ticket) = refused.unwrap_err();
    assert_eq!(answer(&rig.commit(own)), "accepted");
    rig.low();

    // Nor while the recording runs that it would replace.
    rig.groups(1);
    let commitment = rig.commitment();
    let refused = rig.selector.commit(ticket, commitment);
    let UnknownTicket(ticket) = refused.unwrap_err();
    rig.groups(1);
    let segment = rig.publish().0;
    assert_eq!(segment.recording_number, 1);
    assert_eq!(segment.rejections.rows, []);
    assert_eq!(answer(&other.commit(ticket)), "accepted");
}

/// Late data of the running acquisition would count for the next one, and counts of
/// other cameras could never prove a recording.
#[test]
fn an_acquisition_starts_only_with_its_own_number_and_counts() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.selector.begin_tuning().unwrap();
    assert!(!rig.end());
    let rate = FrameRate::from_hz(50.0).unwrap();
    let now = rig.host_now();
    let start = |number| start(CaptureId(number), 2, window(1, 1), rate, now);
    let refused = rig.selector.restart(start(1));
    assert_eq!(refused, Err(RestartRefused::SameCapture));
    for (counted, cameras) in [(1, 2), (2, 3)] {
        let mut start = start(2);
        start.baseline = boundary(CaptureId(counted), 0, std::iter::repeat_n(0, cameras));
        assert!(matches!(
            rig.selector.restart(start),
            Err(RestartRefused::Start(StartRefused::WrongBoundary(_)))
        ));
    }
    rig.restart(window(1, 1)).unwrap();
}

/// The images of the last recording are still in use, and the pool has no room for a longer
/// history next to them.
#[test]
fn a_recovery_keeps_the_window() {
    let mut rig = Rig::new(2, 0, 20, 2);
    rig.trigger();
    rig.groups(20);
    let being_written = rig.hand_over().unwrap();
    rig.fault("cable", rig.next_group, AfterFault::Recover);
    assert!(!rig.end());
    let restarted = rig.restart(window(14, 1));
    assert_eq!(restarted, Err(RestartRefused::OtherWindow));
    rig.restart(window(0, 20)).unwrap();
    drop(being_written);

    // Tuning has waited for the images. If it is interrupted, it can go on with another
    // window.
    let mut rig = Rig::new(2, 0, 20, 2);
    rig.selector.begin_tuning().unwrap();
    rig.fault("cable", rig.next_group, AfterFault::Recover);
    assert!(!rig.end());
    let restarted = rig.restart(window(14, 1));
    assert_eq!(restarted, Err(RestartRefused::OtherWindow));
    rig.restart(window(0, 20)).unwrap();
    rig.settle();
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
    assert_eq!(rig.selector.state(), State::Tuning);
    assert!(!rig.end());
    rig.restart(window(14, 1)).unwrap();
}

/// Nothing that is read later could prove a recording.
#[test]
fn an_acquisition_does_not_start_with_a_count_that_the_counter_cannot_show() {
    let rate = FrameRate::from_hz(50.0).unwrap();
    let start = |number, now| {
        let capture = CaptureId(number);
        let mut start = start(capture, 1, window(1, 1), rate, now);
        let reading = BoundaryReading {
            capture,
            pulse_count: 65_536,
            cameras: vec![CameraDeliveries {
                received: 0,
                queued: 0,
            }],
        };
        start.baseline = QuietBoundary::settled(&reading, reading.clone()).unwrap();
        start
    };
    let refused = StartRefused::NotCountable(PulseCountError::OutOfRange { value: 65_536 });
    let now = HostNanos(1000);
    let ids = vec![camera_id(0)];
    let selector = Selector::<()>::new(ids, NonZeroU64::MIN, true, now, start(1, now));
    assert_eq!(selector.err(), Some(refused));

    let mut rig = Rig::new(1, 1, 1, 1);
    rig.fault("cable", rig.next_group, AfterFault::Recover);
    assert!(!rig.end());
    let restarted = rig.selector.restart(start(2, rig.host_now()));
    assert_eq!(restarted, Err(RestartRefused::Start(refused)));
    assert_eq!(rig.selector.state(), State::Recovering);
    rig.restart(window(1, 1)).unwrap();
}

/// Data that was still on its way when the pulses started again.
#[test]
fn nothing_from_another_acquisition_counts() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    let mut late_group = rig.next();
    // The clock goes on during a restart, so these are older than all times after it.
    for camera in 0..2 {
        good(&mut late_group, camera).timestamp_ns = Some(DeviceNanos(1));
    }
    rig.fault("cable", 0, AfterFault::Recover);
    assert!(!rig.end_after(6).is_some());
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
    rig.trigger();

    let old = CaptureId(1);
    let other = OtherCapture {
        expected: CaptureId(2),
        received: old,
    };
    let time = rig.host_now();
    let selector = &mut rig.selector;
    assert_eq!(selector.observe(late_group), Err(other));
    let reading = PulseReading {
        capture: old,
        pulse_count: 1,
        began: time,
        ended: time,
    };
    let refusal = Err(Refused::OtherCapture(other));
    assert_eq!(selector.read_pulses(reading), refusal);
    let fault = selector.fault(old, fault("cable"), 0, AfterFault::Stop);
    assert_eq!(fault, Err(other));
    let ends = || {
        let unread = NoFinalCounts::Failed {
            capture: old,
            error: "no pulse count".into(),
        };
        [Err(unread), Ok(boundary(old, 6, [6, 6].into_iter()))]
    };
    for end in ends() {
        let ended = selector.end_acquisition(end, time);
        assert_eq!(ended, Err(EndRefused::StillRunning));
    }

    assert!(rig.selector.is_capturing());
    rig.groups(1);
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
    rig.stop_generator();
    let refused = WrongBoundary::OtherCapture(other);
    for end in ends() {
        let ended = rig.selector.end_acquisition(end, time);
        assert_eq!(ended, Err(EndRefused::WrongBoundary(refused)));
    }
    assert!(!rig.end());
    let mut late_group = rig.next();
    late_group.capture = old;
    assert_eq!(rig.selector.observe(late_group), Err(other));
    assert_eq!(rig.selector.read_pulses(reading), refusal);
    // All readings have to come before the counts of the end.
    let late_reading = PulseReading {
        capture: rig.capture(),
        ..reading
    };
    let refused = rig.selector.read_pulses(late_reading);
    assert!(matches!(refused, Err(Refused::Failed(_))));
}

/// The pulses of this acquisition could still come when the next one begins.
#[test]
fn an_acquisition_with_unread_counts_ends_only_after_the_stop_command() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.fault("cable", 0, AfterFault::Recover);
    let unread = NoFinalCounts::Failed {
        capture: rig.capture(),
        error: "no pulse count".into(),
    };
    let time = rig.host_now();
    let ended = rig.selector.end_acquisition(Err(unread), time);
    assert_eq!(ended, Err(EndRefused::StillRunning));
    let refused = rig.restart(window(1, 1));
    assert_eq!(refused, Err(RestartRefused::NotEnded));
    assert!(!rig.end_unread());
    rig.restart(window(1, 1)).unwrap();
}

/// Counts of other cameras decide nothing, so the right ones can still follow.
#[test]
fn an_acquisition_does_not_end_with_counts_of_other_cameras() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    rig.trigger();
    let capture = rig.capture();
    let counts = boundary(capture, 6, [6; 3].into_iter());
    rig.stop_generator();
    let ended = rig.selector.end_acquisition(Ok(counts), rig.host_now());
    assert!(matches!(
        ended,
        Err(EndRefused::WrongBoundary(
            WrongBoundary::OtherCameras { .. }
        ))
    ));
    rig.groups(1);
    assert!(!rig.end());
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// Tuning does not prove the output again, a recovery during tuning does.
#[test]
fn nothing_opens_again_while_the_output_is_stuck() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    let request = rig.key_press();
    assert_eq!(answer(&rig.decide(request)), "accepted");
    let stuck = rig.switch(Some("stuck"));
    rig.selector.acknowledged_low(stuck).unwrap();
    rig.groups(1);
    let slot = rig.hand_over().unwrap().slot;
    rig.selector.abandon(slot).unwrap();
    rig.selector.begin_tuning().unwrap();
    for (recovery, answer) in [(false, Err(NotReady::OutputNotLow)), (true, Ok(()))] {
        if recovery {
            assert!(rig.fault("output", 0, AfterFault::Recover));
        }
        assert!(!rig.end());
        rig.restart(window(1, 1)).unwrap();
        rig.settle();
        rig.groups(1);
        let now = rig.now();
        assert_eq!(rig.selector.reopen(now), answer);
    }
    // The recovery only leads back to tuning, in which settings can change once more.
    assert_eq!(rig.selector.state(), State::Tuning);
    rig.groups(1);
    assert_eq!(rig.ledger.groups(), 0);
    let now = rig.now();
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NotRestarted));
    assert!(!rig.end());
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
    assert!(rig.selector.is_eligible());
}

/// The ticket is from before the reopening, so its request would be refused now.
#[test]
fn nothing_opens_again_during_a_decision() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    let ticket = rig.admit();
    rig.selector.begin_tuning().unwrap();
    let now = rig.now();
    assert_eq!(rig.selector.reopen(now), Err(NotReady::RequestPending));
    assert_eq!(answer(&rig.commit(ticket)), "tuning");
    assert!(!rig.end());
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
}

/// The frames would be judged with the settings from before, and after the stop command
/// there would be none.
#[test]
fn requests_are_accepted_only_after_a_new_start() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    rig.selector.begin_tuning().unwrap();
    rig.groups(3);
    assert_eq!(rig.ledger.groups(), 0);
    let now = rig.now();
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NotRestarted));
    assert!(!rig.end());
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NotRestarted));
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    rig.stop_generator();
    assert_eq!(rig.selector.reopen(now), Err(NotReady::NotRestarted));
}

#[test]
fn no_request_is_accepted_after_the_stop_command() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    assert!(rig.selector.is_eligible());
    rig.stop_generator();
    assert!(!rig.selector.is_eligible());
    let request = rig.key_press();
    assert_eq!(answer(&rig.decide(request)), "not_armed");
    // A group that was on its way changes nothing.
    rig.groups(1);
    assert!(!rig.selector.is_eligible());
    assert_eq!(rig.ledger.groups(), 0);
}

/// The boundary is still the newest group, but no Trigger Frame will follow it.
#[test]
fn a_request_from_before_the_stop_is_not_committed_after_it() {
    let stops: [fn(&mut Rig); 2] = [
        |rig| {
            rig.stop_generator();
        },
        |rig| assert!(!rig.end()),
    ];
    for stop in stops {
        let mut rig = Rig::new(2, 0, 1, 1);
        rig.groups(1);
        let ticket = rig.admit();
        stop(&mut rig);
        let decision = rig.commit(ticket);
        assert_eq!(answer(&decision), "trigger-boundary-unavailable");
        assert!(!rig.selector.is_capturing());
        assert_eq!(rig.selector.capacity().outstanding_segments, 0);
    }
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
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForAcknowledgement);
    rig.low();
    assert_eq!(rig.selector.acknowledged_low(switch), unexpected);
    assert!(rig.publish().1.is_valid());
}
