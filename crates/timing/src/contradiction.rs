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

/// The name of a camera in a text for the operator, or its position from 1, such as `#2`. A
/// result must be reported even if a name is missing.
pub(crate) fn camera_name<S: AsRef<str>>(names: &[S], camera: usize) -> String {
    names.get(camera).map_or_else(
        || format!("#{}", camera.saturating_add(1)),
        |name| name.as_ref().into(),
    )
}

impl Contradiction {
    pub(crate) const fn refutes_every_segment(&self) -> bool {
        !matches!(self, Self::FramesMissing { .. })
    }

    /// Fault code of the session event.
    pub const fn kind(&self) -> &'static str {
        "frame-trigger-correspondence"
    }

    /// Reason for the operator. `names` holds one name per camera, such as its serial number.
    pub fn reason<S: AsRef<str>>(&self, names: &[S]) -> String {
        let name = |camera: usize| camera_name(names, camera);
        let problem = match self {
            Self::FrameBeforePulse {
                camera,
                group,
                early_ns,
            } => format!(
                "the frame of camera {} in group {group} ended {:.1} us before its Frame Trigger \
                 can have caused it. Either the generator is faster than its setting, or a \
                 setting of the camera differs from the one read back, or the counter misses \
                 pulses",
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
                "camera {} delivered {frames} frames for {pulses} Frame Triggers",
                name(*camera)
            ),
            Self::MoreFramesThanCounted {
                camera,
                frames,
                counted,
            } => format!(
                "{frames} frames were received from camera {}, but only {counted} were counted",
                name(*camera)
            ),
            Self::FrameCountWentBack { camera } => {
                format!("the frame count of camera {} went back", name(*camera))
            }
            Self::FramesMissing { pulses, cameras } => {
                let counts = cameras.iter();
                let counts = counts.map(|c| {
                    let name = name(c.camera);
                    format!("camera {name} delivered only {} frames", c.received)
                });
                let counts: Vec<String> = counts.collect();
                format!(
                    "at least {pulses} Frame Triggers were generated, but {}, and no timestamp \
                     shows why",
                    counts.join(" and ")
                )
            }
        };
        format!("imaWorx pulses and frames contradict each other: {problem}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cameras are named by their serial numbers, which must not look like a count.
    #[test]
    fn every_contradiction_has_a_sentence_for_the_operator() {
        let missing =
            [(0, 29), (1, 30)].map(|(camera, received)| FrameMismatch { camera, received });
        for (contradiction, expected) in [
            (
                Contradiction::FrameBeforePulse {
                    camera: 0,
                    group: 736,
                    early_ns: 1200,
                },
                "the frame of camera 40123456 in group 736 ended 1.2 us before its Frame Trigger \
                 can have caused it. Either the generator is faster than its setting, or a setting \
                 of the camera differs from the one read back, or the counter misses pulses",
            ),
            (
                Contradiction::FewerPulsesThanGroups {
                    group: 29,
                    pulses: 29,
                },
                "30 groups were received, but only 29 Frame Triggers were counted",
            ),
            (
                Contradiction::MoreFramesThanPulses {
                    camera: 1,
                    frames: 31,
                    pulses: 30,
                },
                "camera 40123457 delivered 31 frames for 30 Frame Triggers",
            ),
            (
                Contradiction::MoreFramesThanCounted {
                    camera: 1,
                    frames: 31,
                    counted: 30,
                },
                "31 frames were received from camera 40123457, but only 30 were counted",
            ),
            (
                Contradiction::FrameCountWentBack { camera: 1 },
                "the frame count of camera 40123457 went back",
            ),
            (
                Contradiction::FramesMissing {
                    pulses: 31,
                    cameras: missing.to_vec(),
                },
                "at least 31 Frame Triggers were generated, but camera 40123456 delivered only 29 \
                 frames and camera 40123457 delivered only 30 frames, and no timestamp shows why",
            ),
        ] {
            assert_eq!(
                contradiction.reason(&["40123456", "40123457"]),
                format!("imaWorx pulses and frames contradict each other: {expected}")
            );
        }
    }
}
