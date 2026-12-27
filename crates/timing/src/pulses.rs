use std::{fmt, time::Duration};

use cam_recorder_events::HostNanos;

use crate::{
    CaptureId, Contradiction, FrameRate, OtherCapture,
    contradiction::camera_name,
    pace::{NotYetShown, compare_exactly},
    tolerances::signed_ns,
};

/// The generator counts its pulses in 16 bits and starts again at 0. Measured:
/// 30001 pulses after 37475 read 1940.
const PULSE_COUNT_MODULUS: u64 = 1 << 16;

/// After more periods without a reading the counter may have wrapped unnoticed, even if the
/// generator runs at twice its rate.
const LONGEST_GAP: u64 = PULSE_COUNT_MODULUS / 2 - 2;

/// Generated pulses since a baseline cannot be told from the counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PulseCountError {
    /// The value does not fit the counter.
    OutOfRange { value: u64 },
    /// So much time passed that the counter may have wrapped more than once.
    AmbiguousGap { elapsed: Duration },
    /// More pulses than the generator can produce in this time.
    TooManyPulses { pulses: u64, possible: u64 },
    /// So many readings with different counts waited for groups that were not passed on, and
    /// there was no room for another one.
    GroupsTooFarBehind { readings: usize },
}

impl fmt::Display for PulseCountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { value } => {
                write!(f, "pulse count {value} does not fit a 16 bit counter")
            }
            Self::AmbiguousGap { elapsed } => write!(
                f,
                "pulse count was not read for {:.1} s and may have wrapped more than once",
                elapsed.as_secs_f64()
            ),
            Self::TooManyPulses { pulses, possible } => write!(
                f,
                "pulse count rose by {pulses}, at most {possible} pulses were possible"
            ),
            Self::GroupsTooFarBehind { readings } => write!(
                f,
                "the groups are more than {readings} readings behind the pulse count"
            ),
        }
    }
}

impl std::error::Error for PulseCountError {}

/// Follows the wrapping counter of the generator.
#[derive(Debug)]
struct PulseCounter {
    rate: FrameRate,
    /// The last value that can be true, and a time before it was read.
    last: Option<(u64, HostNanos)>,
    /// What limits all later values.
    limit: Option<NotYetShown>,
    /// Pulses since the baseline, at least.
    pulses: u64,
    /// Why there may have been more pulses, which no later value can tell.
    uncertain: Option<PulseCountError>,
    /// Why the last value cannot be true.
    refused: Option<PulseCountError>,
    /// Two values in a row could not be true, so the counter may have started again. A later
    /// value only becomes possible because time passes.
    is_lost: bool,
}

impl PulseCounter {
    fn new(rate: FrameRate, baseline: u64, began: HostNanos) -> Self {
        let baseline = in_range(baseline);
        Self {
            rate,
            last: baseline.ok().map(|value| (value, began)),
            limit: None,
            pulses: 0,
            uncertain: baseline.err(),
            refused: None,
            is_lost: false,
        }
    }

    /// Returns the pulses since the baseline.
    fn advance(
        &mut self,
        value: u64,
        began: HostNanos,
        ended: HostNanos,
    ) -> Result<u64, PulseCountError> {
        if !self.is_lost {
            let error = self.follow(value, began, ended).err();
            match (std::mem::replace(&mut self.refused, error), error) {
                (_, None) => {}
                (None, Some(error)) => return Err(self.uncertain.unwrap_or(error)),
                (Some(first), Some(_)) => {
                    self.is_lost = true;
                    self.lose(first);
                }
            }
        }
        self.uncertain.map_or(Ok(self.pulses), Err)
    }

    /// A value that cannot be true changes nothing, so the next one is compared with the last
    /// one that can.
    fn follow(
        &mut self,
        value: u64,
        began: HostNanos,
        ended: HostNanos,
    ) -> Result<(), PulseCountError> {
        // This does not depend on the value, so one that cannot be true must not hide it.
        if let Some((_, last_began)) = self.last {
            self.check_gap(last_began, ended);
        }
        let value = in_range(value)?;
        let (last, last_began) = *self.last.get_or_insert((value, began));
        let limit = self.limit.unwrap_or(NotYetShown::new(0, last_began));
        let pulses = (value + PULSE_COUNT_MODULUS - last) % PULSE_COUNT_MODULUS;
        // Every rise confirms the reading before it, so more must not be accepted than the rate
        // allows.
        let possible = limit.most_pulses(self.rate, ended);
        let possible = possible.saturating_sub(self.pulses);
        if pulses > possible {
            return Err(PulseCountError::TooManyPulses { pulses, possible });
        }
        self.pulses += pulses;
        self.limit = Some(limit.stricter(self.rate, NotYetShown::new(self.pulses, began)));
        self.last = Some((value, began));
        Ok(())
    }

    fn check_gap(&mut self, last_began: HostNanos, ended: HostNanos) {
        let elapsed_ns = signed_ns(ended, last_began);
        let period_ns = self.rate.exact_period_ns();
        if compare_exactly(elapsed_ns, (1, 1), LONGEST_GAP, period_ns).is_gt() {
            let elapsed = Duration::from_nanos(ended.0.saturating_sub(last_began.0));
            self.lose(PulseCountError::AmbiguousGap { elapsed });
        }
    }

    /// From now on nobody can tell how many pulses there are. The first reason stays.
    fn lose(&mut self, reason: PulseCountError) {
        self.uncertain.get_or_insert(reason);
    }
}

fn in_range(value: u64) -> Result<u64, PulseCountError> {
    if value < PULSE_COUNT_MODULUS {
        Ok(value)
    } else {
        Err(PulseCountError::OutOfRange { value })
    }
}

/// Frames of one camera while the pulses are stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraDeliveries {
    /// Frames taken from the driver since any fixed point before the baseline.
    pub received: u64,
    /// Frames that wait in the driver.
    pub queued: u64,
}

/// One reading of all counters while the pulses are stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryReading {
    /// The capture that ends with this reading or begins after it.
    pub capture: CaptureId,
    /// Raw pulse count of the camera that owns the generator.
    pub pulse_count: u64,
    pub cameras: Vec<CameraDeliveries>,
}

/// Two readings do not show a quiet moment. Frames may still be on their way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsettled {
    /// The capture of the later reading.
    pub capture: CaptureId,
    /// Number of cameras in the later reading.
    pub cameras: usize,
    pub reason: UnsettledReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsettledReason {
    FramesQueued {
        camera: usize,
    },
    CountsChanged,
    /// The earlier reading belongs to another capture.
    DifferentCaptures {
        earlier: CaptureId,
    },
    /// The earlier reading has another number of cameras.
    DifferentCameras {
        earlier: usize,
    },
    /// The readings contain no camera, so there is nothing to compare.
    NoCameras,
}

impl Unsettled {
    /// What was not quiet, in words. `names` holds one name per camera.
    pub fn summary<S: AsRef<str>>(&self, names: &[S]) -> String {
        match self.reason {
            UnsettledReason::FramesQueued { camera } => {
                let name = camera_name(names, camera);
                format!("frames of camera {name} are still queued")
            }
            UnsettledReason::CountsChanged => "pulse or frame counts still change".into(),
            UnsettledReason::DifferentCaptures { .. } => {
                "the counts belong to different captures".into()
            }
            UnsettledReason::DifferentCameras { .. } => {
                "the counts belong to different cameras".into()
            }
            UnsettledReason::NoCameras => "no camera was read".into(),
        }
    }

    /// Whether both readings belong to this capture.
    pub(crate) fn accepted_by(&self, capture: CaptureId) -> Result<(), OtherCapture> {
        if let UnsettledReason::DifferentCaptures { earlier } = self.reason {
            capture.accept(earlier)?;
        }
        capture.accept(self.capture)
    }

    /// Number of cameras in both readings, but not this one if any has another.
    pub(crate) const fn cameras_unlike(&self, cameras: usize) -> usize {
        match self.reason {
            UnsettledReason::DifferentCameras { earlier } if self.cameras == cameras => earlier,
            _ => self.cameras,
        }
    }
}

/// A moment at which every generated pulse has been answered or never will be.
///
/// It serves one audit, as its baseline or as its end. It cannot be copied,
/// because the end of one audit is no baseline for the next: closing and opening
/// the driver generates pulses that no camera answers.
#[derive(Debug, PartialEq, Eq)]
pub struct QuietBoundary(BoundaryReading);

impl QuietBoundary {
    pub(crate) const fn capture(&self) -> CaptureId {
        self.0.capture
    }

    pub(crate) fn camera_count(&self) -> usize {
        self.0.cameras.len()
    }

    /// Accepts two equal readings with empty queues. The caller stops the pulses
    /// first and leaves enough time between the readings for exposure, readout
    /// and transfer of a frame.
    pub fn settled(earlier: &BoundaryReading, later: BoundaryReading) -> Result<Self, Unsettled> {
        let queued = |reading: &BoundaryReading| reading.cameras.iter().position(|c| c.queued > 0);
        let (capture, cameras) = (later.capture, later.cameras.len());
        let reason = if earlier.capture != capture {
            UnsettledReason::DifferentCaptures {
                earlier: earlier.capture,
            }
        } else if earlier.cameras.len() != cameras {
            UnsettledReason::DifferentCameras {
                earlier: earlier.cameras.len(),
            }
        } else if later.cameras.is_empty() {
            UnsettledReason::NoCameras
        } else if let Some(camera) = queued(&later).or_else(|| queued(earlier)) {
            UnsettledReason::FramesQueued { camera }
        } else if *earlier != later {
            UnsettledReason::CountsChanged
        } else {
            return Ok(Self(later));
        };
        Err(Unsettled {
            capture,
            cameras,
            reason,
        })
    }
}

/// A camera whose frames do not match the generated pulses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameMismatch {
    pub camera: usize,
    pub received: u64,
}

/// Why pulses and frames could not be compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inconclusive {
    PulseCount(PulseCountError),
    /// A frame count is lower than at the baseline.
    FramesNotComparable,
    /// No quiet boundary was reached at the stop.
    Unsettled(Unsettled),
    /// There were neither pulses nor frames.
    NothingToAudit,
}

impl Inconclusive {
    /// The reason in words. `names` holds one name per camera.
    pub fn summary<S: AsRef<str>>(&self, names: &[S]) -> String {
        match self {
            Self::PulseCount(error) => error.to_string(),
            Self::FramesNotComparable => {
                "the frame counts do not continue those of the baseline".into()
            }
            Self::Unsettled(unsettled) => unsettled.summary(names),
            Self::NothingToAudit => {
                "no Frame Trigger was generated, so there is nothing to audit".into()
            }
        }
    }
}

/// Result of comparing generated pulses with received frames at the stop.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum AuditDecision {
    /// Every camera delivered exactly one frame per pulse, so all groups since
    /// the baseline are paired correctly.
    Agreed { pulses: u64 },
    /// Some cameras delivered fewer or more frames.
    Mismatch {
        pulses: u64,
        cameras: Vec<FrameMismatch>,
    },
    /// The number of pulses or frames is not known. The counts may still show that frames
    /// are missing.
    Inconclusive(Inconclusive),
    /// The counts at the stop agree with each other, but not with the frames that the run was
    /// given.
    Contradicted(Contradiction),
}

impl AuditDecision {
    /// The result in one sentence. `names` holds one name per camera.
    pub fn summary<S: AsRef<str>>(&self, names: &[S]) -> String {
        match self {
            Self::Agreed { pulses } => {
                format!("every camera delivered one frame for each of {pulses} Frame Triggers")
            }
            Self::Mismatch { pulses, cameras } => {
                let counts: Vec<String> = cameras
                    .iter()
                    .map(|c| {
                        let name = camera_name(names, c.camera);
                        format!("camera {name} delivered {} frames", c.received)
                    })
                    .collect();
                format!(
                    "{pulses} Frame Triggers were generated, but {}",
                    counts.join(" and ")
                )
            }
            Self::Inconclusive(reason) => {
                let reason = reason.summary(names);
                format!("Frame Triggers and frames could not be compared: {reason}")
            }
            Self::Contradicted(contradiction) => contradiction.reason(names),
        }
    }
}

/// Counts generated pulses between two quiet boundaries.
///
/// The generator keeps its count when the driver is opened again, so only the
/// difference to a baseline has a meaning. Take the baseline after opening and
/// directly before the pulses start, and begin a new audit for every start.
#[derive(Debug)]
pub(crate) struct PulseAudit {
    baseline: QuietBoundary,
    pulses: PulseCounter,
    end: Option<End>,
}

#[derive(Debug)]
struct End {
    /// Frames of each camera since the baseline, `None` if its count went back.
    received: Vec<Option<u64>>,
    /// Pulses since the baseline, at least.
    pulses: u64,
    /// There were no more pulses than that.
    is_exact: bool,
}

impl PulseAudit {
    /// `began` is a time before the baseline was read.
    pub fn begin(rate: FrameRate, baseline: QuietBoundary, began: HostNanos) -> Self {
        Self {
            pulses: PulseCounter::new(rate, baseline.0.pulse_count, began),
            baseline,
            end: None,
        }
    }

    /// Follows the counter while pulses are generated. The value was read between
    /// `began` and `ended`.
    ///
    /// A value that cannot be true is left out. After two of them in a row, or a gap in which
    /// the counter may have wrapped unnoticed, the audit can only end as inconclusive.
    pub fn sample(
        &mut self,
        pulse_count: u64,
        began: HostNanos,
        ended: HostNanos,
    ) -> Result<u64, PulseCountError> {
        self.pulses.advance(pulse_count, began, ended)
    }

    /// Gives the counter up for a reason that is not in its values.
    pub fn lose_counter(&mut self, reason: PulseCountError) {
        self.pulses.lose(reason);
    }

    /// Whether no later value can tell how many pulses there were.
    pub const fn is_counter_lost(&self) -> bool {
        self.pulses.uncertain.is_some()
    }

    /// Decides at the stop. `read` is a time after the end boundary was read, which has
    /// as many cameras as the baseline.
    pub fn finish(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        read: HostNanos,
    ) -> AuditDecision {
        let QuietBoundary(end) = match end {
            Ok(end) => end,
            Err(reason) => return AuditDecision::Inconclusive(Inconclusive::Unsettled(reason)),
        };
        let pulses = self.pulses.advance(end.pulse_count, read, read);
        let cameras = self.baseline.0.cameras.iter().zip(&end.cameras);
        let end = self.end.insert(End {
            received: cameras
                .map(|(start, end)| end.received.checked_sub(start.received))
                .collect(),
            pulses: self.pulses.pulses,
            is_exact: pulses.is_ok(),
        });
        let pulses = match pulses {
            Ok(pulses) => pulses,
            Err(error) => return AuditDecision::Inconclusive(Inconclusive::PulseCount(error)),
        };
        let Some(received) = end.received.iter().copied().collect::<Option<Vec<_>>>() else {
            return AuditDecision::Inconclusive(Inconclusive::FramesNotComparable);
        };
        let mismatches = mismatches(received.into_iter(), pulses);
        if mismatches.is_empty() && pulses == 0 {
            AuditDecision::Inconclusive(Inconclusive::NothingToAudit)
        } else if mismatches.is_empty() {
            AuditDecision::Agreed { pulses }
        } else {
            AuditDecision::Mismatch {
                pulses,
                cameras: mismatches,
            }
        }
    }

    /// How the counts at the stop contradict each other or `observed`, the frames that the
    /// run was given of each camera. Frames may be missing because of a fault that is known.
    pub fn contradiction(&self, observed: &[u64]) -> Option<Contradiction> {
        let end = self.end.as_ref()?;
        // Every observed frame was taken from the driver between both readings.
        let impossible = |(camera, (&received, &frames)): (usize, (&Option<u64>, &u64))| {
            let pulses = end.pulses;
            match received {
                None => Some(Contradiction::FrameCountWentBack { camera }),
                Some(counted) if counted < frames => Some(Contradiction::MoreFramesThanCounted {
                    camera,
                    frames,
                    counted,
                }),
                Some(frames) if end.is_exact && frames > pulses => {
                    Some(Contradiction::MoreFramesThanPulses {
                        camera,
                        frames,
                        pulses,
                    })
                }
                Some(_) => None,
            }
        };
        let mut cameras = end.received.iter().zip(observed).enumerate();
        cameras.find_map(impossible).or_else(|| {
            let received = end.received.iter().flatten().copied();
            let pulses = received.clone().fold(end.pulses, u64::max);
            let cameras = mismatches(received, pulses);
            (!cameras.is_empty()).then_some(Contradiction::FramesMissing { pulses, cameras })
        })
    }
}

/// The cameras without exactly one frame per pulse.
fn mismatches(received: impl Iterator<Item = u64>, pulses: u64) -> Vec<FrameMismatch> {
    received
        .enumerate()
        .filter(|&(_, received)| received != pulses)
        .map(|(camera, received)| FrameMismatch { camera, received })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn rate(hz: f64) -> FrameRate {
        FrameRate::from_hz(hz).unwrap()
    }

    fn reading(pulse_count: u64, received: &[u64]) -> BoundaryReading {
        let cameras = received.iter().map(|&received| CameraDeliveries {
            received,
            queued: 0,
        });
        BoundaryReading {
            capture: CaptureId(1),
            pulse_count,
            cameras: cameras.collect(),
        }
    }

    fn quiet(pulse_count: u64, received: &[u64]) -> QuietBoundary {
        let reading = reading(pulse_count, received);
        QuietBoundary::settled(&reading, reading.clone()).unwrap()
    }

    /// An audit whose counts are read some time after each other.
    struct Timed {
        audit: PulseAudit,
        now: HostNanos,
    }

    fn begin(hz: f64, baseline: QuietBoundary) -> Timed {
        let now = HostNanos(1_000_000_000);
        let audit = PulseAudit::begin(rate(hz), baseline, now);
        Timed { audit, now }
    }

    impl Timed {
        fn sample(&mut self, pulse_count: u64, later: Duration) -> Result<u64, PulseCountError> {
            self.now.0 += later.as_nanos() as u64;
            self.audit.sample(pulse_count, self.now, self.now)
        }

        fn finish(
            &mut self,
            end: Result<QuietBoundary, Unsettled>,
            later: Duration,
        ) -> AuditDecision {
            self.now.0 += later.as_nanos() as u64;
            self.audit.finish(end, self.now)
        }

        /// What the counts say if the run was given 20 frames of each camera.
        fn verdict(&mut self, end: (u64, &[u64]), later: Duration) -> Option<Contradiction> {
            let _ = self.finish(Ok(quiet(end.0, end.1)), later);
            self.audit.contradiction(&vec![20; end.1.len()])
        }
    }

    /// There were at least so many pulses, and these cameras have fewer frames.
    fn missing(pulses: u64, received: &[(usize, u64)]) -> Option<Contradiction> {
        let cameras = received.iter();
        let cameras = cameras.map(|&(camera, received)| FrameMismatch { camera, received });
        let cameras = cameras.collect();
        Some(Contradiction::FramesMissing { pulses, cameras })
    }

    fn unsettled(reason: UnsettledReason) -> Result<QuietBoundary, Unsettled> {
        let capture = CaptureId(1);
        let cameras = if reason == UnsettledReason::NoCameras {
            0
        } else {
            2
        };
        Err(Unsettled {
            capture,
            cameras,
            reason,
        })
    }

    #[test]
    fn a_missing_frame_names_the_camera() {
        let mut audit = begin(200.0, quiet(30_749, &[17, 40, 0]));
        for second in 1..=4 {
            assert_eq!(
                audit.sample(30_749 + 200 * second, SECOND),
                Ok(200 * second)
            );
        }
        assert_eq!(
            audit.finish(Ok(quiet(31_749, &[1017, 1039, 1000])), SECOND),
            AuditDecision::Mismatch {
                pulses: 1000,
                cameras: vec![FrameMismatch {
                    camera: 1,
                    received: 999
                }],
            }
        );
    }

    #[test]
    fn pulses_are_counted_across_a_wrap() {
        let mut audit = begin(700.0, quiet(37_475, &[0, 0]));
        assert_eq!(
            audit.finish(Ok(quiet(1940, &[30_001, 30_001])), Duration::from_secs(43)),
            AuditDecision::Agreed { pulses: 30_001 }
        );
    }

    #[test]
    fn a_long_run_is_counted_over_many_wraps() {
        let mut audit = begin(200.0, quiet(65_000, &[5]));
        for second in 1..=600 {
            let raw = (65_000 + 200 * second) % 65_536;
            assert_eq!(audit.sample(raw, SECOND), Ok(200 * second));
        }
        let end = (65_000 + 120_000) % 65_536;
        assert_eq!(
            audit.finish(Ok(quiet(end, &[120_005])), SECOND),
            AuditDecision::Agreed { pulses: 120_000 }
        );
    }

    #[test]
    fn a_gap_that_allows_a_second_wrap_is_refused_for_good() {
        let audit = || begin(200.0, quiet(0, &[0]));
        // 163 s allow 65202 pulses at twice the rate, 164 s allow 65602.
        assert_eq!(audit().sample(32_600, Duration::from_secs(163)), Ok(32_600));
        let mut audit = audit();
        let gap = Duration::from_secs(164);
        let ambiguous = PulseCountError::AmbiguousGap { elapsed: gap };
        assert_eq!(audit.sample(32_800, gap), Err(ambiguous));
        assert_eq!(audit.sample(33_000, SECOND), Err(ambiguous));
        assert_eq!(
            audit.finish(Ok(quiet(33_000, &[33_000])), SECOND),
            AuditDecision::Inconclusive(Inconclusive::PulseCount(ambiguous))
        );
    }

    #[test]
    fn impossible_counts_are_refused() {
        let mut audit = begin(200.0, quiet(500, &[0]));
        assert_eq!(
            audit.sample(499, SECOND),
            Err(PulseCountError::TooManyPulses {
                pulses: 65_535,
                possible: 227
            })
        );
        let mut audit = begin(200.0, quiet(65_535, &[0]));
        assert_eq!(
            audit.sample(65_536, SECOND),
            Err(PulseCountError::OutOfRange { value: 65_536 })
        );
    }

    #[test]
    fn a_boundary_needs_empty_queues_and_two_equal_readings() {
        let first = reading(700, &[700, 699]);
        assert_eq!(
            QuietBoundary::settled(&first, reading(700, &[700, 700])),
            unsettled(UnsettledReason::CountsChanged)
        );
        let mut busy = first.clone();
        busy.cameras[1].queued = 1;
        assert_eq!(
            QuietBoundary::settled(&busy, first.clone()),
            unsettled(UnsettledReason::FramesQueued { camera: 1 })
        );
        assert!(QuietBoundary::settled(&first, first.clone()).is_ok());
    }

    #[test]
    fn readings_of_different_captures_are_reported_before_anything_else() {
        let own = reading(9, &[]);
        let mut foreign = reading(9, &[1]);
        foreign.capture = CaptureId(2);
        foreign.cameras[0].queued = 1;
        for (earlier, later) in [(&own, &foreign), (&foreign, &own)] {
            let earlier_capture = earlier.capture;
            assert_eq!(
                QuietBoundary::settled(earlier, later.clone()),
                Err(Unsettled {
                    capture: later.capture,
                    cameras: later.cameras.len(),
                    reason: UnsettledReason::DifferentCaptures {
                        earlier: earlier_capture
                    },
                })
            );
        }
    }

    #[test]
    fn a_stop_without_comparable_counts_is_inconclusive() {
        let audit = || begin(200.0, quiet(100, &[50, 50]));
        assert_eq!(
            audit().finish(unsettled(UnsettledReason::CountsChanged), SECOND),
            AuditDecision::Inconclusive(Inconclusive::Unsettled(Unsettled {
                capture: CaptureId(1),
                cameras: 2,
                reason: UnsettledReason::CountsChanged,
            }))
        );
        assert_eq!(
            audit().finish(Ok(quiet(300, &[10, 250])), SECOND),
            AuditDecision::Inconclusive(Inconclusive::FramesNotComparable)
        );
    }

    #[test]
    fn pulses_generated_by_opening_the_driver_are_not_expected_as_frames() {
        // The previous run ended at 14120. Opening added two pulses.
        let mut audit = begin(200.0, quiet(14_122, &[0, 0]));
        assert_eq!(
            audit.finish(Ok(quiet(15_953, &[1831, 1831])), Duration::from_secs(10)),
            AuditDecision::Agreed { pulses: 1831 }
        );
    }

    #[test]
    fn a_long_gap_keeps_the_pulses_that_were_counted() {
        let gap = Duration::from_millis(326_780);
        for (frames, expected) in [
            (20, missing(65_556, &[(0, 20), (1, 20)])),
            (200, missing(65_556, &[(0, 200), (1, 200)])),
            (65_556, None),
            (131_092, None),
        ] {
            let mut audit = begin(200.0, quiet(0, &[0, 0]));
            assert_eq!(audit.sample(200, SECOND), Ok(200));
            assert_eq!(audit.verdict((20, &[frames; 2]), gap), expected, "{frames}");
        }
        // The gap may also end at a reading while pulses run. The one after it counts on.
        for (frames, expected) in [(30, missing(65_566, &[(0, 30), (1, 30)])), (65_566, None)] {
            let mut audit = begin(200.0, quiet(0, &[0, 0]));
            assert_eq!(audit.sample(200, SECOND), Ok(200));
            assert!(audit.sample(20, gap).is_err());
            assert_eq!(audit.verdict((30, &[frames; 2]), SECOND), expected);
        }
    }

    #[test]
    fn a_value_that_cannot_be_true_is_left_out() {
        // Outside of the range, back by some pulses, and one pulse more than fits into the
        // time with all tolerances.
        for wrong in [70_000, 150, 200 + 227] {
            let mut audit = begin(200.0, quiet(0, &[0, 0]));
            assert_eq!(audit.sample(200, SECOND), Ok(200));
            assert!(audit.sample(wrong, SECOND).is_err());
            assert_eq!(audit.sample(600, SECOND), Ok(600));
            assert_eq!(
                audit.finish(Ok(quiet(800, &[800, 800])), SECOND),
                AuditDecision::Agreed { pulses: 800 }
            );
        }
    }

    /// The counter starts again at 0 after 1000 pulses. After 73 s its value would be possible
    /// again, as if there had been 14536 more pulses than there were.
    #[test]
    fn a_counter_that_starts_again_makes_the_end_inconclusive() {
        let reading = Duration::from_millis(5);
        let mut audit = begin(200.0, quiet(50_000, &[0, 0]));
        for pulses in 1..=1000 {
            assert_eq!(audit.sample(50_000 + pulses, reading), Ok(pulses));
        }
        for pulses in 1..39_000 {
            let error = PulseCountError::TooManyPulses {
                pulses: 14_537,
                possible: 2,
            };
            assert_eq!(audit.sample(pulses, reading), Err(error));
        }
        let end = quiet(39_000, &[40_000, 40_000]);
        let decision = audit.finish(Ok(end), reading);
        assert!(matches!(
            decision,
            AuditDecision::Inconclusive(Inconclusive::PulseCount(_))
        ));
        assert_eq!(audit.audit.contradiction(&[40_000, 40_000]), None);
    }

    /// The value at 1 s is no value of the counter. So the next one follows 1.005 s after
    /// the baseline and can be true, and the last one 326.775 s later must have wrapped.
    #[test]
    fn the_time_counts_from_the_last_value_that_can_be_true() {
        let mut audit = begin(200.0, quiet(0, &[0]));
        assert!(audit.sample(70_000, SECOND).is_err());
        assert_eq!(audit.sample(201, Duration::from_millis(5)), Ok(201));
        let last = Duration::from_millis(326_775);
        assert_eq!(
            audit.verdict((20, &[20]), last),
            missing(65_556, &[(0, 20)])
        );
    }

    #[test]
    fn counts_without_a_pulse_count_have_to_agree_with_each_other() {
        // The value at the baseline or at the stop does not fit the counter.
        for (start, end) in [(70_000, 30), (0, 70_000)] {
            let verdict =
                |frames| begin(200.0, quiet(start, &[0, 0])).verdict((end, frames), SECOND);
            assert_eq!(verdict(&[30, 30]), None);
            assert_eq!(verdict(&[30, 29]), missing(30, &[(1, 29)]));
        }
        // They cannot be fewer than the pulses that were counted.
        let mut audit = begin(200.0, quiet(0, &[0, 0]));
        assert_eq!(audit.sample(200, SECOND), Ok(200));
        let fewer = audit.verdict((70_000, &[199, 199]), SECOND);
        assert_eq!(fewer, missing(200, &[(0, 199), (1, 199)]));
        assert_eq!(audit.verdict((70_000, &[201, 201]), SECOND), None);
    }

    #[test]
    fn frames_that_cannot_exist_or_were_seen_and_not_counted_are_impossible() {
        use Contradiction::{FrameCountWentBack, MoreFramesThanCounted, MoreFramesThanPulses};
        let more = |frames| MoreFramesThanPulses {
            camera: 1,
            frames,
            pulses: 30,
        };
        let fewer = MoreFramesThanCounted {
            camera: 1,
            frames: 20,
            counted: 19,
        };
        for (start, end, expected) in [
            ([5, 0], [4, 30], FrameCountWentBack { camera: 0 }),
            ([0, 5], [30, 4], FrameCountWentBack { camera: 1 }),
            ([0, 0], [30, 19], fewer),
            ([0, 0], [30, 31], more(31)),
            ([0, 0], [30, u64::MAX], more(u64::MAX)),
        ] {
            let mut audit = begin(200.0, quiet(0, &start));
            assert_eq!(audit.verdict((30, &end), SECOND), Some(expected));
        }
    }

    #[test]
    fn an_audit_without_pulses_or_cameras_does_not_agree() {
        let mut audit = begin(200.0, quiet(9, &[4]));
        assert_eq!(
            audit.finish(Ok(quiet(9, &[4])), SECOND),
            AuditDecision::Inconclusive(Inconclusive::NothingToAudit)
        );
        // Frames without a pulse are a contradiction, not an empty run.
        let mut audit = begin(200.0, quiet(9, &[4]));
        let _ = audit.finish(Ok(quiet(9, &[5])), SECOND);
        assert_eq!(
            audit.audit.contradiction(&[0]),
            Some(Contradiction::MoreFramesThanPulses {
                camera: 0,
                frames: 1,
                pulses: 0
            })
        );
        assert_eq!(
            QuietBoundary::settled(&reading(9, &[]), reading(9, &[])),
            unsettled(UnsettledReason::NoCameras)
        );
    }

    #[test]
    fn every_result_has_a_sentence_for_the_operator() {
        // A name can be the position of another camera.
        let names = ["2", "1"];
        let run = |end| {
            begin(200.0, quiet(0, &[0, 0]))
                .finish(end, SECOND)
                .summary(&names)
        };
        assert_eq!(
            run(Ok(quiet(200, &[200, 200]))),
            "every camera delivered one frame for each of 200 Frame Triggers"
        );
        assert_eq!(
            run(Ok(quiet(200, &[199, 201]))),
            "200 Frame Triggers were generated, but camera 2 delivered 199 frames \
             and camera 1 delivered 201 frames"
        );
        assert_eq!(
            run(unsettled(UnsettledReason::FramesQueued { camera: 1 })),
            "Frame Triggers and frames could not be compared: frames of camera 1 are still queued"
        );
        assert_eq!(
            run(Ok(quiet(0, &[0, 0]))),
            "Frame Triggers and frames could not be compared: \
             no Frame Trigger was generated, so there is nothing to audit"
        );
    }

    #[test]
    fn a_missing_name_does_not_keep_the_operator_from_the_result() {
        let queued = unsettled(UnsettledReason::FramesQueued { camera: 1 });
        for (end, expected) in [
            (queued, "frames of camera #2 are still queued"),
            (
                Ok(quiet(200, &[200, 199])),
                "camera #2 delivered 199 frames",
            ),
        ] {
            let decision = begin(200.0, quiet(0, &[0, 0])).finish(end, SECOND);
            let summary = decision.summary(&["left"]);
            assert!(summary.ends_with(expected), "{summary}");
        }
        let decision = AuditDecision::Contradicted(Contradiction::FrameCountWentBack { camera: 1 });
        let summary = decision.summary(&["left"]);
        assert!(summary.contains("camera #2 "), "{summary}");
    }
}
