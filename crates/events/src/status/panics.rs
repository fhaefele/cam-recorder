use super::StatusStream;
use crate::camera_output::bounded_line;
use std::{
    panic::{self, PanicHookInfo},
    sync::atomic::{AtomicU64, Ordering},
    thread,
};

/// A thread that fails again and again must not use up the stream.
const SHOWN_PANICS: u64 = 10;

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync>;

/// Reports the panics of all threads as lines on stderr, until it is dropped.
///
/// Rust would write them directly. If nobody reads stderr, the failed thread
/// then waits forever, and so does everything that waits for that thread.
pub struct PanicReports {
    before: Option<Hook>,
}

impl PanicReports {
    pub(super) fn start(errors: StatusStream) -> Self {
        let before = panic::take_hook();
        let count = AtomicU64::new(0);
        panic::set_hook(Box::new(move |panic| {
            if count.fetch_add(1, Ordering::Relaxed) < SHOWN_PANICS {
                errors.send_text(describe(panic));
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
