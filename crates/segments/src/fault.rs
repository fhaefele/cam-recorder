use crate::{
    Damage, Group,
    group::{Facts, LastFrame},
};
use cam_recorder_events::{
    ErrorType, Fault, FaultEvidence, FrameIdSource, FrameSource, FrameStatus, ObservationFault,
};

/// What the session does about a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterFault {
    /// End an open capture and start the cameras again. A session that is
    /// already stopping goes on with that.
    Recover,
    /// End an open capture and the session.
    Stop,
    /// Fill the window of an open capture, which stays invalid, and end the
    /// session.
    FinishThenStop,
}

/// A fault that is not about one frame.
#[derive(Debug)]
pub(crate) struct ReportedFault {
    pub fault: Fault,
    /// The first group that it may concern.
    pub first_group: u64,
}

/// A frame that is lost or follows a lost one. A segment that keeps the frame
/// lists this with its position.
#[derive(Debug)]
pub(crate) struct FrameFault {
    pub group: u64,
    pub camera: usize,
    previous_id: Option<u64>,
    frame_id: Option<u64>,
    /// `None` if the image is good, but its identifier does not follow.
    damage: Option<Damage>,
}

impl FrameFault {
    /// Every damaged frame and every gap in a group. `last_frames` are those before
    /// it. A frame without a number is damaged, and no gap.
    pub fn find<H>(group: &Group<H>, index: u64, last_frames: &[LastFrame]) -> Vec<Self> {
        let mut faults = Vec::new();
        for (camera, (frame, last)) in group.frames.iter().zip(last_frames).enumerate() {
            let Some(frame) = frame.as_ref().map(Facts::of) else {
                continue;
            };
            let mut add = |damage| {
                faults.push(Self {
                    group: index,
                    camera,
                    previous_id: last.frame_id,
                    frame_id: frame.frame_id,
                    damage,
                });
            };
            if let Some(damage) = frame.damage {
                add(Some(damage.clone()));
            }
            let has_numbers = last.frame_id.and(frame.frame_id).is_some();
            if has_numbers && last.next_id() != frame.frame_id {
                add(None);
            }
        }
        faults
    }

    pub fn to_fault(&self, camera_ids: &[String]) -> Fault {
        let (error_code, error_description) = match &self.damage {
            Some(damage) => (damage.error_code, damage.error_description.clone()),
            None => (None, None),
        };
        let observation = ObservationFault {
            camera_id: camera_ids[self.camera].clone(),
            previous_frame_id: self.previous_id,
            frame_id: self.frame_id,
            source: FrameSource::FramegrabberSdk,
            frame_id_source: FrameIdSource::SdkDmaNumber,
            status: self
                .damage
                .as_ref()
                .map_or(FrameStatus::Accepted, |damage| damage.kind.into()),
            error_code,
            error_description,
        };
        match self.damage {
            Some(_) => Fault {
                reason: "failed frame observation".into(),
                evidence: FaultEvidence::FailedObservation(observation),
            },
            None => Fault {
                reason: "delivery identifier is not consecutive".into(),
                evidence: FaultEvidence::DeliveryIdDiscontinuity(observation),
            },
        }
    }
}

/// The fault of a group in which a camera delivered nothing.
pub(crate) fn missing_cameras<H>(group: &Group<H>, camera_ids: &[String]) -> Option<Fault> {
    let frames = camera_ids.iter().zip(&group.frames);
    let missing = frames.filter(|(_, frame)| frame.is_none());
    let missing: Vec<&str> = missing.map(|(id, _)| id.as_str()).collect();
    (!missing.is_empty()).then(|| Fault {
        reason: format!(
            "no frame before the capture deadline from {}",
            missing.join(", ")
        ),
        evidence: FaultEvidence::AcquisitionError {
            error_type: ErrorType::Timeout,
        },
    })
}
