//! The only thread that asks the disk about the run directory.
//!
//! Listing a directory can take as long as the file system likes, so nobody who
//! takes images may do it.

use std::{
    io,
    num::NonZeroU64,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, SystemTime},
};

use cam_recorder_config::AppliedSession;
use cam_recorder_model::RunId;
use cam_recorder_output::{RunDirectory, SegmentReservation};

pub(crate) enum FilesOrder {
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
        thread.spawn(move || {
            for order in received {
                if let Some(result) = follow(&mut run, order) {
                    answer(result);
                }
            }
            // Nobody may be waiting for it any more.
            let _ = give_back.send(run);
        })?;
        Ok(Self { orders, returned })
    }

    /// Without its thread no answer comes, which the session notices by itself.
    pub fn order(&self, order: FilesOrder) {
        let _ = self.orders.send(order);
    }

    /// The directory, unless the disk still keeps the thread after `limit`.
    pub fn close(self, limit: Duration) -> Option<RunDirectory> {
        drop(self.orders);
        self.returned.recv_timeout(limit).ok()
    }
}

pub(crate) fn follow(run: &mut RunDirectory, order: FilesOrder) -> Option<FilesAnswer> {
    match order {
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
