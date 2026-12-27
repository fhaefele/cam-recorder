//! Alone in its process, because the panic hook belongs to all threads.

mod common;

use cam_recorder_events::{Outcome, RecordStatus, StatusStream};
use common::{RUN, Recorder, events, pipe, read_stream};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    panic,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::Duration,
};

/// The panics that the hook from before has heard of.
static BEFORE: AtomicU64 = AtomicU64::new(0);

/// How many panics the lines stand for.
fn told(text: &str) -> u64 {
    let count = |line: &str| match line.split_once(" more internal error") {
        Some((count, _)) => count.parse().unwrap(),
        None => {
            assert!(line.starts_with("Internal error in thread "), "{line}");
            1
        }
    };
    text.lines().map(count).sum()
}

/// One test, because the hook belongs to the process.
#[test]
fn no_panic_is_lost_without_a_word() {
    told_until_the_end();
    told_to_the_client();
}

/// Stderr took everything until its reader left. Only the last event can tell
/// that something came after that.
fn told_to_the_client() {
    // Before the hook that would hide a mistake in here.
    let unused = json!({"acknowledgement_output": "not-opened", "frame_triggers_stopped": null});
    let session = events(&Recorder::new().end(unused).log());
    for panics_after in [0, 1] {
        let (reader, errors) = pipe();
        let (text, stream) = read_stream();
        let mut status = RecordStatus::json(stream, errors);
        status.report_panics();
        let fail = || panic::catch_unwind(|| panic!("a synthetic fault")).unwrap_err();
        for _ in 0..10 {
            fail();
        }
        let mut lines = BufReader::new(reader).lines();
        for _ in 0..10 {
            let line = lines.next().unwrap().unwrap();
            assert!(line.starts_with("Internal error in thread "), "{line}");
        }
        drop(lines);
        for _ in 0..panics_after {
            fail();
        }
        for event in &session {
            status.event(event);
        }
        let outcome = status.finished(Some(RUN), &[]);
        status.close();
        assert_eq!(outcome, Outcome::Ok);
        let text = text.join().unwrap();
        let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["event"], "finished");
        assert_eq!(
            last["stderr_incomplete"] == true,
            panics_after > 0,
            "{last}"
        );
    }
}

fn told_until_the_end() {
    panic::set_hook(Box::new(|_| {
        BEFORE.fetch_add(1, Ordering::Relaxed);
    }));
    for _ in 0..20 {
        BEFORE.store(0, Ordering::Relaxed);
        let (errors, stream) = read_stream();
        let mut status = RecordStatus::json(StatusStream::disabled(), stream);
        status.report_panics();
        let (is_over, all) = (AtomicBool::new(false), AtomicU64::new(0));
        thread::scope(|scope| {
            scope.spawn(|| {
                while !is_over.load(Ordering::Relaxed) {
                    panic::catch_unwind(|| panic!("a synthetic fault")).unwrap_err();
                    all.fetch_add(1, Ordering::Relaxed);
                }
            });
            // More than are shown one by one.
            while all.load(Ordering::Relaxed) < 100 {
                thread::yield_now();
            }
            status.close();
            // Later ones are for the hook from before.
            while BEFORE.load(Ordering::Relaxed) == 0 {
                thread::sleep(Duration::from_micros(100));
            }
            is_over.store(true, Ordering::Relaxed);
        });
        let told = told(&errors.join().unwrap());
        assert!(told >= 100);
        assert_eq!(told + BEFORE.load(Ordering::Relaxed), all.into_inner());
    }
    drop(panic::take_hook());
}
