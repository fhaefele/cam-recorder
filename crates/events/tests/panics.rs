//! Alone in its process, because the panic hook belongs to all threads.

use cam_recorder_events::{RecordStatus, StatusStream};
use std::{
    fs::File,
    io::{Read, Seek},
    panic,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::Duration,
};

/// The panics that the hook from before has heard of.
static BEFORE: AtomicU64 = AtomicU64::new(0);

/// How many panics the lines stand for.
fn told(mut errors: File) -> u64 {
    let mut text = String::new();
    errors.rewind().unwrap();
    errors.read_to_string(&mut text).unwrap();
    let count = |line: &str| match line.strip_prefix('(') {
        Some(note) => note.split(' ').next().unwrap().parse().unwrap(),
        None => {
            assert!(line.starts_with("Internal error in thread "), "{line}");
            1
        }
    };
    text.lines().map(count).sum()
}

#[test]
fn no_panic_is_lost_while_the_session_ends() {
    panic::set_hook(Box::new(|_| {
        BEFORE.fetch_add(1, Ordering::Relaxed);
    }));
    for _ in 0..20 {
        BEFORE.store(0, Ordering::Relaxed);
        let errors = tempfile::tempfile().unwrap();
        let stream = StatusStream::new(errors.try_clone().unwrap());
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
        let told = told(errors);
        assert!(told >= 100);
        assert_eq!(told + BEFORE.load(Ordering::Relaxed), all.into_inner());
    }
}
