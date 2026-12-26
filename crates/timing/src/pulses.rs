use std::{
    fmt,
    time::{Duration, Instant},
};

use crate::{CaptureId, FrameRate, OtherCapture};

/// The generator counts its pulses in 16 bits and starts again at 0. Measured:
/// 30001 pulses after 37475 read 1940.
const PULSE_COUNT_MODULUS: u64 = 1 << 16;

/// Generated pulses since a baseline cannot be told from the counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PulseCountError {
    /// The value does not fit the counter.
    OutOfRange { value: u64 },
    /// So much time passed that the counter may have wrapped more than once.
    AmbiguousGap { elapsed: Duration },
    /// More pulses than the generator can produce in this time.
    TooManyPulses { pulses: u64, possible: u64 },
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
        }
    }
}

impl std::error::Error for PulseCountError {}

/// Follows the wrapping counter of the generator.
#[derive(Debug)]
struct PulseCounter {
    rate: FrameRate,
    /// The last value that can be true, and a time before it was read.
    last: Option<(u64, Instant)>,
    /// Pulses since the baseline. After an error there may have been more.
    pulses: u64,
    /// The first error.
    error: Option<PulseCountError>,
}

impl PulseCounter {
    fn new(rate: FrameRate, baseline: u64, began: Instant) -> Self {
        let baseline = in_range(baseline);
        Self {
            rate,
            last: baseline.ok().map(|value| (value, began)),
            pulses: 0,
            error: baseline.err(),
        }
    }

    /// Returns the pulses since the baseline.
    fn advance(
        &mut self,
        value: u64,
        began: Instant,
        ended: Instant,
    ) -> Result<u64, PulseCountError> {
        if let Err(error) = self.count(value, began, ended) {
            self.error.get_or_insert(error);
        }
        self.error.map_or(Ok(self.pulses), Err)
    }

    /// A value that cannot be true changes nothing, so the next one is compared with the
    /// last one that can.
    fn count(&mut self, value: u64, began: Instant, ended: Instant) -> Result<(), PulseCountError> {
        let value = in_range(value)?;
        let Some((last, last_began)) = self.last else {
            self.last = Some((value, began));
            return Ok(());
        };
        let elapsed = ended.saturating_duration_since(last_began);
        let pulses = (value + PULSE_COUNT_MODULUS - last) % PULSE_COUNT_MODULUS;
        // Twice the applied rate leaves room for the time a read itself takes.
        let possible = (elapsed.as_secs_f64() * 2.0 * self.rate.hz()).ceil() as u64;
        let possible = possible.saturating_add(2);
        if pulses > possible {
            return Err(PulseCountError::TooManyPulses { pulses, possible });
        }
        self.pulses += pulses;
        self.last = Some((value, began));
        if possible >= PULSE_COUNT_MODULUS {
            return Err(PulseCountError::AmbiguousGap { elapsed });
        }
        Ok(())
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
    /// The readings contain no camera, so there is nothing to compare.
    NoCameras,
}

impl fmt::Display for UnsettledReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FramesQueued { camera } => {
                write!(f, "frames of camera {} are still queued", camera + 1)
            }
            Self::CountsChanged => f.write_str("pulse or frame counts still change"),
            Self::DifferentCaptures { .. } => {
                f.write_str("the counts belong to different captures")
            }
            Self::NoCameras => f.write_str("no camera was read"),
        }
    }
}

impl fmt::Display for Unsettled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}

impl std::error::Error for Unsettled {}

impl Unsettled {
    /// Whether both readings belong to this capture.
    pub(crate) fn accepted_by(&self, capture: CaptureId) -> Result<(), OtherCapture> {
        if let UnsettledReason::DifferentCaptures { earlier } = self.reason {
            capture.accept(earlier)?;
        }
        capture.accept(self.capture)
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
        let capture = later.capture;
        let reason = if earlier.capture != capture {
            UnsettledReason::DifferentCaptures {
                earlier: earlier.capture,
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
        Err(Unsettled { capture, reason })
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

impl fmt::Display for Inconclusive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PulseCount(error) => error.fmt(f),
            Self::FramesNotComparable => {
                f.write_str("the frame counts do not continue those of the baseline")
            }
            Self::Unsettled(reason) => reason.fmt(f),
            Self::NothingToAudit => {
                f.write_str("no Frame Trigger was generated, so there is nothing to audit")
            }
        }
    }
}

/// Result of comparing generated pulses with received frames.
///
/// It does not know the timestamps. Whether both fit together is told by
/// [`PulseRun::has_contradiction`](crate::PulseRun::has_contradiction).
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
                    .map(|c| format!("{} delivered {}", names[c.camera].as_ref(), c.received))
                    .collect();
                format!(
                    "{pulses} Frame Triggers were generated, but {} frames",
                    counts.join(" and ")
                )
            }
            Self::Inconclusive(reason) => {
                format!("Frame Triggers and frames could not be compared: {reason}")
            }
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
    /// Frames since the baseline, `None` if a count went back.
    received: Option<Vec<u64>>,
    /// Pulses since the baseline, at least.
    pulses: u64,
    /// There were no more pulses than that.
    is_exact: bool,
}

/// What the counts at the stop say about the frames of the whole run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountVerdict {
    /// They fit together, or the counts are not known.
    Possible,
    /// Some camera delivered fewer frames than there were pulses. That does not tell when.
    FramesMissing,
    /// There were more frames than pulses, or fewer than the run has observed.
    Impossible,
}

impl PulseAudit {
    /// `began` is a time before the baseline was read.
    pub fn begin(rate: FrameRate, baseline: QuietBoundary, began: Instant) -> Self {
        Self {
            pulses: PulseCounter::new(rate, baseline.0.pulse_count, began),
            baseline,
            end: None,
        }
    }

    /// Follows the counter while pulses are generated. The value was read between
    /// `began` and `ended`.
    ///
    /// After an error the audit can only end as inconclusive.
    pub fn sample(
        &mut self,
        pulse_count: u64,
        began: Instant,
        ended: Instant,
    ) -> Result<u64, PulseCountError> {
        self.pulses.advance(pulse_count, began, ended)
    }

    /// Decides at the stop. `read` is a time after the end boundary was read, which has
    /// as many cameras as the baseline.
    pub fn finish(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        read: Instant,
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
        let Some(received) = &end.received else {
            return AuditDecision::Inconclusive(Inconclusive::FramesNotComparable);
        };
        let mismatches: Vec<FrameMismatch> = received
            .iter()
            .enumerate()
            .filter(|&(_, &received)| received != pulses)
            .map(|(camera, &received)| FrameMismatch { camera, received })
            .collect();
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

    /// Compares the counts at the stop with each other and with `observed`, the frames
    /// that the run was given of each camera.
    pub fn compare_frames(&self, observed: &[u64]) -> CountVerdict {
        let Some(end) = &self.end else {
            return CountVerdict::Possible;
        };
        let Some(received) = &end.received else {
            return CountVerdict::Impossible;
        };
        // Every observed frame was taken from the driver between both readings.
        let is_short = received.iter().zip(observed).any(|(end, seen)| end < seen);
        let most = received.iter().copied().max().unwrap_or(0);
        if is_short || end.is_exact && most > end.pulses {
            CountVerdict::Impossible
        } else if received.iter().any(|&frames| frames < most.max(end.pulses)) {
            CountVerdict::FramesMissing
        } else {
            CountVerdict::Possible
        }
    }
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

    fn unsettled(reason: UnsettledReason) -> Result<QuietBoundary, Unsettled> {
        let capture = CaptureId(1);
        Err(Unsettled { capture, reason })
    }

    #[test]
    fn a_missing_frame_names_the_camera() {
        let mut audit = PulseAudit::begin(rate(200.0), quiet(30_749, &[17, 40, 0]));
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
        let mut audit = PulseAudit::begin(rate(700.0), quiet(37_475, &[0, 0]));
        assert_eq!(
            audit.finish(Ok(quiet(1940, &[30_001, 30_001])), Duration::from_secs(43)),
            AuditDecision::Agreed { pulses: 30_001 }
        );
    }

    #[test]
    fn a_long_run_is_counted_over_many_wraps() {
        let mut audit = PulseAudit::begin(rate(200.0), quiet(65_000, &[5]));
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
        let begin = || PulseAudit::begin(rate(200.0), quiet(0, &[0]));
        // 163 s allow 65202 pulses at twice the rate, 164 s allow 65602.
        assert_eq!(begin().sample(32_600, Duration::from_secs(163)), Ok(32_600));
        let mut audit = begin();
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
        let mut audit = PulseAudit::begin(rate(200.0), quiet(500, &[0]));
        assert_eq!(
            audit.sample(499, SECOND),
            Err(PulseCountError::TooManyPulses {
                pulses: 65_535,
                possible: 402
            })
        );
        let mut audit = PulseAudit::begin(rate(200.0), quiet(65_535, &[0]));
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
    fn a_stop_without_comparable_counts_is_inconclusive() {
        let begin = || PulseAudit::begin(rate(200.0), quiet(100, &[50, 50]));
        assert_eq!(
            begin().finish(unsettled(UnsettledReason::CountsChanged), SECOND),
            AuditDecision::Inconclusive(Inconclusive::Unsettled(Unsettled {
                capture: CaptureId(1),
                reason: UnsettledReason::CountsChanged,
            }))
        );
        assert_eq!(
            begin().finish(Ok(quiet(300, &[10, 250])), SECOND),
            AuditDecision::Inconclusive(Inconclusive::FramesNotComparable)
        );
    }

    #[test]
    fn pulses_generated_by_opening_the_driver_are_not_expected_as_frames() {
        // The previous run ended at 14120. Opening added two pulses.
        let mut audit = PulseAudit::begin(rate(200.0), quiet(14_122, &[0, 0]));
        assert_eq!(
            audit.finish(Ok(quiet(15_953, &[1831, 1831])), Duration::from_secs(10)),
            AuditDecision::Agreed { pulses: 1831 }
        );
    }

    /// Whether the counts of two cameras contradict each other without a fault.
    fn contradict(audit: &mut PulseAudit, end: (u64, [u64; 2]), elapsed: Duration) -> bool {
        let _ = audit.finish(Ok(quiet(end.0, &end.1)), elapsed);
        audit.compare_frames(&[20, 20], None, false) != CountVerdict::Possible
    }

    #[test]
    fn a_gap_that_allows_a_wrap_keeps_the_pulses_that_were_counted_before() {
        let gap = Duration::from_millis(326_780);
        for (frames, expected) in [(20, true), (200, true), (65_556, false), (131_092, false)] {
            let mut audit = PulseAudit::begin(rate(200.0), quiet(0, &[0, 0]));
            assert_eq!(audit.sample(200, SECOND), Ok(200));
            let contradicts = contradict(&mut audit, (20, [frames; 2]), gap);
            assert_eq!(contradicts, expected, "{frames}");
        }
        // The gap may also end at a reading while pulses run. The one after it counts on.
        for (frames, expected) in [(30, true), (65_566, false)] {
            let mut audit = PulseAudit::begin(rate(200.0), quiet(0, &[0, 0]));
            assert_eq!(audit.sample(200, SECOND), Ok(200));
            assert!(audit.sample(20, gap).is_err());
            let contradicts = contradict(&mut audit, (30, [frames; 2]), SECOND);
            assert_eq!(contradicts, expected, "{frames}");
        }
    }

    #[test]
    fn a_reading_that_cannot_be_true_adds_no_pulses() {
        for wrong in [70_000, 150] {
            let mut audit = PulseAudit::begin(rate(200.0), quiet(0, &[0, 0]));
            assert_eq!(audit.sample(200, SECOND), Ok(200));
            assert!(audit.sample(wrong, SECOND).is_err());
            assert!(!contradict(&mut audit, (600, [600, 600]), SECOND));
            assert!(contradict(&mut audit, (600, [600, 599]), SECOND));
            assert!(contradict(&mut audit, (600, [599, 599]), SECOND));
        }
    }

    #[test]
    fn counts_without_a_pulse_count_have_to_agree_with_each_other() {
        // The value at the baseline or at the stop does not fit the counter.
        for (start, end) in [(70_000, 30), (0, 70_000)] {
            let mut audit = PulseAudit::begin(rate(200.0), quiet(start, &[0, 0]));
            assert!(!contradict(&mut audit, (end, [30, 30]), SECOND));
            assert!(contradict(&mut audit, (end, [30, 29]), SECOND));
        }
        // They cannot be fewer than the pulses that were counted.
        let mut audit = PulseAudit::begin(rate(200.0), quiet(0, &[0, 0]));
        assert_eq!(audit.sample(200, SECOND), Ok(200));
        assert!(contradict(&mut audit, (70_000, [199, 199]), SECOND));
        assert!(!contradict(&mut audit, (70_000, [201, 201]), SECOND));
    }

    #[test]
    fn a_frame_count_that_went_back_is_a_contradiction() {
        for (start, end) in [([5, 0], [4, 30]), ([0, 5], [30, 4]), ([0, 0], [30, 19])] {
            let mut audit = PulseAudit::begin(rate(200.0), quiet(0, &start));
            assert!(contradict(&mut audit, (30, end), SECOND));
        }
    }

    #[test]
    fn numbers_beyond_the_range_agree_with_nothing() {
        let mut fault = PairingFault {
            cause: crate::PairingFaultCause::DeliveryNumber { cameras: vec![1] },
            period_ns: 5_000_000,
            groups: vec![],
            missing: vec![crate::MissingFrames {
                camera: 1,
                at_least: 1,
                at_most: Some(1),
            }],
            keeps_confirmed: true,
        };
        let mut audit = PulseAudit::begin(rate(200.0), quiet(0, &[0, 0]));
        let _ = audit.finish(Ok(quiet(70_000, &[u64::MAX; 2])), SECOND);
        assert_eq!(
            audit.compare_frames(&[20, 20], None, false),
            CountVerdict::Possible
        );
        assert_ne!(
            audit.compare_frames(&[20, 20], Some(&fault), false),
            CountVerdict::Possible
        );
        // An upper end beyond the range is no limit.
        fault.missing[0].at_least = 0;
        assert_eq!(
            audit.compare_frames(&[20, 20], Some(&fault), false),
            CountVerdict::Possible
        );
        // The largest number of pulses is no number of the counter.
        let mut counter = PulseCounter::new(rate(200.0), 65_535);
        counter.pulses.least = u64::MAX;
        assert!(counter.advance(0, SECOND).is_err());
        assert!(counter.totals(0).is_none());
    }

    #[test]
    fn an_audit_without_pulses_or_cameras_does_not_agree() {
        let mut audit = PulseAudit::begin(rate(200.0), quiet(9, &[4]));
        assert_eq!(
            audit.finish(Ok(quiet(9, &[4])), SECOND),
            AuditDecision::Inconclusive(Inconclusive::NothingToAudit)
        );
        // Frames without a pulse are a contradiction, not an empty run.
        let mut audit = PulseAudit::begin(rate(200.0), quiet(9, &[4]));
        let _ = audit.finish(Ok(quiet(9, &[5])), SECOND);
        assert_eq!(
            audit.compare_frames(&[0], None, false),
            CountVerdict::Impossible
        );
        assert_eq!(
            QuietBoundary::settled(&reading(9, &[]), reading(9, &[])),
            unsettled(UnsettledReason::NoCameras)
        );
    }

    #[test]
    fn every_result_has_a_sentence_for_the_operator() {
        let names = ["left", "right"];
        let run = |end| {
            PulseAudit::begin(rate(200.0), quiet(0, &[0, 0]))
                .finish(end, SECOND)
                .summary(&names)
        };
        assert_eq!(
            run(Ok(quiet(200, &[200, 200]))),
            "every camera delivered one frame for each of 200 Frame Triggers"
        );
        assert_eq!(
            run(Ok(quiet(200, &[199, 201]))),
            "200 Frame Triggers were generated, but left delivered 199 and right delivered 201 frames"
        );
        assert_eq!(
            run(unsettled(UnsettledReason::FramesQueued { camera: 1 })),
            "Frame Triggers and frames could not be compared: frames of camera 2 are still queued"
        );
        assert_eq!(
            run(Ok(quiet(0, &[0, 0]))),
            "Frame Triggers and frames could not be compared: \
             no Frame Trigger was generated, so there is nothing to audit"
        );
    }
}
