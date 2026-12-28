//! From the last image of a recording to its final name.

use std::sync::Arc;

use cam_recorder_events::{
    CapacityReleased, CaptureComplete, CounterErrors, DrainReason, ErrorType, EventBody,
    FrameIdSource, FrameLoss, Handoff as HandoffFacts, HostNanos, LifecycleState,
    PublicationContinuity, PublicationDrained, SegmentIncompleteQueued, SegmentLosses, SegmentRef,
    StopReason, Validity, WriterFailure, WriterStart,
};
use cam_recorder_output::{Published, SegmentReservation};
use cam_recorder_segments::{
    CapturedSegment, HandoffId, Loss, NotCleared, NotReleased, SegmentOutcome, Selector, Slot,
    State,
};
use cam_recorder_writer::{Publication, PublishedFile, SessionRecord};

use super::{Core, Disposition, Effect};
use crate::{
    permission::Permission,
    writers::{WriteJob, WriterAnswer, WriterOrder},
};

/// An accepted recording until its slot is free again.
pub(crate) struct Recording {
    pub number: u64,
    pub segment: SegmentRef,
    pub incomplete_path: String,
    /// When its newest image was received.
    pub last_received: HostNanos,
    /// Names it once it has left the selector.
    pub handoff: Option<(HandoffId, HandoffFacts)>,
    /// Whether something speaks against it. This never changes back.
    pub is_spoiled: bool,
    pub stage: Stage,
    record: Arc<SessionRecord>,
    is_capture_logged: bool,
    published: bool,
    /// A failed publication can still leave a complete file under its final name.
    failed_after_link_attempt: bool,
}

/// Where a recording is, and who has its slot.
pub(crate) enum Stage {
    /// The selector has it, and the writer will need the name.
    Captured(SegmentReservation),
    /// The writer stores this outcome.
    Writing(Slot, SegmentOutcome),
    /// The file has this outcome and waits for the permission to publish it.
    Stored(Slot, SegmentOutcome),
    Permitted(Arc<Permission>),
    /// Something has spoken against it before the writer used the permission.
    Withdrawn {
        permission: Arc<Permission>,
        /// The writer has noticed that.
        is_back: bool,
    },
    /// It has its result. Its images may still be in use for a moment.
    Published(Arc<Permission>),
    Failed(Slot),
    /// Only while it changes from one stage to the next.
    Changing,
}

/// A complete recording whose place in the session was not told yet.
pub(crate) struct PublishedHandoff {
    segment: SegmentRef,
    facts: HandoffFacts,
}

/// A recording that may be visible as valid. A fault can still show that it is wrong.
pub(crate) struct KeptRecording {
    pub segment: SegmentRef,
    pub handoff: HandoffId,
    /// Only successful publications count towards the number saved.
    pub credited: bool,
}

impl Recording {
    pub fn new(
        number: u64,
        segment: SegmentRef,
        name: SegmentReservation,
        record: Arc<SessionRecord>,
        now: HostNanos,
    ) -> Self {
        Self {
            number,
            segment,
            incomplete_path: name.incomplete_path().to_string_lossy().into_owned(),
            last_received: now,
            handoff: None,
            is_spoiled: false,
            stage: Stage::Captured(name),
            record,
            is_capture_logged: false,
            published: false,
            failed_after_link_attempt: false,
        }
    }

    fn take_stage(&mut self) -> Stage {
        std::mem::replace(&mut self.stage, Stage::Changing)
    }

    pub(super) fn has_result(&self) -> bool {
        matches!(self.stage, Stage::Published(_) | Stage::Failed(_))
    }

    pub fn is_published(&self) -> bool {
        self.published
    }

    pub fn may_have_final_name(&self) -> bool {
        self.is_published() || self.failed_after_link_attempt
    }

    /// The temporary path of a recording that has no result at the end of the session. If its
    /// writer has not begun to publish it, it never will.
    pub fn without_result(&self) -> Option<String> {
        if self.has_result() {
            return None;
        }
        if let Stage::Permitted(permission) = &self.stage {
            permission.withdraw();
        }
        Some(self.incomplete_path.clone())
    }

    pub fn into_published(self) -> Option<PublishedHandoff> {
        let segment = self.segment;
        let (_, facts) = self.handoff.filter(|_| self.published)?;
        Some(PublishedHandoff { segment, facts })
    }
}

impl Core {
    /// Tells which windows are full, before a fault is told that does not concern them.
    ///
    /// The others wait until they are handed over. Such a window can still lose images that
    /// turn out to belong to other pulses, and then it was never complete.
    pub(super) fn log_unconcerned_captures(&mut self) {
        let Some(selector) = &self.selector else {
            return;
        };
        let full = selector.captured().filter(|captured| captured.is_full);
        let unconcerned = full.filter(|captured| !captured.is_refuted);
        let facts = |captured: CapturedSegment<'_>| (captured.recording_number, captured.images);
        let complete: Vec<_> = unconcerned.map(facts).collect();
        for (number, images) in complete {
            if let Some(index) = self.recordings.iter().position(|one| one.number == number) {
                self.log_complete_capture(index, images);
            }
        }
    }

    fn log_complete_capture(&mut self, index: usize, images: Vec<u64>) {
        let recording = &mut self.recordings[index];
        if !std::mem::replace(&mut recording.is_capture_logged, true) {
            let event = CaptureComplete {
                last_received_ns: Some(recording.last_received),
                segment: recording.segment.clone(),
                frame_counts: self.cameras.by_id(images),
            };
            self.log(EventBody::CaptureComplete(event));
        }
    }

    /// Gives every recording to a writer whose images are proven or never will be.
    pub(super) fn hand_over(&mut self) {
        while let Some(Ok(handoff)) = self.selector.as_mut().map(Selector::hand_over) {
            let number = handoff.segment.recording_number;
            let Some(index) = self.recordings.iter().position(|one| one.number == number) else {
                continue;
            };
            let outcome = handoff.provisional_outcome;
            if !matches!(outcome, SegmentOutcome::Incomplete { .. }) {
                let cameras = handoff.segment.cameras().iter();
                let images = cameras.map(|camera| camera.frames.iter().flatten().count() as u64);
                self.log_complete_capture(index, images.collect());
            }
            let facts = self.handoff_facts();
            let recording = &mut self.recordings[index];
            let Stage::Captured(reservation) = recording.take_stage() else {
                continue;
            };
            recording.handoff = Some((handoff.segment.handoff_id(), facts));
            recording.is_spoiled |= !outcome.is_valid();
            recording.stage = Stage::Writing(handoff.slot, outcome.clone());
            let record = Arc::clone(&recording.record);
            let segment = recording.segment.clone();
            let path = recording.incomplete_path.clone();
            let outstanding_segments = self.capacity().outstanding_segments;
            self.log(match outcome {
                SegmentOutcome::Incomplete { .. } => {
                    EventBody::SegmentIncompleteQueued(SegmentIncompleteQueued { segment, path })
                }
                _ => EventBody::WriterStart(WriterStart {
                    path: segment.event_id.as_str().to_owned(),
                    segment,
                    outstanding_segments,
                }),
            });
            self.effects.push_back(Effect::Write(Box::new(WriteJob {
                number,
                reservation,
                segment: handoff.segment,
                outcome,
                record,
                threads: self.plan.writer_threads,
            })));
        }
    }

    pub(super) fn writer_answered(&mut self, number: u64, answer: WriterAnswer) {
        let Some(index) = self.recordings.iter().position(|one| one.number == number) else {
            return;
        };
        let recording = &mut self.recordings[index];
        match (answer, recording.take_stage()) {
            (WriterAnswer::Stored, Stage::Writing(slot, outcome)) => {
                recording.stage = Stage::Stored(slot, outcome);
            }
            (WriterAnswer::Stored, Stage::Withdrawn { permission, .. }) => {
                recording.stage = Stage::Withdrawn {
                    permission,
                    is_back: true,
                };
            }
            (WriterAnswer::Finished(publication, file), Stage::Permitted(permission)) => {
                recording.stage = Stage::Published(Arc::clone(&permission));
                self.published(index, permission.clearance().outcome(), publication, file);
            }
            (WriterAnswer::Failed(failure), stage) => {
                recording.stage = match stage {
                    Stage::Writing(slot, _) | Stage::Stored(slot, _) => Stage::Failed(slot),
                    Stage::Permitted(permission) => {
                        // A panic after taking permission can leave the final name visible.
                        recording.failed_after_link_attempt = !permission.withdraw();
                        Stage::Published(permission)
                    }
                    Stage::Withdrawn { permission, .. } => Stage::Published(permission),
                    other => other,
                };
                self.writer_failed(failure);
            }
            // The threads of the writer answer in no other order.
            (_, stage) => recording.stage = stage,
        }
    }

    fn published(
        &mut self,
        index: usize,
        outcome: &SegmentOutcome,
        publication: Publication,
        file: Option<Box<PublishedFile>>,
    ) {
        match publication {
            Publication::Failed(failure, state) => {
                self.recordings[index].failed_after_link_attempt = state != Published::No;
                self.writer_failed(failure);
            }
            Publication::Incomplete(event) => {
                self.summary.incomplete += 1;
                self.log(EventBody::SegmentIncomplete(event));
            }
            Publication::Complete(event) => {
                let recording = &mut self.recordings[index];
                // The writer reports what it stored. A fault may have arrived since then.
                recording.is_spoiled |= event.validity != Validity::Valid;
                if recording.is_spoiled {
                    self.summary.saved_invalid += 1;
                } else {
                    self.summary.saved_valid += 1;
                }
                recording.published = true;
                self.stored.push((recording.number, event.path.clone()));
                let segment = recording.segment.clone();
                self.log(EventBody::FrameLoss(FrameLoss::SegmentSummary(losses(
                    segment, outcome,
                ))));
                self.log_with_file(EventBody::WriterComplete(event), file);
            }
        }
    }

    /// Nothing more is recorded after a disk has failed, but the other recordings are kept.
    fn writer_failed(&mut self, failure: WriterFailure) {
        self.summary.publication_failures += 1;
        let message = failure.error.clone();
        self.log(EventBody::WriterFailure(failure));
        self.writer_failed |= !self.is_stopping();
        self.stop(StopReason::WriterFailure);
        self.fail(ErrorType::Publication, message);
    }

    /// Lets the writers publish what nothing can speak against any more.
    pub(super) fn permit(&mut self) {
        let Some(selector) = &self.selector else {
            return;
        };
        for recording in &mut self.recordings {
            if let Stage::Withdrawn { is_back: true, .. } = recording.stage
                && let Stage::Withdrawn { permission, .. } = recording.take_stage()
            {
                recording.stage = match Permission::into_clearance(permission) {
                    Ok(clearance) => {
                        let outcome = clearance.outcome().clone();
                        Stage::Stored(clearance.into_slot(), outcome)
                    }
                    Err(permission) => Stage::Withdrawn {
                        permission,
                        is_back: true,
                    },
                };
            }
            let is_settled = recording.segment.capture_acquisition_index != self.acquisition
                || self.closed.is_some()
                || !self.capture.is_lost() && self.capture.is_settled(recording.last_received);
            if !is_settled || !matches!(recording.stage, Stage::Stored(..)) {
                continue;
            }
            let Stage::Stored(slot, written) = recording.take_stage() else {
                continue;
            };
            let order = match selector.clear_for_publication(slot, &written) {
                Ok(clearance) => {
                    let permission = Permission::new(clearance);
                    recording.stage = Stage::Permitted(Arc::clone(&permission));
                    WriterOrder::Publish(permission)
                }
                Err(NotCleared::Changed { slot, outcome }) => {
                    recording.is_spoiled |= !outcome.is_valid();
                    recording.stage = Stage::Writing(slot, outcome.clone());
                    WriterOrder::Rewrite(outcome)
                }
                // It came from this selector. Without a permission the file is not published.
                Err(NotCleared::Unknown(slot)) => {
                    recording.stage = Stage::Stored(slot, written);
                    continue;
                }
            };
            let order = Effect::Writer(recording.number, order);
            self.effects.push_back(order);
        }
    }

    /// Frees the slots of the recordings that have their result.
    pub(super) fn free_slots(&mut self) {
        let mut index = 0;
        while index < self.recordings.len() {
            if self.recordings[index].has_result() && self.free_slot(index) {
                let recording = self.recordings.remove(index);
                self.effects.push_back(Effect::WriterDone(recording.number));
                let capacity = self.capacity();
                self.log(EventBody::CapacityReleased(CapacityReleased {
                    segment: recording.segment.clone(),
                    capacity,
                }));
                self.handoffs.extend(recording.into_published());
            } else {
                index += 1;
            }
        }
    }

    /// Whether the slot is free. If the images are still in use, this can be tried again.
    fn free_slot(&mut self, index: usize) -> bool {
        let Some(selector) = &mut self.selector else {
            return true;
        };
        let recording = &mut self.recordings[index];
        let slot = match recording.take_stage() {
            Stage::Published(permission) => match Permission::into_clearance(permission) {
                Ok(clearance) if recording.may_have_final_name() && !recording.is_spoiled => {
                    return match selector.release(clearance) {
                        Ok(()) => {
                            if recording.segment.capture_acquisition_index == self.acquisition
                                && let Some((handoff, _)) = &recording.handoff
                            {
                                self.kept.push(KeptRecording {
                                    segment: recording.segment.clone(),
                                    handoff: handoff.clone(),
                                    credited: recording.is_published(),
                                });
                            }
                            true
                        }
                        Err(NotReleased::Unknown(_)) => true,
                        Err(NotReleased::StillHeld(clearance)) => {
                            recording.stage = Stage::Published(Permission::new(clearance));
                            false
                        }
                    };
                }
                Ok(clearance) => clearance.into_slot(),
                Err(permission) => {
                    recording.stage = Stage::Published(permission);
                    return false;
                }
            },
            Stage::Failed(slot) => slot,
            other => {
                recording.stage = other;
                return false;
            }
        };
        match selector.abandon(slot) {
            Ok(()) | Err(NotReleased::Unknown(_)) => true,
            Err(NotReleased::StillHeld(slot)) => {
                recording.stage = Stage::Failed(slot);
                false
            }
        }
    }

    fn handoff_facts(&self) -> HandoffFacts {
        let counters = self.capture.counters.last(&self.cameras);
        HandoffFacts {
            frame_ids_before: self.frame_ids(),
            frame_id_sources: self
                .cameras
                .by_id(self.cameras.ids.iter().map(|_| FrameIdSource::SdkDmaNumber)),
            transport_counter_errors: CounterErrors {
                before: counters.is_none().then(|| "they were not read".into()),
                after: None,
            },
            transport_counters_before: counters,
        }
    }

    fn frame_ids(&self) -> std::collections::BTreeMap<String, u64> {
        let numbers = &self.capture.deliveries.numbers;
        let numbers = self.cameras.ids.iter().zip(numbers);
        numbers
            .filter_map(|(id, number)| Some((id.clone(), (*number)?)))
            .collect()
    }

    /// Tells for each complete recording whether the recorder was ready again after it.
    pub(super) fn report_handoffs(&mut self) {
        if self.handoffs.is_empty() {
            return;
        }
        let draining = self.gate_closed();
        let drained: Vec<_> = self
            .handoffs
            .extract_if(.., |one| {
                draining || one.segment.capture_acquisition_index != self.acquisition
            })
            .collect();
        for PublishedHandoff { segment, facts } in drained {
            let reason = if segment.capture_acquisition_index != self.acquisition
                || self.disposition == Disposition::Recovering
            {
                DrainReason::Recovery
            } else if self.disposition == Disposition::Recording {
                DrainReason::Tuning
            } else if self.writer_failed {
                DrainReason::WriterFailure
            } else {
                DrainReason::Shutdown
            };
            self.log(EventBody::PublicationDrained(Box::new(
                PublicationDrained {
                    segment,
                    handoff: facts,
                    reason,
                    rearm_expected: false,
                },
            )));
        }
        if self.handoffs.is_empty() {
            return;
        }
        let selector = self.selector.as_ref();
        if !selector.is_some_and(|selector| selector.state() == State::Armed) {
            return;
        }
        let ids = self.frame_ids();
        let after = self.capture.counters.last(&self.cameras);
        let ready: Vec<_> = self
            .handoffs
            .extract_if(.., |handoff| {
                // Every camera has to have delivered since then.
                let mut before = handoff.facts.frame_ids_before.iter();
                before.all(|(id, before)| ids.get(id).is_some_and(|after| after > before))
            })
            .collect();
        for PublishedHandoff { segment, facts } in ready {
            self.log(EventBody::PublicationContinuity(Box::new(
                PublicationContinuity {
                    segment,
                    handoff: facts,
                    recorder_state: LifecycleState::Armed,
                    frame_ids_after: ids.clone(),
                    transport_counters_after: after.clone(),
                },
            )));
        }
    }
}

/// The verdict about a full window.
fn losses(segment: SegmentRef, outcome: &SegmentOutcome) -> SegmentLosses {
    // The log and status both encode this on the acquisition thread. Bound
    // both the number formatted and the text they receive. The writer has
    // already recorded the evidence from the original outcome.
    const MAX_DESCRIPTIONS: usize = 32;
    const MAX_BYTES: usize = 16 * 1024;
    let total = match outcome {
        SegmentOutcome::Valid => 0,
        SegmentOutcome::Invalid { further, .. } => 1 + further.len(),
        SegmentOutcome::Incomplete { losses, .. } => losses.len(),
    };
    let mut descriptions = Vec::new();
    let mut remaining = MAX_BYTES;
    for loss in outcome.losses().take(MAX_DESCRIPTIONS) {
        let text = loss.to_string();
        if text.len() > remaining {
            break;
        }
        remaining -= text.len();
        descriptions.push(text);
    }
    SegmentLosses {
        segment,
        valid: outcome.is_valid(),
        losses_omitted: (total - descriptions.len()) as u64,
        losses: descriptions,
        repeated_failure: total == 1
            && matches!(outcome.losses().next(), Some(Loss::Acknowledgement { .. })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::{Event, EventId, LogReader, SessionLog};
    use std::{num::NonZeroU64, time::Duration};

    fn segment() -> SegmentRef {
        SegmentRef {
            event_id: EventId::new("clip-0001.h5").unwrap(),
            capture_acquisition_index: NonZeroU64::MIN,
            configuration_revision: 0,
        }
    }

    #[test]
    fn a_large_loss_summary_keeps_the_first_losses_and_counts_the_rest_once() {
        let outcome = SegmentOutcome::Invalid {
            first: Box::new(Loss::Acknowledgement {
                failure: "no answer".into(),
            }),
            further: (1..200_000)
                .map(|id| Loss::Skipped {
                    camera_id: "left".into(),
                    position: id,
                    frame_id: id,
                    previous_frame_id: id - 1,
                    next_frame_id: id + 1,
                })
                .collect(),
        };
        let summary = losses(segment(), &outcome);
        assert!(!summary.valid && !summary.repeated_failure);
        assert_eq!(summary.losses.len(), 32);
        assert_eq!(summary.losses_omitted, 200_000 - 32);
        for (text, loss) in summary.losses.iter().zip(outcome.losses()) {
            assert_eq!(text, &loss.to_string());
        }
        let event = Event {
            monotonic_ns: HostNanos(1),
            acquisition_index: NonZeroU64::MIN,
            configuration_revision: 0,
            body: EventBody::FrameLoss(FrameLoss::SegmentSummary(summary)),
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        let log = SessionLog::start(file.reopen().unwrap()).unwrap();
        log.append(&event).unwrap();
        assert!(log.close(Duration::from_secs(10)).failure.is_none());
        let bytes = std::fs::read(file.path()).unwrap();
        let line = LogReader::new(&bytes[..]).next().unwrap().content.unwrap();
        assert_eq!(line.into_event().unwrap(), event);
    }

    #[test]
    fn only_a_lone_acknowledgement_failure_is_a_repeat() {
        let with_acknowledgement = |further| {
            losses(
                segment(),
                &SegmentOutcome::Invalid {
                    first: Box::new(Loss::Acknowledgement {
                        failure: "no answer".into(),
                    }),
                    further,
                },
            )
        };
        let summary = with_acknowledgement(Vec::new());
        assert!(summary.repeated_failure);
        assert_eq!(summary.losses_omitted, 0);
        let summary = with_acknowledgement(vec![Loss::Correspondence("x".repeat(16 * 1024))]);
        assert!(!summary.repeated_failure);
        assert_eq!(summary.losses.len(), 1);
        assert_eq!(summary.losses_omitted, 1);
    }
}
