use crate::{
    Acknowledgement, AcquisitionStart, Admission, AfterFault, Boundary, CapturedSegment, Clearance,
    Commitment, EndRefused, Group, Handoff, HandoffId, NoAcknowledgementExpected, NoFinalCounts,
    NotCleared, NotReady, NotRecording, NotReleased, Obstacle, OutputSwitch, Rejection,
    RestartRefused, SegmentOutcome, Slot, StartRefused, Ticket, TriggerRequest, UnknownTicket,
    acquisition::{Acquisition, Findings, Rest},
    capture::{Capture, Commit, Progress},
    publication::{Outstanding, Standing},
    rejection::RejectionHistory,
};
use cam_recorder_events::{Capacity, Decision, Fault, HostNanos, RejectionLimit, RejectionReason};
use cam_recorder_timing::{
    CaptureId, OtherCapture, PulseCountError, PulseReading, QuietBoundary, Refused,
};
use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU64,
    sync::Arc,
};

/// What the recorder is doing. Whether a request would be accepted is told by
/// [`Selector::is_eligible`], because that also needs a free recording slot and
/// the acknowledgement output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// The pairing check is settling, the pre-trigger window is not full yet, or the pulses
    /// were stopped.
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

/// What a group changed.
#[derive(Debug, Default, PartialEq)]
#[must_use = "faults have to be reported"]
pub struct Observed {
    /// The group was the last one of a segment.
    pub window_complete: bool,
    /// New faults that the group shows, the most important one first. They are
    /// already applied, and admission is closed.
    pub faults: Vec<Fault>,
}

/// Why there is no segment for the writer yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// No accepted segment has ended its capture.
    ForSegment,
    /// The acknowledgement output was not switched back yet.
    ForAcknowledgement,
    /// The pairing of its groups is not proven yet. Ask again after the next group,
    /// the next reading of the pulse counter or the counts of the end. Requests are
    /// accepted in the meantime if a slot is free. Do not give the segment up from
    /// outside: [`Selector::hand_over`] does that when waiting is no use any more.
    ForPairing,
}

/// Selects the frames of Recording Segments. See the [crate] documentation.
///
/// `H` is the handle of an image.
///
/// An acquisition goes through these calls:
///
/// 1. [`observe`](Self::observe) for every group and
///    [`read_pulses`](Self::read_pulses) every
///    [`reading_interval`](cam_recorder_timing::PulseRun::reading_interval). A
///    finished segment leaves with [`hand_over`](Self::hand_over).
/// 2. [`stop`](Self::stop), [`begin_tuning`](Self::begin_tuning) or a fault
///    closes admission.
/// 3. [`stop_generator`](Self::stop_generator) stops the pulses. After the last
///    group is observed, [`end_acquisition`](Self::end_acquisition) decides about
///    the segments that are still open.
/// 4. After tuning or a recovery, [`restart`](Self::restart) begins the next
///    acquisition and [`reopen`](Self::reopen) accepts requests again.
///
/// Every segment that was handed over is published with
/// [`clear_for_publication`](Self::clear_for_publication) and ends with
/// [`release`](Self::release), in any of these phases. If it cannot be
/// published, it ends with [`abandon`](Self::abandon).
///
/// Get the clearance and give the file its final name in one step, without
/// observing a group, passing on a reading or reporting a fault in between. A
/// recording with a clearance would otherwise be published as valid although it was
/// refuted just before.
pub struct Selector<H> {
    camera_ids: Vec<String>,
    capacity: NonZeroU64,
    auto_recovery: bool,
    phase: Phase,
    /// The decision whose ticket is out.
    deciding: Option<Arc<()>>,
    acquisition: Acquisition<H>,
    capture: Option<Capture<H>>,
    /// Segments whose capture ended, oldest first.
    captured: VecDeque<Capture<H>>,
    handed_over: Vec<Outstanding>,
    /// The released segments of this acquisition. Something can still speak against them.
    released: HashMap<HandoffId, Standing>,
    accepted: u64,
    output: Output,
    rejections: RejectionHistory,
    /// Since when requests are accepted, and the answer to older ones.
    opened: (HostNanos, RejectionReason),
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
    /// The pulses are about to start. Requests are accepted once the pairing
    /// check has settled and the pre-trigger window is full. Those that were
    /// detected before `now` are refused.
    ///
    /// With `auto_recovery` a fault that a group or a reading shows ends an open capture and
    /// leads to a recovery. Without it the session ends, but first the open
    /// capture goes on for as long as every camera delivers a frame for every
    /// group and nothing shows that they belong to different Frame Triggers. So
    /// lost images and gaps make a segment invalid, and everything else ends it, also a
    /// lost pulse counter.
    ///
    /// Refuses counts with which nothing could be proven. Read them again or give up.
    ///
    /// # Panics
    ///
    /// If there is no camera, or not one timing per camera.
    pub fn new(
        camera_ids: Vec<String>,
        capacity: NonZeroU64,
        auto_recovery: bool,
        now: HostNanos,
        start: AcquisitionStart,
    ) -> Result<Self, StartRefused> {
        Ok(Self {
            acquisition: Acquisition::new(camera_ids.len(), start)?,
            camera_ids,
            capacity,
            auto_recovery,
            phase: Phase::Open,
            deciding: None,
            capture: None,
            captured: VecDeque::new(),
            handed_over: Vec::new(),
            released: HashMap::new(),
            accepted: 0,
            output: Output::Ready,
            rejections: RejectionHistory::default(),
            opened: (now, RejectionReason::NotArmed),
        })
    }

    pub fn state(&self) -> State {
        match self.phase {
            Phase::Open if self.capture.is_some() => State::Capturing,
            Phase::Open if self.acquisition.is_ready() => State::Armed,
            Phase::Open => State::Filling,
            Phase::Draining => State::Draining,
            Phase::Tuning => State::Tuning,
            Phase::Recovering { .. } => State::Recovering,
            Phase::Stopping => State::Stopping,
        }
    }

    /// Whether settling and the fresh pre-trigger window are complete, even
    /// while admission is closed for recovery.
    pub fn history_ready(&self) -> bool {
        self.acquisition.is_ready()
    }

    /// Whether a request that is detected now would be admitted.
    pub fn is_eligible(&self) -> bool {
        self.obstacle(None).is_none()
    }

    /// Whether the last acknowledgement is known to have ended safely.
    pub fn acknowledgement_low(&self) -> bool {
        self.output == Output::Ready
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
                + self.handed_over.len() as u64,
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

    /// The number of groups since the start. The next one is the first that a
    /// fault which begins now can concern.
    pub const fn received_groups(&self) -> u64 {
        self.acquisition.received_groups()
    }

    /// Takes the next group of the acquisition, also if cameras are missing in it
    /// or a fault was found before, because every frame counts for the pairing.
    /// Pass all of them on before the end. The frames of a later one are released,
    /// but it can still show a fault or a contradiction.
    ///
    /// While pulses run, a group has to follow every capture deadline, also if no camera has
    /// delivered a frame. Without groups nothing tells how long a segment has waited for
    /// its proof, and it keeps its slot without a limit.
    ///
    /// Missing and damaged frames, gaps and wrong pairing are found here. What a
    /// group cannot show is reported with [`fault`](Self::fault). A damaged frame
    /// counts as received, so it has to be in the counts of the end too.
    ///
    /// A group with another number of cameras, or with a frame that was not received later
    /// than the one before it, ends the session. Once a fault or the end has stopped the
    /// use of the frames, such a group is not reported any more and a recovery goes on.
    ///
    /// A group of another acquisition is released and changes nothing.
    pub fn observe(&mut self, group: Group<H>) -> Result<Observed, OtherCapture> {
        let mut observed = Observed::default();
        let (name, findings) = self.acquisition.assess(&group, &self.camera_ids)?;
        if let Some(mut capture) = self.capture.take() {
            capture.push(name, group);
            if capture.is_full() {
                self.captured.push_back(capture);
                observed.window_complete = true;
            } else {
                self.capture = Some(capture);
            }
        } else if self.needs_history() {
            self.acquisition.remember(name, group);
        }
        if let Some(findings) = findings {
            observed.faults = self.apply(findings);
        }
        Ok(observed)
    }

    /// Compares a reading of the pulse counter with the groups, see
    /// [`PulseRun::read_pulses`](cam_recorder_timing::PulseRun::read_pulses). Pass the
    /// readings in the order in which they were taken, each one before the groups that
    /// were received after it, and all of them before the end. A reading that comes
    /// after a group with a fault proves nothing any more.
    ///
    /// A count that cannot be true is an error. It proves nothing, and the next one is
    /// compared again.
    ///
    /// Returns a fault, which is already applied, if this reading is the first to show one
    /// of these:
    ///
    /// - Pulses and frames contradict each other. No segment of this acquisition is valid
    ///   that is not published yet.
    /// - The counter is lost, because two counts in a row cannot be true, because it was
    ///   not read for so long that it may have wrapped unnoticed, or because more than 1024
    ///   readings wait for groups or reliable receipt times. An open capture ends as
    ///   incomplete, also in a session that is stopping. A finished segment stays valid if
    ///   it was proven before, otherwise it can only end as invalid. Every later reading of
    ///   this acquisition is an error, and the next [`restart`](Self::restart) takes a new
    ///   baseline.
    pub fn read_pulses(
        &mut self,
        reading: PulseReading,
    ) -> Result<Option<Fault>, Refused<PulseCountError>> {
        let pairing = &mut self.acquisition.evidence.pairing;
        let Some(fault) = pairing.read_pulses(reading, &self.camera_ids)? else {
            return Ok(None);
        };
        let findings = Findings {
            faults: vec![fault],
            cuts: Vec::new(),
            rest: Rest::Useless,
        };
        Ok(self.apply(findings).pop())
    }

    /// Runs `command`, which stops the pulses. `began` is a time before that, so read
    /// the clock directly before this call.
    ///
    /// Groups and readings from before the command can still follow. Later readings
    /// are not compared, because no pulse comes any more. No new request is accepted before
    /// the next start.
    pub fn stop_generator<T>(&mut self, began: HostNanos, command: impl FnOnce() -> T) -> T {
        self.acquisition.evidence.pairing.stop_generator(began);
        self.release_history();
        command()
    }

    /// Without this, images would be held for a segment that cannot come.
    fn needs_history(&self) -> bool {
        match self.phase {
            Phase::Open | Phase::Tuning | Phase::Recovering { .. } => {
                self.acquisition.serves_new_segments()
            }
            Phase::Draining | Phase::Stopping => false,
        }
    }

    /// Closes admission because of what a group or a reading shows. After the end of
    /// the acquisition it is closed already, and the next one starts afresh.
    fn apply(&mut self, findings: Findings) -> Vec<Fault> {
        let after = match (findings.rest, self.auto_recovery) {
            (Rest::Impossible, _) | (Rest::Useless, false) => AfterFault::Stop,
            (_, true) => AfterFault::Recover,
            (Rest::Fits, false) => AfterFault::FinishThenStop,
        };
        if after != AfterFault::FinishThenStop {
            let cause = findings.faults.first().map_or("", |fault| &fault.reason);
            if let Some(mut capture) = self.capture.take() {
                capture.end(cause);
                self.captured.push_back(capture);
            }
            for segment in &mut self.captured {
                for (first_group, on_time) in &findings.cuts {
                    segment.cut(*first_group, on_time, cause);
                }
            }
        }
        if !self.acquisition.evidence.pairing.has_ended() {
            self.close(after);
        }
        findings.faults
    }

    /// Decides whether a request may go on. Everything but its boundary and
    /// file name is checked here, and nothing is queued.
    ///
    /// What counts is the state at this call, not the one when the request was detected. So
    /// one that was detected during a capture is accepted if the capture has ended and its
    /// slot is free by now. The recording names the time of the detection. Only a request that
    /// was detected before the start or the last [`reopen`](Self::reopen), or that
    /// [began](TriggerRequest::began_while_filling) too early, is refused for its time.
    pub fn request(&mut self, request: TriggerRequest, now: HostNanos) -> Admission {
        match self.obstacle(Some(&request)) {
            Some(reason) => Admission::Refused(self.reject(request, reason, None, now)),
            None => {
                let decision = Arc::new(());
                self.deciding = Some(decision.clone());
                Admission::Admitted(Ticket { request, decision })
            }
        }
    }

    /// The first reason against a request. Without a request, one that is
    /// detected now.
    fn obstacle(&self, request: Option<&TriggerRequest>) -> Option<RejectionReason> {
        if self.deciding.is_some() {
            return Some(RejectionReason::BoundaryProcessing);
        }
        if let Some(reason) = self.closed() {
            return Some(reason);
        }
        let is_ready = self.acquisition.is_ready();
        if let Phase::Recovering { .. } = self.phase {
            return Some(if is_ready && !self.has_free_slot() {
                RejectionReason::WriterBusy
            } else {
                RejectionReason::NotArmed
            });
        }
        let (opened_ns, reason) = &self.opened;
        if request.is_some_and(|request| request.detected_ns < *opened_ns) {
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
    pub fn commit(
        &mut self,
        ticket: Ticket,
        commitment: Commitment,
    ) -> Result<Decision, UnknownTicket> {
        let request = self.take_back(ticket)?;
        let closed = match self.phase {
            // The fault was found while the queued groups were observed.
            Phase::Recovering { tuning: false } => Some(RejectionReason::ShuttingDown),
            _ => self.closed(),
        };
        if let Some(reason) = closed {
            return Ok(self.reject(request, reason, None, commitment.decided_ns));
        }
        let is_ready = self.acquisition.is_ready();
        let boundary = self.acquisition.boundary.clone();
        let Some(boundary) =
            boundary.filter(|boundary| is_ready && boundary.group == commitment.boundary_group)
        else {
            let reason = RejectionReason::BoundaryUnavailable;
            return Ok(self.reject(request, reason, None, commitment.decided_ns));
        };

        self.accepted += 1;
        self.output = Output::Busy;
        self.capture = Some(Capture::new(
            self.accepted,
            commitment.segment.clone(),
            self.acquisition.window,
            Commit {
                request,
                decided_ns: commitment.decided_ns,
                committed_ns: commitment.committed_ns,
                boundary,
            },
            self.acquisition.take_history(),
        ));
        Ok(Decision::Accepted {
            segment: commitment.segment,
            boundary_committed_ns: commitment.committed_ns,
        })
    }

    /// Gives up an admitted request.
    pub fn refuse(
        &mut self,
        ticket: Ticket,
        obstacle: Obstacle,
        now: HostNanos,
    ) -> Result<Decision, UnknownTicket> {
        let request = self.take_back(ticket)?;
        let (reason, error) = obstacle.into_reason();
        Ok(self.reject(request, reason, error, now))
    }

    fn take_back(&mut self, ticket: Ticket) -> Result<TriggerRequest, UnknownTicket> {
        let own = self.deciding.as_ref();
        if !own.is_some_and(|own| Arc::ptr_eq(own, &ticket.decision)) {
            return Err(UnknownTicket(ticket));
        }
        self.deciding = None;
        Ok(ticket.request)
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

    /// Reports a fault that the groups do not show, and closes admission.
    /// Returns whether the fault is new.
    ///
    /// No unpublished segment with `first_group` or a later one is valid. For a
    /// counter that is read from time to time this is the number of
    /// [received groups](Self::received_groups) at the previous reading, and 0 if
    /// nothing is known. If the last reading of such a counter is missing, report that in the
    /// same way before the segments are published, also after the end of the acquisition:
    /// nobody knows what it would have shown. An unfinished segment keeps its frames.
    ///
    /// A fault of another acquisition changes nothing.
    pub fn fault(
        &mut self,
        capture: CaptureId,
        fault: Fault,
        first_group: u64,
        after: AfterFault,
    ) -> Result<bool, OtherCapture> {
        self.acquisition.evidence.pairing.accept(capture)?;
        if after != AfterFault::FinishThenStop
            && let Some(mut capture) = self.capture.take()
        {
            capture.end(&fault.reason);
            self.captured.push_back(capture);
        }
        self.close(after);
        Ok(self.acquisition.evidence.add(fault, first_group))
    }

    fn close(&mut self, after: AfterFault) {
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
        self.acquisition.failed |= after != AfterFault::FinishThenStop;
        self.release_history();
    }

    /// The [generator is stopped](Self::stop_generator) and no further group will
    /// come. An open capture ends as incomplete. `end` is the state of the counters
    /// after the stop, or says why it could not be read. `read` is a time after that.
    ///
    /// Observe every group before this, because the comparison counts them. The
    /// first counts decide. Read them again until they settle or the program gives
    /// up, and only then report that there are none. If they come after all, they
    /// still decide about segments that were not handed over yet.
    ///
    /// `received` in these counts has to include every frame that was taken from the
    /// driver, also a [failed](crate::FailedFrame) one. If a frame that was observed is not in
    /// them, they contradict the frames, and no segment that is not published yet is valid.
    ///
    /// Two equal readings are not enough. Pass counts only if whoever read them says that no
    /// frame is on its way and that every frame is in them. Otherwise pass
    /// [`NoFinalCounts::Failed`]. Wrong counts that happen to agree would prove a wrong
    /// segment.
    ///
    /// Counts of another acquisition or of other cameras change nothing, and the
    /// acquisition has not ended.
    ///
    /// Returns a fault if these counts are the first to show that the counter is lost or that
    /// pulses and frames contradict each other. A loss does not concern segments that were
    /// proven before. A contradiction is returned instead of a loss. It also casts doubt on
    /// segments of this acquisition that are already published, unless they were compared
    /// while the pulses ran and frames are only missing. A late group can then still show a
    /// second one that refutes every segment.
    #[must_use = "a fault has to be reported"]
    pub fn end_acquisition(
        &mut self,
        end: Result<QuietBoundary, NoFinalCounts>,
        read: HostNanos,
    ) -> Result<Option<Fault>, EndRefused> {
        let pairing = &mut self.acquisition.evidence.pairing;
        let fault = pairing.end(end, read, &self.camera_ids)?;
        if fault.is_some() && pairing.frames_missing() {
            // A late group can replace this finding with a stronger one.
            // Keep it for each affected writer, even before its next clearance.
            let evidence = &self.acquisition.evidence;
            for pending in &mut self.handed_over {
                if let Standing::Current(claim) = &mut pending.standing {
                    claim.objections = evidence.objections_after_handoff(claim, &self.camera_ids);
                }
            }
        }
        if let Some(mut capture) = self.capture.take() {
            capture.end("acquisition stopped before the segment was complete");
            self.captured.push_back(capture);
        }
        self.release_history();
        Ok(fault)
    }

    fn release_history(&mut self) {
        if !self.needs_history() {
            self.acquisition.take_history();
        }
    }

    /// The oldest segment whose capture ended, once its outcome is known, with
    /// the requests that were rejected until now.
    ///
    /// A segment is invalid and stays so if nothing has proven it when a group comes
    /// more than [`PulseRun::longest_wait`](cam_recorder_timing::PulseRun::longest_wait)
    /// after its last one. Otherwise it could block the only recording slot for as long
    /// as the pulses run. After a pause in the good readings of the pulse counter this time
    /// begins again, for at most five seconds more. This needs a group after every capture deadline, see
    /// [`observe`](Self::observe). During a recovery or a stop, and always after
    /// [`stop_generator`](Self::stop_generator), it waits for the counts of the end
    /// instead. So always call [`end_acquisition`](Self::end_acquisition), also if they
    /// cannot be read.
    pub fn hand_over(&mut self) -> Result<Handoff<H>, Waiting> {
        let oldest = self.captured.front().ok_or(Waiting::ForSegment)?;
        let Progress::Finished(acknowledgement) = &oldest.acknowledgement else {
            return Err(Waiting::ForAcknowledgement);
        };
        let evidence = &self.acquisition.evidence;
        let objections = match evidence.objections(&oldest.whole_groups(), &self.camera_ids) {
            Some(objections) => objections,
            None if self.has_waited_too_long(oldest) => {
                vec![evidence.pairing.never_proven()]
            }
            None => return Err(Waiting::ForPairing),
        };
        let acknowledgement = acknowledgement.clone();
        let oldest = self.captured.pop_front().ok_or(Waiting::ForSegment)?;
        let recording_number = oldest.recording_number;
        let rejections = self.rejections.take();
        let (segment, claim) =
            oldest.split(acknowledgement, &self.camera_ids, rejections, objections);
        let provisional_outcome = evidence.judge(&claim, &self.camera_ids);
        let id = segment.handoff_id();
        self.handed_over.push(Outstanding {
            id: id.clone(),
            standing: Standing::Current(claim),
        });
        Ok(Handoff {
            slot: Slot {
                recording_number,
                id,
            },
            segment,
            provisional_outcome,
        })
    }

    /// Only a session that records or drains keeps the pulses running until every
    /// segment is written.
    fn has_waited_too_long(&self, segment: &Capture<H>) -> bool {
        let pairing = &self.acquisition.evidence.pairing;
        let last_received = segment.last_received;
        matches!(self.phase, Phase::Open | Phase::Draining)
            && last_received.is_some_and(|time| pairing.has_waited_too_long(time))
    }

    /// The segments that wait for [`hand_over`](Self::hand_over), oldest first.
    ///
    /// Whoever writes a log can tell from this that a window was complete before a
    /// fault came, and which segments the fault spoils.
    pub fn captured(&self) -> impl Iterator<Item = CapturedSegment<'_>> {
        self.captured.iter().map(|segment| CapturedSegment {
            recording_number: segment.recording_number,
            identity: &segment.identity,
            images: segment.images().collect(),
            is_full: segment.is_full(),
            is_refuted: self.is_refuted(segment),
        })
    }

    fn is_refuted(&self, segment: &Capture<H>) -> bool {
        let evidence = &self.acquisition.evidence;
        let mut faults = evidence.faults.iter();
        let objections = evidence.objections(&segment.whole_groups(), &self.camera_ids);
        !segment.is_full()
            || faults.any(|fault| fault.first_group < segment.end_group())
            || objections.is_some_and(|objections| !objections.is_empty())
            || !segment.frame_losses(&self.camera_ids).is_empty()
    }

    /// The outcome of a segment that was handed over, as it stands now. One that was
    /// [released](Self::release) is judged as well, until the next acquisition begins, because
    /// a fault can still show that its recording is wrong. Nothing if it is not one of this
    /// selector, or if it was abandoned.
    ///
    /// This is no permission to publish it, see
    /// [`clear_for_publication`](Self::clear_for_publication).
    pub fn outcome_of(&self, segment: &HandoffId) -> Option<SegmentOutcome> {
        // A late fault can require a decision for every published segment
        // before the recorder can stop the cameras. Only active slots are bounded.
        let standing = self.released.get(segment).or_else(|| {
            self.handed_over
                .iter()
                .find(|item| item.id == *segment)
                .map(|item| &item.standing)
        })?;
        Some(match standing {
            Standing::Current(claim) => self.acquisition.evidence.judge(claim, &self.camera_ids),
            Standing::Settled(outcome) => outcome.clone(),
        })
    }

    /// Asks for the outcome of a segment again. Do this immediately before it
    /// is published, because later groups, faults and the end of the acquisition
    /// can still speak against it. `written` is the outcome in the file.
    pub fn clear_for_publication(
        &self,
        slot: Slot,
        written: &SegmentOutcome,
    ) -> Result<Clearance, NotCleared> {
        let Some(outcome) = self.outcome_of(&slot.id) else {
            return Err(NotCleared::Unknown(slot));
        };
        if outcome == *written {
            Ok(Clearance { slot, outcome })
        } else {
            Err(NotCleared::Changed { slot, outcome })
        }
    }

    /// The segment is published and reported. Its slot is free once the
    /// [`Segment`](crate::Segment) with its images is dropped, so do that before.
    pub fn release(&mut self, clearance: Clearance) -> Result<(), NotReleased<Clearance>> {
        let released = self.free(clearance, Clearance::handoff_id)?;
        self.released.insert(released.id, released.standing);
        Ok(())
    }

    /// Like [`release`](Self::release) for a segment that is not published, for
    /// example because it could not be written.
    pub fn abandon(&mut self, slot: Slot) -> Result<(), NotReleased<Slot>> {
        self.free(slot, |slot| &slot.id).map(drop)
    }

    fn free<T>(
        &mut self,
        owner: T,
        id: fn(&T) -> &HandoffId,
    ) -> Result<Outstanding, NotReleased<T>> {
        let id = id(&owner);
        let mut segments = self.handed_over.iter();
        let Some(index) = segments.position(|segment| segment.id == *id) else {
            return Err(NotReleased::Unknown(owner));
        };
        if id.0.strong_count() > 0 {
            return Err(NotReleased::StillHeld(owner));
        }
        let segment = self.handed_over.remove(index);
        self.finish_draining();
        Ok(segment)
    }

    /// Stops accepting requests for good. An open capture goes on.
    pub fn stop(&mut self) {
        self.phase = Phase::Stopping;
        self.release_history();
    }

    /// Closes admission for camera tuning. The state is
    /// [`Draining`](State::Draining) until every accepted segment is written
    /// and then [`Tuning`](State::Tuning).
    ///
    /// A fault during tuning is treated like any other one, also a lost pulse counter and
    /// also after the stop command: with recovery it interrupts tuning, and without
    /// recovery it ends the session. What only the counts of the
    /// [end](Self::end_acquisition) show changes nothing here, because the next start takes a
    /// new baseline.
    pub fn begin_tuning(&mut self) -> Result<(), NotRecording> {
        if self.phase != Phase::Open {
            return Err(NotRecording);
        }
        self.drain_for_tuning();
        Ok(())
    }

    /// From here on the cameras may get other settings, so only a new start can serve
    /// requests again.
    fn drain_for_tuning(&mut self) {
        self.phase = Phase::Draining;
        self.acquisition.outdated = true;
        self.release_history();
        self.finish_draining();
    }

    fn finish_draining(&mut self) {
        if self.phase == Phase::Draining && self.capacity().outstanding_segments == 0 {
            self.phase = Phase::Tuning;
        }
    }

    /// The pulses start again, for a recovery or with settings from camera
    /// tuning. Only tuning can change the window. Groups are counted from 0, and nothing of the previous
    /// acquisition is used, including its rejected requests.
    ///
    /// End the acquisition and hand over every captured segment before. The
    /// outcome of segments that are still being written is final from here on.
    ///
    /// If this is refused, nothing has changed. Counts with which nothing could be proven are
    /// refused like in [`new`](Self::new).
    ///
    /// # Panics
    ///
    /// If there is not one timing per camera.
    pub fn restart(&mut self, start: AcquisitionStart) -> Result<(), RestartRefused> {
        if !matches!(self.phase, Phase::Tuning | Phase::Recovering { .. }) {
            return Err(RestartRefused::NotClosed);
        }
        if self.deciding.is_some() {
            return Err(RestartRefused::RequestPending);
        }
        if !self.acquisition.evidence.pairing.has_ended() {
            return Err(RestartRefused::NotEnded);
        }
        if !self.captured.is_empty() {
            return Err(RestartRefused::SegmentPending);
        }
        if start.capture == self.acquisition.evidence.pairing.capture() {
            return Err(RestartRefused::SameCapture);
        }
        let is_recovery = matches!(self.phase, Phase::Recovering { .. });
        if is_recovery && start.window != self.acquisition.window {
            return Err(RestartRefused::OtherWindow);
        }
        let next = Acquisition::new(self.camera_ids.len(), start)?;
        for segment in &mut self.handed_over {
            if let Standing::Current(claim) = &segment.standing {
                let outcome = self.acquisition.evidence.judge(claim, &self.camera_ids);
                segment.standing = Standing::Settled(outcome);
            }
        }
        self.released.clear();
        if is_recovery {
            // Startup proved again that the output is low.
            self.output = Output::Ready;
        }
        self.acquisition = next;
        self.rejections = RejectionHistory::default();
        Ok(())
    }

    /// Ends a recovery or camera tuning. It needs a [`restart`](Self::restart) after the last
    /// change of a setting, and also if none has changed. Requests that were detected before
    /// `now` are still refused.
    ///
    /// If tuning was interrupted by the recovery, it goes on instead. To end it, start
    /// again and call this a second time, because the settings may change until then.
    ///
    /// If the acknowledgement output could not be switched back, only a recovery
    /// helps, because it proves again that the output is low.
    pub fn reopen(&mut self, now: HostNanos) -> Result<(), NotReady> {
        // The answer to older requests, or nothing if tuning goes on.
        let reason = match self.phase {
            Phase::Recovering { tuning: true } => None,
            Phase::Recovering { tuning: false } => Some(RejectionReason::NotArmed),
            Phase::Tuning => Some(RejectionReason::Tuning),
            Phase::Open | Phase::Draining | Phase::Stopping => return Err(NotReady::NotClosed),
        };
        if self.deciding.is_some() {
            return Err(NotReady::RequestPending);
        }
        if !self.acquisition.serves_new_segments() {
            return Err(NotReady::NotRestarted);
        }
        if self.output != Output::Ready {
            return Err(NotReady::OutputNotLow);
        }
        if !self.acquisition.is_ready() {
            return Err(NotReady::HistoryNotFull);
        }
        if !self.has_free_slot() {
            return Err(NotReady::NoFreeSlot);
        }
        if let Some(reason) = reason {
            self.phase = Phase::Open;
            self.opened = (now, reason);
        } else {
            self.drain_for_tuning();
        }
        Ok(())
    }
}
