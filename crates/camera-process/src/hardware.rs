use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
};

use cam_recorder_camera_protocol::{CameraError, MonotonicNanos, Switched};

use crate::{Cameras, alarm::SafeOutputs};

/// Open cameras whose outputs can be forbidden for good.
///
/// When the process has to end, another thread may be about to switch an output
/// on. It looks before and after switching. If the output was forbidden in
/// between, it switches it off again, whichever of both reached the board last.
pub struct Hardware<C> {
    pub cameras: C,
    forbidden: AtomicBool,
}

impl<C: Cameras> Hardware<C> {
    pub fn new(cameras: C) -> Self {
        Self {
            cameras,
            forbidden: AtomicBool::new(false),
        }
    }

    pub fn start_triggers(&self) -> Result<(), CameraError> {
        self.check()?;
        self.cameras.start_triggers()?;
        self.check().inspect_err(|_| self.stop_triggers())
    }

    pub fn raise_acknowledgement(&self) -> Result<Switched, CameraError> {
        self.check()?;
        let switched = self.acknowledge(true)?;
        match self.check() {
            Ok(()) => Ok(switched),
            Err(error) => {
                self.lower_acknowledgement();
                Err(error)
            }
        }
    }

    pub fn acknowledge(&self, high: bool) -> Result<Switched, CameraError> {
        let started = MonotonicNanos::now();
        self.cameras.set_acknowledgement(high)?;
        Ok(Switched {
            started,
            completed: MonotonicNanos::now(),
        })
    }

    fn check(&self) -> Result<(), CameraError> {
        if self.forbidden.load(SeqCst) {
            let text = "the camera process is ending";
            return Err(CameraError::NotPossibleNow(text.to_owned()));
        }
        Ok(())
    }
}

/// Failures are not reported here. The recorder is gone, or it learns from the end
/// of the process that the state is unknown.
impl<C: Cameras> SafeOutputs for Hardware<C> {
    fn forbid(&self) {
        self.forbidden.store(true, SeqCst);
    }

    fn lower_acknowledgement(&self) {
        let _ = self.cameras.set_acknowledgement(false);
    }

    fn stop_triggers(&self) {
        let _ = self.cameras.stop_triggers();
    }
}

impl<C> fmt::Debug for Hardware<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hardware")
            .field("forbidden", &self.forbidden)
            .finish_non_exhaustive()
    }
}
