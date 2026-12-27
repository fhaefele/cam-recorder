use std::{thread, time::Duration};

use cam_recorder_camera_protocol::{FromCameras, InputSample, MonotonicNanos};

use crate::Cameras;

const READ_INTERVAL: Duration = Duration::from_micros(100);
/// While the level stays the same.
const REPORT_INTERVAL: Duration = Duration::from_millis(1);
/// From this length on a pause between two readings is reported, because a signal can have been
/// missed. In every session the system holds up this thread for some milliseconds now and then,
/// which would only hide the pauses that matter. So a signal that is shorter than this can be
/// missed, and nobody is told.
const REPORTED_PAUSE: Duration = Duration::from_millis(10);

/// Reads the front input until `stopped`, and reports the first and the last
/// sample of every level.
pub fn watch(
    cameras: &impl Cameras,
    capture: u64,
    stopped: impl Fn() -> bool,
    mut report: impl FnMut(FromCameras),
) {
    let mut thinning = Thinning {
        capture,
        ..Thinning::default()
    };
    while !stopped() {
        let began = MonotonicNanos::now();
        match cameras.front_input() {
            Ok(high) => {
                let reading = Reading {
                    began,
                    ended: MonotonicNanos::now(),
                    high,
                };
                thinning.add(reading, &mut report);
            }
            Err(error) => {
                thinning.finish(&mut report);
                return report(FromCameras::InputFailed(capture, error));
            }
        }
        thread::sleep(READ_INTERVAL);
    }
    thinning.finish(report);
}

/// The input had this level at some moment between the two times, which can be far
/// apart if the reading was slow.
#[derive(Clone, Copy, Debug)]
struct Reading {
    began: MonotonicNanos,
    ended: MonotonicNanos,
    high: bool,
}

impl Reading {
    /// Takes the time that makes no level longer than it was seen: a new one counts
    /// from the end of its first reading, and lasts until the last one began.
    fn after(self, last: Option<InputSample>) -> InputSample {
        let is_new = last.is_none_or(|last| last.high != self.high);
        InputSample {
            at: if is_new { self.ended } else { self.began },
            high: self.high,
        }
    }
}

/// Leaves out what says nothing new, and sends the rest at most once in each
/// interval. An input that changes with every reading fills the messages, but it
/// does not add any.
#[derive(Debug, Default)]
struct Thinning {
    capture: u64,
    last: Option<InputSample>,
    /// The latest sample that was not left out.
    kept: Option<InputSample>,
    /// Kept, but not sent yet.
    batch: Vec<InputSample>,
    sent_at: Option<MonotonicNanos>,
}

impl Thinning {
    fn add(&mut self, reading: Reading, mut report: impl FnMut(FromCameras)) {
        let sample = reading.after(self.last);
        if let Some(last) = self.last {
            if last.high != sample.high {
                self.keep_last();
            }
            if sample.at.since(last.at) >= REPORTED_PAUSE {
                self.finish(&mut report);
                report(FromCameras::InputPaused {
                    capture: self.capture,
                    from: last.at,
                    to: sample.at,
                });
            }
        }
        self.last = Some(sample);
        let is_over = |at: MonotonicNanos| sample.at.since(at) >= REPORT_INTERVAL;
        if self
            .kept
            .is_none_or(|kept| kept.high != sample.high || is_over(kept.at))
        {
            self.keep_last();
        }
        if self.sent_at.is_none_or(is_over) {
            self.send(sample.at, report);
        }
    }

    fn keep_last(&mut self) {
        if self.kept != self.last {
            self.batch.extend(self.last);
            self.kept = self.last;
        }
    }

    fn send(&mut self, now: MonotonicNanos, mut report: impl FnMut(FromCameras)) {
        if !self.batch.is_empty() {
            report(FromCameras::Input(
                self.capture,
                std::mem::take(&mut self.batch),
            ));
            self.sent_at = Some(now);
        }
    }

    /// Reports everything up to the last sample.
    fn finish(&mut self, report: impl FnMut(FromCameras)) {
        self.keep_last();
        if let Some(last) = self.last {
            self.send(last.at, report);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Times in microseconds with levels, and pauses as start and end.
    #[derive(Debug, PartialEq)]
    enum Report {
        Samples(Vec<(u64, u8)>),
        Pause(u64, u64),
    }
    use Report::{Pause, Samples};

    fn reports(samples: &[(u64, u8)]) -> Vec<Report> {
        let readings = samples.iter().map(|&(at, level)| (at, at, level));
        reports_of_readings(readings)
    }

    /// The readings with the times when they began and ended.
    fn reports_of_readings(readings: impl IntoIterator<Item = (u64, u64, u8)>) -> Vec<Report> {
        let mut reports = Vec::new();
        let mut report = |message| {
            reports.push(match message {
                FromCameras::Input(_, samples) => {
                    let samples = samples.iter();
                    let samples = samples.map(|sample| (sample.at.0 / 1000, sample.high.into()));
                    Samples(samples.collect())
                }
                FromCameras::InputPaused { from, to, .. } => Pause(from.0 / 1000, to.0 / 1000),
                other => panic!("unexpected {other:?}"),
            });
        };
        let mut thinning = Thinning::default();
        for (began, ended, level) in readings {
            let reading = Reading {
                began: MonotonicNanos(began * 1000),
                ended: MonotonicNanos(ended * 1000),
                high: level == 1,
            };
            thinning.add(reading, &mut report);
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
                Samples(vec![(0, 0)]),
                Samples(vec![(300, 0), (450, 1), (600, 1), (750, 0)]),
            ]
        );
    }

    /// Otherwise a slow reading makes a disturbance long enough for a request, or gives
    /// an edge a time before it.
    #[test]
    fn a_slow_reading_does_not_make_a_level_longer() {
        let readings = [(0, 10, 0), (100, 900, 1), (1000, 1800, 1), (1900, 1910, 0)];
        assert_eq!(
            reports_of_readings(readings),
            [
                Samples(vec![(10, 0)]),
                Samples(vec![(900, 1), (1000, 1), (1910, 0)]),
            ]
        );
    }

    #[test]
    fn a_reading_that_takes_too_long_is_a_pause() {
        let same = [(0, 10, 0), (100, 11_000, 0), (11_100, 11_110, 0)];
        assert!(reports_of_readings(same).contains(&Pause(100, 11_100)));
        let new = [(0, 10, 0), (100, 11_000, 1)];
        assert!(reports_of_readings(new).contains(&Pause(10, 11_000)));
    }

    #[test]
    fn a_steady_level_is_reported_about_every_millisecond() {
        let samples: Vec<_> = (0..20).map(|index| (index * 150, 1)).collect();
        assert_eq!(
            reports(&samples),
            [0, 1050, 2100, 2850].map(|at| Samples(vec![(at, 1)]))
        );
    }

    #[test]
    fn an_input_that_always_changes_keeps_every_edge_in_few_messages() {
        let samples: Vec<_> = (0..500)
            .map(|index| (index * 200, (index % 2) as u8))
            .collect();
        let reports = reports(&samples);
        assert!(reports.len() <= 101, "{}", reports.len());
        let reported = reports.into_iter().flat_map(|report| match report {
            Samples(samples) => samples,
            Pause(..) => panic!("there was no pause"),
        });
        assert_eq!(reported.collect::<Vec<_>>(), samples);
    }

    #[test]
    fn a_pause_of_10_ms_is_reported_between_its_samples_and_a_shorter_one_is_not() {
        let samples = [(0, 0), (150, 0), (10_150, 0), (20_149, 1)];
        assert_eq!(
            reports(&samples),
            [
                Samples(vec![(0, 0)]),
                Samples(vec![(150, 0)]),
                Pause(150, 10_150),
                Samples(vec![(10_150, 0)]),
                Samples(vec![(20_149, 1)])
            ]
        );
    }
}
