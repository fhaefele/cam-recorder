use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::SLOT_WAIT_THRESHOLD;
use cam_recorder_images::{BeginError, CameraPool, Grant, InvalidMessage, SlotWriter};

/// How often a thread that waits for a grant looks whether it should stop.
const CHECK_INTERVAL: Duration = Duration::from_millis(5);

type Current = (u64, Arc<CameraPool>);

/// A queued request must remember which pool it saw, even if the recorder
/// reuses a number. A weak reference lets an earlier return unmap the slots.
#[derive(Debug)]
pub struct Handover {
    pub number: u64,
    pool: Weak<CameraPool>,
}

impl Handover {
    fn matches(&self, (number, pool): &Current) -> bool {
        self.number == *number && self.pool.ptr_eq(&Arc::downgrade(pool))
    }
}

/// The image pool of the recorder while this process has it.
#[derive(Debug, Default)]
pub struct Slots {
    /// With the number of its handover.
    pool: Mutex<Option<Current>>,
    granted: Condvar,
}

impl Slots {
    fn lock(&self) -> MutexGuard<'_, Option<Current>> {
        // It only ever changes as a whole.
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn handover(&self) -> Option<Handover> {
        self.lock().as_ref().map(|(number, pool)| Handover {
            number: *number,
            pool: Arc::downgrade(pool),
        })
    }

    pub fn current(&self, expected: &Handover) -> Option<Arc<CameraPool>> {
        self.lock()
            .as_ref()
            .filter(|pool| expected.matches(pool))
            .map(|(_, pool)| Arc::clone(pool))
    }

    pub fn set(&self, handover: u64, pool: CameraPool) {
        *self.lock() = Some((handover, Arc::new(pool)));
    }

    /// Ends the access to the memory. No capture may run.
    pub fn give_back(&self, expected: &Handover) -> bool {
        self.lock().take_if(|pool| expected.matches(pool)).is_some()
    }

    /// Without a pool the grants are discarded. They were sent before the
    /// recorder learned that the pool was given back.
    pub fn add(&self, grants: Vec<Grant>) -> Result<(), InvalidMessage> {
        if let Some((_, pool)) = &*self.lock() {
            for grant in grants {
                pool.add_grant(grant)?;
            }
            self.granted.notify_all();
        }
        Ok(())
    }

    /// Opens a slot and waits for a grant if there is none. Returns `None` when
    /// `stopped` becomes true first. Only the first sustained wait in this
    /// capture takes `report_wait`.
    pub fn begin<'a>(
        &self,
        pool: &'a CameraPool,
        stopped: impl Fn() -> bool,
        report_wait: &mut Option<impl FnOnce()>,
    ) -> Result<Option<SlotWriter<'a>>, BeginError> {
        // Grants are added under the same lock, so none can come between the
        // attempt and the wait.
        let mut current = self.lock();
        let mut since = None;
        while !stopped() {
            match pool.begin() {
                Ok(slot) => return Ok(Some(slot)),
                Err(BeginError::NoGrantedSlot) => {
                    if let Some(report) = report_wait.take_if(|_| {
                        since.get_or_insert_with(Instant::now).elapsed() >= SLOT_WAIT_THRESHOLD
                    }) {
                        // Never send under the grants lock. A grant can arrive
                        // during the report, so try again before sleeping.
                        drop(current);
                        report();
                        current = self.lock();
                        continue;
                    }
                    let waited = self.granted.wait_timeout(current, CHECK_INTERVAL);
                    current = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use cam_recorder_images::{ImagePool, ImageShape, SlotLayout};
    use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};

    use super::*;

    fn image_pool() -> ImagePool {
        let region = ReadoutRegion::new(0, 0, 40, 20).unwrap();
        let shape = ImageShape::new(region, PixelFormat::Mono8).unwrap();
        let layout = SlotLayout::new(&[(CameraName::ALL[0], shape)].into()).unwrap();
        ImagePool::allocate(layout, 2.try_into().unwrap(), 1 << 20).unwrap()
    }

    #[test]
    fn a_slot_wait_can_receive_a_grant_during_the_notice() {
        let pool = image_pool();
        let (sender, receiver) = UnixStream::pair().unwrap();
        pool.send_to(&sender).unwrap();
        let slots = Slots::default();
        slots.set(1, CameraPool::receive_from(&receiver).unwrap());
        let camera = slots.current(&slots.handover().unwrap()).unwrap();
        let began = Instant::now();
        let mut report = Some(|| {
            assert!(began.elapsed() >= SLOT_WAIT_THRESHOLD);
            assert!(slots.pool.try_lock().is_ok());
            slots.add(vec![pool.grant().unwrap()]).unwrap();
        });
        let stopped = || began.elapsed() >= Duration::from_secs(2);
        assert!(
            slots
                .begin(&camera, stopped, &mut report)
                .unwrap()
                .is_some()
        );
        assert!(report.is_none());
        // Dropping the unfinished writer returned its grant.
        let mut unexpected = Some(|| ());
        assert!(
            slots
                .begin(&camera, stopped, &mut unexpected)
                .unwrap()
                .is_some()
        );
        assert!(unexpected.is_some());
    }

    #[test]
    fn reusing_a_handover_number_does_not_revive_a_queued_request() {
        let pool = image_pool();
        let (sender, receiver) = UnixStream::pair().unwrap();
        let slots = Slots::default();
        let hand_over = || {
            pool.send_to(&sender).unwrap();
            slots.set(1, CameraPool::receive_from(&receiver).unwrap());
            slots.handover().unwrap()
        };
        let old = hand_over();
        assert!(slots.give_back(&old));
        assert!(old.pool.upgrade().is_none());
        let next = hand_over();
        assert!(slots.current(&old).is_none());
        assert!(!slots.give_back(&old));
        assert!(slots.current(&next).is_some());
        assert!(slots.give_back(&next));
    }
}
