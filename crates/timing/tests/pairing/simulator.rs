//! A camera group that answers pulses, for tests of the pairing monitor.

use std::{collections::BTreeSet, time::Duration};

use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CameraTiming, Delivery, FrameRate, PulseRun, QuietBoundary,
};

/// Time of the first pulse on the clock of the frame grabber.
pub const FIRST_PULSE_NS: u64 = 10_000_000_000_000;

/// Transfer end of a frame, relative to its pulse, beyond the expected time.
pub type Deviation = i64;

#[derive(Clone, Debug)]
pub struct Camera {
    pub exposure_us: f64,
    pub readout_us: f64,
    /// Pulses that this camera does not answer.
    pub skipped: BTreeSet<usize>,
    /// Deviation of each pulse in ns.
    pub deviations: Vec<Deviation>,
}

impl Camera {
    pub fn steady(pulses: usize) -> Self {
        Self {
            exposure_us: 4000.0,
            readout_us: 4680.0,
            skipped: BTreeSet::new(),
            deviations: vec![0; pulses],
        }
    }

    pub fn skipping(mut self, pulses: &[usize]) -> Self {
        self.skipped.extend(pulses);
        self
    }

    pub fn deviating(mut self, pulse: usize, ns: Deviation) -> Self {
        self.deviations[pulse] = ns;
        self
    }

    /// Delays consecutive pulses, starting with `first`.
    pub fn delayed(mut self, first: usize, delays_ns: impl IntoIterator<Item = Deviation>) -> Self {
        for (deviation, delay) in self.deviations[first..].iter_mut().zip(delays_ns) {
            *deviation = delay;
        }
        self
    }

    pub fn timing(&self) -> CameraTiming {
        CameraTiming::new(self.exposure_us, self.readout_us).unwrap()
    }

    /// Pulse behind each frame, in the order of delivery.
    pub fn answered(&self) -> Vec<usize> {
        (0..self.deviations.len())
            .filter(|pulse| !self.skipped.contains(pulse))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Rig {
    pub rate_hz: f64,
    /// By how much the rate of the generator is lower than the applied one.
    pub slow_ppm: f64,
    pub cameras: Vec<Camera>,
}

impl Rig {
    pub fn at(rate_hz: f64, cameras: Vec<Camera>) -> Self {
        Self {
            rate_hz,
            slow_ppm: 0.0,
            cameras,
        }
    }

    pub fn rate(&self) -> FrameRate {
        FrameRate::from_hz(self.rate_hz).unwrap()
    }

    pub fn begin(&self) -> PulseRun {
        let timings: Vec<_> = self.cameras.iter().map(Camera::timing).collect();
        let nothing = vec![0; self.cameras.len()];
        PulseRun::begin(self.rate(), &timings, boundary(0, &nothing)).unwrap()
    }

    /// Rounded down, so a frame comes up to 1 ns earlier than its deviation says.
    fn transfer_ns(&self, camera: &Camera, pulse: usize) -> u64 {
        // The generator is off by a part of its rate, not of its period.
        let real_hz = self.rate_hz * (1.0 - self.slow_ppm / 1e6);
        let pulse_ns = pulse as i128 * (1e15 / real_hz) as i128 / 1_000_000;
        // The settings are rounded to 1 ns as well.
        let frame_ns = ((camera.exposure_us + camera.readout_us) * 1000.0).round() as i128;
        (i128::from(FIRST_PULSE_NS) + pulse_ns + frame_ns + i128::from(camera.deviations[pulse]))
            .try_into()
            .unwrap()
    }

    /// Groups as a receiver sees them: the next frame of every camera, with
    /// numbers that hide the skipped pulses.
    pub fn groups(&self) -> Vec<Vec<Option<Delivery>>> {
        let answered: Vec<_> = self.cameras.iter().map(Camera::answered).collect();
        let count = answered.iter().map(Vec::len).min().unwrap_or(0);
        (0..count)
            .map(|group| {
                let frames = self.cameras.iter().zip(&answered);
                frames
                    .map(|(camera, answered)| {
                        Some(Delivery {
                            number: group as u64 + 1,
                            timestamp_ns: Some(self.transfer_ns(camera, answered[group])),
                        })
                    })
                    .collect()
            })
            .collect()
    }

    /// Pulse that a camera shows in a group.
    pub fn pulse(&self, camera: usize, group: usize) -> usize {
        self.cameras[camera].answered()[group]
    }

    /// Whether the frames of a group show different pulses.
    pub fn is_torn(&self, group: usize) -> bool {
        (0..self.cameras.len()).any(|camera| self.pulse(camera, group) != self.pulse(0, group))
    }

    /// Compares pulses and frames of the whole run.
    pub fn stop(&self, run: &mut PulseRun) {
        let received: Vec<_> = self.cameras.iter().map(|c| c.answered().len()).collect();
        self.stop_with(run, &received);
    }

    /// The same if this many frames were received.
    pub fn stop_with(&self, run: &mut PulseRun, received: &[usize]) {
        let pulses = self.cameras[0].deviations.len();
        let duration = Duration::from_secs_f64(pulses as f64 / self.rate_hz);
        run.stop(Ok(boundary(pulses, received)), duration);
    }
}

/// Readings of a counter that wraps on the way.
fn boundary(pulses: usize, received: &[usize]) -> QuietBoundary {
    let cameras = received.iter().map(|&received| CameraDeliveries {
        received: received as u64,
        queued: 0,
    });
    let reading = BoundaryReading {
        pulse_count: (65_530 + pulses as u64) % 65_536,
        cameras: cameras.collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}
