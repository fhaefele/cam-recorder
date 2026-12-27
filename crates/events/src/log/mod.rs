mod reader;
mod recording;
mod run;
mod session;
mod trouble;
mod writer;

pub use reader::{Decoded, Entry, LineProblem, LogReader, ReadLimits, Record};
pub(crate) use recording::RecordingResult;
pub(crate) use session::Session;
pub use session::{Conflict, SessionEnd, UnknownEnd};
pub use writer::{LogFailure, LogReport, LogStorage, SessionLog};

/// The largest line including its line end. Inspectors do not read a longer one.
const MAX_LINE_BYTES: usize = 1024 * 1024;
