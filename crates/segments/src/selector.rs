use crate::{
    Acknowledgement, Admission, AfterFault, Audit, Boundary, Commitment, Extent, Group,
    InvalidGroup, NoAcknowledgementExpected, NotReady, NotRecording, Obstacle, OutputSwitch,
    Rejection, RestartRefused, Segment, Ticket, TriggerRequest, Windows,
    acquisition::Acquisition,
    capture::{Capture, Commit, Progress},
    fault::ReportedFault,
    pairing::Proof,
    rejection::RejectionHistory,
};
use cam_recorder_events::{Capacity, Decision, Fault, HostNanos, RejectionLimit, RejectionReason};
use std::{collections::VecDeque, num::NonZeroU64};

/// What the recorder is doing. Whether a request would be accepted is told by
/// [`Selector::is_eligible`], because that also needs a free recording slot and
/// the acknowledgement output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// The pre-trigger window is not full yet.
    Filling,
    Armed,
    /// The post-trigger window of a segment is being filled.
    Capturing,
    /// Closed for camera tuning until every accepted segment is written.
    Draining,
    /// Closed while camera settings may change.
    Tuning,
    /// Closed after a fault until the cameras run again.
    Recovering,
    /// Closed for good. An accepted segment is still captured.
    Stopping,
}

/// Who may record. The open phase is the only one that accepts requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Open,
    Draining,
    Tuning,
    Recovering {
        /// Continue with camera tuning instead of recording.
        tuning: bool,
    },
    Stopping,
}

/// The effect of a group on the open capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    Continuing,
    /// The group was the last one of a segment.
    WindowComplete,
}

/// A segment for the writer.
#[derive(Debug)]
pub struct Handoff<H> {
    pub slot: Slot,
    pub segment: Segment<H>,
}

/// The recording slot of a segment that left the selector. Give it back with
/// [`Selector::release`] once the outcome is reported and all images are
/// released. Keep it away from code that can fail, because a lost slot is never
/// free again.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a lost slot reduces the recording capacity"]
pub struct Slot {
    recording_number: u64,
}

impl Slot {
    pub const fn recording_number(&self) -> u64 {
        self.recording_number
    }
}

/// Why there is no segment for the writer yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// No accepted segment has ended its capture.
    ForSegment,
    /// The acknowledgement output was not switched back yet.
    ForAcknowledgement,
    /// The last groups are not confirmed. The next group or the end of the
    /// acquisition decides.
    ForPairing,
}

/// Selects the frames of Recording Segments. See the [crate] documentation.
///
/// `H` is the handle of an image.
///
/// An acquisition goes through these calls:
///
/// 1. [`observe`](Self::observe) and [`confirm_groups`](Self::confirm_groups)
///    for every group. A finished segment leaves with
///    [`hand_over`](Self::hand_over).
/// 2. [`stop`](Self::stop), [`begin_tuning`](Self::begin_tuning) or
///    [`fault`](Self::fault) closes admission.
/// 3. After the pulses are stopped, [`end_acquisition`](Self::end_acquisition)
///    settles the segments that are still waiting.
/// 4. After tuning or a recovery, [`restart`](Self::restart) begins the next
///    acquisition and [`reopen`](Self::reopen) accepts requests again.
#[derive(Debug)]
pub struct Selector<H> {
    camera_ids: Vec<String>,
    windows: Windows,
    capacity: NonZeroU64,
    phase: Phase,
    /// A ticket is out.
    deciding: bool,
    acquisition: Acquisition<H>,
    capture: Option<Capture<H>>,
    /// Segments whose capture ended, oldest first.
    captured: VecDeque<Capture<H>>,
    /// Segments whose slot is held outside.
    handed_over: u64,
    accepted: u64,
    output: Output,
    rejections: RejectionHistory,
    /// When requests were accepted again, and the answer to older ones.
    reopened: Option<(HostNanos, RejectionReason)>,
}

/// The acknowledgement output as far as requests are concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    Ready,
    /// High for the newest accepted segment.
    Busy,
    /// Could not be switched back.
    Stuck,
}

impl<H> Selector<H> {
    /// The cameras are running and requests are accepted once the pre-trigger
    /// window is full.
    ///
    /// # Panics
    ///
    /// If there is no camera.
    pub fn new(camera_ids: Vec<String>, windows: Windows, capacity: NonZeroU64) -> Self {
        assert!(!camera_ids.is_empty(), "a segment needs a camera");
        Self {
            acquisition: Acquisition::new(camera_ids.len()),
            camera_ids,
            windows,
            capacity,
            phase: Phase::Open,
            deciding: false,
            capture: None,
            captured: VecDeque::new(),
            handed_over: 0,
            accepted: 0,
            output: Output::Ready,
            rejections: RejectionHistory::default(),
            reopened: None,
        }
    }

    pub fn state(&self) -> State {
        match self.phase {
            Phase::Open if self.capture.is_some() => State::Capturing,
            Phase::Open if self.acquisition.is_ready(self.windows) => State::Armed,
            Phase::Open => State::Filling,
            Phase::Draining => State::Draining,
            Phase::Tuning => State::Tuning,
            Phase::Recovering { .. } => State::Recovering,
            Phase::Stopping => State::Stopping,
        }
    }

    /// Whether a request that is detected now would be admitted.
    pub fn is_eligible(&self) -> bool {
        self.obstacle(None).is_none()
    }

    /// Whether a post-trigger window is open, in any state.
    pub fn is_capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// The slots in use: the open capture, the segments that wait for their
    /// handoff and those that are being written.
    pub fn capacity(&self) -> Capacity {
        Capacity {
            recording_capacity: self.capacity,
            outstanding_segments: u64::from(self.capture.is_some())
                + self.captured.len() as u64
                + self.handed_over,
        }
    }

    fn has_free_slot(&self) -> bool {
        self.capacity().outstanding_segments < self.capacity.get()
    }

    /// The number of the next accepted request. Refused ones do not use it.
    pub const fn next_recording_number(&self) -> u64 {
        self.accepted + 1
    }

    /// The newest group, if every camera delivered a frame. A request that is
    /// committed now has its Trigger Frame directly after it.
    pub fn boundary(&self) -> Option<&Boundary> {
        self.acquisition.boundary.as_ref()
    }

    /// Takes the next group of the acquisition.
    ///
    /// Observe a group before its verdict is reported with
    /// [`confirm_groups`](Self::confirm_groups) or [`fault`](Self::fault), also
    /// if cameras are missing in it. Groups after the end of an acquisition are
    /// released.
    ///
    /// An invalid group is released and changes nothing. It has to be reported
    /// as a fault.
    pub fn observe(&mut self, group: Group<H>) -> Result<Observed, InvalidGroup> {
        if !self.acquisition.running {
            return Ok(Observed::Continuing);
        }
        self.acquisition.check(&group)?;
        self.acquisition.next_group += 1;
        self.acquisition.boundary = Boundary::of(&group);
        for (last, frame) in self.acquisition.last_received.iter_mut().zip(&group.frames) {
            *last = Some(frame.received_ns);
        }

        if let Some(mut capture) = self.capture.take() {
            capture.push(group);
            if capture.is_full() {
                self.captured.push_back(capture);
                return Ok(Observed::WindowComplete);
            }
            self.capture = Some(capture);
        } else if self.needs_history() {
            self.acquisition.remember(group, self.windows);
        }
        Ok(Observed::Continuing)
    }

    /// Without this, images would be held for a segment that cannot come.
    fn needs_history(&self) -> bool {
        match self.phase {
            Phase::Open | Phase::Tuning | Phase::Recovering { .. } => self.acquisition.running,
            Phase::Draining | Phase::Stopping => false,
        }
    }

    /// The frames of every group before `groups` are known to belong to one
    /// Frame Trigger each. That is never withdrawn.
    pub fn confirm_groups(&mut self, groups: u64) {
        self.acquisition.pairing.confirm(groups);
    }

    /// Decides whether a request may go on. Everything but its boundary and
    /// file name is checked here, and nothing is queued.
    pub fn request(&mut self, request: TriggerRequest, now: HostNanos) -> Admission {
        match self.obstacle(Some(&request)) {
            Some(reason) => Admission::Refused(self.reject(request, reason, None, now)),
            None => {
                self.deciding = true;
                Admission::Admitted(Ticket { request })
            }
        }
    }

    /// The first reason against a request. Without a request, one that is
    /// detected now.
    fn obstacle(&self, request: Option<&TriggerRequest>) -> Option<RejectionReason> {
        if self.deciding {
            return Some(RejectionReason::BoundaryProcessing);
        }
        if let Some(reason) = self.closed() {
            return Some(reason);
        }
        let is_ready = self.acquisition.is_ready(self.windows);
        if let Phase::Recovering { .. } = self.phase {
            return Some(if is_ready && !self.has_free_slot() {
                RejectionReason::WriterBusy
            } else {
                RejectionReason::NotArmed
            });
        }
        if let Some((time, reason)) = &self.reopened
            && request.is_some_and(|request| request.detected_ns < *time)
        {
            return Some(reason.clone());
        }
        let began_while_filling = request.is_some_and(|request| request.began_while_filling);
        let is_capturing = self.capture.is_some() && !began_while_filling;
        if !is_capturing && !self.has_free_slot() {
            Some(RejectionReason::WriterBusy)
        } else if is_capturing {
            Some(RejectionReason::CapturingPost)
        } else if began_while_filling || !is_ready {
            Some(RejectionReason::NotArmed)
        } else if self.output != Output::Ready {
            Some(RejectionReason::AcknowledgementOutputBusy)
        } else {
            None
        }
    }

    /// The answer in the phases that do not look at the history.
    fn closed(&self) -> Option<RejectionReason> {
        match self.phase {
            Phase::Open | Phase::Recovering { tuning: false } => None,
            Phase::Draining | Phase::Tuning | Phase::Recovering { tuning: true } => {
                Some(RejectionReason::Tuning)
            }
            Phase::Stopping => Some(RejectionReason::ShuttingDown),
        }
    }

    /// Makes an admitted request a Recording Trigger. The next group holds its
    /// Trigger Frames.
    ///
    /// Switch the acknowledgement output only after an accepted decision, and
    /// report both switches.
    #[must_use = "the request may still be rejected"]
    pub fn commit(&mut self, ticket: Ticket, commitment: Commitment) -> Decision {
        self.deciding = false;
        let request = ticket.request;
        let closed = match self.phase {
            // The fault was found while the queued groups were observed.
            Phase::Recovering { tuning: false } => Some(RejectionReason::ShuttingDown),
            _ => self.closed(),
        };
        if let Some(reason) = closed {
            return self.reject(request, reason, None, commitment.decided_ns);
        }
        let is_ready = self.acquisition.is_ready(self.windows);
        let boundary = self.acquisition.boundary.clone();
        let Some(boundary) =
            boundary.filter(|boundary| is_ready && boundary.group == commitment.boundary_group)
        else {
            let reason = RejectionReason::BoundaryUnavailable;
            return self.reject(request, reason, None, commitment.decided_ns);
        };

        self.accepted += 1;
        self.output = Output::Busy;
        self.capture = Some(Capture::new(
            self.accepted,
            commitment.segment.clone(),
            self.windows,
            Commit {
                request,
                decided_ns: commitment.decided_ns,
                committed_ns: commitment.committed_ns,
                boundary,
            },
            self.acquisition.history.drain(..),
        ));
        Decision::Accepted {
            segment: commitment.segment,
            boundary_committed_ns: commitment.committed_ns,
        }
    }

    /// Gives up an admitted request.
    pub fn refuse(&mut self, ticket: Ticket, obstacle: Obstacle, now: HostNanos) -> Decision {
        self.deciding = false;
        let (reason, error) = obstacle.into_reason();
        self.reject(ticket.request, reason, error, now)
    }

    fn reject(
        &mut self,
        request: TriggerRequest,
        reason: RejectionReason,
        error: Option<String>,
        decided_ns: HostNanos,
    ) -> Decision {
        let limit: Option<RejectionLimit> = self.rejections.push(Rejection {
            detected_ns: request.detected_ns,
            decided_ns,
            source: request.source,
            reason: reason.clone(),
            configured_input: request.configured_input,
            route: request.route,
        });
        Decision::Rejected {
            reason,
            limit,
            error,
        }
    }

    /// The output was switched to high for the last accepted request, or that
    /// failed.
    pub fn acknowledged_high(
        &mut self,
        switch: OutputSwitch,
    ) -> Result<(), NoAcknowledgementExpected> {
        let progress = self.newest_acknowledgement()?;
        if !matches!(progress, Progress::Committed) {
            return Err(NoAcknowledgementExpected);
        }
        *progress = Progress::High(switch);
        Ok(())
    }

    /// The output was switched back to low, or that failed. After a failure no
    /// request is accepted until the next recovery.
    ///
    /// This is needed for every accepted request, also after a fault.
    pub fn acknowledged_low(&mut self, low: OutputSwitch) -> Result<(), NoAcknowledgementExpected> {
        let progress = self.newest_acknowledgement()?;
        let Progress::High(high) = progress else {
            return Err(NoAcknowledgementExpected);
        };
        let high = high.clone();
        let output = match low.failure {
            None => Output::Ready,
            Some(_) => Output::Stuck,
        };
        *progress = Progress::Finished(Acknowledgement { high, low });
        self.output = output;
        Ok(())
    }

    /// Only the newest segment can wait for its acknowledgement, because
    /// requests are refused while the output is busy.
    fn newest_acknowledgement(&mut self) -> Result<&mut Progress, NoAcknowledgementExpected> {
        let newest = self.capture.as_mut().or(self.captured.back_mut());
        let newest = newest.ok_or(NoAcknowledgementExpected)?;
        Ok(&mut newest.acknowledgement)
    }

    /// Reports a fault and closes admission. Returns whether the fault is new.
    ///
    /// A segment that was handed over is not changed. One that is still here
    /// loses its unusable frames unless the window shall be finished, and is
    /// not valid if the fault may concern it.
    pub fn fault(&mut self, fault: Fault, extent: Extent, after: AfterFault) -> bool {
        self.phase = match (after, self.phase) {
            (_, Phase::Stopping) | (AfterFault::Stop | AfterFault::FinishThenStop, _) => {
                Phase::Stopping
            }
            (AfterFault::Recover, Phase::Open) => Phase::Recovering { tuning: false },
            (AfterFault::Recover, Phase::Draining | Phase::Tuning) => {
                Phase::Recovering { tuning: true }
            }
            (AfterFault::Recover, recovering @ Phase::Recovering { .. }) => recovering,
        };
        if let Extent::Pairing { first_group, .. } = extent {
            self.acquisition.pairing.fail(first_group);
        }
        if after != AfterFault::FinishThenStop {
            self.acquisition.running = false;
            self.captured.extend(self.capture.take());
            for segment in &mut self.captured {
                segment.cut(&extent, &fault.reason);
            }
        }
        self.release_history();

        let first_group = extent.first_group();
        let faults = &mut self.acquisition.faults;
        if let Some(known) = faults.iter_mut().find(|known| known.fault == fault) {
            // `None` means every group and is also the smallest value.
            known.first_group = known.first_group.min(first_group);
            return false;
        }
        faults.push(ReportedFault { fault, first_group });
        true
    }

    /// The pulses are stopped and no further group will come. An open capture
    /// ends as incomplete.
    ///
    /// Report a fault before this. If this is called again, the first audit
    /// stays.
    pub fn end_acquisition(&mut self, audit: Audit) {
        self.acquisition.running = false;
        if let Some(mut capture) = self.capture.take() {
            capture.end("acquisition stopped before the segment was complete");
            self.captured.push_back(capture);
        }
        self.acquisition.pairing.end(audit);
        self.release_history();
    }

    fn release_history(&mut self) {
        if !self.needs_history() {
            self.acquisition.history.clear();
        }
    }

    /// The oldest segment whose capture ended, with its final evidence and the
    /// requests that were rejected until now.
    pub fn hand_over(&mut self) -> Result<Handoff<H>, Waiting> {
        let oldest = self.captured.front().ok_or(Waiting::ForSegment)?;
        let Progress::Finished(acknowledgement) = &oldest.acknowledgement else {
            return Err(Waiting::ForAcknowledgement);
        };
        let Proof::Closed { objection } = self.acquisition.pairing.proof(oldest.unproven_end())
        else {
            return Err(Waiting::ForPairing);
        };
        let acknowledgement = acknowledgement.clone();
        let segment = self.captured.pop_front().ok_or(Waiting::ForSegment)?;
        self.handed_over += 1;
        Ok(Handoff {
            slot: Slot {
                recording_number: segment.recording_number,
            },
            segment: segment.freeze(
                acknowledgement,
                &self.camera_ids,
                &self.acquisition.faults,
                objection,
                self.rejections.take(),
            ),
        })
    }

    /// The segment is reported and its images are released.
    pub fn release(&mut self, slot: Slot) {
        debug_assert!(slot.recording_number <= self.accepted, "a foreign slot");
        self.handed_over -= 1;
        self.finish_draining();
    }

    /// Stops accepting requests for good. An open capture goes on.
    pub fn stop(&mut self) {
        self.phase = Phase::Stopping;
        self.release_history();
    }

    /// Closes admission for camera tuning. The state is
    /// [`Draining`](State::Draining) until every accepted segment is written
    /// and then [`Tuning`](State::Tuning).
    pub fn begin_tuning(&mut self) -> Result<(), NotRecording> {
        if self.phase != Phase::Open {
            return Err(NotRecording);
        }
        self.phase = Phase::Draining;
        self.release_history();
        self.finish_draining();
        Ok(())
    }

    fn finish_draining(&mut self) {
        if self.phase == Phase::Draining && self.capacity().outstanding_segments == 0 {
            self.phase = Phase::Tuning;
        }
    }

    /// The pulses start again, for a recovery or with settings from camera
    /// tuning. Groups are counted from 0, and nothing of the previous
    /// acquisition is used, including its rejected requests.
    ///
    /// Hand over every captured segment before.
    pub fn restart(&mut self, windows: Windows) -> Result<(), RestartRefused> {
        if !matches!(self.phase, Phase::Tuning | Phase::Recovering { .. }) {
            return Err(RestartRefused::NotClosed);
        }
        if self.deciding {
            return Err(RestartRefused::RequestPending);
        }
        if self.capture.is_some() || !self.captured.is_empty() {
            return Err(RestartRefused::SegmentPending);
        }
        if let Phase::Recovering { .. } = self.phase {
            // Startup proved again that the output is low.
            self.output = Output::Ready;
        }
        self.windows = windows;
        self.acquisition = Acquisition::new(self.camera_ids.len());
        self.rejections = RejectionHistory::default();
        Ok(())
    }

    /// Ends a recovery or camera tuning. Requests that were detected before
    /// `now` are still refused. If tuning was interrupted by the recovery, it
    /// goes on instead.
    pub fn reopen(&mut self, now: HostNanos) -> Result<(), NotReady> {
        let (phase, reason) = match self.phase {
            Phase::Recovering { tuning: true } => (Phase::Draining, None),
            Phase::Recovering { tuning: false } => (Phase::Open, Some(RejectionReason::NotArmed)),
            Phase::Tuning => (Phase::Open, Some(RejectionReason::Tuning)),
            Phase::Open | Phase::Draining | Phase::Stopping => return Err(NotReady::NotClosed),
        };
        if !self.acquisition.is_ready(self.windows) {
            return Err(NotReady::HistoryNotFull);
        }
        if !self.has_free_slot() {
            return Err(NotReady::NoFreeSlot);
        }
        self.phase = phase;
        self.reopened = reason.map(|reason| (now, reason));
        self.release_history();
        self.finish_draining();
        Ok(())
    }
}
