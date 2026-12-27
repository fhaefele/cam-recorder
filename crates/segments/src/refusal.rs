use cam_recorder_timing::{OtherCapture, PulseCountError, WrongBoundary};
use std::fmt;

/// Why pulses must not start with these counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartRefused {
    /// The counts are not those of this start and its cameras.
    WrongBoundary(WrongBoundary),
    /// The pulse counter is lost from the beginning, so no recording could ever be proven.
    NotCountable(PulseCountError),
}

impl fmt::Display for StartRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("acquisition cannot start with these counts: ")?;
        match self {
            Self::WrongBoundary(wrong) => wrong.fmt(f),
            Self::NotCountable(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for StartRefused {}

impl From<WrongBoundary> for StartRefused {
    fn from(wrong: WrongBoundary) -> Self {
        Self::WrongBoundary(wrong)
    }
}

/// Why the pulses must not start again now. Nothing has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartRefused {
    /// Only camera tuning and a recovery start the pulses again.
    NotClosed,
    /// The segments of the running acquisition could not be judged any more.
    NotEnded,
    RequestPending,
    SegmentPending,
    /// Late data of the running acquisition would count for the next one.
    SameCapture,
    /// A recovery needs the window from before. Segments with another one may still hold
    /// their images, and only camera tuning waits for these.
    OtherWindow,
    Start(StartRefused),
}

impl fmt::Display for RestartRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotClosed => "acquisition can only restart for camera tuning or a recovery",
            Self::NotEnded => "the running acquisition was not ended yet",
            Self::RequestPending => REQUEST_PENDING,
            Self::SegmentPending => "an accepted segment was not handed over yet",
            Self::SameCapture => "the next acquisition has the number of the running one",
            Self::OtherWindow => "a recovery cannot change the recording window",
            Self::Start(refused) => return refused.fmt(f),
        })
    }
}

impl std::error::Error for RestartRefused {}

impl From<StartRefused> for RestartRefused {
    fn from(refused: StartRefused) -> Self {
        Self::Start(refused)
    }
}

/// Why requests are not accepted again yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotReady {
    NotClosed,
    /// An older request must not be accepted after the reopening.
    RequestPending,
    /// The generator was stopped, or its last start was before the tuning or the fault.
    NotRestarted,
    OutputNotLow,
    HistoryNotFull,
    NoFreeSlot,
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotClosed => "there is no camera tuning or recovery to end",
            Self::RequestPending => REQUEST_PENDING,
            Self::NotRestarted => "the acquisition was not started again",
            Self::OutputNotLow => "the acknowledgement output was not switched back to low",
            Self::HistoryNotFull => "the pre-trigger window is not full",
            Self::NoFreeSlot => "all recording slots are in use",
        })
    }
}

impl std::error::Error for NotReady {}

const REQUEST_PENDING: &str = "a Recording Trigger Request is still being decided";

/// Camera tuning can only begin while the session records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotRecording;

impl fmt::Display for NotRecording {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wait for recording readiness before tuning cameras")
    }
}

impl std::error::Error for NotRecording {}

/// The acknowledgement output was switched without an accepted request, or
/// twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoAcknowledgementExpected;

impl fmt::Display for NoAcknowledgementExpected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no accepted request waits for this switch of the acknowledgement output")
    }
}

impl std::error::Error for NoAcknowledgementExpected {}

/// Why an acquisition has not ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndRefused {
    /// The generator was not stopped with
    /// [`stop_generator`](crate::Selector::stop_generator), so more frames can come.
    StillRunning,
    WrongBoundary(WrongBoundary),
}

impl fmt::Display for EndRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StillRunning => f.write_str("the generator was not stopped yet"),
            Self::WrongBoundary(wrong) => wrong.fmt(f),
        }
    }
}

impl std::error::Error for EndRefused {}

impl From<WrongBoundary> for EndRefused {
    fn from(wrong: WrongBoundary) -> Self {
        Self::WrongBoundary(wrong)
    }
}

impl From<OtherCapture> for EndRefused {
    fn from(other: OtherCapture) -> Self {
        Self::WrongBoundary(other.into())
    }
}
