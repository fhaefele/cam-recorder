//! Pixel sources for the recorder's debug simulation. Only the image samples
//! are reused. Pulses, timing, identities and acknowledgements stay simulated.

use std::{
    fmt, fs,
    path::{Path, PathBuf},
    thread,
};

use cam_recorder_budget::{System, ThisMachine};
use cam_recorder_camera_protocol::OpenRequest;
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_recording::{FileState, ImageBuffer, Playback, Recording, Samples};
use sha2::{Digest, Sha256};

use crate::{Pace, Script, SimulatedDriver, inventory};

/// Maximum decoded payload resident while the simulator is running.
pub const MAX_SOURCE_BYTES: u64 = 10 << 30;
/// Bound file enumeration and the arguments passed to the camera process.
pub const MAX_SOURCES: usize = 256;

/// One clip in the repeating sequence. Positions count groups of simultaneous
/// images, starting at zero. Bytes count selected images across all cameras.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub cameras: u8,
    pub width: usize,
    pub height: usize,
    pub frames: usize,
    pub fps: f64,
    pub start: usize,
    pub selected: usize,
    pub bytes: u64,
    /// Opaque file state token for the helper, not a checksum of the images.
    pub id: String,
}

impl Source {
    fn group_bytes(&self) -> usize {
        self.width * self.height * self.cameras as usize
    }
}

fn token(state: FileState) -> String {
    // Includes identity, size and both modification and change time. Only
    // compared between two invocations of the very same executable.
    Sha256::digest(format!("{state:?}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn open(path: &Path) -> Result<Recording, String> {
    Recording::open_intact(path).map_err(|error| error.to_string())
}

fn describe(recording: &Recording) -> Result<(Source, Vec<String>), String> {
    let contents = recording.contents();
    if !recording.is_published()
        || contents.capture_complete() != Some(true)
        || contents.valid() != Some(true)
        || !contents.camera_list_complete
        || recording.findings().errors().next().is_some()
        || recording.findings().omitted_errors() != 0
    {
        return Err("expected a published, complete and valid recording without errors".into());
    }
    let Playback::Ready(timeline) = recording.playback() else {
        return Err("the positions of the camera images are uncertain".into());
    };
    let cameras = contents.cameras.len();
    if !(1..=4).contains(&cameras) || timeline.is_empty() {
        return Err("expected one to four cameras with images".into());
    }
    let fps = contents
        .configuration
        .frame_rate()
        .ok_or("missing frame rate")?;
    let frames = usize::try_from(timeline.len()).map_err(|_| "too many frames")?;
    let mut ids = Vec::new();
    let mut shape = None;
    for (i, camera) in contents.cameras.iter().enumerate() {
        if camera.group != format!("Camera_{}", i + 1) || camera.name != CameraName::ALL[i].as_str()
        {
            return Err("camera slots must start at camera1 and have no gaps".into());
        }
        let images = camera.stored_images.as_ref().ok_or("missing images")?;
        if camera.pixel_format() != Some(PixelFormat::Mono8)
            || !(4..=2448).contains(&images.width)
            || !images.width.is_multiple_of(4)
            || !(4..=2048).contains(&images.height)
            || !images.height.is_multiple_of(4)
        {
            return Err(
                "expected Mono8 images up to 2448 by 2048, both dimensions multiples of four"
                    .into(),
            );
        }
        let size = (images.width as usize, images.height as usize);
        if *shape.get_or_insert(size) != size || images.count != timeline.len() {
            return Err("all cameras must have the same size and complete frame window".into());
        }
        ids.push(
            camera
                .hardware_id
                .clone()
                .ok_or("missing camera identity")?,
        );
    }
    let (width, height) = shape.ok_or("no images")?;
    let source = Source {
        cameras: cameras as u8,
        width,
        height,
        frames,
        fps,
        selected: frames,
        start: 0,
        bytes: 0,
        id: token(recording.file_state()),
    };
    Ok((source, ids))
}

/// Reserve one group per clip, then divide remaining room in proportion to
/// the remaining frames. Rounding down keeps equal length clips equal.
fn select(clips: &mut [Source], limit: u64) -> Result<(), String> {
    let Some(first) = clips.first() else {
        return Ok(());
    };
    let group_bytes = first.group_bytes() as u64;
    let room = limit / group_bytes;
    let minimum = clips.len() as u64;
    if minimum > room {
        return Err(
            "even one group from each clip exceeds the memory limit, select fewer --source files"
                .into(),
        );
    }
    let total: u64 = clips.iter().map(|s| s.frames as u64).sum();
    for clip in clips {
        if total > room {
            let extra =
                (clip.frames - 1) as u128 * (room - minimum) as u128 / (total - minimum) as u128;
            clip.selected = 1 + extra as usize;
            clip.start = (clip.frames - clip.selected) / 2;
        }
        clip.bytes = clip.selected as u64 * group_bytes;
    }
    Ok(())
}

/// Check each recording in order, reading one file's metadata at a time.
/// Empty input selects generated images. Above 10 GiB, each clip contributes
/// a contiguous centered slice, identical for every camera. No clip is skipped.
pub fn inspect_sources(paths: &[PathBuf]) -> Result<Vec<Source>, String> {
    if paths.len() > MAX_SOURCES {
        return Err(format!(
            "at most {MAX_SOURCES} recordings, select fewer --source files"
        ));
    }
    let mut group = None;
    let mut sources = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let (source, ids) = open(path)
            .and_then(|recording| describe(&recording))
            .map_err(|error| format!("source {}: {error}", index + 1))?;
        let key = (ids, source.width, source.height, source.fps);
        if group.as_ref().is_some_and(|first| first != &key) {
            return Err(format!(
                "source {} differs in cameras, dimensions or frame rate",
                index + 1
            ));
        }
        group = Some(key);
        sources.push(source);
    }
    select(&mut sources, MAX_SOURCE_BYTES)?;
    Ok(sources)
}

#[derive(Debug)]
pub(crate) struct DebugInput {
    cameras: u8,
    files: Vec<(PathBuf, String)>,
}

/// The debug recorder's camera process. The caller parses only the explicit
/// list of paths and change tokens. Never parse test scripts or open a board.
pub fn run_debug(camera_count: u8, recording: Vec<(PathBuf, String)>) -> ! {
    let driver = SimulatedDriver::debug(camera_count, recording).unwrap_or_else(|error| {
        eprintln!("simulated cameras: {error}");
        std::process::exit(2)
    });
    cam_recorder_camera_process::run(driver)
}

impl SimulatedDriver {
    /// Real-time simulation without faults, scripted outputs or a board file.
    /// Each source must be paired with the token returned by [inspect_sources].
    pub fn debug(cameras: u8, files: Vec<(PathBuf, String)>) -> Result<Self, String> {
        if !(1..=4).contains(&cameras) || files.len() > MAX_SOURCES {
            return Err("invalid camera or source count".into());
        }
        let script = Script {
            pace: Pace::RealTime,
            inventory: Some(inventory::with_cameras(cameras)),
            ..Script::default()
        };
        Ok(Self::for_debug(script, DebugInput { cameras, files }))
    }
}

impl DebugInput {
    pub(crate) fn load(self, request: &OpenRequest) -> Result<Option<Replay>, String> {
        if request.cameras.len() != self.cameras as usize
            || request.cameras.iter().enumerate().any(|(i, (&slot, cam))| {
                slot != CameraName::ALL[i] || cam.hardware_id != format!("synthetic-{}", i + 1)
            })
        {
            return Err("requested slots do not match the simulated cameras".into());
        }
        let (paths, ids): (Vec<_>, Vec<_>) = self.files.into_iter().unzip();
        let sources = inspect_sources(&paths)?;
        let Some(first) = sources.first() else {
            return Ok(None);
        };
        if !sources.iter().map(|s| &s.id).eq(&ids) {
            return Err("a recording changed after selection".into());
        }
        if first.cameras != self.cameras
            || request.pixel_format != PixelFormat::Mono8
            || request.cameras.values().any(|cam| {
                let roi = cam.settings.readout_region;
                roi.width() != first.width as u64 || roi.height() != first.height as u64
            })
        {
            return Err(
                "requested cameras, pixel format or dimensions do not match the recordings".into(),
            );
        }
        let bytes: u64 = sources.iter().map(|s| s.bytes).sum();
        // Leave headroom for metadata, four decoder buffers and process overhead.
        // The recorder budgets its image pool separately.
        let available = ThisMachine
            .available_memory_bytes()
            .map_err(|e| e.to_string())?;
        if bytes + (1 << 30) > available {
            return Err(
                "insufficient memory to preload images, select fewer --source files".into(),
            );
        }
        let mut pixels = Vec::new();
        let length = usize::try_from(bytes).map_err(|_| "replay exceeds address space")?;
        pixels
            .try_reserve_exact(length)
            .map_err(|e| e.to_string())?;
        pixels.resize(length, 0);
        let mut tail = &mut pixels[..];
        for (i, (source, path)) in sources.iter().zip(&paths).enumerate() {
            let (clip, rest) = tail.split_at_mut(source.bytes as usize);
            decode(path, source, clip).map_err(|e| format!("source {}: {e}", i + 1))?;
            tail = rest;
        }
        // Earlier files could have changed while later ones were decoded.
        for (path, id) in paths.iter().zip(ids) {
            let meta = fs::metadata(path).map_err(|e| e.to_string())?;
            if token(FileState::of(&meta)) != id {
                return Err("a recording changed while preloading images".into());
            }
        }
        Ok(Some(Replay {
            pixels,
            group_bytes: first.group_bytes(),
            frame_bytes: first.width * first.height,
        }))
    }
}

fn decode(path: &Path, source: &Source, target: &mut [u8]) -> Result<(), String> {
    let recording = open(path)?;
    if token(recording.file_state()) != source.id {
        return Err("recording changed before decoding".into());
    }
    let frame = source.width * source.height;
    let cameras = source.cameras as usize;
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let per_worker = (target.len() / frame).div_ceil(workers);
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for (i, part) in target.chunks_mut(per_worker * frame).enumerate() {
            let file = &recording;
            let load = move || {
                let mut scratch = ImageBuffer::default();
                for (j, image) in part.chunks_exact_mut(frame).enumerate() {
                    let index = i * per_worker + j;
                    let row = source.start + index / cameras;
                    let camera = index % cameras;
                    let samples = file
                        .read_image_into(camera, row as u64, &mut scratch)
                        .map_err(|error| {
                            format!("camera {}, frame {}: {error}", camera + 1, row + 1)
                        })?;
                    let Samples::Eight(bytes) = samples else {
                        return Err("expected Mono8 samples".to_string());
                    };
                    if image.len() != bytes.len() {
                        return Err("wrong number of samples in a frame".into());
                    }
                    image.copy_from_slice(bytes);
                }
                Ok(())
            };
            handles.push(
                thread::Builder::new()
                    .name("load replay".into())
                    .spawn_scoped(scope, load)
                    .map_err(|e| e.to_string())?,
            );
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| "image reader stopped unexpectedly")??;
        }
        Ok::<_, String>(())
    })?;
    if !recording.is_untouched() {
        return Err("recording changed during decoding".into());
    }
    Ok(())
}

pub(crate) struct Replay {
    pixels: Vec<u8>,
    group_bytes: usize,
    frame_bytes: usize,
}

impl fmt::Debug for Replay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replay")
            .field("bytes", &self.pixels.len())
            .finish_non_exhaustive()
    }
}

impl Replay {
    /// Pulse 1 belongs to group 0. No second clock, camera-specific cursor,
    /// or synthesized row markers can change the stored image.
    pub(crate) fn image(&self, camera: CameraName, pulse: u64) -> &[u8] {
        let groups = self.pixels.len() / self.group_bytes;
        let group = ((pulse - 1) % groups as u64) as usize;
        let start = group * self.group_bytes + camera as usize * self.frame_bytes;
        &self.pixels[start..start + self.frame_bytes]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(cameras: u8, frames: usize) -> Source {
        Source {
            cameras,
            width: 2448,
            height: 2048,
            frames,
            fps: 200.0,
            selected: frames,
            start: 0,
            bytes: 0,
            id: String::new(),
        }
    }

    #[test]
    fn replay_keeps_two_thousand_full_size_images_without_sampling() {
        let mut sources = [clip(2, 1000)];
        select(&mut sources, MAX_SOURCE_BYTES).unwrap();
        assert_eq!((sources[0].start, sources[0].selected), (0, 1000));
        assert_eq!(sources[0].bytes, 10_027_008_000);
    }

    #[test]
    fn replay_slices_are_centered_proportional_and_never_omit_a_clip() {
        let mut sources = [clip(4, 1), clip(4, 11), clip(4, 21), clip(4, 11)];
        let group = sources[0].group_bytes() as u64;
        assert!(select(&mut sources, group * 3).is_err());
        select(&mut sources, group * 12).unwrap();
        assert_eq!(
            sources.each_ref().map(|s| (s.start, s.selected)),
            [(0, 1), (4, 3), (8, 5), (4, 3)]
        );
        assert_eq!(sources.iter().map(|s| s.bytes).sum::<u64>(), group * 12);
    }

    #[test]
    fn replay_keeps_every_camera_in_step_even_if_images_are_taken_out_of_order() {
        let replay = Replay {
            pixels: (0..24).collect(),
            group_bytes: 8,
            frame_bytes: 2,
        };
        assert_eq!(replay.image(CameraName::Camera4, 3), [22, 23]);
        assert_eq!(replay.image(CameraName::Camera2, 1), [2, 3]);
        assert_eq!(replay.image(CameraName::Camera2, 4), [2, 3]);
        assert_eq!(replay.image(CameraName::Camera1, 5), [8, 9]);
    }
}
