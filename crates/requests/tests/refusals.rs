use std::{fs::File, io::pipe};

use cam_recorder_requests::{Keyboard, StopSignals};

#[test]
fn input_that_is_no_terminal_is_refused() {
    let (reader, _writer) = pipe().unwrap();
    let errors = [
        Keyboard::check(File::open("/dev/null").unwrap()),
        Keyboard::check(reader),
    ];
    for error in errors {
        assert_eq!(
            error.unwrap_err().to_string(),
            "keyboard requests require an interactive terminal. Run the recorder in one, \
             or set recording.keyboard_enabled = false"
        );
    }
}

#[test]
fn the_signals_have_one_owner_at_a_time() {
    let (signals, _inputs) = StopSignals::install().unwrap();
    assert!(StopSignals::install().is_err());
    drop(signals);

    let files = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let before = files();
    for _ in 0..50 {
        StopSignals::install().unwrap();
        assert!(files() < before + 20);
    }
}
