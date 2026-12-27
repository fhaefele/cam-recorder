use crate::{Diagnostic, RecordingSummary, json::Fields};
use serde::{Serialize, Serializer, ser::SerializeStruct};
use std::{error::Error, fmt, process::ExitCode};

/// The result of a command, for `cam-recorder` and `cam-recorder-viewer`.
///
/// Serialises to the four fields `command_version`, `code`, `severity` and
/// `exit_code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    Ok,
    /// Recording failed for a reason without a more exact outcome.
    RecordingFailed,
    AcquisitionFailed,
    /// A recording could not be written, verified or put in place.
    PublicationFailed,
    /// Every recording was written, but at least one is invalid or incomplete.
    CaptureInvalid,
    InspectionFailed,
    /// No recording can be played.
    PlaybackFailed,
    /// The programs could not be updated as wanted. The message says what was changed.
    UpdateFailed,
    /// Too little memory or disk space, or an output that is not writable.
    ResourcesUnavailable,
    InvalidConfiguration,
    UsageError,
    DiscoveryFailed,
    HardwareUnavailable,
    /// Interrupted before the command could do its work.
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Error,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Error => "error",
        }
    }
}

impl Outcome {
    pub const ALL: [Self; 14] = [
        Self::Ok,
        Self::RecordingFailed,
        Self::AcquisitionFailed,
        Self::PublicationFailed,
        Self::CaptureInvalid,
        Self::InspectionFailed,
        Self::PlaybackFailed,
        Self::UpdateFailed,
        Self::ResourcesUnavailable,
        Self::InvalidConfiguration,
        Self::UsageError,
        Self::DiscoveryFailed,
        Self::HardwareUnavailable,
        Self::Interrupted,
    ];

    /// The version of the outcome fields. Readers refuse other versions.
    pub const COMMAND_VERSION: u32 = 1;

    pub const fn code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::RecordingFailed => "recording_failed",
            Self::AcquisitionFailed => "acquisition_failed",
            Self::PublicationFailed => "publication_failed",
            Self::CaptureInvalid => "capture_invalid",
            Self::InspectionFailed => "inspection_failed",
            Self::PlaybackFailed => "playback_failed",
            Self::UpdateFailed => "update_failed",
            Self::ResourcesUnavailable => "resources_unavailable",
            Self::InvalidConfiguration => "invalid_configuration",
            Self::UsageError => "usage_error",
            Self::DiscoveryFailed => "discovery_failed",
            Self::HardwareUnavailable => "hardware_unavailable",
            Self::Interrupted => "interrupted",
        }
    }

    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::RecordingFailed
            | Self::AcquisitionFailed
            | Self::PublicationFailed
            | Self::CaptureInvalid
            | Self::InspectionFailed
            | Self::PlaybackFailed
            | Self::UpdateFailed
            | Self::ResourcesUnavailable => 1,
            Self::InvalidConfiguration | Self::UsageError => 2,
            Self::DiscoveryFailed | Self::HardwareUnavailable => 3,
            Self::Interrupted => 130,
        }
    }

    pub const fn severity(self) -> Severity {
        match self {
            Self::Ok => Severity::Info,
            _ => Severity::Error,
        }
    }

    /// The outcome of a recording session that stopped without an error.
    pub fn of_session(summary: &RecordingSummary) -> Self {
        if summary.publication_failures > 0 {
            Self::PublicationFailed
        } else if summary.saved_invalid > 0 || summary.incomplete > 0 {
            Self::CaptureInvalid
        } else {
            Self::Ok
        }
    }
}

impl From<Outcome> for ExitCode {
    fn from(outcome: Outcome) -> Self {
        outcome.exit_code().into()
    }
}

impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = serializer.serialize_struct("Outcome", 4)?;
        fields.serialize_field("command_version", &Self::COMMAND_VERSION)?;
        fields.serialize_field("code", self.code())?;
        fields.serialize_field("severity", self.severity().as_str())?;
        fields.serialize_field("exit_code", &self.exit_code())?;
        fields.end()
    }
}

/// Why a command did not succeed.
///
/// Serialises to the document that a failed command prints with `--json`.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub outcome: Outcome,
    /// What failed, such as `Invalid configuration`.
    pub label: String,
    pub reason: Option<String>,
    pub diagnostic: Option<Diagnostic>,
}

impl Failure {
    pub fn new(outcome: Outcome, label: impl Into<String>, reason: impl fmt::Display) -> Self {
        Self {
            outcome,
            label: label.into(),
            reason: Some(reason.to_string()),
            diagnostic: None,
        }
    }

    pub fn with_diagnostic(self, diagnostic: Diagnostic) -> Self {
        Self {
            diagnostic: Some(diagnostic),
            ..self
        }
    }
}

/// The message of an error and of everything that caused it.
///
/// An error whose message already contains that of its source does not repeat
/// it.
pub fn error_text(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let message = cause.to_string();
        if !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        source = cause.source();
    }
    text
}

/// The text as programs get it, with its control characters.
/// [`deliver_failure`](crate::deliver_failure) escapes them for a terminal.
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.reason {
            Some(reason) => write!(f, "{}: {reason}", self.label),
            None => f.write_str(&self.label),
        }
    }
}

impl Serialize for Failure {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Document {
            #[serde(flatten)]
            outcome: Outcome,
            error: Fields,
        }
        let mut error = Fields::new();
        error.insert("message".into(), self.to_string().into());
        if let Some(diagnostic) = &self.diagnostic {
            error.insert("diagnostic".into(), diagnostic.fields().clone().into());
        }
        Document {
            outcome: self.outcome,
            error,
        }
        .serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_see_the_documented_codes() {
        let documented = [
            ("ok", 0),
            ("recording_failed", 1),
            ("acquisition_failed", 1),
            ("publication_failed", 1),
            ("capture_invalid", 1),
            ("inspection_failed", 1),
            ("playback_failed", 1),
            ("update_failed", 1),
            ("resources_unavailable", 1),
            ("invalid_configuration", 2),
            ("usage_error", 2),
            ("discovery_failed", 3),
            ("hardware_unavailable", 3),
            ("interrupted", 130),
        ];
        let table = Outcome::ALL.map(|outcome| (outcome.code(), outcome.exit_code()));
        assert_eq!(table, documented);
    }

    #[test]
    fn a_failure_document_starts_with_the_outcome() {
        let failure = Failure::new(
            Outcome::InvalidConfiguration,
            "Invalid configuration",
            "gain is too high",
        )
        .with_diagnostic(Diagnostic::new().with("field", "camera1.gain_db"));
        assert_eq!(
            serde_json::to_string(&failure).unwrap(),
            concat!(
                r#"{"command_version":1,"code":"invalid_configuration","severity":"error","exit_code":2,"#,
                r#""error":{"diagnostic":{"field":"camera1.gain_db"},"message":"Invalid configuration: gain is too high"}}"#
            )
        );
    }

    #[test]
    fn an_error_is_told_with_its_causes() {
        #[derive(Debug)]
        struct Wrapped(&'static str, Option<Box<Wrapped>>);

        impl fmt::Display for Wrapped {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }

        impl Error for Wrapped {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                self.1.as_deref().map(|error| error as _)
            }
        }

        let cause = Wrapped("no such disk", None);
        let middle = Wrapped("cannot open b", Some(cause.into()));
        let error = Wrapped("cannot start: cannot open b", Some(middle.into()));
        assert_eq!(
            error_text(&error),
            "cannot start: cannot open b: no such disk"
        );
    }

    #[test]
    fn a_session_is_only_ok_if_every_accepted_segment_is_valid() {
        let outcome = |saved_invalid, incomplete, publication_failures| {
            Outcome::of_session(&RecordingSummary {
                saved_valid: 3,
                saved_invalid,
                incomplete,
                publication_failures,
                rejected: 7,
            })
        };
        assert_eq!(outcome(0, 0, 0), Outcome::Ok);
        assert_eq!(outcome(1, 0, 0), Outcome::CaptureInvalid);
        assert_eq!(outcome(0, 1, 0), Outcome::CaptureInvalid);
        assert_eq!(outcome(1, 1, 1), Outcome::PublicationFailed);
    }
}
