use std::time::{Duration, Instant};

use crate::Operation;

/// How long an answer may still take to arrive once the recorder has noticed that its time
/// is over. The recorder itself may not have run until then, so the answer can still be on
/// its way.
const ARRIVAL_TIME: Duration = Duration::from_millis(500);

/// What the camera process has to do, and until when.
///
/// One rule decides, with the clock of the recorder: the time of an operation begins with
/// its request, or with the answer to the one before if the process does that one first.
/// When it is over, whatever has arrived by then still counts, and nothing else does. So it
/// makes no difference how often the recorder looks.
#[derive(Debug, Default)]
pub struct Expectations {
    /// In the order of the requests. An operation that was asked for again is in here
    /// twice, and the time that ends first counts.
    waiting: Vec<Expectation>,
}

#[derive(Debug)]
struct Expectation {
    operation: Operation,
    limit: Duration,
    requested: Instant,
    /// Absent while the process has something else to do first.
    begun: Option<Instant>,
    /// When the recorder has noticed that the time is over.
    noticed: Option<Instant>,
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
        Operation::Survey
        | Operation::Open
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
    pub fn has(&self, operation: Operation) -> bool {
        let mut waiting = self.waiting.iter();
        waiting.any(|expected| expected.operation == operation)
    }

    pub fn is_idle(&self) -> bool {
        self.waiting.is_empty()
    }

    /// The final return and close are sent together after a clean stop.
    /// Both must finish within the original close budget.
    pub fn expect_return_and_close(&mut self, limit: Duration, now: Instant) {
        debug_assert!(self.is_idle());
        for operation in [Operation::Close, Operation::ReturnPool] {
            self.waiting.push(Expectation {
                operation,
                limit,
                requested: now,
                begun: Some(now),
                noticed: None,
            });
        }
    }

    /// Call this before the request is sent.
    pub fn expect(&mut self, operation: Operation, limit: Duration, now: Instant) {
        self.waiting.push(Expectation {
            operation,
            limit,
            requested: now,
            begun: None,
            noticed: None,
        });
        self.begin(now);
    }

    /// Begins the time of an operation anew, if it is expected. Never makes it end earlier.
    pub fn renew(&mut self, operation: Operation, at: Instant) {
        let waiting = self.waiting.iter_mut();
        for expected in waiting.filter(|expected| expected.operation == operation) {
            if expected.begun.is_some_and(|begun| begun < at) {
                expected.begun = Some(at);
                expected.noticed = None;
            }
        }
    }

    /// Changes the time of an operation, if it is expected.
    pub fn set_limit(&mut self, operation: Operation, limit: Duration) {
        let waiting = self.waiting.iter_mut();
        for expected in waiting.filter(|expected| expected.operation == operation) {
            expected.limit = limit;
        }
    }

    /// Whether something that has `arrived` can come from this operation: the process has begun
    /// with it, and not before the request.
    pub fn can_answer(&self, operation: Operation, arrived: Instant) -> bool {
        let mut waiting = self.waiting.iter();
        let first = waiting.find(|expected| expected.operation == operation);
        first
            .and_then(|expected| expected.begun)
            .is_some_and(|begun| begun <= arrived)
    }

    /// Ends an operation whose answer has `arrived`. Returns whether this can be the answer.
    pub fn answer(&mut self, operation: Operation, arrived: Instant) -> bool {
        let is_answer = self.can_answer(operation, arrived);
        if is_answer {
            self.end(operation, arrived);
        }
        is_answer
    }

    /// Expects an operation no more.
    pub fn end(&mut self, operation: Operation, at: Instant) {
        self.waiting
            .retain(|expected| expected.operation != operation);
        self.begin(at);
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

    /// The operations whose time is over. Only an answer that has arrived already can end
    /// one of them.
    pub fn overdue(&mut self, now: Instant) -> Vec<Operation> {
        let mut overdue = Vec::new();
        for expected in &mut self.waiting {
            let passed = |begun: Instant| now.saturating_duration_since(begun);
            if expected
                .begun
                .is_some_and(|begun| passed(begun) >= expected.limit)
            {
                let noticed = *expected.noticed.get_or_insert(now);
                if passed(noticed) >= ARRIVAL_TIME {
                    overdue.push(expected.operation);
                }
            }
        }
        overdue
    }

    /// Begins the time of the operations that nothing holds up any more. The one for the
    /// slots also reads all requests, so nothing begins that was asked for while it takes a
    /// pool.
    fn begin(&mut self, at: Instant) {
        for index in 0..self.waiting.len() {
            let operation = self.waiting[index].operation;
            let holds_up = |before: &Expectation| {
                before.operation == Operation::TakePool
                    || (before.operation != operation
                        && worker(before.operation) == worker(operation))
            };
            if !self.waiting[..index].iter().any(holds_up) {
                let expected = &mut self.waiting[index];
                let begun = at.max(expected.requested);
                expected.begun.get_or_insert(begun);
            }
        }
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
            Self {
                now: Instant::now(),
                expected: Expectations::default(),
            }
        }

        fn expect(&mut self, operation: Operation, milliseconds: u64) {
            let limit = Duration::from_millis(milliseconds);
            self.expected.expect(operation, limit, self.now);
        }

        fn answer(&mut self, operation: Operation) {
            assert!(self.expected.answer(operation, self.now));
        }

        /// Passes the time and returns what is overdue at its end.
        fn pass(&mut self, milliseconds: u64) -> Vec<Operation> {
            let mut overdue = Vec::new();
            for _ in 0..milliseconds {
                self.now += Duration::from_millis(1);
                overdue = self.expected.overdue(self.now);
            }
            overdue
        }

        /// In how many milliseconds something is overdue, without the time to arrive.
        fn next(&mut self) -> (Operation, u64) {
            let mut passed = 0;
            loop {
                if let [operation] = self.pass(1)[..] {
                    return (operation, passed - 499);
                }
                passed += 1;
            }
        }
    }

    #[test]
    fn retiring_the_image_pool_does_not_extend_the_close_deadline() {
        let mut clock = Clock::new();
        clock
            .expected
            .expect_return_and_close(Duration::from_secs(5), clock.now);
        assert!(clock.pass(4200).is_empty());
        clock.answer(Operation::ReturnPool);
        assert_eq!(clock.next(), (Operation::Close, 800));
    }

    #[test]
    fn the_time_of_a_request_begins_after_those_before_it() {
        let mut clock = Clock::new();
        clock.expect(Operation::Open, 8000);
        clock.expect(Operation::Close, 5000);
        assert_eq!(clock.pass(7000), []);
        clock.answer(Operation::Open);
        assert_eq!(clock.next(), (Operation::Close, 5000));
    }

    #[test]
    fn nothing_begins_while_the_process_takes_a_pool() {
        let mut clock = Clock::new();
        clock.expect(Operation::Open, 8000);
        clock.expect(Operation::TakePool, 9000);
        clock.expect(Operation::RaiseAcknowledgement, 1000);
        clock.expect(Operation::Close, 5000);
        assert_eq!(clock.pass(8499), []);
        // The opening began before.
        assert_eq!(clock.pass(1), [Operation::Open]);
        clock.answer(Operation::Open);
        assert_eq!(clock.pass(999), []);
        assert_eq!(clock.pass(1), [Operation::TakePool]);
        clock.answer(Operation::TakePool);
        assert_eq!(clock.next(), (Operation::RaiseAcknowledgement, 1000));
    }

    #[test]
    fn a_request_during_a_handover_has_its_whole_time_afterwards() {
        let mut clock = Clock::new();
        clock.expect(Operation::LowerAcknowledgement, 60_000);
        clock.expect(Operation::TakePool, 9000);
        clock.expect(Operation::LowerAcknowledgement, 1000);
        assert_eq!(clock.pass(6000), []);
        clock.answer(Operation::TakePool);
        assert_eq!(clock.next(), (Operation::LowerAcknowledgement, 1000));
    }

    /// The pulse ends by itself, so a hang shows without the request.
    #[test]
    fn a_request_during_a_handover_does_not_stop_the_time_that_runs() {
        let mut clock = Clock::new();
        clock.expect(Operation::LowerAcknowledgement, 1200);
        clock.expect(Operation::TakePool, 9000);
        clock.pass(900);
        clock.expect(Operation::LowerAcknowledgement, 1000);
        assert_eq!(clock.next(), (Operation::LowerAcknowledgement, 300));
        clock.answer(Operation::LowerAcknowledgement);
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
        clock.answer(Operation::RaiseAcknowledgement);
        assert_eq!(clock.next(), (Operation::LowerAcknowledgement, 700));
        clock.answer(Operation::LowerAcknowledgement);
        assert_eq!(clock.next(), (Operation::Start, 300));
    }

    /// How often it looks and how old the messages are that it reads changes no limit.
    #[test]
    fn a_recorder_that_looks_rarely_notices_a_hang_as_well() {
        for interval in [1, 90, 400, 700, 5000] {
            let mut clock = Clock::new();
            clock.expect(Operation::DeliverGroup, 2000);
            let interval = Duration::from_millis(interval);
            let begin = clock.now;
            while clock.expected.overdue(clock.now).is_empty() {
                clock.now += interval;
            }
            let took = clock.now - begin;
            let longest = Duration::from_millis(2500) + 2 * interval;
            assert!(took <= longest, "{interval:?}: {took:?}");
        }
    }

    /// The recorder itself did not run, so an answer may be on its way.
    #[test]
    fn an_answer_can_still_arrive_when_the_recorder_notices_that_its_time_is_over() {
        let mut clock = Clock::new();
        clock.expect(Operation::RaiseAcknowledgement, 1000);
        clock.now += Duration::from_secs(60);
        assert_eq!(clock.expected.overdue(clock.now), []);
        assert_eq!(clock.pass(499), []);
        assert_eq!(clock.pass(1), [Operation::RaiseAcknowledgement]);
    }

    #[test]
    fn only_the_operation_itself_changes_its_time() {
        let mut clock = Clock::new();
        clock.expect(Operation::DeliverGroup, 2000);
        clock.expect(Operation::Stop, 6000);
        let earlier = clock.now;
        clock.pass(1000);
        clock.expected.renew(Operation::DeliverGroup, clock.now);
        // A message from before changes nothing.
        clock.expected.renew(Operation::DeliverGroup, earlier);
        clock.expect(Operation::Stop, 9000);
        assert_eq!(clock.pass(2499), []);
        assert_eq!(clock.pass(1), [Operation::DeliverGroup]);
        clock.expected.end(Operation::DeliverGroup, clock.now);
        assert_eq!(clock.next(), (Operation::Stop, 2500));
    }

    #[test]
    fn an_answer_belongs_to_a_request_that_the_process_has_begun() {
        let mut clock = Clock::new();
        let before = clock.now;
        clock.pass(10);
        assert!(!clock.expected.answer(Operation::Open, clock.now));
        clock.expect(Operation::Open, 1000);
        clock.expect(Operation::Close, 1000);
        // It arrived before anybody asked.
        assert!(!clock.expected.answer(Operation::Open, before));
        // The process does this one later.
        assert!(!clock.expected.answer(Operation::Close, clock.now));
        clock.answer(Operation::Open);
        clock.answer(Operation::Close);
        assert!(!clock.expected.answer(Operation::Close, clock.now));
    }
}
