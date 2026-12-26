//! From stored images to files for the browser.

use crate::{alignment::Cell, clip::Clip};
use cam_recorder_display::{Image, Reduction, Samples, Settings, png};
use cam_recorder_recording::Samples as Stored;
use std::{
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
    time::Duration,
};

/// Answers with images that exist at the same time, from reading the samples
/// until the browser has taken the files. Each can hold about 9 bytes per pixel:
/// 180 MB for four cameras with 2448 x 2048 pixels, and never more than 400 MB.
const MAX_ANSWERS: usize = 4;
/// How long a request waits for its turn.
const LONGEST_WAIT: Duration = Duration::from_secs(1);

/// The images of all cameras at one position as PNG files, or nothing if one of
/// them cannot be read. `reductions` has one for each camera. Each camera has its
/// own thread.
pub(crate) fn images(
    clip: &Clip,
    cells: &[Cell],
    settings: &Settings,
    reductions: &[Reduction],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    let render = |(camera, cell): (usize, &Cell)| {
        let Cell::Image(image) = *cell else {
            return Ok(None);
        };
        let samples = clip.read_image(camera, image)?;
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
    let results: Vec<Result<_, String>> = thread::scope(|scope| {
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
    });
    let results = clip.cameras().iter().zip(results);
    results
        .map(|(camera, result)| result.map_err(|problem| format!("{}: {problem}", camera.name)))
        .collect()
}

/// Limits the memory of all answers together.
#[derive(Default)]
pub(crate) struct Turns {
    taken: Mutex<usize>,
    freed: Condvar,
}

/// The right to hold the images of one answer.
pub(crate) struct Turn(Arc<Turns>);

impl Turns {
    /// Nothing if all are taken for too long. The browser can ask again.
    pub(crate) fn take(self: &Arc<Self>) -> Option<Turn> {
        let taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut taken, _) = self
            .freed
            .wait_timeout_while(taken, LONGEST_WAIT, |taken| *taken == MAX_ANSWERS)
            .unwrap_or_else(PoisonError::into_inner);
        (*taken < MAX_ANSWERS).then(|| {
            *taken += 1;
            Turn(Arc::clone(self))
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.0.taken.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.0.freed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_that_ends_goes_to_one_that_waits() {
        let turns = Arc::new(Turns::default());
        let mut taken: Vec<_> = (0..MAX_ANSWERS).map(|_| turns.take().unwrap()).collect();
        assert!(turns.take().is_none());
        thread::scope(|scope| {
            let waiting = scope.spawn(|| turns.take().is_some());
            thread::sleep(Duration::from_millis(50));
            taken.pop();
            assert!(waiting.join().unwrap());
        });
    }
}
