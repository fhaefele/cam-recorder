//! The only thread that asks the disk about the run directory.
//!
//! Listing a directory can take as long as the file system likes, so nobody who
//! takes images may do it.

use std::{
    io,
    num::NonZeroU64,
    path::PathBuf,
    sync::{
        Arc, Weak,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use cam_recorder_config::AppliedSession;
use cam_recorder_model::RunId;
use cam_recorder_output::{RunDirectory, SavedSettings, SegmentReservation};

/// Evidence for a possible change of settings. Only a successful camera start
/// can make this revision current.
#[derive(Debug)]
pub struct Snapshot {
    /// May exceed the requested number if another file already took that name.
    pub revision: u32,
    pub path: PathBuf,
    /// Hash of the canonical applied configuration, as in the startup event.
    pub configuration_sha256: String,
}

/// A single write to the run directory. Dropping this handle abandons its
/// answer, even if the worker has yet to finish writing the file.
pub struct PendingSnapshot {
    applied: Option<Arc<AppliedSession>>,
    answer: Receiver<Result<SavedSettings, String>>,
    deadline: Instant,
}

impl PendingSnapshot {
    /// Return the result once, without waiting. A success must be observed before
    /// the deadline. A late file stays on disk and occupies its revision number.
    pub fn poll(&mut self) -> Option<Result<Snapshot, String>> {
        let result = match self.answer.try_recv() {
            _ if Instant::now() >= self.deadline => {
                Err("timed out saving the effective settings".into())
            }
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("the run directory worker stopped".into()),
        };
        let applied = self.applied.take()?;
        Some(result.map(|saved| Snapshot {
            revision: saved.revision,
            path: saved.path,
            configuration_sha256: applied.sha256().into(),
        }))
    }
}

pub(crate) enum FilesOrder {
    /// Reply only to this request, separate from recording reservations.
    Snapshot {
        revision: u32,
        applied: Arc<AppliedSession>,
        reply: Sender<Result<SavedSettings, String>>,
    },
    /// Find a free name for a recording. The answer repeats the number.
    Reserve {
        request: u64,
        /// The number that the recording will have.
        recording: NonZeroU64,
        settings: Arc<AppliedSession>,
        run_id: RunId,
    },
    /// The recording of this name does not come about.
    Release(SegmentReservation),
    /// Is the run directory still where the events say?
    CheckLocation,
}

pub(crate) enum FilesAnswer {
    Reserved {
        request: u64,
        result: Result<SegmentReservation, String>,
    },
    Location(Result<(), String>),
}

pub(crate) struct Files {
    orders: Sender<FilesOrder>,
    worker: thread::JoinHandle<()>,
    /// A ticket can expire or be rejected by Unlock while the worker is
    /// still looking for a name. Count every order until its answer arrives.
    reservations: usize,
    /// Both the worker and the pending answer hold the same settings. Neither
    /// a stalled write nor an uncollected result may be overtaken.
    snapshot: Weak<AppliedSession>,
    /// The thread gives the directory back at its end.
    returned: Receiver<RunDirectory>,
}

impl Files {
    pub fn start(
        mut run: RunDirectory,
        answer: impl Fn(FilesAnswer) + Send + 'static,
    ) -> io::Result<Self> {
        let (orders, received) = mpsc::channel();
        let (give_back, returned) = mpsc::channel();
        let thread = thread::Builder::new().name("run-directory".into());
        let worker = thread.spawn(move || {
            for order in received {
                if let Some(result) = follow(&mut run, order) {
                    answer(result);
                }
            }
            // Nobody may be waiting for it any more.
            let _ = give_back.send(run);
        })?;
        Ok(Self {
            orders,
            worker,
            reservations: 0,
            snapshot: Weak::new(),
            returned,
        })
    }

    pub fn directory_busy(&self) -> bool {
        self.reservations != 0 || self.snapshot_pending() || self.worker.is_finished()
    }

    pub fn snapshot_pending(&self) -> bool {
        self.snapshot.strong_count() != 0
    }

    pub fn save_snapshot(
        &mut self,
        revision: u32,
        applied: AppliedSession,
        deadline: Instant,
    ) -> Result<PendingSnapshot, String> {
        if self.directory_busy() {
            return Err("the run directory worker is unavailable".into());
        }
        let applied = Arc::new(applied);
        self.snapshot = Arc::downgrade(&applied);
        let (reply, answer) = mpsc::channel();
        self.orders
            .send(FilesOrder::Snapshot {
                revision,
                applied: applied.clone(),
                reply,
            })
            .map_err(|_| "the run directory worker stopped")?;
        Ok(PendingSnapshot {
            applied: Some(applied),
            answer,
            deadline,
        })
    }

    /// Without its thread no answer comes, which the session notices by itself.
    pub fn order(&mut self, order: FilesOrder) {
        if matches!(order, FilesOrder::Reserve { .. }) {
            self.reservations += 1;
        }
        let _ = self.orders.send(order);
    }

    pub fn received(&mut self, answer: &FilesAnswer) {
        if matches!(answer, FilesAnswer::Reserved { .. }) {
            self.reservations -= 1;
        }
    }

    /// The directory, unless the disk still keeps the thread after `limit`.
    pub fn close(self, limit: Duration) -> Option<RunDirectory> {
        drop(self.orders);
        self.returned.recv_timeout(limit).ok()
    }
}

pub(crate) fn follow(run: &mut RunDirectory, order: FilesOrder) -> Option<FilesAnswer> {
    match order {
        FilesOrder::Snapshot {
            revision,
            applied,
            reply,
        } => {
            let result = save_snapshot(run, revision, &applied);
            // Once the answer is collected a retry can start immediately.
            drop(applied);
            let _ = reply.send(result);
            None
        }
        FilesOrder::Reserve {
            request,
            recording,
            settings,
            run_id,
        } => {
            let stem = settings.recording_stem(SystemTime::now(), recording, run_id);
            let stem = stem.map_err(|error| error.to_string());
            let reserve = |stem: String| run.reserve(&stem).map_err(|error| error.to_string());
            let result = stem.and_then(reserve);
            Some(FilesAnswer::Reserved { request, result })
        }
        FilesOrder::Release(reservation) => {
            run.release(reservation);
            None
        }
        FilesOrder::CheckLocation => {
            let result = run.check_location().map_err(|error| error.to_string());
            Some(FilesAnswer::Location(result))
        }
    }
}

fn save_snapshot(
    run: &mut RunDirectory,
    revision: u32,
    applied: &AppliedSession,
) -> Result<SavedSettings, String> {
    run.check_location().map_err(|error| error.to_string())?;
    let saved = run
        .save_settings(revision, applied.effective_toml())
        .map_err(|error| error.to_string())?;
    run.check_location().map_err(|error| error.to_string())?;
    Ok(saved)
}
