use crate::FrameMismatch;

/// Pulses and frames that cannot both be as they were counted and timed.
///
/// It is an integrity fault of its own, without a [`PairingFault`](crate::PairingFault).
/// Numbers of groups count from 0 since the start of the pulses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Contradiction {
    /// A frame ended at least this much sooner than its pulse can have caused it. The
    /// generator is faster than its applied rate, a setting of the camera is not the one that
    /// was read back, or the counter misses pulses.
    FrameBeforePulse {
        camera: usize,
        group: u64,
        early_ns: i64,
    },
    /// All frames of this group had ended, but a later reading did not count its pulse.
    FewerPulsesThanGroups { group: u64, pulses: u64 },
    /// More frames of a camera were counted at the stop than pulses.
    MoreFramesThanPulses {
        camera: usize,
        frames: u64,
        pulses: u64,
    },
    /// The run was given more frames of a camera than were counted at the stop.
    MoreFramesThanCounted {
        camera: usize,
        frames: u64,
        counted: u64,
    },
    /// The number of frames of a camera is lower at the stop than at the baseline.
    FrameCountWentBack { camera: usize },
    /// Frames are missing at the stop, although the timestamps have not shown a fault.
    ///
    /// Only this one leaves segments proven that the [comparison while pulses
    /// run](crate::PulseRun#comparison-while-pulses-run) covers: no camera had skipped a pulse
    /// until then.
    FramesMissing {
        /// There were at least that many.
        pulses: u64,
        cameras: Vec<FrameMismatch>,
    },
}

impl Contradiction {
    pub(crate) const fn refutes_every_segment(&self) -> bool {
        !matches!(self, Self::FramesMissing { .. })
    }

    /// Fault code of the session event.
    pub const fn kind(&self) -> &'static str {
        "frame-trigger-correspondence"
    }

    /// Reason for the operator. `names` holds one name per camera.
    pub fn reason<S: AsRef<str>>(&self, names: &[S]) -> String {
        let name = |camera: usize| names[camera].as_ref();
        let problem = match self {
            Self::FrameBeforePulse {
                camera,
                group,
                early_ns,
            } => format!(
                "the frame of {} in group {group} ended {:.1} us before its Frame Trigger can \
                 have caused it",
                name(*camera),
                *early_ns as f64 / 1e3
            ),
            Self::FewerPulsesThanGroups { group, pulses } => format!(
                "{} groups were received, but only {pulses} Frame Triggers were counted",
                u128::from(*group) + 1
            ),
            Self::MoreFramesThanPulses {
                camera,
                frames,
                pulses,
            } => format!(
                "{} delivered {frames} frames for {pulses} Frame Triggers",
                name(*camera)
            ),
            Self::MoreFramesThanCounted {
                camera,
                frames,
                counted,
            } => format!(
                "{frames} frames of {} were received, but only {counted} were counted",
                name(*camera)
            ),
            Self::FrameCountWentBack { camera } => {
                format!("the frame count of {} went back", name(*camera))
            }
            Self::FramesMissing { pulses, cameras } => {
                let counts = cameras.iter();
                let counts = counts.map(|c| format!("{} of {}", c.received, name(c.camera)));
                let counts: Vec<String> = counts.collect();
                format!(
                    "at least {pulses} Frame Triggers were generated, but only {} frames were \
                     received, and no timestamp shows why",
                    counts.join(" and ")
                )
            }
        };
        format!("imaWorx pulses and frames contradict each other: {problem}")
    }
}
