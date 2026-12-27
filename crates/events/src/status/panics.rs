use super::StatusStream;
use crate::camera_output::bounded_line;
use std::{
    panic::{self, PanicHookInfo},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::Duration,
};

/// A thread that fails again and again must not use up the stream.
const SHOWN_PANICS: u64 = 10;

const PATIENCE: Duration = Duration::from_millis(250);

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync>;

/// See [`RecordStatus::report_panics`](super::RecordStatus::report_panics).
/// Dropping this waits for panics that are being reported, and leaves later ones
/// to the hook from before.
pub(super) struct PanicReports {
    before: Option<Hook>,
}

impl PanicReports {
    pub(super) fn start(errors: StatusStream) -> Self {
        let before = panic::take_hook();
        let count = AtomicU64::new(0);
        let is_stalled = AtomicBool::new(false);
        panic::set_hook(Box::new(move |panic| {
            if count.fetch_add(1, Ordering::Relaxed) < SHOWN_PANICS {
                errors.send_text(describe(panic));
                if !is_stalled.load(Ordering::Relaxed) && errors.wait(PATIENCE).is_some() {
                    is_stalled.store(true, Ordering::Relaxed);
                }
            } else {
                errors.leave_out(1);
            }
        }));
        Self {
            before: Some(before),
        }
    }
}

impl Drop for PanicReports {
    fn drop(&mut self) {
        // Changing the hook in a panic would end the process at once.
        if let Some(before) = self.before.take()
            && !thread::panicking()
        {
            panic::set_hook(before);
        }
    }
}

fn describe(panic: &PanicHookInfo<'_>) -> String {
    let thread = thread::current();
    let name = thread.name().unwrap_or("without a name");
    let place = panic.location().map(ToString::to_string);
    let message = panic.payload_as_str().unwrap_or("no message");
    bounded_line(&format!(
        "Internal error in thread {name} at {}: {message}",
        place.as_deref().unwrap_or("an unknown place")
    ))
}
