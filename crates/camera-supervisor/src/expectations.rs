use std::time::{Duration, Instant};

use crate::Operation;

/// Time between two looks at the messages, or age of a message, from which on the
/// recorder was not up to date.
///
/// It is shorter than the time for which messages are read ahead, so an answer
/// that waits unread always shows as an old message before it.
const LATE: Duration = Duration::from_millis(500);
/// How long a wait may last so that the time still counts.
pub const LONGEST_WAIT: Duration = Duration::from_millis(100);

/// What the camera process has to do, and how much time it has left for each.
///
/// One rule decides which time counts: that in which the process was busy with this
/// request, and in which the recorder would have seen the answer.
///
/// - The process does requests of the same kind one after the other. So the time of
///   a request begins when those before it are answered, and nothing else changes
///   it.
/// - While the recorder is late, no time counts, because the answer can wait
///   unread. Afterwards there is time to read it.
#[derive(Debug)]
pub struct Expectations {
    /// In the order of the requests. An operation that was asked for again is in here
    /// twice, and its shorter time counts.
    waiting: Vec<Expectation>,
    looked: Instant,
}

#[derive(Debug)]
struct Expectation {
    operation: Operation,
    left: Duration,
}

/// The part of the camera process that does an operation, one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Worker {
    Cameras,
    Images,
    Slots,
    Acknowledgement,
}

fn worker(operation: Operation) -> Worker {
    match operation {
        Operation::Open
        | Operation::Start
        | Operation::Stop
        | Operation::ReturnPool
        | Operation::Close => Worker::Cameras,
        Operation::DeliverGroup => Worker::Images,
        Operation::TakePool => Worker::Slots,
        Operation::RaiseAcknowledgement | Operation::LowerAcknowledgement => {
            Worker::Acknowledgement
        }
    }
}

impl Expectations {
    pub fn new(now: Instant) -> Self {
        Self {
            waiting: Vec::new(),
            looked: now,
        }
    }

    pub fn has(&self, operation: Operation) -> bool {
        let mut waiting = self.waiting.iter();
        waiting.any(|expected| expected.operation == operation)
    }

    /// Expects an operation, or begins its time anew.
    pub fn expect(&mut self, operation: Operation, limit: Duration, now: Instant) {
        // The time until now was not for this one.
        self.look(Duration::ZERO, now);
        let mut waiting = self.waiting.iter_mut();
        match waiting.find(|expected| expected.operation == operation) {
            Some(expected) => expected.left = limit,
            None => self.waiting.push(Expectation {
                operation,
                left: limit,
            }),
        }
    }

    /// Returns whether it was expected.
    pub fn end(&mut self, operation: Operation) -> bool {
        let before = self.waiting.len();
        self.waiting
            .retain(|expected| expected.operation != operation);
        self.waiting.len() < before
    }

    /// Leaves an operation at most this much time, from when the process can read a
    /// new request. The time that it had goes on as well, because it also ends without
    /// this request.
    pub fn ask_again(&mut self, operation: Operation, limit: Duration, now: Instant) {
        // The time until now was not a part of this limit.
        self.look(Duration::ZERO, now);
        let of_this = |expected: &&mut Expectation| expected.operation == operation;
        let mut times = self.waiting.iter_mut().filter(of_this);
        match (times.next(), times.next()) {
            (None, _) => {}
            (Some(_), None) => self.waiting.push(Expectation {
                operation,
                left: limit,
            }),
            // It was asked for before.
            (Some(_), Some(again)) => again.left = again.left.min(limit),
        }
    }

    /// Whether the process should get every slot that is free now.
    ///
    /// While it takes a pool it reads nothing, and after a request for the pool it
    /// needs none. At the end only a capture that is being stopped still does.
    pub fn want_slots(&self, is_ending: bool) -> bool {
        !self.has(Operation::TakePool)
            && !self.has(Operation::ReturnPool)
            && (!is_ending || self.has(Operation::Stop))
    }

    /// Counts the time since the last call. `age` is how long the message has waited
    /// that the recorder has just taken, or zero if there was none.
    pub fn look(&mut self, age: Duration, now: Instant) {
        let passed = now.saturating_duration_since(self.looked);
        self.looked = now;
        let late = passed > LATE || age > LATE;
        for index in self.running() {
            let left = &mut self.waiting[index].left;
            *left = if late {
                (*left).max(LATE)
            } else {
                left.saturating_sub(passed)
            };
        }
    }

    /// The operation whose time ends first, and what is left of it.
    pub fn next(&self) -> Option<(Operation, Duration)> {
        let running = self.running().into_iter();
        let running = running.map(|index| &self.waiting[index]);
        running
            .min_by_key(|expected| expected.left)
            .map(|expected| (expected.operation, expected.left))
    }

    /// The first operation of each worker. The one for the slots also reads all
    /// requests, so nothing begins that was asked for while it takes a pool.
    fn running(&self) -> Vec<usize> {
        let operation = |index: usize| self.waiting[index].operation;
        let holds_up = |before: usize, index: usize| {
            operation(before) == Operation::TakePool
                || (operation(before) != operation(index)
                    && worker(operation(before)) == worker(operation(index)))
        };
        let is_first = |&index: &usize| !(0..index).any(|before| holds_up(before, index));
        (0..self.waiting.len()).filter(is_first).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorder that always looks in time, on a clock of its own.
    struct Clock {
        now: Instant,
        expected: Expectations,
    }

    impl Clock {
        fn new() -> Self {
            let now = Instant::now();
            Self {
                now,
                expected: Expectations::new(now),
            }
        }

        fn expect(&mut self, operation: Operation, milliseconds: u64) {
            let limit = Duration::from_millis(milliseconds);
            self.expected.expect(operation, limit, self.now);
        }

        fn ask_again(&mut self, operation: Operation, milliseconds: u64) {
            let limit = Duration::from_millis(milliseconds);
            self.expected.ask_again(operation, limit, self.now);
        }

        /// Without a message.
        fn pass(&mut self, milliseconds: u64) {
            for _ in 0..milliseconds {
                self.now += Duration::from_millis(1);
                self.expected.look(Duration::ZERO, self.now);
            }
        }

        fn pause(&mut self, milliseconds: u64) {
            self.now += Duration::from_millis(milliseconds);
            self.expected.look(Duration::ZERO, self.now);
        }

        fn next(&self) -> Option<(Operation, u128)> {
            let next = self.expected.next();
            next.map(|(operation, left)| (operation, left.as_millis()))
        }
    }

    #[test]
    fn the_time_of_a_request_begins_after_those_before_it() {
        let mut clock = Clock::new();
        clock.expect(Operation::Open, 8000);
        clock.expect(Operation::Close, 5000);
        clock.pass(7000);
        assert_eq!(clock.next(), Some((Operation::Open, 1000)));
        assert!(clock.expected.end(Operation::Open));
        assert_eq!(clock.next(), Some((Operation::Close, 5000)));
        clock.pass(5000);
        assert_eq!(clock.next(), Some((Operation::Close, 0)));
        assert!(!clock.expected.end(Operation::Open));
    }

    #[test]
    fn nothing_begins_while_the_process_takes_a_pool() {
        let mut clock = Clock::new();
        clock.expect(Operation::Open, 8000);
        clock.expect(Operation::TakePool, 9000);
        clock.expect(Operation::RaiseAcknowledgement, 1000);
        clock.expect(Operation::Close, 5000);
        clock.pass(6000);
        // The opening began before.
        assert_eq!(clock.next(), Some((Operation::Open, 2000)));
        clock.expected.end(Operation::Open);
        clock.pass(1000);
        assert_eq!(clock.next(), Some((Operation::TakePool, 2000)));
        clock.expected.end(Operation::TakePool);
        clock.pass(500);
        assert_eq!(clock.next(), Some((Operation::RaiseAcknowledgement, 500)));
    }

    #[test]
    fn a_request_during_a_handover_has_its_whole_time_afterwards() {
        let mut clock = Clock::new();
        clock.expect(Operation::LowerAcknowledgement, 60_000);
        clock.expect(Operation::TakePool, 9000);
        clock.ask_again(Operation::LowerAcknowledgement, 1000);
        clock.pass(6000);
        assert_eq!(clock.next(), Some((Operation::TakePool, 3000)));
        clock.expected.end(Operation::TakePool);
        clock.pass(400);
        assert_eq!(clock.next(), Some((Operation::LowerAcknowledgement, 600)));
    }

    /// The pulse ends by itself, so a hang shows without the request.
    #[test]
    fn a_request_during_a_handover_does_not_stop_the_time_that_runs() {
        let mut clock = Clock::new();
        clock.expect(Operation::LowerAcknowledgement, 1200);
        clock.expect(Operation::TakePool, 9000);
        for _ in 0..3 {
            clock.pass(300);
            clock.ask_again(Operation::LowerAcknowledgement, 1000);
        }
        assert_eq!(clock.next(), Some((Operation::LowerAcknowledgement, 300)));
        clock.pass(300);
        assert_eq!(clock.next(), Some((Operation::LowerAcknowledgement, 0)));
        assert!(clock.expected.end(Operation::LowerAcknowledgement));
        assert!(!clock.expected.has(Operation::LowerAcknowledgement));
    }

    #[test]
    fn slots_are_wanted_while_a_capture_can_fill_them() {
        for (waiting, before_the_end, at_the_end) in [
            (vec![], true, false),
            (vec![Operation::Start, Operation::DeliverGroup], true, false),
            (vec![Operation::Stop], true, true),
            (vec![Operation::Stop, Operation::Close], true, true),
            (vec![Operation::TakePool], false, false),
            (vec![Operation::TakePool, Operation::Stop], false, false),
            (vec![Operation::ReturnPool], false, false),
            (vec![Operation::Stop, Operation::ReturnPool], false, false),
        ] {
            let mut clock = Clock::new();
            for &operation in &waiting {
                clock.expect(operation, 1000);
            }
            let wanted = [false, true].map(|is_ending| clock.expected.want_slots(is_ending));
            assert_eq!(wanted, [before_the_end, at_the_end], "{waiting:?}");
        }
    }

    #[test]
    fn different_parts_of_the_process_have_their_own_times() {
        let mut clock = Clock::new();
        clock.expect(Operation::Start, 3000);
        clock.pass(1000);
        clock.expect(Operation::RaiseAcknowledgement, 1500);
        clock.expect(Operation::LowerAcknowledgement, 700);
        clock.pass(500);
        assert_eq!(clock.next(), Some((Operation::RaiseAcknowledgement, 1000)));
        clock.expected.end(Operation::RaiseAcknowledgement);
        assert_eq!(clock.next(), Some((Operation::LowerAcknowledgement, 700)));
        clock.expected.end(Operation::LowerAcknowledgement);
        assert_eq!(clock.next(), Some((Operation::Start, 1500)));
    }

    #[test]
    fn time_in_which_the_recorder_was_late_does_not_count() {
        let mut clock = Clock::new();
        clock.expect(Operation::RaiseAcknowledgement, 1000);
        clock.pass(400);
        clock.pause(60_000);
        assert_eq!(clock.next(), Some((Operation::RaiseAcknowledgement, 600)));
        clock.pass(599);
        // An answer can still be unread behind an old message.
        let now = clock.now + Duration::from_millis(1);
        clock.expected.look(Duration::from_millis(900), now);
        let left = clock.expected.next().unwrap().1;
        assert_eq!(left, LATE);
        clock.now = now;
        clock.pass(500);
        assert_eq!(clock.next(), Some((Operation::RaiseAcknowledgement, 0)));
    }

    #[test]
    fn a_recorder_that_only_looks_now_and_then_still_notices_a_hang() {
        let mut clock = Clock::new();
        clock.expect(Operation::DeliverGroup, 2000);
        for _ in 0..5 {
            clock.pause(400);
        }
        assert_eq!(clock.next(), Some((Operation::DeliverGroup, 0)));
    }

    #[test]
    fn only_the_operation_itself_changes_its_time() {
        let mut clock = Clock::new();
        clock.expect(Operation::DeliverGroup, 2000);
        clock.expect(Operation::Stop, 6000);
        clock.pass(1000);
        clock.expect(Operation::DeliverGroup, 2000);
        clock.ask_again(Operation::Stop, 9000);
        clock.expected.end(Operation::DeliverGroup);
        assert_eq!(clock.next(), Some((Operation::Stop, 5000)));
        // Nobody has looked for a while.
        clock.now += Duration::from_millis(350);
        clock.ask_again(Operation::Stop, 700);
        clock.pass(600);
        assert_eq!(clock.next(), Some((Operation::Stop, 100)));
    }
}
