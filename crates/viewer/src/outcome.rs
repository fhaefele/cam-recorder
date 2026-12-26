//! Results of commands and how they are printed.

use serde::{Serialize, Serializer, ser::SerializeMap};
use std::{
    io::{self, ErrorKind, Write},
    process::ExitCode,
};

const COMMAND_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    InspectionFailed,
    PlaybackFailed,
    UsageError,
}

impl Outcome {
    fn code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::InspectionFailed => "inspection_failed",
            Self::PlaybackFailed => "playback_failed",
            Self::UsageError => "usage_error",
        }
    }

    fn exit_code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::InspectionFailed | Self::PlaybackFailed => 1,
            Self::UsageError => 2,
        }
    }
}

/// The fields that every JSON result ends with.
impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let severity = if *self == Self::Ok { "info" } else { "error" };
        let mut map = serializer.serialize_map(Some(4))?;
        map.serialize_entry("command_version", &COMMAND_VERSION)?;
        map.serialize_entry("code", self.code())?;
        map.serialize_entry("severity", severity)?;
        map.serialize_entry("exit_code", &self.exit_code())?;
        map.end()
    }
}

/// Why a command has no result to print.
pub(crate) struct Failure {
    pub(crate) outcome: Outcome,
    pub(crate) message: String,
}

/// Prints a finished result. A reader that closed the pipe has seen enough.
pub(crate) fn deliver_report(
    outcome: Outcome,
    report: &[u8],
    output: &mut impl Write,
    errors: &mut impl Write,
) -> ExitCode {
    let exit_code = match write(output, report) {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => {
            // Nobody is left to tell if this fails as well.
            let _ = writeln!(
                errors,
                "cam-recorder-viewer: cannot write the output: {error}"
            );
            outcome.exit_code().max(1)
        }
        _ => outcome.exit_code(),
    };
    exit_code.into()
}

/// Names the failure on `errors` and, for programs, also as JSON on `output`.
pub(crate) fn deliver_failure(
    failure: &Failure,
    machine: bool,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> ExitCode {
    let text = format!("cam-recorder-viewer: {}", failure.message);
    let mut document = String::new();
    if machine {
        #[derive(Serialize)]
        struct Document<'a> {
            #[serde(flatten)]
            outcome: Outcome,
            error: Message<'a>,
        }
        #[derive(Serialize)]
        struct Message<'a> {
            message: &'a str,
        }
        let content = Document {
            outcome: failure.outcome,
            error: Message { message: &text },
        };
        document = serde_json::to_string(&content).expect("all keys are text") + "\n";
    }
    let _ = write(errors, (text + "\n").as_bytes());
    deliver_report(failure.outcome, document.as_bytes(), output, errors)
}

fn write(output: &mut impl Write, text: &[u8]) -> io::Result<()> {
    output.write_all(text)?;
    output.flush()
}
