//! The keyboard and the signals in a real pseudo terminal.

mod support;

use std::{
    os::unix::process::ExitStatusExt,
    time::{Duration, Instant},
};

use rustix::process::Signal;
use support::{
    emulator::{Emulator, Protocol, ended_by},
    program::ANSWER_DELAY,
};

const REQUEST: &str = "\x1b[114;5u";
const REPEAT: &str = "\x1b[114;5:2u";
const RELEASE: &str = "\x1b[114;1:3u";
const CTRL_C: &str = "\x1b[99;5u";
const NOT_CLOSED: &str =
    "not closed: could not restore the terminal: it did not accept the complete control sequence";
const CTRL_Z: &str = "\x1b[122;5u";

/// The program that the emulator starts. It does nothing in a normal test run.
#[test]
fn program() {
    support::program::run();
}

fn open(program: &str) -> Emulator {
    let mut terminal = Emulator::start(program, Protocol::Complete);
    terminal.wait_for("open");
    terminal.wait_for_key_mode();
    terminal
}

fn request(terminal: &mut Emulator) {
    terminal.press(REQUEST);
    terminal.press(RELEASE);
    terminal.wait_for("request from Keyboard");
}

#[test]
fn a_held_chord_in_single_bytes_makes_one_request() {
    let mut terminal = open("");
    let keys = [REQUEST, REPEAT, REQUEST, REPEAT, RELEASE, "r\x12", CTRL_C].concat();
    for index in 0..keys.len() {
        terminal.press(&keys[index..=index]);
    }
    assert!(terminal.wait_for_end().success());
    terminal.wait_for_normal_mode();
    assert_eq!(
        terminal.reported,
        ["open", "request from Keyboard", "stop by CtrlC", "closed"]
    );
}

#[test]
fn a_request_before_ctrl_c_in_the_same_input_counts() {
    let mut terminal = open("");
    terminal.press(&[REQUEST, CTRL_C, REQUEST].concat());
    assert!(terminal.wait_for_end().success());
    assert_eq!(
        terminal.reported[1..],
        ["request from Keyboard", "stop by CtrlC", "closed"]
    );
}

#[test]
fn a_terminal_that_cannot_report_a_held_key_is_refused() {
    for (protocol, message) in [
        (
            Protocol::Unknown,
            "keyboard requests require a terminal supporting the Kitty keyboard protocol",
        ),
        (
            Protocol::Silent,
            "keyboard requests require a terminal supporting the Kitty keyboard protocol, \
             and this one did not answer within 1 s",
        ),
        (
            Protocol::WithoutReleases,
            "terminal cannot report Kitty keyboard press, repeat, and release events",
        ),
    ] {
        let mut terminal = Emulator::start("", protocol);
        assert_eq!(terminal.wait_for_end().code(), Some(2));
        terminal.wait_for_normal_mode();
        let advice = "Run the recorder outside tmux and screen, in a terminal such as Kitty, \
            Ghostty or foot, or set recording.keyboard_enabled = false";
        assert_eq!(terminal.reported, [format!("{message}. {advice}")]);
    }
}

#[test]
fn a_terminal_that_knows_no_layouts_is_enough() {
    let mut terminal = Emulator::start("", Protocol::WithoutLayouts);
    terminal.wait_for("open");
    request(&mut terminal);
}

#[test]
fn keys_that_are_typed_before_the_terminal_answers_count() {
    // Ctrl+C as an outer program had the terminal send it.
    let mut terminal = Emulator::start_in("", Protocol::Complete, 1, false);
    terminal.typed_before_answers = vec![CTRL_C];
    assert!(terminal.wait_for_end().success());
    assert_eq!(terminal.reported, ["open", "stop by CtrlC", "closed"]);
    terminal.wait_for_normal_mode();

    // And as every other terminal sends it.
    let mut terminal = Emulator::start("", Protocol::Complete);
    terminal.typed_before_answers = vec!["\x03"];
    assert!(terminal.wait_for_end().success());
    assert_eq!(terminal.reported, ["open", "stop by CtrlC", "closed"]);

    let mut terminal = Emulator::start("typed early", Protocol::Complete);
    terminal.answer_delay = ANSWER_DELAY;
    terminal.typed_before_answers = vec!["", REQUEST];
    terminal.wait_for("request from Keyboard");
    terminal.wait_for("typed early: true");

    // Before the first answer the keys belong to whatever ran earlier.
    let mut terminal = Emulator::start("", Protocol::Complete);
    terminal.typed_before_answers = vec![REQUEST];
    terminal.wait_for("open");
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    assert_eq!(terminal.reported, ["open", "stop by CtrlC", "closed"]);
}

#[test]
fn control_characters_in_a_paste_change_nothing() {
    let mut terminal = open("");
    for paste in ["abc\x03def", "abc\x1cdef", "abc\x13def"] {
        terminal.press(&format!("\x1b[200~{paste}\x1b[201~"));
        request(&mut terminal);
    }
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    assert_eq!(terminal.reported.last().unwrap(), "closed");
    terminal.wait_for_normal_mode();
}

#[test]
fn modes_of_an_outer_program_stay() {
    let mut terminal = Emulator::start_in("", Protocol::Complete, 1, true);
    terminal.wait_for("open");
    terminal.wait_for_key_mode();
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    terminal.wait_for_normal_mode();
}

#[test]
fn the_terminal_is_restored_however_the_program_ends() {
    for (reaction, code, signal) in [
        ("error", Some(2), None),
        ("panic", Some(101), None),
        ("panic twice", None, Some(Signal::ABORT)),
        ("exit", Some(7), None),
        ("abort", None, Some(Signal::ABORT)),
        ("abort with blocked signals", None, Some(Signal::ABORT)),
        ("fault", None, Some(Signal::SEGV)),
        ("fault with blocked signals", None, Some(Signal::SEGV)),
        ("overflow", None, Some(Signal::ABORT)),
    ] {
        let mut terminal = open(reaction);
        terminal.press(REQUEST);
        let status = terminal.wait_for_end();
        assert_eq!(
            (status.code(), ended_by(status)),
            (code, signal),
            "{reaction}"
        );
        terminal.wait_for_normal_mode();
    }
}

#[test]
fn a_panic_in_another_thread_leaves_the_keyboard_working() {
    let mut terminal = open("other thread");
    request(&mut terminal);
    terminal.wait_for("other thread panicked");
    request(&mut terminal);
    terminal.press(CTRL_C);
    terminal.wait_for("closed");
    assert!(terminal.wait_for_end().success());
}

#[test]
fn a_signal_to_stop_ends_the_session_in_order() {
    for (signal, cause) in [
        (Signal::INT, "CtrlC"),
        (Signal::TERM, "Sigterm"),
        (Signal::HUP, "Sighup"),
    ] {
        let mut terminal = open("");
        terminal.signal(signal);
        assert!(terminal.wait_for_end().success());
        terminal.wait_for_normal_mode();
        assert_eq!(
            terminal.reported,
            ["open", &format!("stop by {cause}"), "closed"]
        );
    }
}

#[test]
fn signals_count_that_the_parent_process_had_blocked() {
    for (signal, cause) in [
        (Signal::INT, "CtrlC"),
        (Signal::TERM, "Sigterm"),
        (Signal::HUP, "Sighup"),
    ] {
        let mut terminal = open("blocked signals");
        // As if another program had used the terminal.
        terminal.features = 0;
        terminal.signal(Signal::CONT);
        terminal.wait_for_key_mode();
        terminal.signal(signal);
        terminal.wait_for(&format!("stop by {cause}"));
        assert!(terminal.wait_for_end().success());
    }
}

#[test]
fn further_signals_do_not_cut_the_end_short() {
    let mut terminal = open("slow end");
    terminal.press(CTRL_C);
    terminal.wait_for("closed");
    terminal.wait_for_normal_mode();
    // Without the protocol, the terminal turns this into a signal.
    terminal.press("\x03");
    terminal.signal(Signal::HUP);
    terminal.signal(Signal::TERM);
    terminal.wait_for("finished");
    assert!(terminal.wait_for_end().success());
}

#[test]
fn a_program_under_nohup_ignores_a_hang_up() {
    let mut terminal = open("nohup");
    terminal.signal(Signal::HUP);
    request(&mut terminal);
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    assert_eq!(
        terminal.reported,
        ["open", "request from Keyboard", "stop by CtrlC", "closed"]
    );
}

#[test]
fn under_nohup_closing_the_terminal_ends_only_the_keyboard() {
    for (signal, cause) in [(Signal::INT, "CtrlC"), (Signal::TERM, "Sigterm")] {
        let mut terminal = open("nohup");
        terminal.close_and_wait_for_keyboard();
        terminal.signal(signal);
        assert!(terminal.wait_for_end().success());
        assert_eq!(
            terminal.reported,
            [
                "open",
                &format!("stop by {cause}"),
                "keyboard detached",
                "closed"
            ]
        );
    }
}

#[test]
fn a_terminal_that_lost_its_shell_ends_the_session() {
    let mut terminal = open("shell ");
    let job = terminal.kill_shell();
    job.wait_for_end();
    terminal.wait_for_normal_mode();
    // The job can report its end after restoring the terminal. Either
    // SIGHUP or the keyboard reader can report the loss first.
    terminal.read_reports();
    let reports: Vec<_> = terminal
        .reported
        .iter()
        .map(String::as_str)
        .filter(|text| !text.starts_with("job "))
        .collect();
    assert!(
        matches!(
            reports.as_slice(),
            ["open", "stop by Sighup", "closed"]
                | [
                    "open",
                    "could not read the keyboard: the terminal does not control the recorder any more"
                ]
        ),
        "{reports:?}"
    );
}

#[test]
fn under_nohup_losing_the_shell_restores_the_terminal_and_ends_only_the_keyboard() {
    let mut terminal = open("shell nohup");
    let job = terminal.kill_shell();
    // Leave the window open until the reader has noticed the missing shell.
    terminal.wait_for_normal_mode();
    job.terminate();
    terminal.wait_for("stop by Sigterm");
    terminal.wait_for("keyboard detached");
    terminal.wait_for("closed");
    job.wait_for_end();
}

#[test]
fn a_signal_that_kills_does_not_wait_for_changes_that_are_over() {
    let mut terminal = open("");
    let start = Instant::now();
    terminal.signal(Signal::QUIT);
    assert_eq!(ended_by(terminal.wait_for_end()), Some(Signal::QUIT));
    // An unfinished change delays it by 1 s.
    assert!(start.elapsed() < Duration::from_millis(800));
}

#[test]
fn every_other_deadly_signal_restores_the_terminal_and_still_kills() {
    for signal in [
        Signal::ABORT,
        Signal::ALARM,
        Signal::BUS,
        Signal::FPE,
        Signal::ILL,
        Signal::IO,
        Signal::POWER,
        Signal::PROF,
        Signal::QUIT,
        Signal::SEGV,
        Signal::STKFLT,
        Signal::SYS,
        Signal::TRAP,
        Signal::USR1,
        Signal::USR2,
        Signal::VTALARM,
        Signal::XCPU,
        real_time(libc::SIGRTMIN()),
        real_time(libc::SIGRTMAX()),
    ] {
        let mut terminal = open("");
        terminal.signal(signal);
        assert_eq!(terminal.wait_for_end().signal(), Some(signal.as_raw()));
        terminal.wait_for_normal_mode();
    }
}

fn real_time(number: i32) -> Signal {
    // SAFETY: The C library leaves these to programs.
    unsafe { Signal::from_raw_unchecked(number) }
}

#[test]
fn signals_that_another_library_handles_stay_with_it() {
    let mut terminal = open("own handlers");
    terminal.signal(Signal::USR1);
    terminal.signal(Signal::SEGV);
    request(&mut terminal);
    terminal.wait_for_key_mode();
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
}

#[test]
fn a_deadly_signal_restores_a_terminal_that_is_never_idle() {
    for _ in 0..10 {
        let mut terminal = open("chatter");
        request(&mut terminal);
        terminal.wait_for("chattering");
        terminal.signal(Signal::QUIT);
        assert_eq!(ended_by(terminal.wait_for_end()), Some(Signal::QUIT));
        terminal.wait_for_normal_mode();
    }
}

#[test]
fn a_deadly_signal_during_a_slow_end_leaves_normal_settings() {
    let mut terminal = open("stall");
    terminal.press(&[REQUEST, RELEASE].concat());
    terminal.wait_without_reading("stalled");
    terminal.press(CTRL_C);
    terminal.wait_without_reading("stop by CtrlC");
    std::thread::sleep(Duration::from_millis(100));
    terminal.signal(Signal::QUIT);
    terminal.wait_for_end_without_reading();
    assert!(!terminal.is_changed());
}

#[test]
fn many_keyboards_need_no_more_files_than_one() {
    let mut terminal = open("reopen");
    assert_eq!(terminal.reported, ["further files: 0", "open"]);
    request(&mut terminal);
}

#[test]
fn settings_that_another_program_leaves_do_not_cost_a_request() {
    let mut terminal = open("");
    // Such as a program that the recorder has started.
    terminal.reset_settings();
    terminal.features = 0;
    terminal.wait_for_key_mode();
    request(&mut terminal);
}

#[test]
fn pastes_are_marked_again_after_another_program_ended_that() {
    let mut terminal = Emulator::start_in("", Protocol::Complete, 0, true);
    terminal.wait_for("open");
    terminal.reset_settings();
    terminal.features = 0;
    terminal.marks_pastes = false;
    terminal.wait_for_key_mode();
    assert!(terminal.marks_pastes);
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    terminal.wait_for_normal_mode();
}

#[test]
fn the_protocol_returns_after_another_program_changed_only_the_output_settings() {
    let mut terminal = open("");
    terminal.features = 0;
    terminal.stop_processing_output();
    terminal.wait_for_key_mode();
    assert!(terminal.processes_output());
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    terminal.wait_for_normal_mode();
}

#[test]
fn single_keys_arrive_after_another_program_read_in_blocks() {
    let mut terminal = open("");
    terminal.read_in_blocks(64);
    request(&mut terminal);
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
}

#[test]
fn a_child_process_leaves_the_terminal_to_the_recorder() {
    let mut terminal = open("fork");
    request(&mut terminal);
    terminal.wait_for("child ended");
    assert!(terminal.is_changed());
    request(&mut terminal);
    terminal.wait_for_key_mode();
}

#[test]
fn after_sigkill_nobody_restores_the_terminal() {
    let mut terminal = open("");
    terminal.signal(Signal::KILL);
    assert_eq!(ended_by(terminal.wait_for_end()), Some(Signal::KILL));
    assert_eq!(terminal.features, 7);
    assert!(terminal.is_changed());
}

#[test]
fn a_closed_terminal_is_reported_as_such() {
    // Its signal and its end can be noticed in any order.
    for _ in 0..20 {
        let mut terminal = open("");
        terminal.close();
        assert!(terminal.wait_for_end().success());
        assert_eq!(
            terminal.reported,
            ["open", "stop by TerminalClosed", "closed"]
        );
    }
}

#[test]
fn a_request_to_suspend_does_nothing() {
    let mut terminal = open("shell slow end");
    for _ in 0..50 {
        terminal.signal_job(Signal::TSTP);
        std::thread::sleep(Duration::from_micros(30));
        terminal.signal_job(Signal::CONT);
    }
    terminal.signal_job(Signal::TSTP);
    request(&mut terminal);
    terminal.wait_for_key_mode();
    terminal.press(CTRL_C);
    terminal.wait_for("closed");
    terminal.wait_for_normal_mode();

    // Also while recordings are still being written.
    terminal.press("\x1a");
    terminal.signal_job(Signal::TSTP);
    // What the program waits for before it ends.
    terminal.signal_job(Signal::INT);
    terminal.signal_job(Signal::HUP);
    terminal.signal_job(Signal::TERM);
    terminal.wait_for("finished");
    terminal.wait_for("job ended with Some(0)");
    assert!(!terminal.reported.contains(&"job stopped".to_owned()));
}

#[test]
fn ctrl_z_during_a_session_changes_nothing() {
    let mut terminal = open("shell ");
    request(&mut terminal);
    // As the protocol reports it, and as a control character, for example in a paste.
    terminal.press(&[CTRL_Z, "\x1b[122;5:3u", "\x1a"].concat());
    request(&mut terminal);
    terminal.wait_for_key_mode();
    terminal.press(CTRL_C);
    terminal.wait_for("job ended with Some(0)");
    terminal.wait_for_normal_mode();
    assert!(!terminal.reported.contains(&"job stopped".to_owned()));
}

#[test]
fn ctrl_z_while_the_terminal_is_asked_changes_nothing() {
    let mut terminal = Emulator::start("shell ", Protocol::Complete);
    terminal.typed_before_answers = vec!["\x1a", "\x1a"];
    terminal.wait_for("open");
    request(&mut terminal);
    terminal.press(CTRL_C);
    terminal.wait_for("job ended with Some(0)");
    terminal.wait_for_normal_mode();
    assert!(!terminal.reported.contains(&"job stopped".to_owned()));
}

#[test]
fn ctrl_z_requests_if_it_is_the_configured_key() {
    let mut terminal = open("shell bound-to-z");
    terminal.press(CTRL_Z);
    terminal.wait_for("request from Keyboard");
    terminal.press(CTRL_C);
    terminal.wait_for("job ended with Some(0)");
}

#[test]
fn a_recorder_in_the_background_leaves_the_terminal_to_the_shell() {
    let mut terminal = open("shell ");
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    terminal.press("bg\n");
    terminal.wait_for("job in background");
    terminal.wait_for_normal_mode();
    terminal.press("fg\n");
    terminal.wait_for_key_mode();
    request(&mut terminal);

    // It can also end there.
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    terminal.press("bg\n");
    terminal.wait_for("job in background");
    terminal.signal_job(Signal::TERM);
    terminal.wait_for("closed");
    terminal.wait_for_normal_mode();
}

#[test]
fn a_window_closed_on_a_suspended_recorder_ends_it() {
    let mut terminal = open("shell ");
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    terminal.close();
    terminal.wait_for("stop by TerminalClosed");
    terminal.wait_for("closed");
}

#[test]
fn the_key_mode_returns_after_a_stop_that_nobody_can_catch() {
    let mut terminal = open("shell ");
    request(&mut terminal);
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    // In place of the shell, which would switch to its own mode.
    terminal.features = 0;
    terminal.press("fg\n");
    terminal.wait_for_key_mode();
    request(&mut terminal);
    terminal.press(CTRL_C);
    terminal.wait_for("job ended with Some(0)");
    terminal.wait_for_normal_mode();
}

#[test]
fn a_key_that_is_held_while_the_recorder_continues_makes_one_request() {
    loop {
        let start = Instant::now();
        let mut terminal = open("");
        terminal.press(REQUEST);
        terminal.wait_for("request from Keyboard");
        // As if another program had used the terminal.
        terminal.features = 0;
        terminal.signal(Signal::CONT);
        terminal.wait_for_key_mode();
        // Some terminals report a repeat as a press.
        terminal.press(&[REQUEST, RELEASE, CTRL_C].concat());
        assert!(terminal.wait_for_end().success());
        // After 2 s, it would count as a new press.
        if start.elapsed() < Duration::from_secs(2) {
            assert_eq!(
                terminal.reported[1..],
                ["request from Keyboard", "stop by CtrlC", "closed"]
            );
            break;
        }
    }
}

#[test]
fn a_recorder_in_the_background_leaves_none_of_its_own_settings() {
    let mut terminal = open("shell ");
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    assert!(terminal.is_changed());
    terminal.press("bg as it is\n");
    terminal.wait_for("job in background");
    terminal.wait_for_normal_mode();
}

#[test]
fn changed_output_settings_do_not_keep_the_key_mode_in_the_background() {
    // The silent one is stopped while the recorder still waits for an answer.
    for protocol in [Protocol::Complete, Protocol::Silent] {
        let mut terminal = Emulator::start("shell ", protocol);
        terminal.wait_for_changed_settings();
        if protocol == Protocol::Complete {
            terminal.wait_for("open");
        }
        terminal.stop_processing_output();
        terminal.signal_job(Signal::STOP);
        terminal.wait_for("job stopped");
        terminal.press("bg as it is\n");
        terminal.wait_for("job in background");
        terminal.wait_for_line_mode();
    }
}

#[test]
fn settings_that_another_job_has_changed_stay() {
    let mut terminal = open("shell ");
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    terminal.press("bg and read\n");
    terminal.wait_for("job in background");
    terminal.wait_for_features(0);
    terminal.wait_for_line_mode();
    assert!(!terminal.processes_output());
    assert_eq!(terminal.interrupt_character(), 0x18);
}

#[test]
fn a_recorder_moved_to_the_background_during_its_start_leaves_no_settings() {
    // It still waits for an answer when it is stopped.
    let mut terminal = Emulator::start("shell ", Protocol::Silent);
    terminal.wait_for_changed_settings();
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    assert!(terminal.is_changed());
    terminal.press("bg as it is\n");
    terminal.wait_for("job in background");
    terminal.wait_for_normal_mode();
}

#[test]
fn a_session_gets_no_signal_of_the_last_one() {
    let mut terminal = Emulator::start("sessions", Protocol::Complete);
    assert!(terminal.wait_for_end().success());
    assert_eq!(terminal.reported, ["all sessions ended"]);
}

#[test]
fn other_keys_and_text_mean_nothing() {
    let mut terminal = open("");
    terminal.press("\u{c3}\r\n\t\x7f\x1b[13u\x1b[200~one\rtwo\n\x1b[201~\x04");
    request(&mut terminal);
    assert_eq!(terminal.reported, ["open", "request from Keyboard"]);
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end().success());
    terminal.wait_for_normal_mode();
}

#[test]
fn a_recorder_that_wakes_in_the_background_leaves_the_settings_of_the_shell() {
    let mut terminal = open("shell ");
    terminal.signal_job(Signal::STOP);
    terminal.wait_for("job stopped");
    terminal.press("bg and edit\n");
    terminal.wait_for("job in background");
    terminal.wait_for_features(0);
    terminal.signal_job(Signal::TERM);
    terminal.wait_for("closed");
    assert!(terminal.is_changed());
}

#[test]
fn a_recorder_started_in_the_background_is_refused() {
    let mut terminal = Emulator::start("shell-in-background ", Protocol::Complete);
    terminal.wait_for(
        "keyboard requests require the recorder to run in the foreground of its terminal. \
         Start it without &, or set recording.keyboard_enabled = false",
    );
    terminal.wait_for("job ended with Some(2)");
    terminal.wait_for_normal_mode();
}

#[test]
fn a_terminal_of_another_session_is_refused() {
    let mut terminal = Emulator::start("other session", Protocol::Complete);
    assert_eq!(terminal.wait_for_end().code(), Some(2));
    assert_eq!(
        terminal.reported,
        [
            "keyboard requests require the terminal that controls the recorder. Start it from \
             the shell of that terminal, without setsid or su -c, or set recording.keyboard_enabled = false"
        ]
    );
    terminal.wait_for_normal_mode();
}

#[test]
fn a_stalled_terminal_delays_neither_requests_nor_the_end() {
    let mut terminal = open("stall");
    terminal.press(&[REQUEST, RELEASE].concat());
    terminal.wait_without_reading("stalled");
    terminal.press(REQUEST);
    terminal.wait_without_reading("request from Keyboard");
    terminal.press(CTRL_C);
    assert!(terminal.wait_for_end_without_reading().success());
    assert_eq!(terminal.reported.last().unwrap(), NOT_CLOSED);
    // The settings of the kernel do not depend on the emulator.
    assert!(!terminal.is_changed());
}

#[test]
fn a_stalled_terminal_is_changed_as_soon_as_it_reads_again() {
    let mut terminal = open("stall");
    terminal.press(&[REQUEST, RELEASE].concat());
    terminal.wait_without_reading("stalled");
    terminal.signal(Signal::CONT);
    terminal.press(&[REQUEST, RELEASE].concat());
    terminal.wait_without_reading("request from Keyboard");
    // Longer than the recorder waits for a terminal.
    std::thread::sleep(Duration::from_millis(400));
    // As if another program had used the terminal.
    terminal.features = 0;
    terminal.wait_for_key_mode_while_typing();
    request(&mut terminal);
}

#[test]
fn what_a_stalled_terminal_could_not_undo_is_tried_again() {
    for reads_again in [false, true] {
        let mut terminal = open("shell stall");
        terminal.press(&[REQUEST, RELEASE].concat());
        terminal.wait_without_reading("stalled");
        terminal.signal_job(Signal::STOP);
        terminal.wait_without_reading("job stopped");
        terminal.press("bg\n");
        terminal.wait_without_reading("job in background");
        // The recorder gives up for the first time.
        std::thread::sleep(Duration::from_millis(400));
        if reads_again {
            terminal.wait_for_normal_mode();
        }
        terminal.signal_job(Signal::TERM);
        let end = if reads_again { "closed" } else { NOT_CLOSED };
        terminal.wait_without_reading(end);
    }
}
