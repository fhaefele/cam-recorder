use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, ExitReason, MonotonicNanos, ReleaseReport, SwitchError, Switched,
};

use crate::{
    Cameras,
    alarm::{Alarm, exit},
    switch::Switch,
};

/// How often an output is switched off before the process gives up and ends.
const ATTEMPTS: u32 = 5;
const RETRY_PAUSE: Duration = Duration::from_millis(10);
/// How long it may take altogether until an output is off, and how long the call may take that
/// raises the acknowledgement. It takes milliseconds, so one that takes longer hangs.
pub const SWITCH_OFF_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub enum Output {
    /// The generator of the Frame Triggers.
    Pulses,
    /// The output that passes the pulses on to other devices. Opening the cameras lets it do
    /// that, so this only ever switches it off. Stopped pulses alone do not prove that it is
    /// low.
    ExportedPulses,
    Acknowledgement,
}

impl Output {
    pub const ALL: [Self; 3] = [Self::Pulses, Self::ExportedPulses, Self::Acknowledgement];
}

/// The only owner of everything that the board can keep doing without this
/// process.
///
/// [`Switch`] decides what counts as evidence that an output is off. It never stays
/// without once somebody wants it off: either that succeeds after some attempts and within
/// [`SWITCH_OFF_LIMIT`], or the alarm is raised and the process ends. This goes for every
/// caller, also if the call never returns, because the watch looks at the time. It does the
/// same for the call that raises the acknowledgement, which can have its effect and hang. If an
/// output may still be on at the end, the exit reason is [`ExitReason::OutputsUnknown`],
/// and the recorder starts a cleanup. An output is switched on only while it is known to
/// be off, and never after the alarm.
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
    board: Board,
    pulses: Line,
    exported_pulses: Line,
    acknowledgement: Line,
    /// The recorder has asked to close, so the acknowledgement is not raised any more.
    is_closing: bool,
}

#[derive(Debug, Default)]
struct Line {
    switch: Switch,
    /// When each watched attempt to switch it began that has not ended. One that succeeds says
    /// nothing about a thread that hangs in another one.
    attempts: Vec<Instant>,
}

impl Line {
    fn begin_attempt(&mut self) -> Instant {
        let began = Instant::now();
        self.attempts.push(began);
        began
    }

    fn end_attempt(&mut self, began: Instant) {
        if let Some(index) = self.attempts.iter().position(|&other| other == began) {
            self.attempts.swap_remove(index);
        }
    }

    fn is_overdue(&self) -> bool {
        let is_overdue = |began: &Instant| began.elapsed() > SWITCH_OFF_LIMIT;
        self.attempts.iter().any(is_overdue)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Board {
    /// The outputs are as somebody else left them. This says nothing about them.
    #[default]
    Untouched,
    /// The driver has not said yet how opening the board ended.
    Opening,
    /// This process has to show that the outputs are off.
    Used,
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
            (Output::ExportedPulses, true) => Err(CameraError::NotPossibleNow(
                "only opening the cameras lets the output follow the pulses".to_owned(),
            )),
            (Output::ExportedPulses, false) => self.ground_trigger_output(),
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
        failure: SwitchError,
        off: Box<Result<Switched, SwitchError>>,
    },
}

impl State {
    fn line(&mut self, output: Output) -> &mut Line {
        match output {
            Output::Pulses => &mut self.pulses,
            Output::ExportedPulses => &mut self.exported_pulses,
            Output::Acknowledgement => &mut self.acknowledgement,
        }
    }

    fn lines(&self) -> [&Line; 3] {
        [&self.pulses, &self.exported_pulses, &self.acknowledgement]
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

    /// The board is about to be opened, which changes its outputs.
    pub fn opening(&self) {
        self.state().board = Board::Opening;
    }

    /// Whether the driver has not said yet how opening the board ended.
    pub fn is_opening(&self) -> bool {
        self.state().board == Board::Opening
    }

    /// The cameras are open, and pulses and acknowledgement were read back as off.
    pub fn connect(&self, cameras: Arc<impl Cameras>) {
        let mut state = self.state();
        state.cameras = Some(cameras);
        state.board = Board::Used;
        state.pulses.switch.set_off();
        state.acknowledgement.switch.set_off();
    }

    /// The cameras did not open. `released` is what was done with the board, or `None`
    /// if it was not touched.
    pub fn not_opened(&self, released: Option<&ReleaseReport>) {
        let mut state = self.state();
        let Some(released) = released else {
            state.board = Board::Untouched;
            return;
        };
        state.board = Board::Used;
        if released.outputs_are_safe() {
            for output in Output::ALL {
                state.line(output).switch.set_off();
            }
        } else {
            drop(state);
            self.alarm.raise(ExitReason::OutputsUnknown);
        }
    }

    /// Ends the access to the cameras.
    pub fn disconnect(&self) {
        self.state().cameras = None;
    }

    /// Whether nobody has to switch anything off after this process.
    fn is_settled(&self) -> bool {
        let state = self.state();
        state.board == Board::Untouched || state.lines().iter().all(|line| line.switch.is_off())
    }

    /// From now on the acknowledgement is not raised any more, also not for a request that
    /// arrived before and still waits.
    pub fn closing(&self) {
        self.state().is_closing = true;
    }

    pub fn turn_on(&self, output: Output) -> Result<Switched, NotOn> {
        let (cameras, began) = {
            let mut state = self.state();
            let cameras = state.cameras().map_err(NotOn::Refused)?;
            let refused =
                |text: &str| Err(NotOn::Refused(CameraError::NotPossibleNow(text.into())));
            // Looked at under the lock. The guards look at the state after the
            // alarm, so they see this attempt or it sees the alarm.
            if self.alarm.raised().is_some() {
                return refused("the camera process is ending");
            }
            if state.is_closing && matches!(output, Output::Acknowledgement) {
                return refused("the camera process is closing");
            }
            if !state.line(output).switch.begin_raising() {
                return refused(match output {
                    Output::Pulses => "the pulses are running already",
                    Output::ExportedPulses => "the output follows the pulses already",
                    Output::Acknowledgement => {
                        "the acknowledgement is still high from an earlier pulse"
                    }
                });
            }
            // The recorder gives a start its own time, which can be longer.
            let is_watched = matches!(output, Output::Acknowledgement);
            let began = is_watched.then(|| state.line(output).begin_attempt());
            (cameras, began)
        };
        let started = MonotonicNanos::now();
        let result = cameras.switch(output, true);
        let completed = MonotonicNanos::now();
        {
            let mut state = self.state();
            state.line(output).switch.end_raising();
            if let Some(began) = began {
                state.line(output).end_attempt(began);
            }
        }
        match result {
            Ok(()) => Ok(Switched { started, completed }),
            Err(error) => Err(NotOn::Failed {
                failure: SwitchError {
                    error,
                    timing: Some(Switched { started, completed }),
                },
                off: Box::new(self.turn_off(output)),
            }),
        }
    }

    /// Switches an output off and reads that back. If this fails again and again or takes
    /// too long, the process ends.
    pub fn turn_off(&self, output: Output) -> Result<Switched, SwitchError> {
        let began = self.state().line(output).begin_attempt();
        let started = MonotonicNanos::now();
        let result = self.try_until_off(output);
        let completed = MonotonicNanos::now();
        if let Err(error) = &result {
            self.alarm.raise_with(ExitReason::OutputsUnknown, error);
        }
        self.state().line(output).end_attempt(began);
        let timing = Switched { started, completed };
        match result {
            Ok(()) => Ok(timing),
            Err(error) => Err(SwitchError {
                error,
                timing: Some(timing),
            }),
        }
    }

    fn try_until_off(&self, output: Output) -> Result<(), CameraError> {
        let mut attempt = 1;
        loop {
            match self.try_off(output) {
                Ok(()) => return Ok(()),
                Err(error) if attempt == ATTEMPTS => return Err(error),
                Err(_) => attempt += 1,
            }
            thread::sleep(RETRY_PAUSE);
        }
    }

    fn try_off(&self, output: Output) -> Result<(), CameraError> {
        let (cameras, lowering) = {
            let mut state = self.state();
            (state.cameras()?, state.line(output).switch.begin_lowering())
        };
        cameras.switch(output, false)?;
        if self.state().line(output).switch.lowered(lowering) {
            Ok(())
        } else {
            Err(CameraError::failed(
                "another call was switching the output on at the same time",
            ))
        }
    }

    /// Whether a thread tries to switch an output for too long already. Never blocks for long.
    pub fn is_overdue(&self) -> bool {
        self.state().lines().into_iter().any(Line::is_overdue)
    }

    /// Waits for the alarm, and then switches off until the output is off.
    ///
    /// Each output has a thread for this from the start of the process on. It works
    /// while every other thread hangs and while the system has no thread left.
    pub fn guard(&self, output: Output) {
        self.alarm.wait();
        while !self.is_known_to_be_off(output) {
            // While the board is being opened there is nothing to call yet.
            let _ = self.try_off(output);
            thread::sleep(RETRY_PAUSE);
        }
    }

    fn is_known_to_be_off(&self, output: Output) -> bool {
        self.state().line(output).switch.is_off()
    }

    /// Ends the process, and tells if an output may still be on.
    pub fn exit(&self, reason: ExitReason) -> ! {
        exit(if self.is_settled() {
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
            .field("board", &state.board)
            .field("pulses", &state.pulses)
            .field("exported_pulses", &state.exported_pulses)
            .field("acknowledgement", &state.acknowledgement)
            .finish_non_exhaustive()
    }
}
