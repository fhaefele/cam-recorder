//! From stored images to files for the browser.

use crate::{alignment::Cell, clip::Clip, publications::Run};
use cam_recorder_display::{Image, Reduction, Samples, Settings, png};
use cam_recorder_recording::Samples as Stored;
use std::{
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
    time::Duration,
};

/// Answers with images that exist at the same time, from reading the samples
/// until the browser has taken the files.
const MAX_ANSWERS: usize = 4;
/// Their memory together, as far as it is known beforehand. The largest recording
/// needs almost all of it for one answer. The allocator keeps some for the next
/// answers, so up to 1.1 GB were measured with many requests at a time.
const MAX_BYTES: u64 = 900_000_000;
/// The most that was measured for one answer, with noise of 12 bits and one image
/// or less in a chunk.
const BYTES_PER_PIXEL: u64 = 12;
const ADJUSTED_BYTES_PER_PIXEL: u64 = 19;
/// How long a request waits for its turn.
const LONGEST_WAIT: Duration = Duration::from_secs(1);

type Rendered = Result<Option<Vec<u8>>, String>;

/// The images of all cameras at one position as PNG files, or why one cannot be
/// read. Only standalone playback starts one thread per camera.
pub(crate) fn images(
    clip: &Clip,
    cells: &[Cell],
    settings: &Settings,
    reductions: &[Reduction],
    run: Option<&Run>,
) -> Option<Vec<Rendered>> {
    let render = |(camera, cell): (usize, &Cell)| {
        let Cell::Image(image) = *cell else {
            return Ok(None);
        };
        // The page counts positions from 1, so it is said what this counts.
        let samples = clip.read_image(camera, image).map_err(|problem| {
            format!("stored image {image}, counted from 0, cannot be read: {problem}")
        })?;
        let reduction = reductions[camera];
        let camera = &clip.cameras()[camera];
        let image = Image {
            width: camera.width as usize,
            height: camera.height as usize,
            samples: match &samples {
                Stored::Eight(samples) => Samples::Eight(samples),
                Stored::Sixteen(samples) => Samples::Sixteen {
                    samples,
                    bits: camera.format.significant_bits() as u8,
                },
            },
        };
        Ok(Some(png(&image, settings, reduction)))
    };
    if let Some(run) = run {
        let mut images = Vec::with_capacity(cells.len());
        for cell in cells.iter().enumerate() {
            if run.paused() {
                return None;
            }
            images.push(render(cell));
        }
        return Some(images);
    }
    Some(thread::scope(|scope| {
        let threads: Vec<_> = cells
            .iter()
            .enumerate()
            .map(|cell| {
                let thread = thread::Builder::new().name("render image".into());
                thread.spawn_scoped(scope, move || render(cell))
            })
            .collect();
        let results = threads.into_iter().map(|thread| match thread {
            Ok(thread) => thread
                .join()
                .unwrap_or_else(|_| Err("the image cannot be converted".into())),
            Err(error) => Err(format!("cannot start a thread: {error}")),
        });
        results.collect()
    }))
}

/// What decides how much memory an image of a camera needs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Size {
    pub(crate) pixels: u64,
    pub(crate) bytes_per_sample: u64,
    /// Of the part of the file that is decoded as a whole for the image.
    pub(crate) chunk_bytes: u64,
}

/// How much memory an answer with the images of all cameras needs at most.
pub(crate) fn needed_bytes(sizes: &[Size], settings: &Settings) -> u64 {
    let is_adjusted = *settings != Settings::default();
    bytes_with(
        sizes,
        if is_adjusted {
            ADJUSTED_BYTES_PER_PIXEL
        } else {
            BYTES_PER_PIXEL
        },
    )
}

fn bytes_with(sizes: &[Size], bytes_per_pixel: u64) -> u64 {
    let of_image = |size: &Size| {
        let image_bytes = size.pixels * size.bytes_per_sample;
        // A chunk is there before and after a step of decoding it.
        let of_others = 2 * size.chunk_bytes.saturating_sub(image_bytes);
        size.pixels * bytes_per_pixel + of_others
    };
    sizes.iter().map(of_image).sum()
}

/// Fails if even a single answer could need too much memory.
pub(crate) fn check_memory(sizes: &[Size]) -> Result<(), String> {
    if bytes_with(sizes, ADJUSTED_BYTES_PER_PIXEL) > MAX_BYTES {
        return Err(
            "so many images share a chunk of the file that showing one takes too much memory"
                .into(),
        );
    }
    Ok(())
}

/// Limits the memory of all answers together.
#[derive(Default)]
pub(crate) struct Turns {
    taken: Mutex<Taken>,
    freed: Condvar,
}

#[derive(Default)]
struct Taken {
    answers: usize,
    bytes: u64,
}

/// The right to hold the images of one answer.
pub(crate) struct Turn {
    turns: Arc<Turns>,
    bytes: u64,
}

impl Turns {
    /// Nothing if the others need too much for too long. The browser can ask
    /// again. A single answer always gets its turn.
    pub(crate) fn take(self: &Arc<Self>, bytes: u64) -> Option<Turn> {
        let is_full = |taken: &mut Taken| {
            let is_too_much = taken.answers > 0 && taken.bytes + bytes > MAX_BYTES;
            is_too_much || taken.answers == MAX_ANSWERS
        };
        let taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut taken, _) = self
            .freed
            .wait_timeout_while(taken, LONGEST_WAIT, is_full)
            .unwrap_or_else(PoisonError::into_inner);
        if is_full(&mut taken) {
            return None;
        }
        taken.answers += 1;
        taken.bytes += bytes;
        Some(Turn {
            turns: Arc::clone(self),
            bytes,
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut taken = self
            .turns
            .taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        taken.answers -= 1;
        taken.bytes -= self.bytes;
        // Another one may need less than the first that waits.
        self.turns.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_that_ends_goes_to_one_that_waits() {
        let turns = Arc::new(Turns::default());
        let mut taken: Vec<_> = (0..MAX_ANSWERS).map(|_| turns.take(1).unwrap()).collect();
        assert!(turns.take(1).is_none());
        thread::scope(|scope| {
            let waiting = scope.spawn(|| turns.take(1).is_some());
            thread::sleep(Duration::from_millis(50));
            taken.pop();
            assert!(waiting.join().unwrap());
        });
    }

    #[test]
    fn large_answers_have_fewer_turns() {
        let turns = Arc::new(Turns::default());
        let large = turns.take(MAX_BYTES / 2 + 1).unwrap();
        assert!(turns.take(MAX_BYTES / 2).is_none());
        assert!(turns.take(MAX_BYTES / 3).is_some());
        drop(large);
        // It would never come otherwise.
        assert!(turns.take(2 * MAX_BYTES).is_some());
    }

    /// Four cameras with 1024 x 1024 samples of 12 bits.
    #[test]
    fn images_that_share_a_chunk_need_the_memory_of_the_whole_chunk() {
        let recording = |images_per_chunk: u64| {
            [Size {
                pixels: 1 << 20,
                bytes_per_sample: 2,
                chunk_bytes: images_per_chunk * (2 << 20),
            }; 4]
        };
        let turns = Arc::new(Turns::default());
        let alone = needed_bytes(&recording(1), &Settings::default());
        let _alone: Vec<_> = (0..4).map(|_| turns.take(alone).unwrap()).collect();

        let shared = needed_bytes(&recording(32), &Settings::default());
        // The chunks of all cameras before and after the checksum was checked.
        assert!(shared >= 4 * 2 * (64 << 20), "{shared}");
        let turns = Arc::new(Turns::default());
        let _first = turns.take(shared).unwrap();
        assert!(turns.take(shared).is_none());

        assert_eq!(check_memory(&recording(32)), Ok(()));
        let [camera, ..] = recording(32);
        assert!(check_memory(&[camera; 8]).is_err());
    }
}
