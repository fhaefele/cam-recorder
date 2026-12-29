//! The schedule for opening the camera group. All times are monotonic nanoseconds.

const MINUTE: u64 = 60_000_000_000;
const SPACING: u64 = MINUTE / 5;

/// The first and sixth openings are at least five intervals apart. This limits
/// every rolling minute to five starts, including the initial open and failed
/// attempts. A recovery's own minute cannot admit a sixth attempt either.
pub(super) struct RecoveryBudget {
    last_open: u64,
}

impl RecoveryBudget {
    pub(super) fn new(initial_open: u64) -> Self {
        Self {
            last_open: initial_open,
        }
    }

    /// The earliest remaining start, if any. Pass the session's original fault
    /// time throughout teardown, retries and filling the replacement history.
    pub(super) fn next(&self, fault: u64, now: u64) -> Option<u64> {
        let start = now.max(fault).max(self.last_open.checked_add(SPACING)?);
        (start - fault < MINUTE).then_some(start)
    }

    /// Check again immediately before sending Open. A slow check or process
    /// launch can use up the remaining time or move the next attempt later.
    pub(super) fn start(&mut self, fault: u64, now: u64) -> bool {
        if self.next(fault, now) != Some(now) {
            return false;
        }
        self.last_open = now;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::RecoveryBudget;

    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn spacing_includes_the_initial_open_and_survives_a_successful_recovery() {
        let mut budget = RecoveryBudget::new(0);
        let first = SECOND;
        assert_eq!(budget.next(first, first), Some(12 * SECOND));
        assert!(!budget.start(first, 12 * SECOND - 1));
        assert!(budget.start(first, 12 * SECOND));

        let next_fault = 15 * SECOND;
        for at in [24, 36, 48, 60, 72] {
            assert!(!budget.start(next_fault, at * SECOND - 1));
            assert!(budget.start(next_fault, at * SECOND));
        }
        assert_eq!(budget.next(next_fault, 72 * SECOND), None);
        assert!(budget.start(83 * SECOND, 84 * SECOND));
    }

    #[test]
    fn a_manual_open_and_recovery_share_the_last_actual_start() {
        let mut budget = RecoveryBudget::new(0);
        // Apply checks the schedule before launching. The helper is ready later.
        assert_eq!(budget.next(SECOND, SECOND), Some(12 * SECOND));
        let applied = 14 * SECOND;
        assert!(budget.start(applied, applied));

        let fault = applied + SECOND;
        let recovered = applied + 12 * SECOND;
        assert_eq!(budget.next(fault, fault), Some(recovered));
        assert!(!budget.start(fault, recovered - 1));
        assert!(budget.start(fault, recovered));

        // Preview and Restore each check the schedule with their own start time.
        for at in [38 * SECOND, 50 * SECOND] {
            assert!(!budget.start(at - 1, at - 1));
            assert!(budget.start(at, at));
        }
    }

    #[test]
    fn a_delayed_attempt_cannot_be_followed_by_a_burst() {
        let mut budget = RecoveryBudget::new(0);
        let fault = 120 * SECOND;
        assert_eq!(budget.next(fault, fault), Some(fault));
        assert!(budget.start(fault, 145 * SECOND));
        assert_eq!(budget.next(fault, 146 * SECOND), Some(157 * SECOND));
        assert!(budget.start(fault, 168 * SECOND));
        assert_eq!(budget.next(fault, 168 * SECOND), None);
        assert!(!budget.start(fault, 180 * SECOND));
    }

    #[test]
    fn the_minute_starts_at_the_fault_and_excludes_its_endpoint() {
        let mut budget = RecoveryBudget::new(0);
        let fault = 20 * SECOND;
        let deadline = 80 * SECOND;
        assert_eq!(budget.next(fault, deadline - 1), Some(deadline - 1));
        assert!(!budget.start(fault, deadline));
        assert_eq!(budget.next(fault, deadline), None);
    }

    #[test]
    fn a_timestamp_near_the_clock_limit_cannot_wrap() {
        let mut budget = RecoveryBudget::new(u64::MAX - 12 * SECOND);
        assert!(budget.start(u64::MAX - SECOND, u64::MAX));
        assert_eq!(budget.next(u64::MAX, u64::MAX), None);
    }
}
