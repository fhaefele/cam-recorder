//! What a fault does to the recordings, and in which order the log tells it.

use cam_recorder_events::{
    ErrorType, EventBody, Fault, FaultEvidence, FrameLoss, IntegrityFault, ObservedLoss,
    SegmentRef, StopReason,
};
use cam_recorder_segments::AfterFault;

use super::{Core, Disposition, Problem, publication::Stage};
use cam_recorder_camera_supervisor::{Failure, Operation};

/// A fault and what the selector knows about it.
pub(super) struct Found {
    fault: Fault,
    origin: Origin,
}

#[derive(Clone, Copy)]
enum Origin {
    /// The selector found it itself.
    Applied,
    /// It has to be told. No image before this group can be affected.
    FromGroup(u64),
    /// It explains something that the selector finds by itself.
    Explained,
}

impl Found {
    pub fn applied(fault: Fault) -> Self {
        let origin = Origin::Applied;
        Self { fault, origin }
    }

    pub fn from_group(fault: Fault, first_group: u64) -> Self {
        let origin = Origin::FromGroup(first_group);
        Self { fault, origin }
    }

    pub fn explained(fault: Fault) -> Self {
        let origin = Origin::Explained;
        Self { fault, origin }
    }
}

pub(crate) fn lost_delivery(failure: &Failure) -> bool {
    matches!(
        failure,
        Failure::Ended | Failure::NotReading | Failure::TimedOut(Operation::DeliverGroup)
    )
}

fn recoverable(evidence: &FaultEvidence, origin: Origin) -> bool {
    use FaultEvidence::*;
    match evidence {
        FailedObservation(_)
        | DeliveryIdDiscontinuity(_)
        | FrameTriggerCorrespondence(_)
        | SkippedFrameTriggers(_)
        | Transport(_) => true,
        MissingGroupMember { expected, observed } => {
            observed.len() < expected.len()
                && observed
                    .iter()
                    .enumerate()
                    .all(|(i, id)| expected.contains(id) && !observed[..i].contains(id))
        }
        AcquisitionError { error_type } => match error_type {
            ErrorType::Timeout | ErrorType::Hardware => true,
            ErrorType::Acquisition => matches!(origin, Origin::Explained),
            _ => false,
        },
        InvalidObservation {} | Other { .. } => false,
    }
}

/// What happened, with the camera and the facts that the log has apart from the reason.
fn told(fault: &Fault) -> String {
    let (camera, facts) = match &fault.evidence {
        FaultEvidence::FailedObservation(frame) => {
            let status = frame.status.as_str();
            let description = frame.error_description.as_deref();
            let facts = [Some(status), description].into_iter().flatten();
            (&frame.camera_id, facts.collect::<Vec<_>>().join(", "))
        }
        FaultEvidence::DeliveryIdDiscontinuity(frame) => {
            let number = |id: Option<u64>| id.map_or("unknown".into(), |id| id.to_string());
            let (before, now) = (number(frame.previous_frame_id), number(frame.frame_id));
            (&frame.camera_id, format!("{now} after {before}"))
        }
        FaultEvidence::Transport(fault) => {
            let rises = fault.increments.iter();
            let rises = rises.map(|(counter, more)| format!("{counter} +{more}"));
            (&fault.camera_id, rises.collect::<Vec<_>>().join(", "))
        }
        // The reason names the cameras if there are some.
        _ => return fault.reason.clone(),
    };
    format!("Camera {camera}: {} ({facts})", fault.reason)
}

#[derive(Clone, Default)]
pub(super) struct CameraFaults {
    last_acquisition: u64,
    total: u64,
    consecutive: u64,
}

impl CameraFaults {
    /// One failure can be seen in several frames, then again at the final count.
    fn notice(&mut self, acquisition: u64, id: &str, found: &[Found]) -> Option<String> {
        if self.last_acquisition == acquisition {
            return None;
        }
        let one = found.iter().find(|one| match &one.fault.evidence {
            FaultEvidence::FailedObservation(frame)
            | FaultEvidence::DeliveryIdDiscontinuity(frame) => frame.camera_id == id,
            FaultEvidence::Transport(fault) => fault.camera_id == id,
            FaultEvidence::SkippedFrameTriggers(skipped) => skipped.camera_id == id,
            FaultEvidence::MissingGroupMember { expected, observed } => {
                expected.iter().any(|name| name == id) && !observed.iter().any(|name| name == id)
            }
            _ => false,
        })?;
        self.consecutive = if self.last_acquisition + 1 == acquisition {
            self.consecutive + 1
        } else {
            1
        };
        self.total += 1;
        self.last_acquisition = acquisition;
        let camera = match one.fault.evidence {
            FaultEvidence::FailedObservation(_)
            | FaultEvidence::DeliveryIdDiscontinuity(_)
            | FaultEvidence::Transport(_) => told(&one.fault),
            _ => format!("Camera {id}"),
        };
        Some(format!(
            "{camera}. Faults in {} {} this session ({} in a row). \
             Check its cable, connector and port.",
            self.total,
            if self.total == 1 {
                "acquisition"
            } else {
                "acquisitions"
            },
            self.consecutive
        ))
    }
}

fn too_late(segment: &SegmentRef, confirmed: bool) -> String {
    let name = if confirmed {
        "already has"
    } else {
        "may already have"
    };
    format!(
        "{} {name} its final name, but a later fault invalidated the recording. Do \
         not use it as a valid recording.",
        segment.event_id.as_str()
    )
}

impl Core {
    /// Ends the acquisition because of these faults.
    ///
    /// A reader of the log takes a fault for one that spoils every recording whose
    /// `capture-complete` comes later. So the recordings that are not concerned get this
    /// event first, and those that had it before are named.
    pub(super) fn found(&mut self, found: Vec<Found>) {
        self.found_with_losses(found, Vec::new());
    }

    fn apply_faults(&mut self, found: Vec<Found>) -> Option<AfterFault> {
        if found.is_empty() {
            return None;
        }
        let first = self.faults.is_empty();
        let after = if self.can_recover()
            && found
                .iter()
                .all(|one| recoverable(&one.fault.evidence, one.origin))
        {
            self.disposition = Disposition::Recovering;
            self.ready_since = None;
            AfterFault::Recover
        } else {
            self.close_gate();
            AfterFault::Stop
        };
        if let Some(selector) = &mut self.selector {
            for Found { fault, origin } in &found {
                if let Origin::FromGroup(first_group) = *origin {
                    let id = self.capture.id;
                    // It has the name of this capture, so it is not refused.
                    let _ = selector.fault(id, fault.clone(), first_group, after);
                }
            }
        }
        let spoiled = self.newly_spoiled();
        self.refuse_pending();
        self.stop_pulses();
        self.log_unconcerned_captures();
        // Collect the camera IDs before a late count is reduced to an acquisition error.
        let mut warnings = Vec::new();
        if self.disposition == Disposition::Recovering {
            for (counter, id) in self.camera_faults.iter_mut().zip(&self.cameras.ids) {
                if let Some(message) = counter.notice(self.acquisition.get(), id, &found) {
                    warnings.push(message);
                }
            }
        }
        let mut names: Vec<Option<SegmentRef>> = spoiled.into_iter().map(Some).collect();
        for Found { mut fault, origin } in found {
            if matches!(origin, Origin::Explained) && self.has_proven_recording() {
                // Counts alone say that nobody knows since when images are missing, and then
                // every recording of the acquisition is in doubt.
                let error_type = ErrorType::Acquisition;
                fault.evidence = FaultEvidence::AcquisitionError { error_type };
            }
            let is_new = !self.faults.contains(&fault);
            if !is_new && names.is_empty() {
                continue;
            }
            if names.is_empty() {
                names.push(None);
            }
            for segment in names.drain(..) {
                let fault = fault.clone();
                let event = Box::new(IntegrityFault { segment, fault });
                self.log(EventBody::IntegrityFault(event));
            }
            if is_new {
                self.log_lost_frame(&fault);
                self.explain(&fault, origin);
                self.faults.push(fault);
            }
        }
        for warning in warnings {
            self.acquisition_notice(warning);
        }
        first.then_some(after)
    }

    /// The selector says nothing about the images that come after the first fault. They are
    /// counted all the same, so the log has to tell which ones were lost.
    pub(super) fn found_with_losses(&mut self, found: Vec<Found>, losses: Vec<ObservedLoss>) {
        let is_told = |loss: &ObservedLoss| {
            found.iter().any(|one| match &one.fault.evidence {
                FaultEvidence::FailedObservation(frame)
                | FaultEvidence::DeliveryIdDiscontinuity(frame) => {
                    frame.camera_id == loss.camera_id
                }
                _ => false,
            })
        };
        let untold: Vec<_> = losses.into_iter().filter(|loss| !is_told(loss)).collect();
        let first = self.apply_faults(found);
        if !untold.is_empty() {
            self.log_unconcerned_captures();
        }
        for loss in untold {
            self.log(EventBody::FrameLoss(FrameLoss::Observed(loss)));
        }
        if let Some(after) = first {
            self.request_shutdown(StopReason::IntegrityFault);
            if after == AfterFault::Recover {
                self.start_recovery(self.faults[0].clone());
            }
        }
    }

    /// A fault that speaks against everything that was ever recorded, at any time. The counts of
    /// the end can do that too, but only then.
    #[cfg(test)]
    pub fn accuse_everything(&mut self, now: cam_recorder_events::HostNanos) {
        self.advance(now);
        let error_type = ErrorType::Acquisition;
        let fault = Fault {
            reason: "a synthetic fault".into(),
            evidence: FaultEvidence::AcquisitionError { error_type },
        };
        self.found(vec![Found::from_group(fault, 0)]);
        self.settle();
    }

    /// Whether the comparison with the pulses has shown that a recording is right. This only
    /// means something once the acquisition has ended.
    fn has_proven_recording(&self) -> bool {
        !self.kept.is_empty()
            || self.recordings.iter().any(|one| {
                one.segment.capture_acquisition_index == self.acquisition && !one.is_spoiled
            })
    }

    /// The recordings against which nothing spoke before. Whoever was about to publish one of
    /// them may not do so any more. Those that have their final name keep it, and the operator
    /// is told.
    fn newly_spoiled(&mut self) -> Vec<SegmentRef> {
        let Some(selector) = &self.selector else {
            return Vec::new();
        };
        let mut spoiled = Vec::new();
        let mut reclassified = 0;
        for recording in &mut self.recordings {
            if recording.segment.capture_acquisition_index != self.acquisition {
                continue;
            }
            let outcome = recording.handoff.as_ref();
            let outcome = outcome.and_then(|(id, _)| selector.outcome_of(id));
            let mut is_final =
                matches!(recording.stage, Stage::Published(_)) && recording.may_have_final_name();
            let is_refuted = match &outcome {
                Some(outcome) => !outcome.is_valid(),
                None => selector.captured().any(|captured| {
                    captured.recording_number == recording.number && captured.is_refuted
                }),
            };
            if let (Stage::Permitted(permission), Some(outcome)) = (&recording.stage, &outcome)
                && permission.clearance().outcome() != outcome
            {
                if permission.withdraw() {
                    let permission = permission.clone();
                    recording.stage = Stage::Withdrawn {
                        permission,
                        is_back: false,
                    };
                } else {
                    is_final = true;
                }
            }
            if is_refuted && !recording.is_spoiled {
                // A writer may have taken its permission without reporting a result yet.
                reclassified += u64::from(recording.is_published());
                recording.is_spoiled = true;
                spoiled.push(recording.segment.clone());
                if is_final {
                    self.invalidated
                        .push(too_late(&recording.segment, recording.is_published()));
                }
            }
        }
        self.kept.retain(|kept| {
            let outcome = selector.outcome_of(&kept.handoff);
            let is_refuted = outcome.is_some_and(|outcome| !outcome.is_valid());
            if is_refuted {
                reclassified += u64::from(kept.credited);
                self.invalidated
                    .push(too_late(&kept.segment, kept.credited));
                spoiled.push(kept.segment.clone());
            }
            !is_refuted
        });
        self.summary.saved_valid -= reclassified;
        self.summary.saved_invalid += reclassified;
        spoiled
    }

    fn log_lost_frame(&mut self, fault: &Fault) {
        if let FaultEvidence::FailedObservation(frame) = &fault.evidence {
            self.log(EventBody::FrameLoss(FrameLoss::Observed(ObservedLoss {
                camera_id: frame.camera_id.clone(),
                frame_id: frame.frame_id,
                timestamp_ns: None,
                status: frame.status.clone(),
                source: frame.source.clone(),
                error_code: frame.error_code,
                error_description: frame.error_description.clone(),
            })));
        }
    }

    /// The operator sees the first fault, unless a later one tells what to do about it.
    fn explain(&mut self, fault: &Fault, origin: Origin) {
        // The last counts can still invalidate a recording after cancellation.
        // Another recoverable fault does not turn that stop into a failed session.
        if self.disposition == Disposition::Recovering
            || self.recovery_cancelled && recoverable(&fault.evidence, origin)
        {
            if matches!(origin, Origin::Explained) {
                self.acquisition_notice(told(fault));
            }
            return;
        }
        let is_advice = matches!(origin, Origin::Explained);
        if self.problem.is_none() || is_advice && self.fault_needs_advice {
            self.fault_needs_advice = !is_advice;
            self.problem = Some(Problem {
                kind: ErrorType::Acquisition,
                message: told(fault),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_camera_supervisor::{Failure, Operation};
    use cam_recorder_events::{
        CorrespondenceFault, FrameIdSource, FrameSource, FrameStatus, TransportFault,
    };

    #[test]
    fn recurring_camera_counts_skip_duplicates_and_reset_the_streak() {
        let missing = [Found::applied(Fault {
            reason: "a missing camera".into(),
            evidence: FaultEvidence::MissingGroupMember {
                expected: vec!["A".into(), "B".into()],
                observed: vec!["A".into()],
            },
        })];
        let mut count = CameraFaults::default();
        assert!(count.notice(1, "A", &missing).is_none());
        assert!(count.notice(1, "B", &missing).is_some());
        assert!(count.notice(1, "B", &missing).is_none());
        assert!(
            count
                .notice(2, "B", &missing)
                .unwrap()
                .contains("2 acquisitions this session (2 in a row)")
        );
        assert!(
            count
                .notice(4, "B", &missing)
                .unwrap()
                .contains("3 acquisitions this session (1 in a row)")
        );
    }

    #[test]
    fn only_known_acquisition_faults_allow_recovery() {
        use FaultEvidence::*;
        let frame = cam_recorder_events::ObservationFault {
            camera_id: "A".into(),
            previous_frame_id: None,
            frame_id: None,
            source: FrameSource::FramegrabberSdk,
            frame_id_source: FrameIdSource::SdkDmaNumber,
            status: FrameStatus::Dropped,
            error_code: None,
            error_description: None,
        };
        let missing = |observed| MissingGroupMember {
            expected: vec!["A".into(), "B".into()],
            observed,
        };
        let error = |error_type| AcquisitionError { error_type };
        let cases = [
            (FailedObservation(frame.clone()), true),
            (DeliveryIdDiscontinuity(frame), true),
            (
                FrameTriggerCorrespondence(CorrespondenceFault {
                    frame_period_ns: 1,
                    frame_ids: Default::default(),
                    frame_intervals_ns: Default::default(),
                    frame_timestamps_ns: Default::default(),
                }),
                true,
            ),
            (
                SkippedFrameTriggers(cam_recorder_events::SkippedFrameTriggers {
                    camera_id: "A".into(),
                    generated_frame_triggers: 2,
                    delivered_frames: 1,
                }),
                true,
            ),
            (
                Transport(Box::new(TransportFault {
                    camera_id: "A".into(),
                    increments: Default::default(),
                    before: Default::default(),
                    after: Default::default(),
                })),
                true,
            ),
            (missing(vec!["A".into()]), true),
            (missing(vec!["C".into()]), false),
            (error(ErrorType::Timeout), true),
            (error(ErrorType::Hardware), true),
            (error(ErrorType::Acquisition), false),
            (error(ErrorType::Io), false),
            (InvalidObservation {}, false),
            (
                Other {
                    kind: "new".into(),
                    facts: Default::default(),
                },
                false,
            ),
        ];
        for (evidence, expected) in cases {
            assert_eq!(
                recoverable(&evidence, Origin::Applied),
                expected,
                "{evidence:?}"
            );
        }
        assert!(recoverable(
            &error(ErrorType::Acquisition),
            Origin::Explained
        ));
    }

    #[test]
    fn only_failure_of_running_delivery_can_be_retried() {
        for (failure, retry) in [
            (Failure::Ended, true),
            (Failure::NotReading, true),
            (Failure::TimedOut(Operation::DeliverGroup), true),
            (Failure::TimedOut(Operation::Start), false),
            (Failure::TimedOut(Operation::Stop), false),
            (Failure::TimedOut(Operation::LowerAcknowledgement), false),
            (Failure::TimedOut(Operation::RaiseAcknowledgement), false),
            (Failure::WrongMessage(String::new()), false),
        ] {
            assert_eq!(lost_delivery(&failure), retry);
        }
    }
}
