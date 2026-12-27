//! Everything that asks the recorder to begin or to stop.
//!
//! - [`Keyboard`] reads a terminal and sends one [`Input`] for each press.
//! - [`StopSignals`] sends an [`Input`] for signals that would end the process.
//! - [`refuse_too_large_files`] turns the signal for a file that is too large into an error.
//! - [`Step`] is work that can block, while its caller still notices a stop.
//! - [`FrontInput`] turns samples of Front GPI0 into requests. It is a plain value
//!   without a thread, for whoever receives the samples.
//!
//! None of them decides whether a request is accepted. They tell when they noticed it, so
//! that the session can refuse a request from before it was armed even if it learns about
//! it later.
//!
//! ```no_run
//! # fn session(recording: &cam_recorder_config::Recording) -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::mpsc::TryRecvError;
//!
//! use cam_recorder_requests::{Input, Keyboard, StopSignals};
//!
//! // Keep `signals` until all recordings are written. Without it, the next signal
//! // ends the process.
//! let (signals, inputs) = StopSignals::install()?;
//! let keyboard = Keyboard::open(std::io::stdin(), &recording.keyboard_binding, &signals)?;
//! loop {
//!     // Between two frame groups, without waiting:
//!     match inputs.try_recv() {
//!         Ok(Input::Request(request)) => println!("requested at {:?}", request.detected),
//!         Ok(Input::Stop(_) | Input::Failed(_)) => break,
//!         Err(TryRecvError::Empty) => {}
//!         Err(error @ TryRecvError::Disconnected) => return Err(error.into()),
//!     }
//! }
//! // Stop the cameras first, then:
//! keyboard.close()?;
//! // Finish writing before the signals end the process again.
//! drop(signals);
//! # Ok(())
//! # }
//! ```

mod csi;
mod front_input;
mod keyboard;
mod keys;
mod signals;
mod step;
mod stop;
mod terminal;
mod time;

pub use front_input::{FrontInput, InputSample};
pub use keyboard::{Keyboard, KeyboardError};
pub use signals::refuse_too_large_files;
pub use step::Step;
pub use stop::StopSignals;
pub use time::MonotonicNanos;

/// Somebody asked for a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingRequest {
    pub source: RequestSource,
    /// When the recorder read the first byte of the key, or the time of the first sample
    /// with the active level.
    ///
    /// A key may have waited in the terminal before that, so it can be older than this
    /// says. A key that was typed while [`Keyboard::open`] waited for the terminal has the
    /// time when the wait began, so it counts as too early rather than too late.
    pub detected: MonotonicNanos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestSource {
    Keyboard,
    FrontGpi0,
}

/// What a [`Keyboard`] and [`StopSignals`] send.
#[derive(Debug)]
pub enum Input {
    Request(RecordingRequest),
    /// Sent for every cause. Only the first one matters, and later ones must not end
    /// the session any faster.
    Stop(StopRequest),
    /// Keys or signals can no longer be noticed, so the session should end.
    Failed(std::io::Error),
}

/// Somebody or something asked the session to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopRequest {
    pub cause: StopCause,
    pub detected: MonotonicNanos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopCause {
    /// The key or `SIGINT`
    CtrlC,
    Sigterm,
    /// `SIGHUP` while the terminal is still there
    Sighup,
    /// The window or connection of the terminal was closed.
    TerminalClosed,
}
