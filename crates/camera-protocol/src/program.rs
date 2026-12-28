use std::fmt;

use cam_recorder_images::WRITABLE_MEMORY_EXIT_CODE;

/// Before [`Role::Discover`], ask only for the identities found during the port scan.
/// The process still reports the full release status.
pub const IDENTITIES_ARGUMENT: &str = "--identities";

/// What the recorder starts the camera program for, its last argument.
///
/// Standard input is always the socket to the recorder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Serve the recorder for one session.
    Serve,
    /// Stop the pulses, lower the outputs, report and end. The recorder asks for
    /// this after a camera process ended without doing so.
    CleanUp,
    /// Look for the board and its cameras, change no setting, report and end.
    Discover,
}

impl Role {
    pub const ALL: [Self; 3] = [Self::Serve, Self::CleanUp, Self::Discover];

    pub const fn argument(self) -> &'static str {
        match self {
            Self::Serve => "serve",
            Self::CleanUp => "clean-up",
            Self::Discover => "discover",
        }
    }

    pub fn from_argument(argument: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|role| role.argument() == argument)
    }
}

/// Why a camera process ended itself, as its exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// As the recorder asked, and after a report.
    Finished,
    /// Image memory could not be protected or freed. The process ends at once then,
    /// so the outputs may still be on, as after [`Self::OutputsUnknown`].
    ImageMemory,
    /// The recorder ended or closed the connection.
    RecorderGone,
    /// The recorder gave no sign of life or did not read messages any more.
    RecorderNotReading,
    WrongMessage,
    OtherVersion,
    Panicked,
    /// The process had to end for another reason, but the cameras did not return
    /// in time.
    Hung,
    /// A signal asked the process to end.
    Terminated,
    /// The process could not show that the pulses are stopped and both outputs are
    /// low, whatever else made it end. A cleanup has to follow. If the recorder is gone
    /// as well, the next one that opens the board does this.
    OutputsUnknown,
}

impl ExitReason {
    const ALL: [Self; 10] = [
        Self::Finished,
        Self::ImageMemory,
        Self::RecorderGone,
        Self::RecorderNotReading,
        Self::WrongMessage,
        Self::OtherVersion,
        Self::Panicked,
        Self::Hung,
        Self::Terminated,
        Self::OutputsUnknown,
    ];

    pub const fn code(self) -> i32 {
        match self {
            Self::Finished => 0,
            Self::ImageMemory => WRITABLE_MEMORY_EXIT_CODE,
            Self::RecorderGone => 72,
            Self::RecorderNotReading => 73,
            Self::WrongMessage => 74,
            Self::OtherVersion => 75,
            Self::Panicked => 76,
            Self::Hung => 77,
            Self::Terminated => 78,
            Self::OutputsUnknown => 79,
        }
    }

    pub fn from_code(code: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.code() == code)
    }
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Finished => "it finished",
            Self::ImageMemory => "the system did not protect or free its image memory",
            Self::RecorderGone => "the recorder ended",
            Self::RecorderNotReading => {
                "the recorder gave no sign of life or did not read its messages"
            }
            Self::WrongMessage => "it received a message that it does not know",
            Self::OtherVersion => "the recorder has another version",
            Self::Panicked => "it found an error in itself",
            Self::Hung => "it had to end while the cameras did not respond",
            Self::Terminated => "a signal asked it to end",
            Self::OutputsUnknown => {
                "it could not make sure that the pulses are stopped and both outputs are low"
            }
        })
    }
}
