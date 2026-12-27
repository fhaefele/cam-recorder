use std::collections::BTreeMap;

use cam_recorder_camera_protocol::{CameraError, FrameFacts};
use cam_recorder_model::CameraName;

/// Images of each camera that are compared.
const IMAGES: usize = 3;

/// Whether the cameras answer the first pulses of a capture one by one.
///
/// A camera that is still busy with the image before ignores a pulse. Neither its
/// image numbers nor a counter of errors show that. The images come in longer intervals then,
/// and there are fewer of them than pulses.
#[derive(Debug)]
pub struct FirstPulses {
    period_ns: f64,
    transferred_ns: BTreeMap<CameraName, Vec<u64>>,
}

impl FirstPulses {
    pub fn new(cameras: impl Iterator<Item = CameraName>, frame_rate_hz: f64) -> Self {
        Self {
            period_ns: 1e9 / frame_rate_hz,
            transferred_ns: cameras.map(|camera| (camera, Vec::new())).collect(),
        }
    }

    /// An image that was lost on the way was still an answer, so the comparison
    /// begins anew after it.
    ///
    /// Late transfers can look like longer intervals. So `are_pulses_unanswered` is asked then,
    /// and if it does not confirm this, the next image decides.
    pub fn add(
        &mut self,
        camera: CameraName,
        facts: &FrameFacts,
        are_pulses_unanswered: impl FnOnce() -> bool,
    ) -> Result<(), CameraError> {
        let Some(times) = self.transferred_ns.get_mut(&camera) else {
            return Ok(());
        };
        if times.len() == IMAGES {
            return Ok(());
        }
        if facts.missing_before > 0 {
            times.clear();
        }
        times.push(facts.transferred_ns);
        if times.len() < IMAGES {
            return Ok(());
        }
        let intervals = times.windows(2);
        let periods = intervals.map(|pair| pair[1].saturating_sub(pair[0]) as f64 / self.period_ns);
        // One pulse alone can stay without an answer for another reason.
        let fewest = periods.fold(f64::INFINITY, f64::min).round();
        if fewest < 2.0 {
            return Ok(());
        }
        if !are_pulses_unanswered() {
            times.remove(0);
            return Ok(());
        }
        let answered = if fewest == 2.0 {
            "every second pulse".to_owned()
        } else {
            format!("one of {fewest} pulses")
        };
        let rate_hz = 1e9 / self.period_ns;
        Err(CameraError::failed(format_args!(
            "{camera} answers only {answered}, so it cannot deliver {rate_hz} images per second \
             with the applied settings"
        )))
    }

    /// Whether all cameras have answered one by one.
    pub fn are_confirmed(&self) -> bool {
        self.transferred_ns
            .values()
            .all(|times| times.len() == IMAGES)
    }
}

#[cfg(test)]
mod tests {
    use cam_recorder_camera_protocol::MonotonicNanos;
    use cam_recorder_model::CameraName::{Camera1, Camera2};

    use super::*;

    /// Images at 200 Hz with these transfer times in milliseconds and these numbers
    /// of lost images before them.
    fn add(
        first: &mut FirstPulses,
        camera: CameraName,
        images: &[(f64, u64)],
    ) -> Result<(), CameraError> {
        images.iter().try_for_each(|&(at_ms, missing_before)| {
            let facts = FrameFacts {
                number: 1,
                transferred_ns: 7_000_000_000 + (at_ms * 1e6) as u64,
                received: MonotonicNanos(0),
                missing_before,
                lost: 0,
            };
            first.add(camera, &facts, || true)
        })
    }

    fn at_200_hz() -> FirstPulses {
        FirstPulses::new([Camera1, Camera2].into_iter(), 200.0)
    }

    #[test]
    fn cameras_that_answer_every_pulse_are_confirmed_together() {
        let mut first = at_200_hz();
        add(&mut first, Camera1, &[(0.0, 0), (5.3, 0), (9.8, 0)]).unwrap();
        assert!(!first.are_confirmed());
        // One pulse without an answer is not a rule.
        add(&mut first, Camera2, &[(1.0, 0), (11.0, 0), (16.0, 0)]).unwrap();
        assert!(first.are_confirmed());
        // What happens later is for somebody else.
        add(&mut first, Camera2, &[(26.0, 0), (36.0, 0), (46.0, 0)]).unwrap();
    }

    #[test]
    fn a_camera_that_skips_pulses_is_named() {
        let mut first = at_200_hz();
        add(&mut first, Camera1, &[(0.0, 0), (5.0, 0), (10.0, 0)]).unwrap();
        let error = add(&mut first, Camera2, &[(0.0, 0), (10.2, 0), (19.9, 0)]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "camera2 answers only every second pulse, so it cannot deliver 200 images per \
             second with the applied settings"
        );
        let mut first = at_200_hz();
        let error = add(&mut first, Camera1, &[(0.0, 0), (15.0, 0), (30.0, 0)]).unwrap_err();
        assert!(error.to_string().contains("one of 3 pulses"), "{error}");
    }

    #[test]
    fn late_images_are_no_missing_answers() {
        let mut first = FirstPulses::new([Camera1].into_iter(), 200.0);
        for (at_ms, is_confirmed) in [(0, false), (8, false), (16, false), (18, true)] {
            let facts = FrameFacts {
                number: 1,
                transferred_ns: 7_000_000_000 + at_ms * 1_000_000,
                received: MonotonicNanos(0),
                missing_before: 0,
                lost: 0,
            };
            first.add(Camera1, &facts, || false).unwrap();
            assert_eq!(first.are_confirmed(), is_confirmed, "{at_ms}");
        }
    }

    #[test]
    fn images_that_were_lost_on_the_way_are_no_missing_answers() {
        let mut first = at_200_hz();
        let images = [(0.0, 0), (10.0, 1), (20.0, 1), (25.0, 0), (30.0, 0)];
        add(&mut first, Camera1, &images).unwrap();
        add(&mut first, Camera2, &images).unwrap();
        assert!(first.are_confirmed());
    }
}
