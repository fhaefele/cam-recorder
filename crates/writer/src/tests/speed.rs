//! How long a recording of full size takes. Run it alone and in release mode:
//!
//! ```text
//! TMPDIR=/var/tmp cargo test --release -p cam-recorder-writer speed -- --ignored --nocapture
//! ```
//!
//! It needs 6 GB of memory and up to 4 GB of disk, and `SPEED_KEEP` names a
//! directory that gets the recordings. `SPEED_THREADS` selects the number of
//! writer threads (default 8), `SPEED_PAIRS` the number of frame pairs (480).
//! `SPEED_RUNS` repeats both cases in one process (default 1).

use std::{
    env, fs, io,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, PixelFormat};

use super::rig::{Images, Rig, Setup};
use crate::{
    Publication,
    probe::{Probe, Step},
};

fn setting(key: &str, default: u32) -> u32 {
    let value = env::var(key).map_or(default, |value| value.parse().unwrap());
    assert!(value > 0, "{key} must be positive");
    value
}

/// Writes down when the steps were reached.
struct Clock {
    started: Instant,
    steps: Arc<Mutex<Vec<String>>>,
}

impl Probe for Clock {
    fn reached(&self, step: Step) -> io::Result<()> {
        if !matches!(step, Step::ChunkWritten) {
            let seconds = self.started.elapsed().as_secs_f64();
            let text = format!("{step:?} {seconds:.2}");
            self.steps.lock().unwrap().push(text);
        }
        Ok(())
    }
}

fn textured(shape: ImageShape, seed: u64) -> Vec<u8> {
    let format = shape.format();
    let mut noise = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed + 1);
    let mut bytes = Vec::with_capacity(shape.bytes());
    for row in 0..shape.height() {
        for column in 0..shape.width() {
            noise ^= noise << 13;
            noise ^= noise >> 7;
            noise ^= noise << 17;
            let pattern = 60 + (column / 40 + row / 30 + seed as usize * 7) % 90;
            let grain = (noise & 7) + ((noise >> 8) & 7) + ((noise >> 16) & 7);
            let sample = pattern as u16 + grain as u16;
            match format {
                PixelFormat::Mono8 => bytes.push(sample as u8),
                _ => bytes.extend((sample << 8).to_le_bytes()),
            }
        }
    }
    bytes
}

fn dark(shape: ImageShape, seed: u64) -> Vec<u8> {
    let mut bytes = vec![0; shape.bytes()];
    // A few hot pixels.
    for pixel in 0..200 {
        let place = (pixel * 7_919 + seed) * 613 % shape.bytes() as u64;
        bytes[place as usize] = 0x10;
    }
    bytes
}

/// Repeats a few images. Each gets its number, so that all are different.
fn repeated(make: fn(ImageShape, u64) -> Vec<u8>, shape: ImageShape) -> Images {
    let images: Vec<_> = (0..8).map(|seed| make(shape, seed)).collect();
    Box::new(move |group, camera, _, bytes| {
        let number = group.wrapping_mul(4) + camera as u64;
        bytes.clear();
        bytes.extend(&images[number as usize % images.len()]);
        bytes[..16].fill(0);
        bytes[..8].copy_from_slice(&(number << 4).to_be_bytes());
    })
}

#[test]
#[ignore = "takes minutes and gigabytes"]
fn full_size_recordings() {
    let pairs = setting("SPEED_PAIRS", 480);
    let threads = setting("SPEED_THREADS", 8);
    for _ in 0..setting("SPEED_RUNS", 1) {
        run(pairs, threads);
    }
}

fn run(pairs: u32, threads: u32) {
    let cameras = vec![
        (CameraName::Camera1, 2448, 2048),
        (CameraName::Camera3, 2448, 2048),
    ];
    let keep = env::var("SPEED_KEEP").ok();
    for (name, make, format) in [
        ("dark", dark as fn(_, _) -> _, PixelFormat::Mono8),
        ("textured", textured, PixelFormat::Mono8),
    ] {
        let mut rig = Rig::new(Setup {
            cameras: cameras.clone(),
            format,
            pre: pairs / 2,
            post: pairs - pairs / 2,
            capacity: 1,
            level: 4,
        });
        rig.threads = (threads as usize).try_into().unwrap();
        let shape = rig.shape(CameraName::Camera1);
        rig = rig.with_images(repeated(make, shape));
        let (reservation, handoff) = rig.record();
        let steps = Arc::default();
        let clock = Clock {
            started: Instant::now(),
            steps: Arc::clone(&steps),
        };
        let publication = rig.store_handoff(reservation, handoff, Arc::new(clock));
        let Publication::Complete(event) = publication else {
            panic!("{publication:?}");
        };
        let bytes = fs::metadata(&event.path).unwrap().len();
        println!(
            "{name} {format} {threads} threads: {:.4} s for {} MB in {} MB ({})",
            event.write_duration_seconds.as_secs_f64(),
            event.uncompressed_bytes / 1_000_000,
            bytes / 1_000_000,
            steps.lock().unwrap().join(", "),
        );
        if let Some(keep) = &keep {
            fs::rename(&event.path, Path::new(keep).join(format!("{name}.h5"))).unwrap();
        }
        drop(rig);
        if let Ok(status) = fs::read_to_string("/proc/self/status")
            && let Some(rss) = status.lines().find(|line| line.starts_with("VmRSS:"))
        {
            println!("{rss}");
        }
    }
}
