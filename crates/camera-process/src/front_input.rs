use std::{thread, time::Duration};

use cam_recorder_camera_protocol::{FromCameras, InputSample, MonotonicNanos};

use crate::{Cameras, outbox::Outbox};

const READ_INTERVAL: Duration = Duration::from_micros(100);
/// While the level stays the same.
const REPORT_INTERVAL: Duration = Duration::from_millis(1);
/// A pause that is longer is reported, because a pulse can have been missed.
const LONGEST_PAUSE: Duration = Duration::from_millis(2);

/// Reads the front input until `stopped`, and reports the first and the last
/// sample of every level.
pub fn watch(cameras: &impl Cameras, stopped: impl Fn() -> bool, out: &Outbox) {
    let mut thinning = Thinning::default();
    while !stopped() {
        let at = MonotonicNanos::now();
        match cameras.front_input() {
            Ok(high) => thinning.add(InputSample { at, high }, |message| out.send(message)),
            Err(error) => {
                thinning.finish(|message| out.send(message));
                return out.send(FromCameras::InputFailed(error));
            }
        }
        thread::sleep(READ_INTERVAL);
    }
    thinning.finish(|message| out.send(message));
}

#[derive(Debug, Default)]
struct Thinning {
    last: Option<InputSample>,
    reported: Option<InputSample>,
}

impl Thinning {
    fn add(&mut self, sample: InputSample, mut report: impl FnMut(FromCameras)) {
        if let Some(last) = self.last {
            if last.high != sample.high {
                self.finish(&mut report);
            }
            if sample.at.since(last.at) > LONGEST_PAUSE {
                report(FromCameras::InputPaused {
                    from: last.at,
                    to: sample.at,
                });
            }
        }
        let due = self.reported.is_none_or(|reported| {
            reported.high != sample.high || sample.at.since(reported.at) >= REPORT_INTERVAL
        });
        if due {
            report(FromCameras::Input(sample));
            self.reported = Some(sample);
        }
        self.last = Some(sample);
    }

    /// Reports the last sample if it was left out.
    fn finish(&mut self, mut report: impl FnMut(FromCameras)) {
        if let Some(last) = self.last
            && self.reported != self.last
        {
            report(FromCameras::Input(last));
            self.reported = Some(last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Times in microseconds with levels, and pauses as start and end.
    #[derive(Debug, PartialEq)]
    enum Report {
        Sample(u64, u8),
        Pause(u64, u64),
    }
    use Report::{Pause, Sample};

    fn reports(samples: &[(u64, u8)]) -> Vec<Report> {
        let mut reports = Vec::new();
        let mut report = |message| {
            reports.push(match message {
                FromCameras::Input(sample) => Sample(sample.at.0 / 1000, sample.high.into()),
                FromCameras::InputPaused { from, to } => Pause(from.0 / 1000, to.0 / 1000),
                other => panic!("unexpected {other:?}"),
            });
        };
        let mut thinning = Thinning::default();
        for &(at, level) in samples {
            let sample = InputSample {
                at: MonotonicNanos(at * 1000),
                high: level == 1,
            };
            thinning.add(sample, &mut report);
        }
        thinning.finish(&mut report);
        reports
    }

    #[test]
    fn the_first_and_last_sample_of_every_level_are_reported() {
        let samples = [(0, 0), (150, 0), (300, 0), (450, 1), (600, 1), (750, 0)];
        assert_eq!(
            reports(&samples),
            [
                Sample(0, 0),
                Sample(300, 0),
                Sample(450, 1),
                Sample(600, 1),
                Sample(750, 0)
            ]
        );
    }

    #[test]
    fn a_steady_level_is_reported_about_every_millisecond() {
        let samples: Vec<_> = (0..20).map(|index| (index * 150, 1)).collect();
        assert_eq!(
            reports(&samples),
            [
                Sample(0, 1),
                Sample(1050, 1),
                Sample(2100, 1),
                Sample(2850, 1)
            ]
        );
    }

    #[test]
    fn a_long_pause_is_reported_between_its_samples() {
        let samples = [(0, 0), (150, 0), (5150, 0), (9000, 1)];
        assert_eq!(
            reports(&samples),
            [
                Sample(0, 0),
                Pause(150, 5150),
                Sample(5150, 0),
                Pause(5150, 9000),
                Sample(9000, 1)
            ]
        );
    }
}
