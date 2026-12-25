use std::{fmt, time::Duration};

use crate::FrameRate;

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
    /// Raw pulse count of the camera that owns the generator.
    pub pulse_count: u64,
    pub cameras: Vec<CameraDeliveries>,
}

/// Frames may still be on their way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsettled {
    FramesQueued { camera: usize },
    CountsChanged,
}

impl fmt::Display for Unsettled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FramesQueued { camera } => {
                write!(f, "frames of camera {} are still queued", camera + 1)
            }
            Self::CountsChanged => f.write_str("pulse or frame counts still change"),
        }
    }
}

impl std::error::Error for Unsettled {}

/// A moment at which every generated pulse has been answered or never will be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuietBoundary(BoundaryReading);

impl QuietBoundary {
    /// Accepts two equal readings with empty queues. The caller stops the pulses
    /// first and leaves enough time between the readings for exposure, readout
    /// and transfer of a frame.
    pub fn settled(earlier: &BoundaryReading, later: BoundaryReading) -> Result<Self, Unsettled> {
        let queued = |reading: &BoundaryReading| reading.cameras.iter().position(|c| c.queued > 0);
        if let Some(camera) = queued(&later).or_else(|| queued(earlier)) {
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
}

/// Result of comparing generated pulses with received frames.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum AuditDecision {
    /// Every camera delivered exactly one frame per pulse, so all groups since
    /// the baseline are paired correctly.
    Agreed { pulses: u64 },
    /// Nothing captured since the baseline may be published as valid.
    Mismatch {
        pulses: u64,
        cameras: Vec<FrameMismatch>,
    },
    /// Proves nothing in either direction.
    Inconclusive(Inconclusive),
}

/// Counts generated pulses between two quiet boundaries.
///
/// The generator keeps its count when the driver is opened again, so only the
/// difference to a baseline has a meaning. After an audit the final boundary is
/// the baseline of the next one.
#[derive(Debug)]
pub struct PulseAudit {
    baseline: QuietBoundary,
    pulses: PulseCounter,
}

impl PulseAudit {
    pub fn begin(rate: FrameRate, baseline: QuietBoundary) -> Self {
        Self {
            pulses: PulseCounter::new(rate, baseline.0.pulse_count),
            baseline,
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
        mut self,
        end: Result<&QuietBoundary, Unsettled>,
        elapsed: Duration,
    ) -> AuditDecision {
        let end = match end {
            Ok(QuietBoundary(end)) => end,
            Err(reason) => return AuditDecision::Inconclusive(Inconclusive::Unsettled(reason)),
        };
        let pulses = match self.pulses.advance(end.pulse_count, elapsed) {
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
        let cameras: Vec<FrameMismatch> = received
            .into_iter()
            .enumerate()
            .filter(|&(_, received)| received != pulses)
            .map(|(camera, received)| FrameMismatch { camera, received })
            .collect();
        if cameras.is_empty() {
            AuditDecision::Agreed { pulses }
        } else {
            AuditDecision::Mismatch { pulses, cameras }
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
            audit.finish(Ok(&quiet(31_749, &[1017, 1039, 1000])), SECOND),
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
        let audit = PulseAudit::begin(rate(700.0), quiet(37_475, &[0, 0]));
        assert_eq!(
            audit.finish(Ok(&quiet(1940, &[30_001, 30_001])), Duration::from_secs(43)),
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
            audit.finish(Ok(&quiet(end, &[120_005])), SECOND),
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
            audit.finish(Ok(&quiet(33_000, &[33_000])), SECOND),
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
                begin().finish(Ok(&quiet(300, received)), SECOND),
                AuditDecision::Inconclusive(Inconclusive::FramesNotComparable)
            );
        }
    }
}
