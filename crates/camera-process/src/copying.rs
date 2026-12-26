use std::{
    collections::BTreeMap,
    io,
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    thread::{Builder, Scope},
};

use cam_recorder_camera_protocol::{CameraError, FailedImage, ImageStatus};
use cam_recorder_images::{SlotLayout, SlotWriter};
use cam_recorder_model::CameraName;

use crate::CapturedImage;

/// Threads that copy besides the one that receives the images. The memory of the
/// computer limits the copies, and more threads made them no faster.
const HELPERS: usize = 3;

/// Threads that copy images during a whole capture.
///
/// Each thread takes the next part of any image until none is left. The one that
/// receives the images copies as well, so a helper that gets no processor for a
/// while delays the group only if it has begun with a part.
#[derive(Debug)]
pub struct Copying<'a, I> {
    /// Every part of every image.
    parts: Vec<(CameraName, usize)>,
    /// Helpers read it while they copy. Whoever gets it for writing knows that they
    /// are ready.
    group: RwLock<Option<Group<'a, I>>>,
    round: Mutex<Round>,
    changed: Condvar,
}

#[derive(Debug)]
struct Group<'a, I> {
    slot: SlotWriter<'a>,
    images: BTreeMap<CameraName, I>,
    /// The first of the parts that no thread has taken yet.
    next: AtomicUsize,
}

#[derive(Debug, Default)]
struct Round {
    /// Counts the groups.
    number: u64,
    ended: bool,
}

impl<'a, I: CapturedImage> Copying<'a, I> {
    pub fn new(layout: &SlotLayout) -> Self {
        let parts = layout
            .shapes()
            .flat_map(|(camera, shape)| (0..shape.parts()).map(move |part| (camera, part)));
        Self {
            parts: parts.collect(),
            group: RwLock::new(None),
            round: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Starts the helpers. They end when the result is dropped.
    pub fn start_helpers<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
    ) -> io::Result<Helpers<'scope, 'a, I>> {
        // Also ends those that were started before one that could not be.
        let helpers = Helpers(self);
        for _ in 0..HELPERS {
            let helper = Builder::new().name("copy images".to_owned());
            helper.spawn_scoped(scope, || self.help())?;
        }
        Ok(helpers)
    }

    /// Copies all images into the slot. Only one thread may call this.
    pub fn copy(&self, slot: SlotWriter<'a>, images: BTreeMap<CameraName, I>) -> Copied<'a, I> {
        *self.write() = Some(Group {
            slot,
            images,
            next: AtomicUsize::new(0),
        });
        self.round().number += 1;
        self.changed.notify_all();
        if let Some(group) = &*self.read() {
            self.copy_parts(group);
        }
        // Waits for the helpers that still copy.
        let Some(Group { slot, images, .. }) = self.write().take() else {
            unreachable!("only this method takes the group");
        };
        let mut failed = BTreeMap::new();
        for (&camera, image) in &images {
            // Trying again tells why an image could not be copied.
            if let Some(target) = slot.image(camera)
                && !target.is_complete()
                && let Err(error) = target.fill(image.pixels())
            {
                let image = FailedImage {
                    number: Some(image.facts().number),
                    status: ImageStatus::Incomplete,
                    error_code: None,
                    error: CameraError::failed(error),
                };
                failed.insert(camera, image);
            }
        }
        Copied {
            slot,
            images,
            failed,
        }
    }

    fn copy_parts(&self, group: &Group<'a, I>) {
        while let Some(&(camera, part)) = self.parts.get(group.next.fetch_add(1, Relaxed)) {
            if let Some(image) = group.images.get(&camera)
                && let Some(target) = group.slot.image(camera)
            {
                // The image stays incomplete then, which is noticed at the end.
                let _ = target.fill_part(part, image.pixels());
            }
        }
    }

    fn help(&self) {
        let mut seen = 0;
        loop {
            let mut round = self.round();
            while round.number == seen && !round.ended {
                round = self
                    .changed
                    .wait(round)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if round.ended {
                return;
            }
            seen = round.number;
            drop(round);
            // Too late if the others have copied everything.
            if let Some(group) = &*self.read() {
                self.copy_parts(group);
            }
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Option<Group<'a, I>>> {
        self.group.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Option<Group<'a, I>>> {
        // It only ever changes as a whole.
        self.group.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn round(&self) -> MutexGuard<'_, Round> {
        self.round.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What is left after the copy of a group.
#[derive(Debug)]
pub struct Copied<'a, I> {
    pub slot: SlotWriter<'a>,
    pub images: BTreeMap<CameraName, I>,
    /// Those that are not in the slot.
    pub failed: BTreeMap<CameraName, FailedImage>,
}

/// Ends the helpers when it is dropped, also in a panic. Their scope waits for them.
#[derive(Debug)]
pub struct Helpers<'c, 'a, I: CapturedImage>(&'c Copying<'a, I>);

impl<I: CapturedImage> Drop for Helpers<'_, '_, I> {
    fn drop(&mut self) {
        self.0.round().ended = true;
        self.0.changed.notify_all();
    }
}
