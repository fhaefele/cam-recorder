use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use crate::StopSignals;

/// How long a stop can wait until it is noticed.
const LOOK_INTERVAL: Duration = Duration::from_millis(10);

/// Work that can take long or never end, on a thread of its own.
///
/// Disks, terminals and drivers can keep a thread waiting without a limit. If the thread
/// that receives the inputs waited for them itself, no signal could end the process. So it
/// starts a step and waits for that or for a stop, whichever comes first:
///
/// ```no_run
/// # fn search() -> Vec<String> { Vec::new() }
/// # fn session(signals: &cam_recorder_requests::StopSignals) -> std::io::Result<()> {
/// use cam_recorder_requests::Step;
///
/// let step = Step::start("camera-search", search)?;
/// match step.unless_stopped(signals) {
///     Ok(cameras) => println!("{} cameras", cameras.len()),
///     // `inputs` has the reason. The search goes on until the process ends.
///     Err(_unfinished) => return Ok(()),
/// }
/// # Ok(())
/// # }
/// ```
///
/// Nothing can interrupt the work. After a stop its result is dropped as soon as it is
/// there, on either thread. If the work changes something that has to be undone, such as an
/// open camera, dropping the result has to do that, and the process should give it some time
/// with [`within`](Self::within).
#[derive(Debug)]
pub struct Step<T>(Receiver<thread::Result<T>>);

impl<T: Send + 'static> Step<T> {
    /// Install the [`StopSignals`] before, because threads inherit how signals are treated.
    pub fn start(name: &str, work: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let (sender, result) = mpsc::sync_channel(1);
        thread::Builder::new().name(name.into()).spawn(move || {
            // Nobody waits for the result any more if this fails.
            let _ = sender.send(catch_unwind(AssertUnwindSafe(work)));
        })?;
        Ok(Self(result))
    }

    /// Waits for the result. If the session should end before that, or already should, the
    /// step comes back. A panic of the work goes on in this thread.
    pub fn unless_stopped(self, signals: &StopSignals) -> Result<T, Self> {
        while !signals.is_stopping() {
            if let Some(result) = self.wait(LOOK_INTERVAL) {
                return Ok(result);
            }
        }
        Err(self)
    }

    /// Waits for the result no longer than `limit`, whether the session should end or not.
    pub fn within(self, limit: Duration) -> Option<T> {
        self.wait(limit)
    }

    fn wait(&self, limit: Duration) -> Option<T> {
        match self.0.recv_timeout(limit) {
            Ok(Ok(result)) => Some(result),
            Ok(Err(panic)) => resume_unwind(panic),
            // The thread always sends something, so this is only the time limit.
            Err(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_gives_its_result_or_its_panic() {
        let forever = Duration::from_secs(60);
        assert_eq!(Step::start("step", || 7).unwrap().within(forever), Some(7));
        let step = Step::start("step", || -> u8 { panic!("a synthetic fault") }).unwrap();
        assert!(catch_unwind(AssertUnwindSafe(|| step.within(forever))).is_err());
        let (_open, never) = mpsc::channel::<()>();
        let step = Step::start("step", move || never.recv()).unwrap();
        assert!(step.within(Duration::from_millis(1)).is_none());
    }
}
