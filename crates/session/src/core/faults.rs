//! What a fault does to the recordings, and in which order the log tells it.

use cam_recorder_events::{
    ErrorType, EventBody, Fault, FaultEvidence, FrameLoss, IntegrityFault, ObservedLoss,
    SegmentRef, StopReason,
};
use cam_recorder_segments::AfterFault;

use super::{Core, Problem, publication::Stage};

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
        if found.is_empty() {
            return;
        }
        if let Some(selector) = &mut self.selector {
            for Found { fault, origin } in &found {
                if let Origin::FromGroup(first_group) = *origin {
                    let (id, after) = (self.capture.id, AfterFault::Stop);
                    // It has the name of this capture, so it is not refused.
                    let _ = selector.fault(id, fault.clone(), first_group, after);
                }
            }
        }
        let spoiled = self.newly_spoiled();
        self.log_unconcerned_captures();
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
        self.stop(StopReason::IntegrityFault);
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
        self.found(found);
        if !untold.is_empty() {
            self.log_unconcerned_captures();
        }
        for loss in untold {
            self.log(EventBody::FrameLoss(FrameLoss::Observed(loss)));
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
        !self.kept.is_empty() || self.recordings.iter().any(|one| !one.is_spoiled)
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
            let outcome = recording.handoff.as_ref();
            let outcome = outcome.and_then(|id| selector.outcome_of(id));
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
                    self.notices
                        .push(too_late(&recording.segment, recording.is_published()));
                }
            }
        }
        self.kept.retain(|kept| {
            let outcome = selector.outcome_of(&kept.handoff);
            let is_refuted = outcome.is_some_and(|outcome| !outcome.is_valid());
            if is_refuted {
                reclassified += u64::from(kept.credited);
                self.notices.push(too_late(&kept.segment, kept.credited));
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
        let is_advice = matches!(origin, Origin::Explained) && !self.has_advice;
        let is_from_fault = self.faults.is_empty() || self.is_fault_shown;
        if self.problem.is_none() || is_advice && is_from_fault {
            self.has_advice = matches!(origin, Origin::Explained);
            self.is_fault_shown = true;
            self.problem = Some(Problem {
                kind: ErrorType::Acquisition,
                message: told(fault),
            });
        }
    }
}
