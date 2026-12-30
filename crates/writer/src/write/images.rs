use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Mutex, PoisonError, mpsc},
    thread,
    time::Instant,
};

use super::chunk::Encoder;
use crate::{
    Failure,
    content::{CameraContent, Content, StoredFrame},
    hdf5,
    probe::{Place, Probe, Step},
};

/// The rows of a chunk, unless the images have fewer.
pub(crate) const CHUNK_ROWS: usize = 256;
/// Compressed chunks that may wait for the disk, for each thread.
const CHUNKS_PER_THREAD: usize = 2;
/// After so many chunks the images so far can be found in the file.
///
/// The library writes the index in several parts, each node before new ones
/// below it. If the process is killed between them, the index is damaged.
const CHUNKS_PER_FLUSH: u64 = 128;

pub(super) fn chunk_rows(camera: &CameraContent) -> usize {
    CHUNK_ROWS.min(camera.shape.height())
}

struct Chunk<'a> {
    place: Place,
    frame: StoredFrame<'a>,
    /// The rows of the image that the chunk has. The last one can be shorter.
    rows: usize,
    chunk_rows: usize,
}

/// All chunks in the order in which they are written.
fn chunks<'a>(
    cameras: &'a [CameraContent<'a>],
    probe: &'a dyn Probe,
) -> impl Iterator<Item = Chunk<'a>> + Send {
    cameras.iter().enumerate().flat_map(move |(index, camera)| {
        let (height, chunk_rows) = (camera.shape.height(), chunk_rows(camera));
        (0..)
            .zip(camera.stored_frames())
            .flat_map(move |(image, frame)| {
                let frame = match probe.source(index, image) {
                    source if source == image => frame,
                    other => camera.stored_frames().nth(other as usize).unwrap_or(frame),
                };
                (0..height).step_by(chunk_rows).map(move |row| Chunk {
                    place: Place {
                        camera: index,
                        image,
                        row,
                    },
                    frame,
                    rows: chunk_rows.min(height - row),
                    chunk_rows,
                })
            })
    })
}

#[derive(Default)]
pub(crate) struct ImageTiming {
    pub stage_ns: u64,
    pub compression_ns: u64,
    pub helpers: usize,
    pub write_ns: u64,
}

/// Compresses the images on `threads` threads and writes them on this one.
///
/// `datasets` belong to the cameras of `content` in their order. Chunks are
/// written in order, so equal segments make equal files. A thread needs an
/// empty buffer before it takes a chunk. This bounds the memory, and the chunk
/// that has to be written next always has a buffer already.
pub(super) fn write_images(
    content: &Content,
    file: &hdf5::File,
    datasets: &[hdf5::Images],
    threads: NonZeroUsize,
    probe: &dyn Probe,
    flushed: &mut dyn FnMut(usize) -> std::io::Result<()>,
) -> Result<ImageTiming, Failure> {
    let level = content
        .session
        .applied
        .settings()
        .recording
        .gzip_compression_level;
    let buffers = threads.get() * CHUNKS_PER_THREAD;
    let work = Mutex::new((0_u64..).zip(chunks(&content.cameras, probe)));
    let (return_buffer, empty) = mpsc::sync_channel::<Vec<u8>>(buffers);
    let empty = Mutex::new(empty);
    let (finish, finished) = mpsc::sync_channel(buffers);

    let compress = |finish: mpsc::SyncSender<_>| {
        let mut encoder = Encoder::new(level);
        loop {
            let buffer = lock(&empty).recv();
            let Ok(buffer) = buffer else { break };
            // A panic that stayed here would leave the writer waiting for the
            // chunk whose turn it was.
            let encoded = catch_unwind(AssertUnwindSafe(|| {
                let next = lock(&work).next();
                let (number, chunk) = next?;
                let first = chunk.place.row;
                let rows = first..first + chunk.rows;
                let image = chunk.frame.image;
                let started = Instant::now();
                let samples = encoder.load(&image, rows, chunk.chunk_rows);
                probe.samples(chunk.place, samples);
                let has_two_bytes = image.shape().format().bytes_per_sample() == 2;
                let encoded = encoder.encode(has_two_bytes, buffer);
                let elapsed = started.elapsed().as_nanos() as u64;
                Some(encoded.map(|stored| (number, chunk.place, stored, elapsed)))
            }));
            let Some(encoded) = encoded.transpose() else {
                break;
            };
            let ended = encoded.is_err();
            if finish.send(encoded).is_err() || ended {
                break;
            }
        }
    };
    let compress = &compress;
    thread::scope(|scope| {
        // Both ends for the buffers are dropped when this closure ends, however
        // it ends, and that ends the threads.
        let (return_buffer, finished) = (return_buffer, finished);
        for _ in 0..buffers {
            return_buffer.send(Vec::new())?;
        }
        let mut timing = ImageTiming::default();
        for number in 0..threads.get() {
            let finish = finish.clone();
            let started = thread::Builder::new()
                .name("compress images".into())
                .spawn_scoped(scope, move || compress(finish));
            // Fewer threads only take longer.
            timing.helpers += usize::from(started.is_ok());
            if number == 0 {
                started?;
            }
        }
        drop(finish);

        let mut waiting = BTreeMap::new();
        let mut next = 0;
        let mut image_bytes = 0_usize;
        for encoded in finished {
            let encoded = encoded.unwrap_or_else(|panic| resume_unwind(panic));
            let (number, place, stored, elapsed) = encoded?;
            timing.compression_ns = timing.compression_ns.saturating_add(elapsed);
            waiting.insert(number, (place, stored));
            while let Some((place, stored)) = waiting.remove(&next) {
                next += 1;
                if let Some(place) = probe.place(place) {
                    let started = Instant::now();
                    datasets[place.camera].write_chunk(
                        place.image,
                        place.row as u64,
                        stored.bytes(),
                    )?;
                    timing.write_ns += started.elapsed().as_nanos() as u64;
                    image_bytes = image_bytes.saturating_add(stored.bytes().len());
                }
                if next % CHUNKS_PER_FLUSH == 0 {
                    let started = Instant::now();
                    file.flush()?;
                    timing.write_ns += started.elapsed().as_nanos() as u64;
                    flushed(image_bytes)?;
                }
                probe.reached(Step::ChunkWritten)?;
                // Fails if all threads have found that nothing is left to do.
                let _ = return_buffer.send(stored.into_buffer());
            }
        }
        Ok(timing)
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
