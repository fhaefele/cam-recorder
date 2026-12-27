//! How far readings of the pulse counter can be from the pulses.

use cam_recorder_events::HostNanos;

/// The counter may show one pulse this much later after its start than another one.
///
/// Measured with the applet Acq_QuadCXP12Area 2.4.8.0 in three runs with 3,000 to 10,500
/// pulses at 200 and 700 Hz: from the second pulse on, two pulses differ by about 5 us, and by
/// less than 8 us including the uncertainty of the reading. Repeat the measurement for another
/// applet or board.
///
/// What decides is the sum of this difference and of the time by which a frame ends sooner than
/// exposure and readout after its pulse is shown. A wrong proof needs more than this constant
/// and the 0.2 ms for the frame together, so the sum must stay below 0.21 ms. On the hardware
/// it was at most about 0.11 ms.
///
/// The first pulse after a start is an exception. It was shown 0.09 to 0.12 ms later than the
/// grid of all others, although its frames came in time. So nothing is derived from the time
/// at which the counter shows it.
pub(crate) const COUNTER_SPREAD_NS: i128 = 10_000;

/// A time that the host measured is off by at most one part in this many. It covers a clock
/// that is up to a seventh too fast or a ninth too slow. The kernel lets a program that sets
/// the clock change its rate by up to 10.05 %. So much tolerance costs little, because the
/// time from a frame to a reading is short whenever the comparison is tight.
pub(crate) const HOST_CLOCK_TOLERANCE: i128 = 8;

/// The least time on the clock of the transfers if the host measured this one. Both
/// times and the tolerance are rounded to 1 ns.
pub(crate) const fn at_least(host_ns: i128) -> i128 {
    host_ns - host_ns.abs() / HOST_CLOCK_TOLERANCE - 2
}

/// The most time in the same way.
pub(crate) const fn at_most(host_ns: i128) -> i128 {
    host_ns + host_ns.abs() / HOST_CLOCK_TOLERANCE + 2
}

pub(crate) fn signed_ns(time: HostNanos, reference: HostNanos) -> i128 {
    i128::from(time.0) - i128::from(reference.0)
}
