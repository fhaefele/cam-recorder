//! What needs a terminal.

use super::*;

/// Opens a terminal and returns its screen and the side for programs.
fn terminal(columns: u16) -> (File, File) {
    let screen = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
    grantpt(&screen).unwrap();
    unlockpt(&screen).unwrap();
    let name = ptsname(&screen, Vec::new()).unwrap();
    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    let program_side = open(name, flags, Mode::empty()).unwrap();
    let size = Winsize {
        ws_row: 24,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&program_side, size).unwrap();
    (File::from(screen), File::from(program_side))
}

/// Reads until no program has the terminal any more, and answers like a
/// terminal that can report keys.
fn read_screen(mut screen: File) -> String {
    let mut shown = Vec::new();
    let mut buffer = [0; 4096];
    // Linux reports the end of a terminal as an error.
    while let Ok(read @ 1..) = screen.read(&mut buffer) {
        shown.extend(&buffer[..read]);
        if shown.ends_with(b"\x1b[c") {
            let features = key_features(&String::from_utf8_lossy(&shown));
            write!(screen, "\x1b[?{features}u\x1b[?2004;2$y\x1b[?62c").unwrap();
        }
    }
    String::from_utf8_lossy(&shown).replace("\r\n", "\n")
}

/// What the program has last told the terminal to report about keys.
fn key_features(shown: &str) -> u32 {
    let last = shown.rsplit_once("\x1b[=");
    last.map_or(0, |(_, last)| {
        last.split_once('u').unwrap().0.parse().unwrap()
    })
}

/// Runs a command in a terminal of that width and returns what it shows.
fn in_terminal(columns: u16, command: &mut Command) -> String {
    let (screen, terminal) = terminal(columns);
    command
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal);
    let mut child = command.spawn().unwrap();
    // Only the program still has the terminal, so reading ends with it.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let shown = read_screen(screen);
    child.wait().unwrap();
    shown
}

/// Records with the keyboard until a signal, and returns the exit code and what
/// was shown. The terminal must be as before, whether its user has stopped the
/// output with Ctrl+S or not.
fn record_with_keyboard(session: &Session, scenario: &str, is_stalled: bool) -> (i32, String) {
    let config = fs::read_to_string(&session.config).unwrap();
    let config = config.replace("keyboard_enabled = false", "keyboard_enabled = true");
    fs::write(&session.config, config).unwrap();
    let (screen, terminal) = terminal(80);
    let settings = || format!("{:?}", tcgetattr(&terminal).unwrap());
    let before = settings();
    let end = || Stdio::from(terminal.try_clone().unwrap());
    // Gives the program the terminal like a shell. It stays the same process.
    let child = Command::new("setsid")
        .args(["--ctty", PROGRAM, "record", "--color=never", "--config"])
        .arg(&session.config)
        .env("SIMULATION", format!("{scenario} until-stop"))
        .stdin(end())
        .stdout(end())
        .stderr(end())
        .spawn()
        .unwrap();
    let shown = thread::spawn(move || read_screen(screen));
    wait_for(session, "startup");
    assert_ne!(settings(), before, "the keyboard is not open");
    if is_stalled {
        tcflow(&terminal, Action::OOff).unwrap();
    }
    signal(&child, Signal::TERM);
    let status = end_of(child);
    assert_eq!(settings(), before);
    tcflow(&terminal, Action::OOn).unwrap();
    drop(terminal);
    (status.code().unwrap(), shown.join().unwrap())
}

#[test]
fn a_panic_gives_the_terminal_back_and_ends_the_session_as_usual() {
    for (scenario, code) in [("", 0), ("worker-panics=1", 0), ("panics", 1)] {
        for is_stalled in [false, true] {
            let session = Session::new();
            let scenario = format!("segments=3 {scenario}");
            let (exit_code, shown) = record_with_keyboard(&session, &scenario, is_stalled);
            assert_eq!(exit_code, code, "{scenario} {is_stalled}");
            assert_eq!(session.recorded().0.len(), 3);
            if !is_stalled {
                assert_eq!(
                    shown.contains("Internal error in thread"),
                    scenario.contains("panics")
                );
                let failure = "Recording failed: internal error: a synthetic fault\n";
                assert_eq!(shown.contains(failure), code == 1, "{shown:?}");
                assert_eq!(key_features(&shown), 0, "{shown:?}");
            }
        }
    }
}

/// With `stty tostop` the system suspends a program in the background that
/// writes to the terminal.
#[test]
fn a_recording_in_the_background_goes_on_whatever_the_terminal_wants() {
    const SHELL: &str = r#"set -m; stty tostop; "$@" < /dev/null & wait $!"#;
    let session = Session::new();
    let (screen, terminal) = terminal(80);
    let end = || Stdio::from(terminal.try_clone().unwrap());
    let child = Command::new("setsid")
        .args(["--ctty", "bash", "--norc", "-c", SHELL, "bash"])
        .args([PROGRAM, "record", "--config", &session.config])
        .env("SIMULATION", "segments=3")
        .stdin(end())
        .stdout(end())
        .stderr(end())
        .spawn()
        .unwrap();
    drop(terminal);
    let shown = thread::spawn(move || read_screen(screen));
    assert_eq!(end_of(child).code(), Some(0));
    assert_eq!(session.recorded().0.len(), 3);
    assert!(
        shown
            .join()
            .unwrap()
            .contains("Session stopped  3 accepted")
    );
}

#[test]
fn colour_is_for_terminals_and_for_those_who_ask() {
    let colored = |shown: &str| shown.contains("\x1b[");
    for arguments in [&["list"][..], &["list", "--help"], &["help", "list"]] {
        assert!(colored(&in_terminal(80, &mut command("", arguments))));
        let mut plain = command("", arguments);
        assert!(!colored(&in_terminal(80, plain.env("NO_COLOR", "1"))));
        let mut dumb = command("", arguments);
        assert!(!colored(&in_terminal(80, dumb.env("TERM", "dumb"))));
        let mut never = command("", arguments);
        assert!(!colored(&in_terminal(80, never.arg("--color=never"))));

        assert!(!colored(text(&run("", arguments).stdout)));
        let mut always = command("", arguments);
        let always = always.arg("--color=always").env("NO_COLOR", "1").output();
        assert!(colored(text(&always.unwrap().stdout)));
    }
    let json = &mut command("no-driver", &["list", "--json", "--color=always"]);
    assert!(!colored(&in_terminal(80, json)));
}

#[test]
fn help_is_wrapped_only_for_a_terminal() {
    let widest = |shown: &str| shown.lines().map(str::len).max().unwrap();
    let help = || {
        let mut command = command("", &["record", "--help"]);
        command.env("NO_COLOR", "1");
        command
    };
    assert!(
        widest(&in_terminal(60, &mut help())) <= 60 + 40,
        "paragraphs are wrapped"
    );
    assert!(widest(&in_terminal(300, &mut help())) <= 100);
    assert!(widest(text(&help().output().unwrap().stdout)) > 100);
}
