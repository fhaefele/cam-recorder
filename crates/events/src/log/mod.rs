mod reader;
mod session;
mod trouble;
mod writer;

pub use reader::{Decoded, Entry, LineProblem, LogReader, ReadLimits, Record};
pub use session::{Conflict, SessionEnd, UnknownEnd};
pub(crate) use session::{RecordingResult, Session};
pub use writer::{LogFailure, LogReport, LogStorage, SessionLog};

/// The largest line including its line end. Inspectors do not read a longer one.
const MAX_LINE_BYTES: usize = 1024 * 1024;
