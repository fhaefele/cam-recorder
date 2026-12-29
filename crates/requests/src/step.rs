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
        Self::start_then(name, move || (work(), || ()))
    }

    /// Like [`Self::start`], but the same thread continues working after it
    /// sends the result. For example, it can send a queue and then drain it.
    /// If nobody is waiting, both values are dropped. A continuation must
    /// also handle the receiver dropping the result just after the send.
    pub fn start_then<F: FnOnce()>(
        name: &str,
        prepare: impl FnOnce() -> (T, F) + Send + 'static,
    ) -> io::Result<Self> {
        let (sender, result) = mpsc::sync_channel(1);
        thread::Builder::new().name(name.into()).spawn(move || {
            match catch_unwind(AssertUnwindSafe(prepare)) {
                Ok((result, run)) => {
                    if sender.send(Ok(result)).is_ok() {
                        run();
                    }
                }
                Err(panic) => {
                    let _ = sender.send(Err(panic));
                }
            }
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
    fn a_continuation_does_not_run_if_setup_was_abandoned() {
        let (release, wait) = mpsc::channel();
        let (ran, observed) = mpsc::channel();
        let step = Step::start_then("setup", move || {
            wait.recv().unwrap();
            ((), move || ran.send(()).unwrap())
        })
        .unwrap();
        drop(step);
        release.send(()).unwrap();
        assert_eq!(
            observed.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn dropping_an_unread_result_releases_the_running_continuation() {
        let (progress, observed) = mpsc::channel();
        let limit = Duration::from_secs(5);
        let step = Step::start_then("setup", move || {
            // The result owns the only sender, like a stream owning its queue.
            let (stream, lines) = mpsc::channel::<()>();
            (stream, move || {
                progress.send("running").unwrap();
                assert_eq!(
                    lines.recv_timeout(limit),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                );
                progress.send("finished").unwrap();
            })
        })
        .unwrap();
        // Wait for delivery, but never take the result out of the step.
        assert_eq!(observed.recv_timeout(limit), Ok("running"));
        drop(step);
        assert_eq!(observed.recv_timeout(limit), Ok("finished"));
    }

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
