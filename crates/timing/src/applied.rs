use std::{fmt, ops::RangeInclusive, time::Duration};

use crate::PairingMonitor;

const LONGEST_US: f64 = 3_600_000_000.0;

/// The real rate of the generator differs from the applied one by at most one part
/// in this many, 200 ppm. Everything that follows a generator derives from this.
const RATE_TOLERANCE: i64 = 5000;

/// A setting read back from the hardware that cannot describe a capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InvalidTiming {
    pub setting: &'static str,
    pub value: f64,
}

impl fmt::Display for InvalidTiming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} cannot be {}", self.setting, self.value)
    }
}

impl std::error::Error for InvalidTiming {}

fn microseconds(setting: &'static str, value: f64) -> Result<f64, InvalidTiming> {
    if value > 0.0 && value <= LONGEST_US {
        Ok(value)
    } else {
        Err(InvalidTiming { setting, value })
    }
}

/// The rate of the pulse generator as read back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameRate {
    hz: f64,
    period_ns: i64,
}

impl FrameRate {
    pub fn from_hz(hz: f64) -> Result<Self, InvalidTiming> {
        let period_us = 1_000_000.0 / hz;
        // Timestamps have a resolution of 1 ns. A period below 1 us could not be
        // judged with it.
        if (1.0..=LONGEST_US).contains(&period_us) {
            Ok(Self {
                hz,
                period_ns: (period_us * 1000.0).round() as i64,
            })
        } else {
            Err(InvalidTiming {
                setting: "frame rate in Hz",
                value: hz,
            })
        }
    }

    pub const fn hz(self) -> f64 {
        self.hz
    }

    /// Time between two pulses, rounded to the resolution of the timestamps.
    pub const fn period_ns(self) -> i64 {
        self.period_ns
    }

    /// Most by which the real time between two pulses is longer or shorter than
    /// [`period_ns`](Self::period_ns), rounded up.
    ///
    /// A period is the reciprocal of a rate. The lowest rate, `1 - 1 / 5000` of the
    /// applied one, therefore has the period `5000 / 4999` of the applied one. That
    /// in turn is up to half a nanosecond longer than its rounded value.
    pub(crate) const fn drift_ns(self) -> i64 {
        (self.period_ns + RATE_TOLERANCE / 2) / (RATE_TOLERANCE - 1) + 1
    }

    /// How many periods this time is, rounded to whole ones. The first number is for the
    /// slowest rate that the generator may really have, the last one for the fastest.
    pub(crate) fn periods_in(self, ns: i128) -> RangeInclusive<u64> {
        let (numerator, denominator) = self.exact_period_ns();
        let nearest = |ns: i128| {
            let periods = (2 * ns * denominator + numerator).div_euclid(2 * numerator);
            u64::try_from(periods).unwrap_or(0)
        };
        let tolerance = ns.abs() / i128::from(RATE_TOLERANCE) + 1;
        nearest(ns - tolerance)..=nearest(ns + tolerance)
    }

    /// The period without any rounding, as numerator and denominator.
    ///
    /// The rate is a number of 53 bits, divided by a power of two between 2^33 and 2^64
    /// for all rates that are accepted. So products with twice the time between any two
    /// timestamps fit into 128 bits.
    const fn exact_period_ns(self) -> (i128, i128) {
        const FRACTION_BITS: u32 = f64::MANTISSA_DIGITS - 1;
        let bits = self.hz.to_bits();
        let fraction = bits & ((1 << FRACTION_BITS) - 1);
        let power = 1075 - (bits >> FRACTION_BITS);
        (
            1_000_000_000 << power,
            (fraction | 1 << FRACTION_BITS) as i128,
        )
    }
}

/// Exposure and sensor readout time of one camera as read back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraTiming {
    exposure_us: f64,
    readout_us: f64,
}

impl CameraTiming {
    pub fn new(exposure_us: f64, readout_us: f64) -> Result<Self, InvalidTiming> {
        Ok(Self {
            exposure_us: microseconds("exposure time in us", exposure_us)?,
            readout_us: microseconds("sensor readout time in us", readout_us)?,
        })
    }

    /// Time from the pulse to the end of the frame, without the constant part
    /// that all cameras share.
    pub(crate) fn frame_end_ns(self) -> i64 {
        ((self.exposure_us + self.readout_us) * 1000.0).round() as i64
    }
}

/// Where the transfer timestamps of one pulse are expected per camera.
///
/// The frame grabber stamps the end of a transfer. Cameras that receive the
/// same pulse therefore differ by the difference of exposure plus readout time.
/// Subtracting it makes equal and unequal cameras comparable by one rule, while
/// capturing as well as during playback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferOffsets {
    /// Relative to the camera whose frames end first.
    behind_first_ns: Vec<i64>,
}

impl TransferOffsets {
    pub fn new(cameras: &[CameraTiming]) -> Self {
        let ends = cameras.iter().map(|camera| camera.frame_end_ns());
        let first = ends.clone().min().unwrap_or_default();
        Self {
            // A frame ends at most two hours after its pulse.
            behind_first_ns: ends.map(|end| end - first).collect(),
        }
    }

    /// Builds the offsets from the time between pulse and end of the frame per
    /// camera, for example from a session log. A constant that all cameras share
    /// makes no difference. Offsets that do not fit into 64 bits are refused.
    pub fn from_frame_ends_ns(ends: &[i64]) -> Result<Self, InvalidTiming> {
        let first = ends.iter().min().copied().unwrap_or_default();
        let behind_first = ends.iter().map(|&end| {
            end.checked_sub(first).ok_or(InvalidTiming {
                setting: "end of a frame in ns",
                value: end as f64,
            })
        });
        Ok(Self {
            behind_first_ns: behind_first.collect::<Result<_, _>>()?,
        })
    }

    pub fn camera_count(&self) -> usize {
        self.behind_first_ns.len()
    }

    /// How much later the transfer of `camera` ends than that of `reference`.
    pub fn expected_ns(&self, camera: usize, reference: usize) -> i64 {
        self.behind_first_ns[camera] - self.behind_first_ns[reference]
    }

    /// A timestamp as the camera whose frames end first would have produced it.
    /// Values of different cameras can be compared directly.
    pub fn aligned_ns(&self, camera: usize, timestamp_ns: u64) -> i128 {
        i128::from(timestamp_ns) - i128::from(self.behind_first_ns[camera])
    }

    /// Measured minus expected offset between the frames of two cameras, each
    /// given as camera and timestamp.
    pub fn residual_ns(&self, frame: (usize, u64), reference: (usize, u64)) -> i128 {
        self.aligned_ns(frame.0, frame.1) - self.aligned_ns(reference.0, reference.1)
    }
}

/// How long to wait for the next group, or for the first one after the start of the
/// pulses. A camera that needs longer is missing.
///
/// It has to outlast every delay that the pairing tolerates. The frames of a camera
/// arrive in order, and the last late one arrives before a frame on time, so a late
/// frame lags by less than [`longest_delay`](PairingMonitor::longest_delay) periods
/// and the jitter. To these come the period up to the next pulse, half a period for
/// jitter, exposure and readout of the slowest camera and 25 ms for scheduling.
///
/// With 4 ms exposure and 4.68 ms readout that is 5534 ms at 1 Hz, 584 ms at 10 Hz,
/// 144 ms at 50 Hz, 129 ms at 100 Hz and 122 ms at 200 Hz.
///
/// It follows from the applied settings only. A rate measured while frames are
/// late must not extend it.
pub fn capture_deadline(rate: FrameRate, cameras: &[CameraTiming]) -> Duration {
    let periods = PairingMonitor::longest_delay(rate) as f64 + 1.5;
    let frame_us = cameras
        .iter()
        .map(|camera| camera.exposure_us + camera.readout_us)
        .fold(0.0, f64::max);
    let milliseconds = periods * 1000.0 / rate.hz + frame_us / 1000.0 + 25.0;
    Duration::from_millis(milliseconds.ceil() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(exposure_us: f64, readout_us: f64) -> CameraTiming {
        CameraTiming::new(exposure_us, readout_us).unwrap()
    }

    #[test]
    fn offsets_reproduce_the_differences_measured_between_two_cameras() {
        // Exposure and readout of both cameras, then the measured median in us.
        let cases = [
            ((4000.0, 4680.0), (4000.0, 4680.0), 0.6),
            ((4000.0, 4680.0), (4000.0, 2611.0), -2069.3),
            ((4000.0, 4680.0), (4000.0, 1577.0), -3105.0),
            ((4000.0, 1577.0), (4000.0, 4680.0), 3105.1),
            ((4000.0, 4680.0), (4000.0, 4309.0), -355.4),
            ((4000.0, 4680.0), (1000.0, 4680.0), -3000.2),
        ];
        for (a, b, measured_us) in cases {
            let offsets = TransferOffsets::new(&[camera(a.0, a.1), camera(b.0, b.1)]);
            let expected_us = offsets.expected_ns(1, 0) as f64 / 1000.0;
            assert!((expected_us - measured_us).abs() < 20.0, "{a:?} {b:?}");
        }
    }

    #[test]
    fn residual_is_what_the_settings_do_not_explain() {
        let offsets = TransferOffsets::new(&[camera(3000.0, 4680.0), camera(1000.0, 2611.0)]);
        let (first, second) = ((0, 14_069_250), (1, 10_000_000));
        assert_eq!(offsets.expected_ns(0, 1), 4_069_000);
        assert_eq!(offsets.residual_ns(first, second), 250);
        assert_eq!(offsets.residual_ns(second, first), -250);
    }

    #[test]
    fn offsets_can_be_built_from_plain_numbers() {
        assert_eq!(
            TransferOffsets::from_frame_ends_ns(&[9_680_000, 5_611_000]),
            Ok(TransferOffsets::new(&[
                camera(5000.0, 4680.0),
                camera(3000.0, 2611.0)
            ]))
        );
        assert!(TransferOffsets::from_frame_ends_ns(&[i64::MAX, 0]).is_ok());
        assert!(TransferOffsets::from_frame_ends_ns(&[-1, i64::MAX]).is_err());
    }

    #[test]
    fn deadline_follows_the_longest_delay_and_the_slowest_camera() {
        let deadline = |hz, exposures: &[f64]| {
            let cameras: Vec<_> = exposures.iter().map(|&e| camera(e, 4680.0)).collect();
            capture_deadline(FrameRate::from_hz(hz).unwrap(), &cameras).as_millis()
        };
        for (hz, expected) in [
            (1.0, 5534),
            (10.0, 584),
            (50.0, 144),
            (100.0, 129),
            (200.0, 122),
        ] {
            assert_eq!(deadline(hz, &[4000.0]), expected, "{hz} Hz");
        }
        assert_eq!(deadline(200.0, &[500.0, 9000.0, 1000.0]), 127);
        assert_eq!(deadline(200.0, &[2820.0]), 120);
        assert_eq!(deadline(200.0, &[2820.5]), 121);
    }

    #[test]
    fn the_drift_covers_every_rate_within_the_tolerance() {
        for hz in [
            1e6,
            700.0,
            333.333,
            200.0,
            187.500_02,
            10.0,
            1.0,
            1.0 / 3600.0,
        ] {
            let rate = FrameRate::from_hz(hz).unwrap();
            let period = rate.period_ns() as f64;
            let slowest = 1e9 / (hz * (1.0 - 200e-6)) - period;
            let fastest = period - 1e9 / (hz * (1.0 + 200e-6));
            let drift = rate.drift_ns() as f64;
            assert!(drift >= slowest.max(fastest), "{hz} Hz");
            assert!(drift < slowest + 2.0, "{hz} Hz");
        }
    }

    #[test]
    fn long_times_are_counted_with_the_exact_rate() {
        for hz in [250_030.0, 700.0, 333.333, 1.0, 1.0 / 3600.0, 1e6] {
            let rate = FrameRate::from_hz(hz).unwrap();
            // The rounded period is up to half a ns off, which adds up over a day.
            let pulses = (86_400.0 * hz) as u64;
            for (real_hz, is_least) in [
                (hz, None),
                (hz * 0.9998, Some(true)),
                (hz * 1.0002, Some(false)),
            ] {
                let ns = (pulses as f64 / real_hz * 1e9).round() as i128;
                let periods = rate.periods_in(ns);
                assert!(periods.contains(&pulses), "{hz} Hz");
                match is_least {
                    None => assert!(periods.end() - periods.start() <= pulses / 2500 + 2),
                    Some(true) => assert!(pulses - periods.start() <= 1, "{hz} Hz"),
                    Some(false) => assert!(periods.end() - pulses <= 1, "{hz} Hz"),
                }
            }
        }
        let rate = FrameRate::from_hz(200.0).unwrap();
        assert_eq!(rate.periods_in(-3 * 5_000_000), 0..=0);
        assert_eq!(rate.periods_in(7_400_000), 1..=1);
        // The longest time between two timestamps.
        let fastest = FrameRate::from_hz(1e6).unwrap();
        assert!(
            fastest
                .periods_in(u64::MAX.into())
                .contains(&(u64::MAX / 1000))
        );
    }

    #[test]
    fn unusable_settings_are_refused() {
        for hz in [0.0, -200.0, f64::NAN, f64::INFINITY, 1e-9, 1e9] {
            assert!(FrameRate::from_hz(hz).is_err(), "{hz}");
        }
        for us in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(CameraTiming::new(us, 4680.0).is_err(), "{us}");
            assert!(CameraTiming::new(4000.0, us).is_err(), "{us}");
        }
    }
}
