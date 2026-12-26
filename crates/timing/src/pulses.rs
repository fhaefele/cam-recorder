use std::{fmt, time::Duration};

use crate::{CaptureId, FrameRate, PairingFault};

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

/// Extends the wrapping counter of the generator.
#[derive(Debug)]
struct PulseCounter {
    rate: FrameRate,
    last: u64,
    /// Stays at the first error, because the total is lost from there on.
    total: Result<u64, PulseCountError>,
}

impl PulseCounter {
    fn new(rate: FrameRate, value: u64) -> Self {
        Self {
            rate,
            last: value,
            total: in_range(value).map(|_| 0),
        }
    }

    fn advance(&mut self, value: u64, elapsed: Duration) -> Result<u64, PulseCountError> {
        self.total = self.total.and_then(|total| {
            let pulses = self.pulses_since_last(in_range(value)?, elapsed)?;
            Ok(total + pulses)
        });
        self.last = value;
        self.total
    }

    fn pulses_since_last(&self, value: u64, elapsed: Duration) -> Result<u64, PulseCountError> {
        // Twice the applied rate leaves room for the time a read itself takes.
        let possible = (elapsed.as_secs_f64() * 2.0 * self.rate.hz()).ceil() as u64;
        let possible = possible.saturating_add(2);
        if possible >= PULSE_COUNT_MODULUS {
            return Err(PulseCountError::AmbiguousGap { elapsed });
        }
        let pulses = (value + PULSE_COUNT_MODULUS - self.last) % PULSE_COUNT_MODULUS;
        if pulses > possible {
            return Err(PulseCountError::TooManyPulses { pulses, possible });
        }
        Ok(pulses)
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

/// Frames may still be on their way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsettled {
    FramesQueued {
        camera: usize,
    },
    CountsChanged,
    /// The readings belong to different captures.
    DifferentCaptures,
    /// The readings contain no camera, so there is nothing to compare.
    NoCameras,
}

impl fmt::Display for Unsettled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FramesQueued { camera } => {
                write!(f, "frames of camera {} are still queued", camera + 1)
            }
            Self::CountsChanged => f.write_str("pulse or frame counts still change"),
            Self::DifferentCaptures => f.write_str("the counts belong to different captures"),
            Self::NoCameras => f.write_str("no camera was read"),
        }
    }
}

impl std::error::Error for Unsettled {}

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
        if later.cameras.is_empty() {
            Err(Unsettled::NoCameras)
        } else if earlier.capture != later.capture {
            Err(Unsettled::DifferentCaptures)
        } else if let Some(camera) = queued(&later).or_else(|| queued(earlier)) {
            Err(Unsettled::FramesQueued { camera })
        } else if *earlier != later {
            Err(Unsettled::CountsChanged)
        } else {
            Ok(Self(later))
        }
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
    /// A frame count is lower than at the baseline, or cameras are missing.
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
    pulses: PulseTotal,
}

/// What the counts at the stop say about the frames of the whole run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountVerdict {
    /// They fit together, or the counts are not known.
    Possible,
    /// More frames are missing than the timestamps explain. That does not tell when.
    MoreMissing,
    /// There were more frames than pulses or than were counted.
    Impossible,
}

/// What is known about the pulses between both boundaries.
#[derive(Clone, Copy, Debug)]
enum PulseTotal {
    Exactly(u64),
    /// The counter was not followed, so any number of wraps may have to be added.
    Wrapped(u64),
    /// A reading was no value of the counter.
    Unknown,
}

impl PulseTotal {
    /// Whether the number of pulses can lie in this range.
    fn compare(self, least: u64, most: Option<u64>) -> CountVerdict {
        let first = match self {
            Self::Exactly(pulses) => (pulses >= least).then_some(pulses),
            Self::Wrapped(rest) => {
                let missing = rest.wrapping_sub(least) % PULSE_COUNT_MODULUS;
                least.checked_add(missing)
            }
            // Any number is possible, but it has to be the same for all cameras.
            Self::Unknown => Some(least),
        };
        match first {
            None => CountVerdict::Impossible,
            Some(first) if most.is_some_and(|most| first > most) => CountVerdict::MoreMissing,
            Some(_) => CountVerdict::Possible,
        }
    }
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
    /// boundary.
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
        let known = in_range(self.baseline.0.pulse_count).and(in_range(end.pulse_count));
        let end = self.end.insert(End {
            cameras: end.cameras,
            pulses: match (pulses, known) {
                (Ok(pulses), _) => PulseTotal::Exactly(pulses),
                (_, Ok(count)) => PulseTotal::Wrapped(
                    (count + PULSE_COUNT_MODULUS - self.baseline.0.pulse_count)
                        % PULSE_COUNT_MODULUS,
                ),
                (_, Err(_)) => PulseTotal::Unknown,
            },
        });
        let pulses = match pulses {
            Ok(pulses) => pulses,
            Err(error) => return AuditDecision::Inconclusive(Inconclusive::PulseCount(error)),
        };
        let start = &self.baseline.0.cameras;
        let received: Option<Vec<u64>> = (start.len() == end.cameras.len())
            .then(|| {
                let pairs = start.iter().zip(&end.cameras);
                pairs
                    .map(|(start, end)| end.received.checked_sub(start.received))
                    .collect()
            })
            .flatten();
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
        let start = &self.baseline.0.cameras;
        let Some(end) = &self.end else {
            return CountVerdict::Possible;
        };
        // `None` if a count went back, which says nothing about the pulses.
        let received: Vec<Option<u64>> = start
            .iter()
            .zip(&end.cameras)
            .map(|(start, end)| end.received.checked_sub(start.received))
            .collect();
        // An observed frame was taken from the driver between the readings, so one of
        // them is wrong. Frames that the driver lost are in neither number.
        if received
            .iter()
            .zip(observed)
            .any(|(received, &observed)| received.unwrap_or(0) < observed)
        {
            return CountVerdict::Impossible;
        }
        if start.len() != end.cameras.len() {
            return CountVerdict::Possible;
        }
        let explained = fault.map_or(&[][..], |fault| &fault.missing);
        // The pulses that every camera allows.
        let (mut least, mut most) = (0, None);
        for (camera, received) in received.into_iter().enumerate() {
            let Some(received) = received else {
                continue;
            };
            let missing = explained.iter().find(|missing| missing.camera == camera);
            let (at_least, at_most) =
                missing.map_or((0, Some(0)), |missing| (missing.at_least, missing.at_most));
            least = least.max(received.saturating_add(at_least));
            if let Some(at_most) = if must_agree { Some(0) } else { at_most } {
                let allowed = received.saturating_add(at_most);
                most = Some(most.map_or(allowed, |most: u64| most.min(allowed)));
            }
        }
        end.pulses.compare(least, most)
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
            Err(Unsettled::CountsChanged)
        );
        let mut busy = first.clone();
        busy.cameras[1].queued = 1;
        assert_eq!(
            QuietBoundary::settled(&busy, first.clone()),
            Err(Unsettled::FramesQueued { camera: 1 })
        );
        assert!(QuietBoundary::settled(&first, first.clone()).is_ok());
    }

    #[test]
    fn a_stop_without_comparable_counts_is_inconclusive() {
        let begin = || PulseAudit::begin(rate(200.0), quiet(100, &[50, 50]));
        assert_eq!(
            begin().finish(Err(Unsettled::CountsChanged), SECOND),
            AuditDecision::Inconclusive(Inconclusive::Unsettled(Unsettled::CountsChanged))
        );
        for received in [&[10, 250][..], &[250]] {
            assert_eq!(
                begin().finish(Ok(quiet(300, received)), SECOND),
                AuditDecision::Inconclusive(Inconclusive::FramesNotComparable)
            );
        }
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

    #[test]
    fn counts_that_cannot_be_compared_hide_no_contradiction_of_the_others() {
        let verdict = |start: &[u64], end: (u64, &[u64]), observed: &[u64]| {
            let mut audit = PulseAudit::begin(rate(200.0), quiet(9, start));
            let _ = audit.finish(Ok(quiet(end.0, end.1)), SECOND);
            audit.compare_frames(observed, None, false)
        };
        // Another number of cameras, and fewer frames than were observed.
        assert_eq!(
            verdict(&[0, 0], (39, &[10, 30, 30]), &[30, 30]),
            CountVerdict::Impossible
        );
        assert_eq!(
            verdict(&[0, 0], (39, &[30, 30, 30]), &[30, 30]),
            CountVerdict::Possible
        );
        // The count of one camera went back. The other one misses a frame or not.
        assert_eq!(
            verdict(&[5, 0], (39, &[4, 29]), &[0, 29]),
            CountVerdict::MoreMissing
        );
        assert_eq!(
            verdict(&[0, 5], (39, &[29, 4]), &[29, 0]),
            CountVerdict::MoreMissing
        );
        assert_eq!(
            verdict(&[5, 0], (39, &[4, 30]), &[0, 30]),
            CountVerdict::Possible
        );
        // The number of pulses is no value of the counter.
        assert_eq!(
            verdict(&[0, 0], (70_000, &[30, 29]), &[29, 29]),
            CountVerdict::MoreMissing
        );
        assert_eq!(
            verdict(&[0, 0], (70_000, &[30, 30]), &[29, 29]),
            CountVerdict::Possible
        );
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
            Err(Unsettled::NoCameras)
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
            run(Err(Unsettled::FramesQueued { camera: 1 })),
            "Frame Triggers and frames could not be compared: frames of camera 2 are still queued"
        );
        assert_eq!(
            run(Ok(quiet(0, &[0, 0]))),
            "Frame Triggers and frames could not be compared: \
             no Frame Trigger was generated, so there is nothing to audit"
        );
    }
}
