use std::{fmt, ops::RangeInclusive, time::Duration};

use crate::{CaptureId, FrameRate, OtherCapture, PairingFault};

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
    /// The last value that could be true.
    last: Option<u64>,
    /// Pulses since the baseline that `last` allows.
    pulses: PulseTotals,
    /// The first error. From there on the number of pulses is not known exactly.
    error: Option<PulseCountError>,
}

/// Numbers of pulses that readings of the counter allow.
#[derive(Clone, Copy, Debug)]
struct PulseTotals {
    least: u64,
    /// From each possible number to the next larger one, or 0 if there is only one.
    step: u64,
}

impl PulseTotals {
    /// The smallest possible number that is not below this one.
    fn first_from(self, least: u64) -> Option<u64> {
        let short = least.saturating_sub(self.least);
        if short == 0 {
            return Some(self.least);
        }
        let steps = short.checked_next_multiple_of(self.step)?;
        self.least.checked_add(steps)
    }
}

impl PulseCounter {
    fn new(rate: FrameRate, baseline: u64) -> Self {
        let baseline = in_range(baseline);
        Self {
            rate,
            last: baseline.ok(),
            pulses: PulseTotals {
                least: 0,
                // Without a baseline no number can be excluded.
                step: u64::from(baseline.is_err()),
            },
            error: baseline.err(),
        }
    }

    /// Returns the pulses since the baseline.
    fn advance(&mut self, value: u64, elapsed: Duration) -> Result<u64, PulseCountError> {
        if let Err(error) = self.count(value, elapsed) {
            self.error.get_or_insert(error);
            // The counter may have wrapped.
            self.pulses.step = match self.pulses.step {
                0 => PULSE_COUNT_MODULUS,
                step => step,
            };
        }
        self.error.map_or(Ok(self.pulses.least), Err)
    }

    /// A reading that cannot be true changes nothing.
    fn count(&mut self, value: u64, elapsed: Duration) -> Result<(), PulseCountError> {
        let pulses = self.since_last(in_range(value)?);
        // Twice the applied rate leaves room for the time a read itself takes.
        let possible = (elapsed.as_secs_f64() * 2.0 * self.rate.hz()).ceil() as u64;
        let possible = possible.saturating_add(2);
        let may_have_wrapped = possible >= PULSE_COUNT_MODULUS;
        let possible = if may_have_wrapped { u64::MAX } else { possible };
        let possible = possible.min(u64::MAX - self.pulses.least);
        if pulses > possible {
            return Err(PulseCountError::TooManyPulses { pulses, possible });
        }
        self.pulses.least += pulses;
        self.last = Some(value);
        if may_have_wrapped {
            return Err(PulseCountError::AmbiguousGap { elapsed });
        }
        Ok(())
    }

    /// Pulses since the last value, without any wraps between them.
    fn since_last(&self, value: u64) -> u64 {
        self.last.map_or(0, |last| {
            (value + PULSE_COUNT_MODULUS - last) % PULSE_COUNT_MODULUS
        })
    }

    /// The possible numbers of pulses when the counter shows this value, after
    /// [`advance`](Self::advance) was given the same. `None` if there is none.
    ///
    /// The value counts even if the counter cannot have reached it in the time, because
    /// then the frames have to agree with it all the same.
    fn totals(&self, value: u64) -> Option<PulseTotals> {
        let PulseTotals { least, step } = self.pulses;
        Some(match in_range(value) {
            Ok(value) => PulseTotals {
                least: least.checked_add(self.since_last(value))?,
                step,
            },
            Err(_) => PulseTotals { least, step: 1 },
        })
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
        let reason = if later.cameras.is_empty() {
            UnsettledReason::NoCameras
        } else if earlier.capture != capture {
            UnsettledReason::DifferentCaptures {
                earlier: earlier.capture,
            }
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
    /// Some cameras delivered fewer or more frames. Unless the monitor already
    /// found out why, nothing since the baseline can be trusted.
    Mismatch {
        pulses: u64,
        cameras: Vec<FrameMismatch>,
    },
    /// The number of pulses or frames is not known. The counts may still contradict the
    /// timestamps.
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
    cameras: Vec<CameraDeliveries>,
    /// `None` if no number of pulses is possible.
    pulses: Option<PulseTotals>,
}

/// What the counts at the stop say about the frames of the whole run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountVerdict {
    /// They fit together, or the counts are not known.
    Possible,
    /// More frames are missing than the timestamps explain. That does not tell when.
    MoreMissing,
    /// There were more frames than pulses, or fewer than the run has observed.
    Impossible,
}

impl PulseAudit {
    pub fn begin(rate: FrameRate, baseline: QuietBoundary) -> Self {
        Self {
            pulses: PulseCounter::new(rate, baseline.0.pulse_count),
            baseline,
            end: None,
        }
    }

    /// Follows the counter while pulses are generated. `elapsed` is the time
    /// since the previous reading or the baseline. It must not be understated.
    ///
    /// After an error the audit can only end as inconclusive.
    pub fn sample(&mut self, pulse_count: u64, elapsed: Duration) -> Result<u64, PulseCountError> {
        self.pulses.advance(pulse_count, elapsed)
    }

    /// Decides at the stop. `elapsed` counts from the last sample to the end
    /// boundary, which has as many cameras as the baseline.
    pub fn finish(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        elapsed: Duration,
    ) -> AuditDecision {
        let QuietBoundary(end) = match end {
            Ok(end) => end,
            Err(reason) => return AuditDecision::Inconclusive(Inconclusive::Unsettled(reason)),
        };
        let pulses = self.pulses.advance(end.pulse_count, elapsed);
        let end = self.end.insert(End {
            cameras: end.cameras,
            pulses: self.pulses.totals(end.pulse_count),
        });
        let pulses = match pulses {
            Ok(pulses) => pulses,
            Err(error) => return AuditDecision::Inconclusive(Inconclusive::PulseCount(error)),
        };
        let cameras = self.baseline.0.cameras.iter().zip(&end.cameras);
        let received: Option<Vec<u64>> = cameras
            .map(|(start, end)| end.received.checked_sub(start.received))
            .collect();
        let Some(received) = received else {
            return AuditDecision::Inconclusive(Inconclusive::FramesNotComparable);
        };
        let mismatches: Vec<FrameMismatch> = received
            .into_iter()
            .enumerate()
            .filter(|&(_, received)| received != pulses)
            .map(|(camera, received)| FrameMismatch { camera, received })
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

    /// Compares the counts at the stop with the frames, see
    /// [`PulseRun::has_contradiction`](crate::PulseRun::has_contradiction). `observed`
    /// holds the frames that the run was given of each camera. If the confirmed groups
    /// have lost their proof, `must_agree` says that no frame may be missing at all.
    pub fn compare_frames(
        &self,
        observed: &[u64],
        fault: Option<&PairingFault>,
        must_agree: bool,
    ) -> CountVerdict {
        let Some(end) = &self.end else {
            return CountVerdict::Possible;
        };
        match self.possible_totals(end, observed, fault, must_agree) {
            None => CountVerdict::Impossible,
            Some(totals) if totals.is_empty() => CountVerdict::MoreMissing,
            Some(_) => CountVerdict::Possible,
        }
    }

    /// From the smallest number of pulses that the counter allows for the frames received
    /// and lost, to the largest that the frames allow. It is empty if more are missing.
    /// Numbers beyond 64 bits do not exist.
    fn possible_totals(
        &self,
        end: &End,
        observed: &[u64],
        fault: Option<&PairingFault>,
        must_agree: bool,
    ) -> Option<RangeInclusive<u64>> {
        let explained = fault.map_or(&[][..], |fault| &fault.missing);
        let (mut least, mut most) = (0, u64::MAX);
        let cameras = self.baseline.0.cameras.iter().zip(&end.cameras);
        for (camera, ((start, end), &observed)) in cameras.zip(observed).enumerate() {
            // Every observed frame was taken from the driver between both readings. Frames
            // that the driver lost are in neither number.
            let received = end.received.checked_sub(start.received);
            let received = received.filter(|&received| received >= observed)?;
            let missing = explained.iter().find(|missing| missing.camera == camera);
            let (at_least, at_most) =
                missing.map_or((0, Some(0)), |missing| (missing.at_least, missing.at_most));
            let at_most = if must_agree { Some(0) } else { at_most };
            least = least.max(received.checked_add(at_least)?);
            let allowed = at_most.and_then(|at_most| received.checked_add(at_most));
            most = most.min(allowed.unwrap_or(u64::MAX));
        }
        Some(end.pulses?.first_from(least)?..=most)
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
