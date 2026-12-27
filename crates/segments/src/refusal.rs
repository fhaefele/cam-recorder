use cam_recorder_timing::{OtherCapture, WrongBoundary};
use std::fmt;

macro_rules! refusals {
    ($($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident = $text:literal,)+ })+) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            pub enum $name {
                $($(#[$variant_meta])* $variant,)+
            }

            impl fmt::Display for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(match self {
                        $(Self::$variant => $text,)+
                    })
                }
            }

            impl std::error::Error for $name {}
        )+
    };
}

refusals! {
    RestartRefused {
        /// Only camera tuning and a recovery start the pulses again.
        NotClosed = "acquisition can only restart for camera tuning or a recovery",
        /// The segments of the running acquisition could not be judged any more.
        NotEnded = "the running acquisition was not ended yet",
        RequestPending = "a Recording Trigger Request is still being decided",
        SegmentPending = "an accepted segment was not handed over yet",
        /// Late data of the running acquisition would count for the next one.
        SameCapture = "the next acquisition has the number of the running one",
        WrongBoundary = "the counts before the start are not those of this start and its cameras",
    }

    /// Why requests are not accepted again yet.
    NotReady {
        NotClosed = "there is no camera tuning or recovery to end",
        /// An older request must not be accepted after the reopening.
        RequestPending = "a Recording Trigger Request is still being decided",
        /// The generator was stopped, or its last start was before the tuning or the fault.
        NotRestarted = "the acquisition was not started again",
        OutputNotLow = "the acknowledgement output was not switched back to low",
        HistoryNotFull = "the pre-trigger window is not full",
        NoFreeSlot = "all recording slots are in use",
    }
}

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
