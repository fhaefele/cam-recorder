//! The only place that knows the rules by which the events crate judges a log.

use cam_recorder_events::{Conflict, LogReader, SessionEnd, UnknownEnd};
use std::io::BufRead;

/// How the session ended, as far as the log proves it and says it itself.
#[derive(Debug)]
pub(crate) struct Verdict {
    pub(crate) end: SessionEnd,
    /// Why the session was no success.
    pub(crate) trouble: Option<String>,
}

impl Verdict {
    pub(crate) fn of<R: BufRead>(reader: &LogReader<R>) -> Self {
        Self {
            end: reader.session_end(),
            trouble: reader.reported_trouble().map(str::to_owned),
        }
    }

    pub(crate) fn not_read() -> Self {
        Self {
            end: SessionEnd::Unknown(UnknownEnd::NotRead),
            trouble: None,
        }
    }

    /// The line that contradicts others, if any recording can be the wrong one.
    pub(crate) fn contradiction(&self) -> Option<(u64, Conflict)> {
        match self.end {
            SessionEnd::Unknown(UnknownEnd::Contradiction { line, conflict })
                if !is_about_one_recording(conflict) =>
            {
                Some((line, conflict))
            }
            _ => None,
        }
    }
}

/// Every other conflict, also one of a later version, is about the whole log.
fn is_about_one_recording(conflict: Conflict) -> bool {
    matches!(
        conflict,
        Conflict::NeverAccepted
            | Conflict::RepeatedAcceptance
            | Conflict::Acceptance
            | Conflict::RecordingPath
            | Conflict::FrameCounts
            | Conflict::Verdict
            | Conflict::NoVerdict
            | Conflict::Result
    )
}

/// Whether a line needs another one before it that is missing. It says nothing
/// that another line denies.
pub(crate) fn only_lacks_line(conflict: Conflict, log_has_damage: bool) -> bool {
    match conflict {
        Conflict::NoVerdict => true,
        // Without damage, two lines name different recordings.
        Conflict::NeverAccepted => log_has_damage,
        _ => false,
    }
}
