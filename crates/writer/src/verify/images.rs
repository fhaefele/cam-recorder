use std::{
    num::NonZeroUsize,
    sync::{Mutex, PoisonError},
    thread,
};

use cam_recorder_images::Image;
use cam_recorder_recording::{ImageBuffer, Recording, Samples};
use cam_recorder_segments::Frame;

use super::{differs, metadata::group_name};
use crate::{CapturedImage, Failure, content::Content};

/// Rows that are copied out of the image memory at once.
const ROWS: usize = 32;

struct Task<'a> {
    group: &'static str,
    /// The position of the camera in the file.
    camera: usize,
    row: u64,
    frame: &'a Frame<CapturedImage>,
}

/// Compares every sample. Row `n` of a camera must be its `n`-th image that was
/// captured.
pub(super) fn compare(
    recording: &Recording,
    content: &Content,
    threads: NonZeroUsize,
) -> Result<(), Failure> {
    let stored = &recording.contents().cameras;
    let mut cameras = Vec::new();
    for camera in &content.cameras {
        let group = group_name(camera.name);
        let position = stored.iter().position(|stored| stored.group == group);
        cameras.push((group, position.ok_or_else(|| differs(group))?, camera));
    }
    let tasks = cameras.iter().flat_map(|&(group, position, camera)| {
        let rows = (0..).zip(camera.frames.frames.iter().flatten());
        rows.map(move |(row, frame)| Task {
            group,
            camera: position,
            row,
            frame,
        })
    });
    let tasks = Mutex::new(tasks);
    let next = || tasks.lock().unwrap_or_else(PoisonError::into_inner).next();
    let first_problem = Mutex::new(None);
    let problem = || first_problem.lock().unwrap_or_else(PoisonError::into_inner);
    let work = || {
        let mut captured = Vec::new();
        let mut stored = ImageBuffer::default();
        while problem().is_none()
            && let Some(task) = next()
        {
            if let Err(error) = task.compare(recording, &mut captured, &mut stored) {
                problem().get_or_insert(error);
            }
        }
    };
    let work = &work;
    thread::scope(|scope| {
        for number in 0..threads.get() {
            let started = thread::Builder::new()
                .name("verify images".into())
                .spawn_scoped(scope, work);
            // Fewer threads only take longer.
            if number == 0 {
                started?;
            }
        }
        Ok::<_, Failure>(())
    })?;
    problem().take().map_or(Ok(()), Err)
}

impl Task<'_> {
    fn compare(
        &self,
        recording: &Recording,
        captured: &mut Vec<u8>,
        stored: &mut ImageBuffer,
    ) -> Result<(), Failure> {
        let place = || format!("image {} of {}", self.row, self.group);
        let samples = recording
            .read_image_into(self.camera, self.row, stored)
            .map_err(|error| format!("{}: {error}", place()))?;
        if is_equal(&self.frame.image.image.image(), samples, captured) {
            Ok(())
        } else {
            Err(differs(place()))
        }
    }
}

fn is_equal(image: &Image, stored: &Samples, captured: &mut Vec<u8>) -> bool {
    let shape = image.shape();
    let (width, height) = (shape.width(), shape.height());
    let (count, sample_bytes) = match stored {
        Samples::Eight(samples) => (samples.len(), 1),
        Samples::Sixteen(samples) => (samples.len(), 2),
    };
    if sample_bytes != shape.format().bytes_per_sample() || count != width * height {
        return false;
    }
    (0..height).step_by(ROWS).all(|first| {
        let rows = first..height.min(first + ROWS);
        captured.resize(rows.len() * shape.row_bytes(), 0);
        image.copy_rows(rows.clone(), captured);
        let samples = rows.start * width..rows.end * width;
        // musl compares equal slices one byte at a time. Without an early
        // end the compiler can use vector instructions for both formats.
        match stored {
            Samples::Eight(stored) => {
                let pairs = stored[samples].iter().zip(captured.iter());
                pairs.fold(0, |difference, (&stored, &captured)| {
                    difference | (stored ^ captured)
                }) == 0
            }
            Samples::Sixteen(stored) => {
                let captured = captured.as_chunks().0.iter();
                let pairs = stored[samples].iter().zip(captured);
                pairs.fold(0, |difference, (&stored, &captured)| {
                    difference | (stored ^ u16::from_le_bytes(captured))
                }) == 0
            }
        }
    })
}
