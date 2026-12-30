use std::{
    num::NonZeroUsize,
    sync::{Mutex, PoisonError},
    thread,
};

use cam_recorder_recording::{ImageBuffer, Recording};
use cam_recorder_segments::Frame;

use super::{differs, metadata::group_name};
use crate::{CapturedImage, Failure, content::Content};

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
) -> Result<usize, Failure> {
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
        let mut stored = ImageBuffer::default();
        while problem().is_none()
            && let Some(task) = next()
        {
            if let Err(error) = task.compare(recording, &mut stored) {
                problem().get_or_insert(error);
            }
        }
    };
    let work = &work;
    let helpers = thread::scope(|scope| {
        let mut helpers = 0;
        for number in 0..threads.get() {
            let started = thread::Builder::new()
                .name("verify images".into())
                .spawn_scoped(scope, work);
            // Fewer threads only take longer.
            helpers += usize::from(started.is_ok());
            if number == 0 {
                started?;
            }
        }
        Ok::<_, Failure>(helpers)
    })?;
    problem().take().map_or(Ok(helpers), Err)
}

impl Task<'_> {
    fn compare(&self, recording: &Recording, stored: &mut ImageBuffer) -> Result<(), Failure> {
        let place = || format!("image {} of {}", self.row, self.group);
        let image = self.frame.image.image.image();
        let shape = image.shape();
        let matches = recording
            .matches_image(
                self.camera,
                self.row,
                (shape.width(), shape.height(), shape.format()),
                stored,
                |rows, target| image.copy_rows(rows, target),
            )
            .map_err(|error| format!("{}: {error}", place()))?;
        if matches {
            Ok(())
        } else {
            Err(differs(place()))
        }
    }
}
