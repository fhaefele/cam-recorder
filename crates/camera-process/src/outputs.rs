use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use cam_recorder_camera_protocol::{CameraError, ExitReason, MonotonicNanos, Switched};

use crate::{
    Cameras,
    alarm::{Alarm, exit},
};

/// How often an output is switched off before the process gives up and ends.
const ATTEMPTS: u32 = 5;
const RETRY_PAUSE: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug)]
pub enum Output {
    /// The generator of the Frame Triggers.
    Pulses,
    Acknowledgement,
}

/// What the board does with one output, as far as this process knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Level {
    /// Read back, or not touched by this process.
    #[default]
    Off,
    On,
    /// A call that can change it runs, failed or did not return.
    Unknown,
}

/// The only owner of everything that the board can keep doing without this
/// process.
///
/// An output is unknown from the moment a call for it begins until a call has
/// succeeded. Unknown never lasts: either switching off succeeds after some
/// attempts, or the alarm is raised and the process ends. Its exit reason is then
/// [`ExitReason::OutputsUnknown`], and the recorder starts a cleanup. An output is
/// switched on only while it is known to be off, and never after the alarm.
///
/// No lock is held during a call into the vendor's library, so the state can be
/// asked while such a call hangs.
pub struct Outputs {
    alarm: Arc<Alarm>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Present while the cameras are open. A panic elsewhere cannot drop them.
    cameras: Option<Arc<dyn Switches>>,
    opening: bool,
    pulses: Switch,
    acknowledgement: Switch,
}

#[derive(Clone, Copy, Debug, Default)]
struct Switch {
    level: Level,
    /// A call that switches it on has begun and not ended. Whatever another call
    /// reports in the meantime, this one may take effect after it.
    turning_on: bool,
}

/// The part of [`Cameras`] that switches outputs, for any cameras.
trait Switches: Send + Sync {
    fn switch(&self, output: Output, on: bool) -> Result<(), CameraError>;
}

impl<C: Cameras> Switches for C {
    fn switch(&self, output: Output, on: bool) -> Result<(), CameraError> {
        match (output, on) {
            (Output::Pulses, true) => self.start_triggers(),
            (Output::Pulses, false) => self.stop_triggers(),
            (Output::Acknowledgement, on) => self.set_acknowledgement(on),
        }
    }
}

/// An output was not switched on.
#[derive(Debug)]
pub enum NotOn {
    /// Nothing was tried.
    Refused(CameraError),
    /// The attempt failed, and the output was switched off again with this result.
    Failed {
        error: CameraError,
        off: Box<Result<Switched, CameraError>>,
    },
}

impl State {
    fn switch(&mut self, output: Output) -> &mut Switch {
        match output {
            Output::Pulses => &mut self.pulses,
            Output::Acknowledgement => &mut self.acknowledgement,
        }
    }

    fn cameras(&self) -> Result<Arc<dyn Switches>, CameraError> {
        let cameras = self.cameras.clone();
        cameras.ok_or_else(|| CameraError::NotPossibleNow("no camera is open".to_owned()))
    }
}

impl Outputs {
    pub fn new(alarm: Arc<Alarm>) -> Self {
        Self {
            alarm,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every change is complete before anything can panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_both(&self, level: Level) {
        let mut state = self.state();
        state.pulses.level = level;
        state.acknowledgement.level = level;
    }

    /// The board is about to be opened, which changes its outputs.
    pub fn opening(&self) {
        self.state().opening = true;
        self.set_both(Level::Unknown);
    }

    /// Whether the driver has not said yet how opening the board ended.
    pub fn is_opening(&self) -> bool {
        self.state().opening
    }

    /// The cameras are open, and both outputs were read back as off.
    pub fn connect(&self, cameras: Arc<impl Cameras>) {
        let mut state = self.state();
        state.cameras = Some(cameras);
        state.opening = false;
        drop(state);
        self.set_both(Level::Off);
    }

    /// The cameras did not open.
    pub fn not_opened(&self, outputs_are_safe: bool) {
        self.state().opening = false;
        if outputs_are_safe {
            self.set_both(Level::Off);
        } else {
            self.alarm.raise(ExitReason::OutputsUnknown);
        }
    }

    /// Ends the access to the cameras.
    pub fn disconnect(&self) {
        self.state().cameras = None;
    }

    pub fn are_off(&self) -> bool {
        let state = self.state();
        [state.pulses, state.acknowledgement]
            .iter()
            .all(|switch| switch.level == Level::Off)
    }

    pub fn turn_on(&self, output: Output) -> Result<Switched, NotOn> {
        let cameras = {
            let mut state = self.state();
            let cameras = state.cameras().map_err(NotOn::Refused)?;
            let refused =
                |text: &str| Err(NotOn::Refused(CameraError::NotPossibleNow(text.into())));
            // Looked at under the lock. The guards look at the state after the
            // alarm, so they see this attempt or it sees the alarm.
            if self.alarm.raised().is_some() {
                return refused("the camera process is ending");
            }
            let switch = state.switch(output);
            if switch.level != Level::Off {
                return refused(match output {
                    Output::Pulses => "the pulses are running already",
                    Output::Acknowledgement => {
                        "the acknowledgement is still high from an earlier pulse"
                    }
                });
            }
            *switch = Switch {
                level: Level::Unknown,
                turning_on: true,
            };
            cameras
        };
        let started = MonotonicNanos::now();
        let result = cameras.switch(output, true);
        let completed = MonotonicNanos::now();
        *self.state().switch(output) = Switch {
            level: match result {
                Ok(()) => Level::On,
                Err(_) => Level::Unknown,
            },
            turning_on: false,
        };
        match result {
            Ok(()) => Ok(Switched { started, completed }),
            Err(error) => Err(NotOn::Failed {
                error,
                off: Box::new(self.turn_off(output)),
            }),
        }
    }

    /// Switches an output off and reads that back. If this fails again and again,
    /// the process ends.
    pub fn turn_off(&self, output: Output) -> Result<Switched, CameraError> {
        let started = MonotonicNanos::now();
        let mut attempt = 1;
        loop {
            match self.try_off(output) {
                Ok(()) => {
                    let completed = MonotonicNanos::now();
                    return Ok(Switched { started, completed });
                }
                Err(error) if attempt == ATTEMPTS => {
                    self.alarm.raise_with(ExitReason::OutputsUnknown, &error);
                    return Err(error);
                }
                Err(_) => attempt += 1,
            }
            thread::sleep(RETRY_PAUSE);
        }
    }

    fn try_off(&self, output: Output) -> Result<(), CameraError> {
        let cameras = {
            let mut state = self.state();
            let cameras = state.cameras()?;
            state.switch(output).level = Level::Unknown;
            cameras
        };
        cameras.switch(output, false)?;
        let mut state = self.state();
        let switch = state.switch(output);
        if switch.turning_on || switch.level == Level::On {
            return Err(CameraError::failed(
                "another call was switching the output on at the same time",
            ));
        }
        switch.level = Level::Off;
        Ok(())
    }

    /// Waits for the alarm, and then switches off until the output is off.
    ///
    /// Each output has a thread for this from the start of the process on. It works
    /// while every other thread hangs and while the system has no thread left.
    pub fn guard(&self, output: Output) {
        self.alarm.wait();
        while self.state().switch(output).level != Level::Off {
            // While the board is being opened there is nothing to call yet.
            let _ = self.try_off(output);
            thread::sleep(RETRY_PAUSE);
        }
    }

    /// Ends the process, and tells if an output may still be on.
    pub fn exit(&self, reason: ExitReason) -> ! {
        exit(if self.are_off() {
            reason
        } else {
            ExitReason::OutputsUnknown
        })
    }
}

impl fmt::Debug for Outputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("Outputs")
            .field("pulses", &state.pulses)
            .field("acknowledgement", &state.acknowledgement)
            .finish_non_exhaustive()
    }
}
