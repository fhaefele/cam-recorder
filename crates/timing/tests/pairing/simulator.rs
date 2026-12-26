//! A camera group that answers pulses, for tests of the pairing monitor.

use std::{
    collections::{BTreeSet, VecDeque},
    ops::Deref,
    time::{Duration, Instant},
};

use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CameraTiming, Delivery, FrameRate, GroupStatus,
    PairingFault, PulseReading, PulseRun, QuietBoundary, Unsettled,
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
    /// By how much all frames end sooner than exposure and readout allow.
    pub early_ns: u64,
    pub host: Host,
}

/// What the program does and when, on the clock of the frame grabber.
#[derive(Clone, Debug, Default)]
pub struct Host {
    /// By how much the clock of the host is faster.
    pub fast_ppm: i64,
    /// Time from the last transfer of a group until the program has its frames, one
    /// after the other and then from the start again.
    pub latencies_ns: Vec<i64>,
    /// In the order in which they are taken. `None` reads just before every pulse.
    pub readings: Option<Vec<Reading>>,
}

/// Times in ns since the first pulse.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    pub began: i64,
    pub counted: i64,
    pub ended: i64,
    /// When the program passes it on.
    pub passed: i64,
}

impl Reading {
    pub const fn at(ns: i64) -> Self {
        Self {
            began: ns,
            counted: ns,
            ended: ns,
            passed: ns,
        }
    }
}

/// A run with the readings that the program takes meanwhile.
pub struct Run {
    run: PulseRun,
    fast_ppm: i64,
    /// The host clock at the first pulse.
    first_pulse: Instant,
    latencies_ns: Vec<i64>,
    /// With the raw pulse count.
    readings: VecDeque<(Reading, u64)>,
    now: i64,
}

impl Deref for Run {
    type Target = PulseRun;

    fn deref(&self) -> &PulseRun {
        &self.run
    }
}

impl Run {
    pub fn observe(
        &mut self,
        deliveries: &[Option<Delivery>],
    ) -> Result<GroupStatus, PairingFault> {
        let ends = deliveries.iter().filter_map(|frame| (*frame)?.timestamp_ns);
        let ends = ends.map(|end| end.saturating_sub(FIRST_PULSE_NS) as i64);
        let group = self.run.pairing().received_groups() as usize;
        let latency = self
            .latencies_ns
            .get(group % self.latencies_ns.len().max(1));
        self.now = ends.fold(self.now, i64::max) + latency.copied().unwrap_or(0);
        self.pass_readings();
        self.run.observe(deliveries, self.host_time(self.now))
    }

    pub fn stop(&mut self, end: Result<QuietBoundary, Unsettled>) {
        self.now += 1_000_000_000;
        self.pass_readings();
        let _ = self.run.stop(end, self.host_time(self.now));
    }

    fn pass_readings(&mut self) {
        while let Some((reading, pulse_count)) = self
            .readings
            .pop_front_if(|(reading, _)| reading.passed <= self.now)
        {
            let reading = PulseReading {
                pulse_count,
                began: self.host_time(reading.began),
                ended: self.host_time(reading.ended),
            };
            self.run.read_pulses(reading).unwrap();
        }
    }

    fn host_time(&self, ns: i64) -> Instant {
        let ns = i128::from(ns) * i128::from(1_000_000 + self.fast_ppm);
        let ns = ns.div_euclid(1_000_000) as i64;
        let distance = Duration::from_nanos(ns.unsigned_abs());
        if ns < 0 {
            self.first_pulse - distance
        } else {
            self.first_pulse + distance
        }
    }
}

impl Rig {
    pub fn at(rate_hz: f64, cameras: Vec<Camera>) -> Self {
        Self {
            rate_hz,
            slow_ppm: 0.0,
            cameras,
            early_ns: 0,
            host: Host::default(),
        }
    }

    pub fn rate(&self) -> FrameRate {
        FrameRate::from_hz(self.rate_hz).unwrap()
    }

    pub fn begin(&self) -> Run {
        let timings: Vec<_> = self.cameras.iter().map(Camera::timing).collect();
        let nothing = vec![0; self.cameras.len()];
        let pulses: Vec<i64> = self.pulses_ns().collect();
        let readings = self.host.readings.clone().unwrap_or_else(|| {
            let mut pulses: Vec<_> = pulses.iter().map(|ns| Reading::at(ns - 1000)).collect();
            pulses.extend(pulses.last().map(|last| Reading::at(last.began + 2000)));
            pulses
        });
        let count = |reading: &Reading| pulses.partition_point(|&pulse| pulse <= reading.counted);
        let first_pulse = Instant::now() + Duration::from_secs(1);
        let before = first_pulse - Duration::from_millis(1);
        Run {
            run: PulseRun::begin(self.rate(), &timings, boundary(0, &nothing), before).unwrap(),
            fast_ppm: self.host.fast_ppm,
            first_pulse,
            latencies_ns: self.host.latencies_ns.clone(),
            readings: readings
                .iter()
                .map(|reading| (*reading, raw(count(reading))))
                .collect(),
            now: 0,
        }
    }

    /// Times of all pulses since the first one, rounded down.
    pub fn pulses_ns(&self) -> impl Iterator<Item = i64> {
        // The generator is off by a part of its rate, not of its period.
        let real_hz = self.rate_hz * (1.0 - self.slow_ppm / 1e6);
        let period_fs = (1e15 / real_hz) as i128;
        let pulses = self.cameras[0].deviations.len();
        (0..pulses).map(move |pulse| (pulse as i128 * period_fs / 1_000_000) as i64)
    }

    /// Rounded down, so a frame comes up to 1 ns earlier than its deviation says.
    fn transfer_ns(&self, camera: &Camera, pulse: usize) -> u64 {
        let real_hz = self.rate_hz * (1.0 - self.slow_ppm / 1e6);
        let pulse_ns = pulse as i128 * (1e15 / real_hz) as i128 / 1_000_000;
        // The settings are rounded to 1 ns as well.
        let frame_ns = ((camera.exposure_us + camera.readout_us) * 1000.0).round() as i128;
        (i128::from(FIRST_PULSE_NS) + pulse_ns + frame_ns + i128::from(camera.deviations[pulse]))
            .try_into()
            .unwrap()
    }

    /// A constant part of all transfers, so that no frame ends before exposure and
    /// readout although it may come earlier than expected.
    fn link_ns(&self) -> u64 {
        let deviations = self.cameras.iter().flat_map(|camera| &camera.deviations);
        deviations.min().map_or(0, |least| (-least).max(0) as u64)
    }

    /// Groups as a receiver sees them: the next frame of every camera, with
    /// numbers that hide the skipped pulses.
    pub fn groups(&self) -> Vec<Vec<Option<Delivery>>> {
        let answered: Vec<_> = self.cameras.iter().map(Camera::answered).collect();
        let link_ns = self.link_ns();
        let count = answered.iter().map(Vec::len).min().unwrap_or(0);
        (0..count)
            .map(|group| {
                let frames = self.cameras.iter().zip(&answered);
                frames
                    .map(|(camera, answered)| {
                        Some(Delivery {
                            number: group as u64 + 1,
                            timestamp_ns: Some(
                                self.transfer_ns(camera, answered[group]) + link_ns - self.early_ns,
                            ),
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
    pub fn stop(&self, run: &mut Run) {
        let received: Vec<_> = self.cameras.iter().map(|c| c.answered().len()).collect();
        self.stop_with(run, &received);
    }

    /// The same if this many frames were received.
    pub fn stop_with(&self, run: &mut Run, received: &[usize]) {
        let pulses = self.cameras[0].deviations.len();
        run.stop(Ok(boundary(pulses, received)));
    }
}

/// Raw value of a counter that wraps on the way.
fn raw(pulses: usize) -> u64 {
    (65_530 + pulses as u64) % 65_536
}

fn boundary(pulses: usize, received: &[usize]) -> QuietBoundary {
    let cameras = received.iter().map(|&received| CameraDeliveries {
        received: received as u64,
        queued: 0,
    });
    let reading = BoundaryReading {
        pulse_count: raw(pulses),
        cameras: cameras.collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}
