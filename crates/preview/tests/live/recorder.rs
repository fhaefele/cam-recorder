//! A recorder with simulated cameras, and pages without a browser.

use crate::simulation::{Cameras, settings};
use cam_recorder_events::Capacity;
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_preview::{Preview, Reporter, Services, Started, Status};
use serde_json::Value;
use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[path = "page.rs"]
mod page;
pub use page::*;

type Sample = Arc<dyn Fn(u64, CameraName, usize, usize) -> u16 + Send + Sync>;

/// Offers images at 200 Hz on a thread of its own.
pub struct Recorder {
    pub preview: Preview,
    pub reporter: Reporter,
    pub port: u16,
    is_over: Arc<AtomicBool>,
    is_stalled: Arc<AtomicBool>,
    offered: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// `sample` gives the samples of a group, camera, column and row. There are
    /// ten groups, which are offered again and again.
    pub fn start(
        cameras: &[(u8, u64, u64, u16)],
        format: PixelFormat,
        preview: &str,
        sample: impl Fn(u64, CameraName, usize, usize) -> u16 + Send + Sync + 'static,
    ) -> Self {
        Self::start_with(cameras, format, preview, sample, Services::default())
    }

    pub fn start_with(
        cameras: &[(u8, u64, u64, u16)],
        format: PixelFormat,
        preview: &str,
        sample: impl Fn(u64, CameraName, usize, usize) -> u16 + Send + Sync + 'static,
        services: Services,
    ) -> Self {
        let sample: Sample = Arc::new(sample);
        let settings = settings(cameras, format, 200, preview);
        let source = Cameras::new(&settings, 10);
        let groups: Vec<_> = (0..10)
            .map(|group| {
                source
                    .group(|camera, x, y| sample(group, camera, x, y))
                    .unwrap()
            })
            .collect();
        let started = Preview::start_with(&settings, "/runs/run-7".as_ref(), services);
        let Started {
            preview,
            mut feed,
            reporter,
        } = started.unwrap_or_else(|failure| panic!("{}", failure.message));
        let port = preview.url().trim_end_matches('/').rsplit(':').next();
        let port = port.unwrap().parse().unwrap();
        let (is_over, is_stalled) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        let offered = Arc::<AtomicU64>::default();
        let thread = thread::spawn({
            let is_over = Arc::clone(&is_over);
            let (is_stalled, offered) = (Arc::clone(&is_stalled), Arc::clone(&offered));
            move || {
                while !is_over.load(Ordering::Relaxed) {
                    if !is_stalled.load(Ordering::Relaxed) {
                        let number = offered.fetch_add(1, Ordering::Relaxed);
                        feed.offer(&groups[number as usize % 10]);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });
        Self {
            preview,
            reporter,
            port,
            is_over,
            is_stalled,
            offered,
            thread: Some(thread),
        }
    }

    pub fn stall(&self, is_stalled: bool) {
        self.is_stalled.store(is_stalled, Ordering::Relaxed);
    }

    pub fn offered(&self) -> u64 {
        self.offered.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> Value {
        get(self.port, "/api/state").json()
    }

    /// The preview, after the cameras were stopped.
    pub fn finish(mut self) -> Preview {
        self.is_over.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
        self.preview
    }
}

pub fn status(state: &'static str) -> Status {
    Status {
        state,
        publishing: 1,
        capacity: Capacity {
            recording_capacity: NonZeroU64::new(3).unwrap(),
            outstanding_segments: 2,
        },
        last_decline: None,
        timing: None,
        omitted_warnings: 0,
        warnings: Vec::new(),
    }
}
