//! Where in a session something happened.

use cam_recorder_events::HostNanos;
use std::fmt;

const NS_PER_MS: u64 = 1_000_000;

/// The time since the first event of a log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SinceStart(pub u64);

impl SinceStart {
    /// Nothing if a damaged log has a time before its start.
    pub(crate) fn of(time: HostNanos, start: HostNanos) -> Option<Self> {
        time.0.checked_sub(start.0).map(Self)
    }
}

impl fmt::Display for SinceStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = self.0 / NS_PER_MS;
        let (minutes, ms) = (ms / 60_000, ms % 60_000);
        let (hours, minutes) = (minutes / 60, minutes % 60);
        if hours > 0 {
            write!(f, "{hours} h ")?;
        }
        if hours > 0 || minutes > 0 {
            write!(f, "{minutes} min ")?;
        }
        write!(f, "{}.{:03} s", ms / 1000, ms % 1000)
    }
}

/// A line of the log, counted from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Position {
    pub(crate) line: u64,
    /// Not known of a line that cannot be read.
    pub(crate) time: Option<SinceStart>,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}", self.line)?;
        match self.time {
            Some(time) => write!(f, " (at {time})"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_told_in_the_units_that_it_needs() {
        let shown = |ms: u64| SinceStart(ms * NS_PER_MS + 999_999).to_string();
        assert_eq!(shown(0), "0.000 s");
        assert_eq!(shown(59_999), "59.999 s");
        assert_eq!(shown(61_050), "1 min 1.050 s");
        assert_eq!(shown(7_200_007), "2 h 0 min 0.007 s");
    }

    #[test]
    fn a_time_before_the_start_is_not_known() {
        assert_eq!(SinceStart::of(HostNanos(4), HostNanos(5)), None);
        assert_eq!(
            SinceStart::of(HostNanos(5), HostNanos(5)),
            Some(SinceStart(0))
        );
    }
}
