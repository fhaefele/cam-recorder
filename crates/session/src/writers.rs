//! The threads that write recordings.

use std::{
    any::Any,
    collections::HashMap,
    io,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use cam_recorder_events::WriterFailure;
use cam_recorder_output::SegmentReservation;
use cam_recorder_segments::{Segment, SegmentOutcome};
use cam_recorder_writer::{
    CapturedImage, Publication, PublishedFile, SessionRecord, Written, write_segment,
};

use crate::permission::Permission;

/// A segment and everything that its file needs.
///
/// The slot stays with the session, so whatever happens to a writer costs no slot for good.
pub(crate) struct WriteJob {
    /// Of the recording. All answers repeat it.
    pub number: u64,
    pub reservation: SegmentReservation,
    pub segment: Segment<CapturedImage>,
    pub outcome: SegmentOutcome,
    pub record: Arc<SessionRecord>,
    pub threads: NonZeroUsize,
}

/// What to do with a file that is written and verified.
#[derive(Debug)]
pub(crate) enum WriterOrder {
    /// Give it its final name if the permission still holds.
    Publish(Arc<Permission>),
    /// Something has spoken against the recording since.
    Rewrite(SegmentOutcome),
}

#[derive(Debug)]
pub(crate) enum WriterAnswer {
    /// The file is verified and has only its temporary name. The writer waits for an order.
    /// This comes again if a permission was withdrawn.
    Stored,
    /// The permission was used, and this became of the recording. Its images are released.
    Finished(Publication, Option<Box<PublishedFile>>),
    /// There is no recording. Its images are released.
    Failed(WriterFailure),
}

pub(crate) struct Writers {
    jobs: Sender<(WriteJob, Receiver<WriterOrder>)>,
    orders: HashMap<u64, Sender<WriterOrder>>,
}

impl Writers {
    pub fn start(
        count: u64,
        answer: impl Fn(u64, WriterAnswer) + Clone + Send + 'static,
    ) -> io::Result<Self> {
        let (jobs, received) = mpsc::channel::<(WriteJob, Receiver<WriterOrder>)>();
        let received = Arc::new(Mutex::new(received));
        for index in 1..=count {
            let received = Arc::clone(&received);
            let answer = answer.clone();
            let thread = thread::Builder::new().name(format!("writer-{index}"));
            thread.spawn(move || {
                loop {
                    // The lock ends with this statement, so another thread can wait.
                    let next = received
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                    let Ok((job, orders)) = next else { return };
                    let number = job.number;
                    work(job, &orders, &|result| answer(number, result));
                }
            })?;
        }
        Ok(Self {
            jobs,
            orders: HashMap::new(),
        })
    }

    pub fn write(&mut self, job: WriteJob) {
        let (sender, orders) = mpsc::channel();
        self.orders.insert(job.number, sender);
        // The threads end only after this.
        let _ = self.jobs.send((job, orders));
    }

    pub fn order(&mut self, number: u64, order: WriterOrder) {
        if let Some(orders) = self.orders.get(&number) {
            let _ = orders.send(order);
        }
    }

    pub fn forget(&mut self, number: u64) {
        self.orders.remove(&number);
    }
}

/// Writes a segment and follows the orders about it until it has its last name.
pub(crate) fn work(job: WriteJob, orders: &Receiver<WriterOrder>, answer: &dyn Fn(WriterAnswer)) {
    let segment = job.segment.identity.clone();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut written = write(job)?;
        loop {
            answer(WriterAnswer::Stored);
            // Without a session nobody can permit anything. The file keeps its name.
            let Ok(order) = orders.recv() else {
                return Ok(None);
            };
            match follow(written, order)? {
                Followed::Stored(again) => written = *again,
                Followed::Finished(publication, file) => return Ok(Some((publication, file))),
            }
        }
    }));
    // All images are released here.
    let result = result.unwrap_or_else(|panic| {
        Err(WriterFailure {
            segment,
            error: format!("internal error: {}", message(&*panic)),
        })
    });
    match result {
        Ok(Some((publication, file))) => answer(WriterAnswer::Finished(publication, file)),
        Ok(None) => {}
        Err(failure) => answer(WriterAnswer::Failed(failure)),
    }
}

pub(crate) fn write(job: WriteJob) -> Result<Written, WriterFailure> {
    write_segment(
        job.reservation,
        job.segment,
        job.outcome,
        job.record,
        job.threads,
    )
}

pub(crate) enum Followed {
    Stored(Box<Written>),
    Finished(Publication, Option<Box<PublishedFile>>),
}

pub(crate) fn follow(written: Written, order: WriterOrder) -> Result<Followed, WriterFailure> {
    match order {
        WriterOrder::Publish(permission) => {
            let Some(clearance) = permission.take() else {
                return Ok(Followed::Stored(Box::new(written)));
            };
            let published = written.publish(clearance);
            drop(permission);
            let (publication, file) = published.finish_with_metadata();
            Ok(Followed::Finished(publication, file.map(Box::new)))
        }
        WriterOrder::Rewrite(outcome) => {
            let written = written.rewrite(outcome)?;
            Ok(Followed::Stored(Box::new(written)))
        }
    }
}

pub(crate) fn message(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<&str>().copied();
    let text = text.or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    text.unwrap_or("no message")
}
