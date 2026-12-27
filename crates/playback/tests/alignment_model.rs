//! Cameras that answer pulses, with everything that can go wrong within the
//! limits of the alignment. The pulse of every image is known here.

use cam_recorder_playback::alignment::{Alignment, CameraFrames, Cell, Frame, align};
use proptest::prelude::*;
use std::fmt;

/// A pulse as one camera sees it.
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// Transferred this many ns after the pulse, beyond the expected time.
    Frame(i64),
    /// Arrived with a time, but without a usable image.
    Failed(i64),
    Skipped,
}

#[derive(Clone)]
struct Model {
    rate_hz: f64,
    /// How much slower the pulses are than configured.
    slow_ppm: f64,
    /// The first frame of each camera in the recording, and its answers.
    cameras: Vec<(usize, Vec<Answer>)>,
    frames: usize,
    trigger: usize,
}

struct Recorded {
    cameras: Vec<CameraFrames>,
    /// The pulse of every frame.
    pulses: Vec<Vec<usize>>,
}

/// Short enough to read: the pulses of the recorded frames and how late they were,
/// in periods.
impl fmt::Debug for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} Hz, {} ppm slow", self.rate_hz, self.slow_ppm)?;
        let period_ns = 1e9 / self.rate_hz;
        for ((start, answers), pulses) in self.cameras.iter().zip(self.record().pulses) {
            write!(f, "\n  from frame {start}:")?;
            for pulse in pulses {
                match answers[pulse] {
                    Answer::Frame(late) => write!(f, " {pulse}{:+.3}", late as f64 / period_ns)?,
                    Answer::Failed(late) => write!(f, " {pulse}x{:+.3}", late as f64 / period_ns)?,
                    Answer::Skipped => {}
                }
            }
        }
        Ok(())
    }
}

impl Model {
    fn record(&self) -> Recorded {
        let period_ns = 1e9 / self.rate_hz * (1.0 + self.slow_ppm / 1e6);
        let mut recorded = Recorded {
            cameras: Vec::new(),
            pulses: Vec::new(),
        };
        for (camera, (start, answers)) in self.cameras.iter().enumerate() {
            let answered = answers.iter().enumerate().filter_map(|(pulse, answer)| {
                let (late_ns, stored) = match *answer {
                    Answer::Frame(late_ns) => (late_ns, true),
                    Answer::Failed(late_ns) => (late_ns, false),
                    Answer::Skipped => return None,
                };
                let time_ns = 5_000_000_000 + (pulse as f64 * period_ns).round() as i64 + late_ns;
                Some((pulse, time_ns, stored))
            });
            let mut previous_ns = 0;
            let (mut frames, mut pulses, mut images) = (Vec::new(), Vec::new(), 0..);
            for (number, (pulse, time_ns, stored)) in answered.enumerate() {
                // Frames cannot overtake each other.
                previous_ns = time_ns.max(previous_ns);
                if (*start..start + self.frames).contains(&number) {
                    frames.push(Frame {
                        id: (1000 * camera + number) as u64,
                        time_ns: previous_ns,
                        image: stored.then(|| images.next().unwrap()),
                    });
                    pulses.push(pulse);
                }
            }
            recorded.cameras.push(CameraFrames {
                frames,
                trigger_id: (1000 * camera + start + self.trigger) as u64,
            });
            recorded.pulses.push(pulses);
        }
        recorded
    }
}

#[derive(Default, Debug)]
struct Shown {
    images: usize,
    certain: usize,
    wrong: usize,
}

/// Counts images that are shown at another pulse than their own, pulses that are
/// said to have no image although there is one, and a wrong pulse of the trigger.
fn judge(recorded: &Recorded, alignment: &Alignment) -> Shown {
    let mut shown = Shown::default();
    // The alignment numbers the pulses relative to the trigger, so any certain
    // image gives the difference.
    let pulse_of = |camera: usize, image: u64| {
        let frames = recorded.cameras[camera].frames.iter();
        let mut frames = frames.zip(&recorded.pulses[camera]);
        *frames
            .find(|(frame, _)| frame.image == Some(image))
            .unwrap()
            .1
    };
    let cells = |camera| (0..alignment.len()).map(move |p| (p, alignment.cell(camera, p).unwrap()));
    let offsets = |camera| {
        cells(camera).filter_map(move |(position, cell)| match cell {
            Cell::Image(image) => Some(pulse_of(camera, image) as i64 - position as i64),
            _ => None,
        })
    };
    let mut votes: Vec<i64> = (0..recorded.cameras.len()).flat_map(offsets).collect();
    votes.sort_unstable();
    let offset = votes[votes.len() / 2];
    if let Some(first) = alignment.first_trigger_relative() {
        let triggers = (0..recorded.cameras.len()).map(|camera| {
            let recorded_frames = &recorded.cameras[camera];
            let is_trigger = |frame: &Frame| frame.id == recorded_frames.trigger_id;
            let index = recorded_frames.frames.iter().position(is_trigger).unwrap();
            let is_shown = offsets(camera).next().is_some();
            (recorded.pulses[camera][index] as i64, is_shown)
        });
        // A camera without any known pulse has no say.
        let earliest = triggers.clone().map(|(pulse, _)| pulse).min().unwrap();
        let shown_ones = triggers.filter(|&(_, is_shown)| is_shown);
        let earliest_shown = shown_ones.map(|(pulse, _)| pulse).min().unwrap();
        let named = offset - first;
        shown.wrong += usize::from(!(earliest..=earliest_shown).contains(&named));
    }
    for camera in 0..recorded.cameras.len() {
        let frames = &recorded.cameras[camera].frames;
        shown.images += frames.iter().filter(|frame| frame.image.is_some()).count();
        shown.certain += offsets(camera).count();
        shown.wrong += offsets(camera).filter(|&found| found != offset).count();
        for (position, cell) in cells(camera) {
            let pulse = position as i64 + offset;
            let mut stored = frames.iter().zip(&recorded.pulses[camera]);
            let exists = stored.any(|(f, &p)| f.image.is_some() && p as i64 == pulse);
            shown.wrong += usize::from(cell == Cell::Missing && exists);
        }
    }
    shown
}

/// Deviations of the pulses of one camera. `jitter` is the largest spread in
/// parts of the limit, and `recovery` the slowest end of a delay in periods per
/// frame.
fn answers(
    pulses: usize,
    rate_hz: f64,
    jitter: f64,
    trouble: f64,
    recovery: f64,
) -> impl Strategy<Value = Vec<Answer>> {
    let period_ns = 1e9 / rate_hz;
    let tolerance_ns = (period_ns / 6.0).min(500_000.0);
    let spread_ns = jitter * 0.98 * (period_ns / 2.0 - tolerance_ns);
    let one = (
        0.0..1.0_f64,
        0.0..1.0_f64,
        prop_oneof![
            // The delays that look like another pulse.
            (0.9..1.1_f64),
            (1.9..2.1_f64),
            (0.0..4.0_f64)
        ],
        prop_oneof![Just(recovery), recovery..0.1, recovery..1.0],
        0..4_usize,
        0.0..1.0_f64,
    );
    prop::collection::vec(one, pulses).prop_map(move |random| {
        let mut answers = Vec::new();
        // What is left of a delay, in periods, and how fast it ends.
        let mut delay: Option<(f64, f64)> = None;
        let mut skip = 0;
        for (event, noise, size, recovery, skips, failure) in random {
            let on_time_ns = (noise - 0.5) * spread_ns;
            if skip > 0 {
                skip -= 1;
                answers.push(Answer::Skipped);
                continue;
            }
            let mut late_ns = on_time_ns;
            if let Some((left, step)) = delay {
                let left = left - step;
                if left * period_ns > on_time_ns {
                    late_ns = left * period_ns;
                    delay = Some((left, step));
                } else {
                    delay = None;
                }
            } else if event < trouble / 2.0 {
                late_ns = on_time_ns.max(size * period_ns);
                delay = Some((size, recovery));
            } else if event < trouble {
                skip = skips;
                answers.push(Answer::Skipped);
                continue;
            }
            let late_ns = late_ns.round() as i64;
            answers.push(if failure < trouble / 4.0 {
                Answer::Failed(late_ns)
            } else {
                Answer::Frame(late_ns)
            });
        }
        answers
    })
}

fn model(jitter: impl Strategy<Value = f64>) -> impl Strategy<Value = Model> {
    let rate = prop_oneof![
        Just(200.0),
        Just(60.0),
        Just(700.0),
        0.01..10.0,
        10.0..1000.0_f64
    ];
    let trouble = prop_oneof![Just(0.0), Just(0.02), Just(0.1), Just(0.3)];
    (
        rate,
        trouble,
        jitter,
        2..5_usize,
        1..60_usize,
        -200.0..200.0_f64,
    )
        .prop_flat_map(|(rate_hz, trouble, jitter, cameras, frames, slow_ppm)| {
            // The limits are different for a few frames.
            let is_short = (frames as f64) < 2.0 + 0.03 * rate_hz;
            let recovery = if is_short { 0.05001 } else { 0.01001 };
            let camera = (
                0..4_usize,
                answers(3 * frames + 20, rate_hz, jitter, trouble, recovery),
            );
            let cameras = prop::collection::vec(camera, cameras);
            (cameras, 0..frames).prop_map(move |(cameras, trigger)| Model {
                rate_hz,
                slow_ppm,
                cameras,
                frames,
                trigger,
            })
        })
}

proptest! {
    #![proptest_config(ProptestConfig { max_shrink_iters: 20_000, ..ProptestConfig::default() })]

    #[test]
    fn no_wrong_image_is_ever_certain(model in model(0.0..1.0_f64)) {
        let recorded = model.record();
        if let Ok(alignment) = align(model.rate_hz, &recorded.cameras) {
            let shown = judge(&recorded, &alignment);
            prop_assert_eq!(shown.wrong, 0, "{:?} {:?}", alignment, recorded.pulses);
        }
    }

    /// Doubting everything would be safe as well.
    #[test]
    fn undisturbed_cameras_are_completely_certain(
        frames in 2..80_usize,
        starts in prop::collection::vec(0..3_usize, 2..5),
        rate_hz in prop_oneof![Just(200.0), Just(700.0), 0.01..1.0_f64, 1.0..700.0_f64],
        slow_ppm in -200.0..200.0_f64,
        noise in prop::collection::vec(-1.0..1.0_f64, 4 * 90),
    ) {
        // As measured. In recordings of a few frames, a larger part of the period
        // can look like the end of a delay.
        let largest_ns = if frames < 6 { 1e9 / rate_hz / 50.0 } else { f64::INFINITY };
        let noise_ns = largest_ns.min(70_000.0);
        let cameras = starts.iter().enumerate().map(|(camera, &start)| {
            let late = noise[camera * 90..][..90].iter();
            let late_ns = late.map(|noise| (noise * noise_ns) as i64);
            (start, late_ns.map(Answer::Frame).collect())
        });
        let model = Model { rate_hz, slow_ppm, cameras: cameras.collect(), frames, trigger: frames / 2 };
        let recorded = model.record();
        let alignment = align(rate_hz, &recorded.cameras).unwrap();
        let shown = judge(&recorded, &alignment);
        prop_assert_eq!((shown.wrong, shown.certain), (0, shown.images), "{:?}", alignment);
        let trigger = starts.iter().min().unwrap() + frames / 2;
        let first = starts.iter().min().unwrap();
        let expected = *first as i64 - trigger as i64;
        prop_assert_eq!(alignment.first_trigger_relative(), Some(expected));
    }

    /// As measured: the camera skips single pulses, and the next image is a little
    /// late.
    #[test]
    fn images_around_skipped_pulses_are_certain(
        starts in prop::collection::vec(0..3_usize, 2..5),
        rate_hz in prop_oneof![Just(200.0), Just(210.0), 0.01..1.0_f64, 1.0..700.0_f64],
        slow_ppm in -200.0..200.0_f64,
        noise in prop::collection::vec(-1.0..1.0_f64, 4 * 200),
        skips in prop::collection::vec(2..40_usize, 4 * 100),
    ) {
        let period_ns = 1e9 / rate_hz;
        let noise_ns = (period_ns / 50.0).min(70_000.0);
        let (frames, pulses) = (100, 200);
        let cameras = starts.iter().enumerate().map(|(camera, &start)| {
            let mut answers: Vec<_> = noise[camera * pulses..][..pulses]
                .iter()
                .map(|noise| Answer::Frame((noise * noise_ns) as i64))
                .collect();
            let mut pulse = 0;
            for distance in &skips[camera * 100..][..100] {
                pulse += distance;
                // Enough frames follow to tell the skipped pulse from a delay.
                if pulse >= frames - 30 {
                    break;
                }
                answers[pulse] = Answer::Skipped;
                answers[pulse + 1] = Answer::Frame((0.02 * period_ns).min(100_000.0) as i64);
            }
            (start, answers)
        });
        let model = Model { rate_hz, slow_ppm, cameras: cameras.collect(), frames, trigger: 50 };
        let recorded = model.record();
        let alignment = align(rate_hz, &recorded.cameras).unwrap();
        let shown = judge(&recorded, &alignment);
        prop_assert_eq!((shown.wrong, shown.certain), (0, shown.images), "{:?}", alignment);
    }
}
