use std::time::Duration;

use rustix::time::{ClockId, clock_gettime};

use crate::{Input, Malformed, Schema, Wire};

/// Nanoseconds of the host's monotonic clock, which all processes of a computer
/// share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicNanos(pub u64);

impl MonotonicNanos {
    pub fn now() -> Self {
        let time = clock_gettime(ClockId::Monotonic);
        Self(time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64)
    }

    /// The time since `earlier`, or zero if it is not earlier.
    pub const fn since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }
}

impl Wire for MonotonicNanos {
    fn put(self, out: &mut Vec<u8>) {
        self.0.put(out);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        u64::take(input).map(Self)
    }
    fn describe(schema: &mut Schema) {
        schema.add("MonotonicNanos");
    }
}
