mod reader;
mod session;
mod writer;

pub use reader::{Decoded, Entry, LineProblem, LogReader, ReadLimits, Record};
pub use session::{Conflict, LoggedRecording, RecordingResult, SessionEnd, UnknownEnd};
pub use writer::{LogFailure, LogReport, LogStorage, SessionLog};

/// The largest line including its line end. Inspectors do not read a longer one.
const MAX_LINE_BYTES: usize = 1024 * 1024;
