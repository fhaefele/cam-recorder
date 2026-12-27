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
    /// Counted by the camera, but nothing arrived.
    Lost,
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
    /// The pulse of the trigger frame of each camera.
    triggers: Vec<usize>,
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
                    Answer::Lost | Answer::Skipped => {}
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
            triggers: Vec::new(),
        };
        for (camera, (start, answers)) in self.cameras.iter().enumerate() {
            let answers = answers.iter().enumerate();
            let answered = answers.filter(|(_, answer)| !matches!(answer, Answer::Skipped));
            let answered: Vec<_> = answered.skip(*start).take(self.frames).collect();
            let mut previous_ns = 0;
            let (mut frames, mut pulses, mut images) = (Vec::new(), Vec::new(), 0..);
            for (number, &(pulse, answer)) in answered.iter().enumerate() {
                let (late_ns, stored) = match *answer {
                    Answer::Frame(late_ns) => (late_ns, true),
                    Answer::Failed(late_ns) => (late_ns, false),
                    Answer::Lost | Answer::Skipped => continue,
                };
                // Frames cannot overtake each other.
                let time_ns = 5_000_000_000 + (pulse as f64 * period_ns).round() as i64 + late_ns;
                previous_ns = time_ns.max(previous_ns);
                frames.push(Frame {
                    id: (100_000 * camera + number) as u64,
                    time_ns: previous_ns,
                    image: stored.then(|| images.next().unwrap()),
                });
                pulses.push(pulse);
            }
            recorded.cameras.push(CameraFrames {
                frames,
                trigger_id: Some((100_000 * camera + self.trigger) as u64),
            });
            recorded.pulses.push(pulses);
            recorded.triggers.push(answered[self.trigger].0);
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
    // The pulse of every stored image, in their order.
    let cameras = recorded.cameras.iter().zip(&recorded.pulses);
    let stored: Vec<Vec<i64>> = cameras
        .map(|(camera, pulses)| {
            let frames = camera.frames.iter().zip(pulses);
            let stored = frames.filter(|(frame, _)| frame.image.is_some());
            stored.map(|(_, &pulse)| pulse as i64).collect()
        })
        .collect();
    // The alignment numbers the pulses relative to the trigger, so any certain
    // image gives the difference.
    let cells = |camera| (0..alignment.len()).map(move |p| (p, alignment.cell(camera, p).unwrap()));
    let offsets = |camera: usize| {
        let stored = &stored[camera];
        cells(camera).filter_map(move |(position, cell)| match cell {
            Cell::Image(image) => Some(stored[image as usize] - position as i64),
            _ => None,
        })
    };
    let mut votes: Vec<i64> = (0..stored.len()).flat_map(offsets).collect();
    votes.sort_unstable();
    let offset = votes[votes.len() / 2];
    if let Some(first) = alignment.first_trigger_relative() {
        let triggers = recorded.triggers.iter().enumerate();
        let triggers = triggers.map(|(camera, &pulse)| (pulse as i64, offsets(camera).next()));
        // A camera without any known pulse has no say.
        let earliest = triggers.clone().map(|(pulse, _)| pulse).min().unwrap();
        let shown_ones = triggers.filter(|(_, shown)| shown.is_some());
        let earliest_shown = shown_ones.map(|(pulse, _)| pulse).min().unwrap();
        let named = offset - first;
        shown.wrong += usize::from(!(earliest..=earliest_shown).contains(&named));
    }
    for (camera, stored) in stored.iter().enumerate() {
        shown.images += stored.len();
        shown.certain += offsets(camera).count();
        shown.wrong += offsets(camera).filter(|&found| found != offset).count();
        let missing = cells(camera).filter(|&(_, cell)| cell == Cell::Missing);
        let missing = missing.map(|(position, _)| position as i64 + offset);
        shown.wrong += missing.filter(|p| stored.binary_search(p).is_ok()).count();
    }
    shown
}

/// The slowest end of a delay in periods per frame.
const SLOWEST: f64 = 0.01;

/// Deviations of the pulses of one camera. `jitter` is the largest spread in
/// parts of the limit.
fn answers(
    pulses: usize,
    rate_hz: f64,
    jitter: f64,
    trouble: f64,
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
        prop_oneof![Just(SLOWEST), SLOWEST..0.1, SLOWEST..1.0],
        0..4_usize,
        0.0..1.0_f64,
    );
    prop::collection::vec(one, pulses).prop_map(move |random| {
        let mut answers = Vec::new();
        // What is left of a delay, in periods, and how fast it ends.
        let mut delay: Option<(f64, f64)> = None;
        // Whether a frame was seen on time since the last delay.
        let mut is_over = true;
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
                is_over = false;
            } else if event < trouble && is_over {
                skip = skips;
                answers.push(Answer::Skipped);
                continue;
            }
            let late_ns = late_ns.round() as i64;
            if failure > 1.0 - trouble / 4.0 {
                answers.push(Answer::Lost);
                continue;
            }
            is_over = delay.is_none();
            answers.push(if failure < trouble / 4.0 {
                Answer::Failed(late_ns)
            } else {
                Answer::Frame(late_ns)
            });
        }
        answers
    })
}

/// The largest possible errors of the clock are the most interesting ones.
fn slow_ppm() -> impl Strategy<Value = f64> {
    prop_oneof![Just(-200.0), Just(200.0), -200.0..200.0_f64]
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
    (rate, trouble, jitter, 2..5_usize, 1..60_usize, slow_ppm()).prop_flat_map(
        |(rate_hz, trouble, jitter, cameras, frames, slow_ppm)| {
            // The camera can have skipped almost everything, but every one has its
            // frames.
            let answers = answers(3 * frames + 20, rate_hz, jitter, trouble);
            let answers = answers.prop_map(move |mut answers| {
                answers.extend(vec![Answer::Frame(0); frames + 4]);
                answers
            });
            let camera = (0..4_usize, answers);
            let cameras = prop::collection::vec(camera, cameras);
            (cameras, 0..frames).prop_map(move |(cameras, trigger)| Model {
                rate_hz,
                slow_ppm,
                cameras,
                frames,
                trigger,
            })
        },
    )
}

/// What happens to a camera in a long recording. Lengths are numbers of frames.
#[derive(Clone, Copy, Debug)]
enum Event {
    OnTime(usize),
    /// Pulses, not frames.
    Skip(usize),
    Lost(usize),
    /// So late that `left` periods are left after `frames`, or at the end of the
    /// recording. The rest can happen while frames are lost.
    Delay {
        frames: Option<usize>,
        left: f64,
        recovery: f64,
        is_end_lost: bool,
    },
}

fn event() -> impl Strategy<Value = Event> {
    let length = || prop_oneof![0..12_usize, 0..60_usize, 0..3000_usize];
    let left = (1..4_u8, prop_oneof![-0.1..0.1_f64, -0.6..0.6_f64]);
    let recovery = prop_oneof![Just(SLOWEST), Just(1.0), SLOWEST..0.02, SLOWEST..1.0];
    prop_oneof![
        length().prop_map(Event::OnTime),
        (1..4_usize).prop_map(Event::Skip),
        (1..12_usize).prop_map(Event::Lost),
        (prop::option::of(length()), left, recovery, any::<bool>()).prop_map(
            |(frames, (periods, more), recovery, is_end_lost)| Event::Delay {
                frames,
                left: f64::from(periods) + more,
                recovery,
                is_end_lost,
            }
        ),
    ]
}

/// The answers of a camera that delivers this many frames. `spread` is the largest
/// distance of two frames on time, in periods.
fn long_answers(
    events: &[Event],
    frames: usize,
    spread: f64,
    seed: u64,
    period_ns: f64,
) -> Vec<Answer> {
    let mut random = seed;
    let mut on_time = || {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let late = (random >> 40) as f64 / f64::from(1 << 24) - 0.5;
        // Many frames of every second camera have the largest distance.
        let is_extreme = seed % 2 == 1 && late.abs() > 0.25;
        spread
            * if is_extreme {
                late.signum() / 2.0
            } else {
                late
            }
    };
    let answer = |late: f64| Answer::Frame((late * period_ns).round() as i64);
    let mut answers = Vec::new();
    let mut delivered = 0;
    // Whether a frame was seen on time since the last delay.
    let mut is_over = true;
    for event in events {
        let rest = frames - delivered;
        match *event {
            Event::OnTime(length) => {
                let length = length.min(rest);
                answers.extend((0..length).map(|_| answer(on_time())));
                delivered += length;
                is_over |= length > 0;
            }
            Event::Skip(pulses) if is_over => answers.extend(vec![Answer::Skipped; pulses]),
            Event::Skip(_) => {}
            Event::Lost(length) => {
                let length = length.min(rest);
                answers.extend(vec![Answer::Lost; length]);
                delivered += length;
            }
            Event::Delay { .. } if !is_over => {}
            Event::Delay {
                frames,
                left,
                recovery,
                is_end_lost,
            } => {
                let seen = frames.map_or(rest, |frames| frames.min(rest));
                let late = |frame: usize| left + (seen as f64 - 1.0 - frame as f64) * recovery;
                for frame in 0..rest {
                    let on_time = on_time();
                    if late(frame) <= on_time {
                        break;
                    }
                    is_over = false;
                    let is_lost = is_end_lost && frame >= seen;
                    answers.push(if is_lost {
                        Answer::Lost
                    } else {
                        answer(late(frame))
                    });
                    delivered += 1;
                }
            }
        }
    }
    answers.extend((delivered..frames).map(|_| answer(on_time())));
    answers
}

fn long_model() -> impl Strategy<Value = Model> {
    let rate = prop_oneof![
        Just(200.0),
        Just(210.0),
        Just(700.0),
        2.0..1000.0_f64,
        2.0..30.0_f64
    ];
    let frames = prop_oneof![2..200_usize, 40..5000_usize];
    (rate, 2..5_usize, frames, slow_ppm()).prop_flat_map(|(rate_hz, cameras, frames, slow_ppm)| {
        let period_ns = 1e9 / rate_hz;
        let tolerance = (500_000.0 / period_ns).min(1.0 / 6.0);
        let spread = prop_oneof![Just(0.0), Just(0.03), Just(0.999), 0.0..0.999_f64];
        let spread = spread.prop_map(move |part| part * (0.5 - tolerance));
        let events = prop::collection::vec(event(), 0..12);
        let camera = (0..4_usize, events, spread, any::<u64>());
        let cameras = prop::collection::vec(camera, cameras);
        (cameras, 0..frames).prop_map(move |(cameras, trigger)| Model {
            rate_hz,
            slow_ppm,
            cameras: cameras
                .into_iter()
                .map(|(start, events, spread, seed)| {
                    let answers = long_answers(&events, start + frames, spread, seed, period_ns);
                    (start, answers)
                })
                .collect(),
            frames,
            trigger,
        })
    })
}

fn never_wrong(model: &Model) -> Result<(), TestCaseError> {
    let recorded = model.record();
    if let Ok(alignment) = align(model.rate_hz, &recorded.cameras) {
        let shown = judge(&recorded, &alignment);
        prop_assert_eq!(shown.wrong, 0, "{:?}", shown);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { max_shrink_iters: 20_000, ..ProptestConfig::default() })]

    #[test]
    fn no_wrong_image_is_ever_certain(model in model(0.0..1.0_f64)) {
        never_wrong(&model)?;
    }

    #[test]
    fn no_wrong_image_is_certain_in_long_recordings(model in long_model()) {
        never_wrong(&model)?;
    }

    /// Doubting everything would be safe as well.
    #[test]
    fn undisturbed_cameras_are_completely_certain(
        frames in 2..80_usize,
        starts in prop::collection::vec(0..3_usize, 2..5),
        rate_hz in prop_oneof![Just(200.0), Just(700.0), 0.01..1.0_f64, 1.0..700.0_f64],
        slow_ppm in slow_ppm(),
        noise in prop::collection::vec(-1.0..1.0_f64, 4 * 90),
    ) {
        // As measured. In recordings of a few frames, half of the slowest end of a
        // delay is less.
        let largest_ns = (frames - 1) as f64 * 1e9 / rate_hz / 420.0;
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
        slow_ppm in slow_ppm(),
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
                // Enough frames are on time between the skipped pulses, too.
                pulse += (0.03 * rate_hz) as usize + 2 + distance;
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
