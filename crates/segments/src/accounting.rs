use crate::{Damage, DamageKind, Frame};
use cam_recorder_events::{
    Fault, FaultEvidence, FrameIdSource, FrameSource, FrameStatus, ObservationFault,
};
use cam_recorder_model::SegmentWindow;
use std::fmt;

/// Up to this many identifiers in a window are explained as lost frames. More
/// than that is a broken counter.
const MAX_INFERRED_LOSSES: u64 = 4096;

/// Something that speaks against a segment. The text is the one that is stored
/// in the recording.
#[derive(Clone, Debug, PartialEq)]
pub enum Loss {
    /// The transport reported that the frame at this position is lost or
    /// damaged.
    Reported {
        camera_id: String,
        position: u64,
        frame_id: u64,
        damage: Damage,
    },
    /// The identifiers skip a frame that nobody reported. It would have been at
    /// this position.
    Skipped {
        camera_id: String,
        position: u64,
        frame_id: u64,
        previous_frame_id: u64,
        next_frame_id: u64,
    },
    /// The identifiers repeat, go back or jump too far to be a loss.
    BrokenSequence {
        camera_id: String,
        previous_frame_id: u64,
        next_frame_id: u64,
        expected_frame_id: u64,
    },
    Acknowledgement {
        failure: String,
    },
    /// A fault of the acquisition that may concern the segment.
    Integrity(Fault),
    /// It is not known that the frames of every group belong together.
    Correspondence(String),
    CaptureEnded {
        cause: String,
    },
}

impl fmt::Display for Loss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = FrameSource::FramegrabberSdk;
        match self {
            Self::Reported {
                camera_id,
                position,
                frame_id,
                damage,
            } => {
                let kind = match damage.kind {
                    DamageKind::Dropped => "dropped_frame",
                    DamageKind::Corrupt => "corrupt_frame",
                    DamageKind::Incomplete => "incomplete_frame",
                    DamageKind::FailedBuffer => "failed_buffer",
                };
                write!(
                    f,
                    "kind={kind}; source={source}; camera={camera_id}; \
                     expected_position={position}; frame_id={frame_id}"
                )?;
                if let Some(code) = damage.error_code {
                    write!(f, "; error_code={code}")?;
                }
                if let Some(description) = &damage.error_description {
                    write!(f, "; error_description={description}")?;
                }
                if damage.kind == DamageKind::Dropped {
                    f.write_str("; reported_by_transport=True")?;
                }
                Ok(())
            }
            Self::Skipped {
                camera_id,
                position,
                frame_id,
                previous_frame_id,
                next_frame_id,
            } => write!(
                f,
                "kind=dropped_frame; source={source}; camera={camera_id}; \
                 expected_position={position}; expected_frame_id={frame_id}; \
                 previous_frame_id={previous_frame_id}; next_frame_id={next_frame_id}; \
                 reported_by_transport=False"
            ),
            Self::BrokenSequence {
                camera_id,
                previous_frame_id,
                next_frame_id,
                expected_frame_id,
            } => write!(
                f,
                "kind=counter_mismatch; source={source}; camera={camera_id}; \
                 previous_frame_id={previous_frame_id}; next_frame_id={next_frame_id}; \
                 counter_name={}_sequence; expected_count={expected_frame_id}; \
                 actual_count={next_frame_id}",
                FrameIdSource::SdkDmaNumber.as_str().replace('-', "_")
            ),
            Self::Acknowledgement { failure } => {
                write!(f, "Recording Trigger Acknowledgement failed: {failure}")
            }
            Self::Integrity(fault) => match serde_json::to_value(fault) {
                Ok(fields) => write!(f, "acquisition-integrity: {fields}"),
                Err(_) => write!(f, "acquisition-integrity: {}", fault.reason),
            },
            Self::Correspondence(text) => f.write_str(text),
            Self::CaptureEnded { cause } => write!(f, "capture incomplete: {cause}"),
        }
    }
}

/// How many frames of one camera a segment should have and what became of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CameraAccounting {
    /// The size of the whole window.
    pub expected: u64,
    /// Positions that were observed, with or without an image.
    pub observed: u64,
    pub accepted: u64,
    pub dropped: u64,
    pub corrupt: u64,
    /// Incomplete frames and failed buffers.
    pub incomplete: u64,
    /// Positions of the window without an image, in ascending order.
    pub missing_positions: Vec<u64>,
}

impl CameraAccounting {
    pub(crate) fn of<H>(window: SegmentWindow, frames: &[Frame<H>]) -> Self {
        let mut accounting = Self {
            expected: window.total_frames().into(),
            observed: frames.len() as u64,
            ..Self::default()
        };
        for (position, frame) in (0..).zip(frames) {
            let Err(damage) = &frame.image else {
                accounting.accepted += 1;
                continue;
            };
            accounting.missing_positions.push(position);
            match damage.kind {
                DamageKind::Dropped => accounting.dropped += 1,
                DamageKind::Corrupt => accounting.corrupt += 1,
                DamageKind::Incomplete | DamageKind::FailedBuffer => accounting.incomplete += 1,
            }
        }
        let never_observed = accounting.observed..accounting.expected;
        accounting.missing_positions.extend(never_observed);
        accounting
    }
}

/// The evidence within the frames of one camera. `boundary_frame_id` is given
/// if the boundary is not part of the segment.
pub(crate) fn frame_losses<H>(
    camera_id: &str,
    frames: &[Frame<H>],
    boundary_frame_id: Option<u64>,
) -> Vec<Loss> {
    let mut losses = Vec::new();
    for (position, frame) in (0..).zip(frames) {
        if let Err(damage) = &frame.image {
            losses.push(Loss::Reported {
                camera_id: camera_id.into(),
                position,
                frame_id: frame.frame_id,
                damage: damage.clone(),
            });
        }
    }

    // Positions are counted from 1 here, so that the boundary has one too.
    let mut previous = boundary_frame_id.map(|id| (0, id));
    let mut explainable = MAX_INFERRED_LOSSES;
    for (place, frame) in (1_u64..).zip(frames) {
        let id = frame.frame_id;
        if let Some((previous_place, previous_id)) = previous.replace((place, id)) {
            let steps = place - previous_place;
            let expected = previous_id.saturating_add(steps);
            let advance = id.checked_sub(previous_id);
            match advance.and_then(|advance| advance.checked_sub(steps)) {
                Some(skipped) if skipped <= explainable => {
                    explainable -= skipped;
                    losses.extend((0..skipped).map(|offset| Loss::Skipped {
                        camera_id: camera_id.into(),
                        position: place - 1 + offset,
                        frame_id: expected + offset,
                        previous_frame_id: previous_id,
                        next_frame_id: id,
                    }));
                }
                _ => losses.push(Loss::BrokenSequence {
                    camera_id: camera_id.into(),
                    previous_frame_id: previous_id,
                    next_frame_id: id,
                    expected_frame_id: expected,
                }),
            }
        }
    }
    losses
}

/// Whether the evidence within the frames already says what the fault says.
pub(crate) fn is_listed(fault: &Fault, losses: &[Loss]) -> bool {
    match &fault.evidence {
        FaultEvidence::DeliveryIdDiscontinuity(gap) => losses.iter().any(|loss| {
            matches!(loss, Loss::Skipped { camera_id, previous_frame_id, next_frame_id, .. }
                if *camera_id == gap.camera_id
                    && Some(*previous_frame_id) == gap.previous_frame_id
                    && Some(*next_frame_id) == gap.frame_id)
        }),
        FaultEvidence::FailedObservation(failed) => losses.iter().any(|loss| {
            matches!(loss, Loss::Reported { camera_id, frame_id, damage, .. }
                if *camera_id == failed.camera_id
                    && failed.frame_id == Some(*frame_id)
                    && describes(failed, damage))
        }),
        _ => false,
    }
}

fn describes(fault: &ObservationFault, damage: &Damage) -> bool {
    fault.status == FrameStatus::from(damage.kind)
        && fault.error_code == damage.error_code
        && fault.error_description == damage.error_description
}
