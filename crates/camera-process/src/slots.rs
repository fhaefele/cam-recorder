use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use cam_recorder_images::{BeginError, CameraPool, Grant, InvalidMessage, SlotWriter};

/// How often a thread that waits for a grant looks whether it should stop.
const CHECK_INTERVAL: Duration = Duration::from_millis(5);

/// The image pool of the recorder while this process has it.
#[derive(Debug, Default)]
pub struct Slots {
    pool: Mutex<Option<Arc<CameraPool>>>,
    granted: Condvar,
}

impl Slots {
    fn lock(&self) -> MutexGuard<'_, Option<Arc<CameraPool>>> {
        // It only ever changes as a whole.
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn current(&self) -> Option<Arc<CameraPool>> {
        self.lock().clone()
    }

    pub fn set(&self, pool: CameraPool) {
        *self.lock() = Some(Arc::new(pool));
    }

    /// Ends the access to the memory. No capture may run.
    pub fn give_back(&self) {
        *self.lock() = None;
    }

    /// Without a pool the grants are discarded. They were sent before the
    /// recorder learned that the pool was given back.
    pub fn add(&self, grants: Vec<Grant>) -> Result<(), InvalidMessage> {
        if let Some(pool) = &*self.lock() {
            for grant in grants {
                pool.add_grant(grant)?;
            }
            self.granted.notify_all();
        }
        Ok(())
    }

    /// Opens a slot and waits for a grant if there is none. Returns `None` when
    /// `stopped` becomes true first.
    pub fn begin<'a>(
        &self,
        pool: &'a CameraPool,
        stopped: impl Fn() -> bool,
    ) -> Result<Option<SlotWriter<'a>>, BeginError> {
        // Grants are added under the same lock, so none can come between the
        // attempt and the wait.
        let mut current = self.lock();
        while !stopped() {
            match pool.begin() {
                Ok(slot) => return Ok(Some(slot)),
                Err(BeginError::NoGrantedSlot) => {
                    let waited = self.granted.wait_timeout(current, CHECK_INTERVAL);
                    current = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}
