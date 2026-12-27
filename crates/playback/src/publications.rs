//! The recorder offers only the files it published. Neither the browser nor a
//! directory scan chooses a path. A browser can pin a publication while the
//! recorder reuses its slot. The session never waits for a reader.

use crate::{Clip, RecordingId, session_log::Evidence};
use cam_recorder_events::{Decision, Event, EventBody, Request, SegmentRef};
use cam_recorder_recording::FileState;
use std::{
    collections::BTreeMap,
    fs::Metadata,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

// Path, event ID and hardware description together take at most 24 KiB per
// recording. Usually all recordings share a single hardware description.
const MAX_RECORDINGS: u64 = 2048;
const MAX_PATH: usize = 4096;
const MAX_HARDWARE: usize = 16 << 10;

/// The session's end of an embedded [Player](crate::Player).
pub struct Publications {
    run: Arc<Run>,
    hardware: Option<Hardware>,
    pending: BTreeMap<String, Capture>,
    // The session has its own index, so even a late fault does not have
    // to acquire a slot lock held by a suspended HTTP worker.
    retained: BTreeMap<String, Arc<Publication>>,
    announced: Option<Capture>,
}

struct Hardware {
    acquisition: NonZeroU64,
    revision: u64,
    cameras: Arc<[u8]>,
}

struct Capture {
    request: Request,
    invalidated: OnceLock<String>,
    cameras: Arc<[u8]>,
}

impl Capture {
    fn matches(&self, published: &SegmentRef) -> bool {
        matches!(&self.request.decision, Decision::Accepted { segment, .. } if segment == published)
    }
}

struct Publication {
    id: RecordingId,
    path: PathBuf,
    file: FileState,
    capture: Capture,
}

pub(crate) struct Run {
    recordings: Box<[Mutex<Option<Arc<Publication>>>]>,
    last: AtomicU64,
    omitted: AtomicU64,
    paused: AtomicBool,
    occupied: AtomicBool,
}

impl Publications {
    pub(crate) fn new() -> Self {
        Self {
            run: Arc::new(Run {
                recordings: (0..MAX_RECORDINGS).map(|_| Mutex::default()).collect(),
                last: AtomicU64::new(0),
                omitted: AtomicU64::new(0),
                paused: AtomicBool::new(false),
                occupied: AtomicBool::new(false),
            }),
            hardware: None,
            pending: BTreeMap::new(),
            retained: BTreeMap::new(),
            announced: None,
        }
    }

    pub(crate) fn run(&self) -> Arc<Run> {
        Arc::clone(&self.run)
    }

    /// Retain the acquisition that accepted each request, even if another
    /// acquisition is running by the time the writer finishes.
    pub fn observe(&mut self, event: &Event) {
        if self.announced.take().is_some() {
            // The writer had no file identity for the preceding completion.
            self.run.omit();
        }
        match &event.body {
            EventBody::HardwareConfiguration(hardware) => {
                self.hardware = serde_json::to_vec(&hardware.cameras)
                    .ok()
                    .filter(|data| data.len() <= MAX_HARDWARE)
                    .map(|data| Hardware {
                        acquisition: event.acquisition_index,
                        revision: event.configuration_revision,
                        cameras: data.into(),
                    });
            }
            EventBody::Request(request) => {
                if let Decision::Accepted { segment, .. } = &request.decision
                    && self.pending.len() < MAX_RECORDINGS as usize
                    && segment.event_id.as_str().len() <= MAX_PATH
                    && let Some(hardware) = &self.hardware
                    && hardware.acquisition == segment.capture_acquisition_index
                    && hardware.revision == segment.configuration_revision
                {
                    self.pending.insert(
                        segment.event_id.to_string(),
                        Capture {
                            request: request.as_ref().clone(),
                            invalidated: OnceLock::new(),
                            cameras: Arc::clone(&hardware.cameras),
                        },
                    );
                }
            }
            EventBody::IntegrityFault(fault) => {
                if let Some(segment) = &fault.segment {
                    let key = segment.event_id.as_str();
                    let capture = self
                        .pending
                        .get(key)
                        .or_else(|| self.retained.get(key).map(|p| &p.capture));
                    if let Some(capture) = capture.filter(|c| c.matches(segment)) {
                        let reason: String = fault.fault.reason.chars().take(512).collect();
                        let _ = capture
                            .invalidated
                            .set(format!("The session invalidated this recording. {reason}"));
                    }
                }
            }
            EventBody::WriterComplete(written) => {
                self.announced = self
                    .pending
                    .remove(written.segment.event_id.as_str())
                    .filter(|capture| capture.matches(&written.segment));
                if self.announced.is_none() {
                    self.run.omit();
                }
            }
            EventBody::WriterFailure(_) | EventBody::SegmentIncomplete(_) => {
                if let Some(segment) = event.body.segment() {
                    self.pending.remove(segment.event_id.as_str());
                }
            }
            _ => {}
        }
    }

    /// Immediately after writer-complete, with metadata from the writer's
    /// still open handle. Never look up the path on the session thread.
    pub fn published(&mut self, path: &Path, metadata: &Metadata, segment: &SegmentRef) {
        let Some(capture) = self.announced.take() else {
            return;
        };
        let file = FileState::of(metadata);
        if !capture.matches(segment)
            || !metadata.is_file()
            || file.identity().is_none()
            || path.as_os_str().len() > MAX_PATH
        {
            self.run.omit();
            return;
        }
        let Some(number) = self.run.last.load(Ordering::Relaxed).checked_add(1) else {
            self.run.omit();
            return;
        };
        let id = RecordingId(number);
        let publication = Arc::new(Publication {
            id,
            path: path.into(),
            file,
            capture,
        });
        // Only this end writes. Reader contention can omit a listing but
        // cannot delay the session, even if the HTTP worker is suspended.
        let Ok(mut slot) = self.run.slot(id).try_lock() else {
            self.run.omit();
            return;
        };
        let previous = slot.replace(Arc::clone(&publication));
        drop(slot);
        if let Some(previous) = previous {
            if let Decision::Accepted { segment, .. } = &previous.capture.request.decision {
                let key = segment.event_id.as_str();
                if self.retained.get(key).is_some_and(|p| p.id == previous.id) {
                    self.retained.remove(key);
                }
            }
            self.run.omit();
        }
        self.retained
            .insert(segment.event_id.to_string(), publication);
        self.run.last.store(number, Ordering::Release);
    }

    /// Prevent new file reads while the session needs recording resources.
    pub fn pause(&self, paused: bool) {
        self.run.paused.store(paused, Ordering::Release);
    }
}

impl Run {
    fn omit(&self) {
        self.omitted.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn warning(&self) -> Option<String> {
        let count = self.omitted.load(Ordering::Relaxed);
        (count != 0).then(|| format!(
            "{count} publications omitted from Player. It can list {MAX_RECORDINGS} recordings with verified identities. Use the standalone viewer for the whole run."
        ))
    }

    fn slot(&self, id: RecordingId) -> &Mutex<Option<Arc<Publication>>> {
        &self.recordings[(id.0 % MAX_RECORDINGS) as usize]
    }

    fn publication(&self, id: RecordingId) -> Option<Arc<Publication>> {
        let slot = self.slot(id).lock().unwrap_or_else(PoisonError::into_inner);
        slot.as_ref()
            .filter(|published| published.id == id)
            .cloned()
    }

    /// Available even when the file is already open or a slow browser
    /// occupies the single rendering slot.
    pub(crate) fn invalidation(&self, id: RecordingId) -> Result<Option<String>, &'static str> {
        let publication = self.publication(id).ok_or("recording no longer listed")?;
        Ok(publication.capture.invalidated.get().cloned())
    }

    pub(crate) fn range(&self) -> std::ops::RangeInclusive<u64> {
        let last = self.last.load(Ordering::Acquire);
        last.saturating_sub(MAX_RECORDINGS - 1).max(1)..=last
    }

    pub(crate) fn path(&self, id: RecordingId) -> Option<PathBuf> {
        Some(self.publication(id)?.path.clone())
    }

    pub(crate) fn clip(&self, collection: Arc<str>, id: RecordingId) -> Result<Clip, String> {
        let published = self
            .publication(id)
            .ok_or("recording not in the Player list")?;
        let path = &published.path;
        let current = path.symlink_metadata().map_err(|error| error.to_string())?;
        if !current.is_file() || FileState::of(&current) != published.file {
            return Err("the published recording was changed or replaced".into());
        }
        let capture = &published.capture;
        let evidence = Evidence::Captured(&capture.request, &capture.cameras);
        Clip::published(path, published.file, evidence, (collection, id))
    }

    /// The low-priority HTTP worker holds this through opening, rendering and
    /// sending the entire answer. It never waits behind another browser.
    pub(crate) fn enter(self: &Arc<Self>) -> Option<Visit> {
        self.occupied
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Visit(Arc::clone(self)))
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
}

pub(crate) struct Visit(Arc<Run>);

impl Drop for Visit {
    fn drop(&mut self) {
        self.0.occupied.store(false, Ordering::Release);
    }
}
