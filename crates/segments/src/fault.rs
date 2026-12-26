use crate::{Damage, Group};
use cam_recorder_events::{
    Fault, FaultEvidence, FrameIdSource, FrameSource, FrameStatus, ObservationFault,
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

#[derive(Debug)]
pub(crate) struct ReportedFault {
    pub fault: Fault,
    /// The first group that it may concern.
    pub first_group: u64,
}

/// What speaks against a group and the later ones.
#[derive(Debug)]
pub(crate) struct Finding {
    pub faults: Vec<Fault>,
    pub first_group: u64,
    /// For `first_group` and those after it, whether the frame of every camera
    /// is known to belong to the group. Later groups have no such frame.
    pub on_time: Vec<Vec<bool>>,
    /// The frames that follow are as good as before, so an open window can be
    /// filled. It stays invalid.
    pub can_finish: bool,
}

/// A fault for every frame without a usable image. `previous_ids` are those of
/// the group before.
pub(crate) fn damaged_frames<H>(
    group: &Group<H>,
    previous_ids: &[Option<u64>],
    camera_ids: &[String],
) -> Vec<Fault> {
    let frames = group.frames.iter().zip(previous_ids).zip(camera_ids);
    frames
        .filter_map(|((frame, &previous_frame_id), camera_id)| {
            let frame = frame.as_ref()?;
            let Damage {
                kind,
                error_code,
                error_description,
            } = frame.image.as_ref().err()?.clone();
            Some(Fault {
                reason: "failed frame observation".into(),
                evidence: FaultEvidence::FailedObservation(ObservationFault {
                    camera_id: camera_id.clone(),
                    previous_frame_id,
                    frame_id: Some(frame.frame_id),
                    source: FrameSource::FramegrabberSdk,
                    frame_id_source: FrameIdSource::SdkDmaNumber,
                    status: FrameStatus::from(kind),
                    error_code,
                    error_description,
                }),
            })
        })
        .collect()
}
