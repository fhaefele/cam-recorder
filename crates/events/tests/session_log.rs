mod common;

use cam_recorder_events::{
    Decoded, Event, EventBody, FrameLoss, LineProblem, LogFailure, LogReader, LogStorage,
    ReadLimits, RecordingSummary, SessionEnd, SessionLog, UnknownEnd,
};
use common::{SESSION, event, events};
use proptest::prelude::*;
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Cursor, Read},
    iter,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

const LONG: Duration = Duration::from_secs(20);

fn create(path: &Path) -> File {
    OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(path)
        .unwrap()
}

/// Reads everything and returns how the session ended.
fn end_of(log: impl AsRef<[u8]>) -> SessionEnd {
    let mut reader = LogReader::new(log.as_ref());
    reader.by_ref().for_each(drop);
    reader.session_end()
}

#[test]
fn a_written_session_reads_back_in_order() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runtime.jsonl");
    let log = SessionLog::start(create(&path)).unwrap();
    let session = events(SESSION);
    for event in &session {
        log.append(event).unwrap();
    }
    let report = log.close(LONG);
    assert_eq!((report.written, report.lost), (session.len() as u64, 0));
    assert!(report.failure.is_none() && report.synced);

    let written = fs::read_to_string(&path).unwrap();
    assert_eq!(events(&written), session);
    assert_eq!(
        end_of(&written),
        SessionEnd::Stopped(RecordingSummary {
            saved_valid: 1,
            saved_invalid: 1,
            incomplete: 1,
            publication_failures: 1,
            rejected: 2,
        })
    );
}

fn wait_for_failure(log: &SessionLog) -> LogFailure {
    let started = Instant::now();
    loop {
        if let Some(failure) = log.failure() {
            return failure;
        }
        assert!(started.elapsed() < LONG);
        std::thread::yield_now();
    }
}

/// An event that fits no line.
fn oversized() -> Event {
    let mut large = event("preview-failure");
    let EventBody::PreviewFailure(failure) = &mut large.body else {
        unreachable!()
    };
    failure.message = "x".repeat(1024 * 1024);
    large
}

/// A disk that takes a number of lines and then half a line.
struct FillingDisk {
    room: usize,
    file: File,
}

impl LogStorage for FillingDisk {
    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        if self.room == 0 {
            self.file.append(&line[..line.len() / 2])?;
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.room -= 1;
        self.file.append(line)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync()
    }
}

#[test]
fn a_full_disk_ends_the_log_and_is_reported_with_the_lost_events() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runtime.jsonl");
    let log = SessionLog::start(FillingDisk {
        room: 3,
        file: create(&path),
    })
    .unwrap();
    let session = events(SESSION);
    for event in &session[..4] {
        log.append(event).unwrap();
    }
    wait_for_failure(&log);
    assert!(matches!(
        log.append(session.last().unwrap()),
        Err(LogFailure::Write(error)) if error.kind() == io::ErrorKind::StorageFull
    ));
    // The first failure stays the reason, also for an event that is too large.
    assert!(matches!(
        log.append(&oversized()),
        Err(LogFailure::Write(_))
    ));
    let report = log.close(LONG);
    assert_eq!((report.written, report.lost), (3, 3));
    assert!(matches!(report.failure, Some(LogFailure::Write(_))));
    assert!(!report.synced);

    let written = fs::read(&path).unwrap();
    let mut reader = LogReader::new(&written[..]);
    let entries: Vec<_> = reader.by_ref().collect();
    assert_eq!(entries.len(), 4);
    assert!(entries[..3].iter().all(|entry| entry.content.is_ok()));
    assert!(matches!(entries[3].content, Err(LineProblem::Truncated)));
    assert_eq!(
        reader.session_end(),
        SessionEnd::Unknown(UnknownEnd::Truncated)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_error_of_a_full_device_reaches_the_session() {
    let full = OpenOptions::new().append(true).open("/dev/full").unwrap();
    let log = SessionLog::start(full).unwrap();
    log.append(&event("session-start")).unwrap();
    let report = log.close(LONG);
    assert_eq!((report.written, report.lost), (0, 1));
    let failure = report.failure.unwrap().to_string();
    assert!(failure.contains("No space left on device"), "{failure}");
}

/// A disk that hangs until the sender is dropped.
struct HangingDisk(mpsc::Receiver<()>);

impl LogStorage for HangingDisk {
    fn append(&mut self, _: &[u8]) -> io::Result<()> {
        let _ = self.0.recv();
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_hanging_disk_delays_neither_the_session_nor_its_end() {
    let (release, disk) = mpsc::channel();
    let log = SessionLog::start(HangingDisk(disk)).unwrap();
    let event = event("startup");
    let line = event.to_json().len() as u64 + 1;
    let started = Instant::now();
    let mut accepted = 0;
    let failure = loop {
        match log.append(&event) {
            Ok(()) => accepted += 1,
            Err(failure) => break failure,
        }
    };
    assert!(matches!(failure, LogFailure::TooSlow));
    assert_eq!(accepted, 8 * 1024 * 1024 / line);
    let report = log.close(Duration::from_millis(20));
    assert_eq!((report.written, report.lost), (0, accepted + 1));
    assert!(matches!(report.failure, Some(LogFailure::TooSlow)));
    assert!(started.elapsed() < LONG);
    drop(release);
}

#[test]
fn events_that_a_hanging_disk_holds_at_the_end_count_as_lost() {
    let (_release, disk) = mpsc::channel();
    let log = SessionLog::start(HangingDisk(disk)).unwrap();
    log.append(&event("shutdown-complete")).unwrap();
    let report = log.close(Duration::from_millis(20));
    assert_eq!((report.written, report.lost), (0, 1));
    assert!(matches!(report.failure, Some(LogFailure::Unfinished)));
}

/// Its driver panics at the first line.
struct PanickingDisk;

impl LogStorage for PanickingDisk {
    fn append(&mut self, _: &[u8]) -> io::Result<()> {
        panic!("synthetic panic");
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_panic_of_the_writer_thread_ends_the_log_at_once() {
    let log = SessionLog::start(PanickingDisk).unwrap();
    log.append(&event("session-start")).unwrap();
    let failure = wait_for_failure(&log);
    assert!(failure.to_string().contains("panicked"), "{failure}");
    assert!(log.append(&event("shutdown-complete")).is_err());
    let started = Instant::now();
    let report = log.close(LONG);
    assert!(started.elapsed() < LONG / 2);
    assert_eq!((report.written, report.lost), (0, 2));
    assert!(matches!(report.failure, Some(LogFailure::Write(_))));
}

/// A disk that takes every line but fails or hangs when it has to keep them.
struct ForgetfulDisk {
    sync: Box<dyn FnMut() -> io::Result<()> + Send>,
}

impl LogStorage for ForgetfulDisk {
    fn append(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        (self.sync)()
    }
}

#[test]
fn a_failed_sync_is_told_apart_from_one_that_takes_too_long() {
    let close = |sync: Box<dyn FnMut() -> io::Result<()> + Send>, timeout| {
        let log = SessionLog::start(ForgetfulDisk { sync }).unwrap();
        log.append(&event("shutdown-complete")).unwrap();
        let report = log.close(timeout);
        assert!(!report.synced);
        report
    };
    let report = close(
        Box::new(|| Err(io::Error::other("write-back failed"))),
        LONG,
    );
    assert_eq!((report.written, report.lost), (1, 0));
    let failure = report.failure.unwrap();
    assert!(matches!(failure, LogFailure::Sync(_)), "{failure}");
    assert!(failure.to_string().ends_with("write-back failed"));

    let (release, disk) = mpsc::channel::<()>();
    let report = close(
        Box::new(move || {
            let _ = disk.recv();
            Ok(())
        }),
        Duration::from_millis(200),
    );
    assert!(matches!(report.failure, Some(LogFailure::Unfinished)));
    drop(release);
}

#[test]
fn thousands_of_losses_fit_into_one_readable_line() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runtime.jsonl");
    let log = SessionLog::start(create(&path)).unwrap();
    let mut large = event("frame-loss");
    let EventBody::FrameLoss(FrameLoss::SegmentSummary(summary)) = &mut large.body else {
        unreachable!()
    };
    summary.valid = false;
    summary.losses = (0..16_384)
        .map(|frame| {
            format!(
                "kind=dropped_frame; expected_position={frame}; {}",
                "x".repeat(200)
            )
        })
        .collect();
    log.append(&large).unwrap();
    assert_eq!(log.close(LONG).lost, 0);

    let read = events(&fs::read_to_string(&path).unwrap());
    let EventBody::FrameLoss(FrameLoss::SegmentSummary(read)) = &read[0].body else {
        unreachable!()
    };
    assert!(read.losses[0].starts_with("kind=dropped_frame; expected_position=0;"));
    assert_eq!(read.losses.len() as u64 + read.losses_omitted, 16_384);
    assert!(read.losses.len() > 1000);
}

#[test]
fn reducing_losses_cannot_wrap_the_omitted_count() {
    let log = SessionLog::start(tempfile::tempfile().unwrap()).unwrap();
    let mut large = event("frame-loss");
    let EventBody::FrameLoss(FrameLoss::SegmentSummary(summary)) = &mut large.body else {
        unreachable!()
    };
    summary.valid = false;
    summary.losses_omitted = u64::MAX;
    summary.losses = vec!["x".repeat(1024 * 1024)];
    assert!(matches!(log.append(&large), Err(LogFailure::EventTooLarge)));
    let report = log.close(LONG);
    assert_eq!((report.written, report.lost), (0, 1));
    assert!(!report.synced);
}

#[test]
fn an_event_that_fits_no_line_ends_the_log() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runtime.jsonl");
    let log = SessionLog::start(create(&path)).unwrap();
    log.append(&event("session-start")).unwrap();
    assert!(matches!(
        log.append(&oversized()),
        Err(LogFailure::EventTooLarge)
    ));
    assert!(log.append(&event("shutdown-complete")).is_err());
    let report = log.close(LONG);
    assert_eq!((report.written, report.lost), (1, 2));
    assert_eq!(events(&fs::read_to_string(&path).unwrap()).len(), 1);
}

/// Otherwise the reader would call the session unreadable, and the recorder a
/// success.
#[test]
fn an_event_that_is_nested_too_deep_for_the_reader_ends_the_log() {
    let nested = |levels| {
        let mut startup = event("startup");
        let EventBody::Startup(facts) = &mut startup.body else {
            unreachable!()
        };
        // Brackets in a text are no levels.
        let text = Value::from(format!("\\\"{}", "[{".repeat(200)));
        let nested = (0..levels).fold(text, |inner, _| Value::Array(vec![inner]));
        facts.resolved_configuration.insert("nested".into(), nested);
        startup
    };
    // The event and the configuration are two levels more.
    for (levels, is_taken) in [(98, true), (99, false), (150, false)] {
        let event = nested(levels);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.jsonl");
        let log = SessionLog::start(create(&path)).unwrap();
        let taken = log.append(&event);
        assert_eq!(taken.is_ok(), is_taken, "{levels}");
        let report = log.close(LONG);
        assert_eq!((report.written, report.synced), (is_taken.into(), is_taken));
        if is_taken {
            assert_eq!(events(&fs::read_to_string(&path).unwrap()), [event]);
        } else {
            assert!(matches!(taken, Err(LogFailure::EventTooLarge)));
            // The reader has the same limit.
            let line = event.to_json() + "\n";
            let entry = LogReader::new(line.as_bytes()).next().unwrap();
            let problem = entry.content.unwrap_err().to_string();
            assert!(problem.contains("more than 100 levels"), "{problem}");
        }
    }
}

#[test]
fn damaged_and_unknown_lines_do_not_hide_the_others() {
    let session = SESSION.lines().next().unwrap();
    let shutdown = SESSION.lines().last().unwrap();
    let unknown = r#"{"event":"lens-changed","event_version":2,"monotonic_ns":5,"acquisition_index":1,"configuration_revision":0,"lens":{"focal_length_mm":35}}"#;
    let extended = event("preview-failure")
        .to_json()
        .replace("\"message\"", "\"operator\":\"syn\",\"message\"");
    let later = extended.replace("\"event_version\":2", "\"event_version\":3");
    let unpaired = extended.replace("syn", "\\udcff");
    let log = [
        session.as_bytes(),
        b"{\"event\":\"lifecy",
        b"\xff\xfe\x00",
        b"",
        b"[1]",
        br#"{"event":"lifecycle","event_version":2,"monotonic_ns":NaN}"#,
        unpaired.as_bytes(),
        "[".repeat(5000).as_bytes(),
        unknown.as_bytes(),
        extended.as_bytes(),
        later.as_bytes(),
        shutdown.as_bytes(),
    ]
    .map(|line| [line, b"\n"].concat())
    .concat();

    let mut reader = LogReader::new(&log[..]);
    let entries: Vec<_> = reader.by_ref().collect();
    assert_eq!(
        entries.iter().map(|entry| entry.line).collect::<Vec<_>>(),
        (1..=12).collect::<Vec<_>>()
    );
    for entry in &entries[1..8] {
        assert!(
            matches!(entry.content, Err(LineProblem::Malformed(_))),
            "{entry:?}"
        );
    }
    let unknown = entries[8].content.as_ref().unwrap();
    assert_eq!(unknown.body, Decoded::Unknown);
    assert_eq!(unknown.name, "lens-changed");
    assert_eq!(unknown.fields["lens"]["focal_length_mm"], 35);
    let extended = entries[9].content.as_ref().unwrap();
    assert!(matches!(extended.body, Decoded::Event(_)));
    assert_eq!(extended.fields["operator"], "syn");
    assert!(matches!(
        &entries[10].content,
        Err(LineProblem::UnsupportedVersion(Some(version))) if version == 3
    ));
    assert_eq!(
        reader.session_end(),
        SessionEnd::Unknown(UnknownEnd::Unreadable { line: 2 })
    );
    // Only a decoded event can be shown again.
    let shown: Vec<_> = entries
        .into_iter()
        .filter_map(|entry| Some(entry.content.ok()?.into_event()?.body.name()))
        .collect();
    assert_eq!(
        shown,
        ["session-start", "preview-failure", "shutdown-complete"]
    );
}

#[test]
fn a_log_of_another_version_is_refused_with_its_version() {
    let refused = |log: String| {
        let mut reader = LogReader::new(log.as_bytes());
        let entries: Vec<_> = reader.by_ref().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            reader.session_end(),
            SessionEnd::Unknown(UnknownEnd::NotRead)
        );
        entries[0].content.as_ref().unwrap_err().to_string()
    };
    assert_eq!(
        refused(SESSION.replace("\"event_version\":2", "\"event_version\":1")),
        "unsupported event_version 1, this version reads 2"
    );
    let hostile = SESSION.replace("\"event_version\":2", "\"event_version\":\"\u{9b}2J\"");
    assert_eq!(
        refused(hostile),
        r#"unsupported event_version "\u{9b}2J", this version reads 2"#
    );
    assert_eq!(
        refused(SESSION.replace("\"event_version\":2,", "")),
        "unsupported event without event_version, this version reads 2"
    );
}

#[test]
fn a_damaged_first_line_does_not_hide_the_session() {
    let count = SESSION.lines().count();
    let first = &SESSION[..SESSION.find('\n').unwrap() + 1];
    let version = "\"event_version\":2";
    for damaged in [
        "{\"event\":null}\n".into(),
        "{\"event\":null}\n{\"event\":7,\"event_version\":1}\n".into(),
        first.replace(version, "\"event_version\":3"),
        first.replace(version, "\"event_version\":\"2\""),
        first.replace(version, "\"event-version\":2"),
        // Two damaged versions that are not the same are no other version.
        [
            first.replace(version, "\"event_version\":3"),
            first.replace(version, "\"event_version\":null"),
        ]
        .concat(),
    ] {
        let log = [&*damaged, SESSION].concat();
        let entries: Vec<_> = LogReader::new(log.as_bytes()).collect();
        let unreadable = damaged.lines().count();
        assert_eq!(entries.len(), unreadable + count, "{damaged}");
        let (before, session) = entries.split_at(unreadable);
        assert!(before.iter().all(|entry| entry.content.is_err()));
        assert!(session.iter().all(|entry| entry.content.is_ok()));
        assert!(matches!(end_of(log), SessionEnd::Unknown(_)));
    }
}

#[test]
fn only_a_final_shutdown_event_proves_the_outcome() {
    let without_last = &SESSION[..SESSION.trim_end().rfind('\n').unwrap() + 1];
    let last = &SESSION[without_last.len()..];
    let unknown = SessionEnd::Unknown;
    assert_eq!(end_of(""), unknown(UnknownEnd::NoShutdown));
    assert_eq!(end_of(without_last), unknown(UnknownEnd::NoShutdown));
    // Complete JSON without its line end was still cut off.
    assert_eq!(end_of(SESSION.trim_end()), unknown(UnknownEnd::Truncated));
    assert_eq!(
        end_of([SESSION, "garbage\n"].concat()),
        unknown(UnknownEnd::LinesAfterShutdown)
    );
    // The end of a cut log hides nothing that is wrong before it.
    let cut = "{\"event\"";
    assert_eq!(
        end_of([SESSION, cut].concat()),
        unknown(UnknownEnd::LinesAfterShutdown)
    );
    assert_eq!(
        end_of([without_last, "garbage\n", cut].concat()),
        unknown(UnknownEnd::Unreadable {
            line: without_last.lines().count() as u64 + 1
        })
    );
    assert_eq!(
        LogReader::new(last.as_bytes()).session_end(),
        unknown(UnknownEnd::NotRead)
    );
    // A summary counts for the whole log only if the log has one whole session.
    let first = &SESSION[..SESSION.find('\n').unwrap() + 1];
    let rest = &SESSION[first.len()..];
    assert_eq!(end_of(rest), unknown(UnknownEnd::NoStart));
    assert_eq!(
        end_of([without_last, SESSION].concat()),
        unknown(UnknownEnd::SeveralStarts)
    );
    for repeated in [last, SESSION] {
        assert_eq!(
            end_of([SESSION, repeated].concat()),
            unknown(UnknownEnd::LinesAfterShutdown)
        );
    }
}

/// Lines that this version cannot read, each made from an intact one.
fn unreadable(line: &str) -> [String; 6] {
    [
        // A torn line, also with the next one behind it.
        line[1..].into(),
        format!("{{\"event\":\"req{line}"),
        // One damaged character within the name of the event.
        line.replacen("\",\"event_version\"", "!,\"event_version\"", 1),
        line.replacen("\"event_version\":2", "\"event_version\":3", 1),
        // The facts of the event are not complete.
        line.replacen('}', ",\"details_omitted\":true}", 1),
        "x".repeat(1024 * 1024) + "\n",
    ]
}

#[test]
fn an_unreadable_line_makes_the_outcome_unknown_wherever_it_is() {
    let line = |number: usize| SESSION.lines().nth(number - 1).unwrap().to_owned() + "\n";
    let count = SESSION.lines().count();
    let lifecycle = line(8);
    assert!(lifecycle.contains("lifecycle"));
    let read = |log: String| {
        let mut reader = LogReader::new(log.as_bytes());
        let decoded = reader
            .by_ref()
            .filter_map(|entry| entry.content.ok()?.into_event())
            .count();
        (decoded, reader.session_end())
    };
    let unreadable_line = |line| SessionEnd::Unknown(UnknownEnd::Unreadable { line });

    for damaged in unreadable(&lifecycle) {
        // The other events are decoded in every case.
        let before = [&*damaged, SESSION].concat();
        assert_eq!(read(before), (count, unreadable_line(1)), "{damaged:.80}");
        let inside = SESSION.replacen(&lifecycle, &damaged, 1);
        assert_eq!(read(inside), (count - 1, unreadable_line(8)));
        let after = [SESSION, &damaged].concat();
        let end = SessionEnd::Unknown(UnknownEnd::LinesAfterShutdown);
        assert_eq!(read(after), (count, end));
    }
    // Both ends of the session, and the start of a second one.
    let without_last = &SESSION[..SESSION.len() - line(count).len()];
    for damaged in unreadable(&line(1)) {
        let session = SESSION.replacen(&line(1), &damaged, 1);
        assert_eq!(end_of(&session), unreadable_line(1));
        let second = [without_last, &session].concat();
        assert_eq!(end_of(second), unreadable_line(count as u64));
    }
    for damaged in unreadable(&line(count)) {
        let session = [without_last, &damaged].concat();
        assert_eq!(end_of(session), unreadable_line(count as u64));
    }
    let reason = UnknownEnd::Unreadable { line: 8 }.to_string();
    assert_eq!(reason, "line 8 of the log cannot be read");
}

#[test]
fn a_line_with_a_repeated_key_is_damaged() {
    for (key, value) in [
        ("\"saved_valid\":", "7"),
        ("\"event_version\":", "1"),
        ("\"event\":", "\"lifecycle\""),
        // The same value twice was not written by a recorder either.
        ("\"rejected\":", "2"),
    ] {
        let last = SESSION.lines().last().unwrap();
        let repeated = last.replacen(key, &format!("{key}{value},{key}"), 1);
        assert_ne!(repeated, last);
        let log = SESSION.replace(last, &repeated);
        let entry = LogReader::new(log.as_bytes()).last().unwrap();
        assert!(
            matches!(entry.content, Err(LineProblem::Malformed(_))),
            "{entry:?}"
        );
        let line = SESSION.lines().count() as u64;
        assert_eq!(
            end_of(log),
            SessionEnd::Unknown(UnknownEnd::Unreadable { line })
        );
    }
}

#[test]
fn no_problem_of_a_log_can_control_the_terminal() {
    let hostile = || io::Error::other("disk\n\x1b[2J\u{9b}2J");
    let escaped = r"disk\n\u{1b}[2J\u{9b}2J";
    for (problem, expected) in [
        (
            LineProblem::Read(hostile()).to_string(),
            format!("cannot read the log: {escaped}"),
        ),
        (
            LogFailure::Write(hostile().into()).to_string(),
            format!("cannot write the session log: {escaped}"),
        ),
        (
            LogFailure::Sync(hostile().into()).to_string(),
            format!("cannot sync the session log: {escaped}"),
        ),
    ] {
        assert_eq!(problem, expected);
    }
    let repeated = "{\"a\\n\u{9b}2J\":1,\"a\\n\u{9b}2J\":2}\n";
    let entry = LogReader::new(repeated.as_bytes()).next().unwrap();
    let problem = entry.content.unwrap_err().to_string();
    assert!(problem.contains(r"a\n\u{9b}2J"), "{problem}");
}

#[test]
fn an_old_log_with_a_damaged_first_line_is_recognised() {
    let old = SESSION.replace("\"event_version\":2", "\"event_version\":1");
    let log = old.replacen("\"event_version\":1,", "", 1);
    let mut reader = LogReader::new(log.as_bytes());
    assert_eq!(reader.by_ref().count(), 2);
    assert_eq!(
        reader.session_end(),
        SessionEnd::Unknown(UnknownEnd::NotRead)
    );
}

#[test]
fn an_event_of_a_later_version_does_not_make_the_outcome_unknown() {
    let log = SESSION.replacen("\"lifecycle\"", "\"lens-changed\"", 1);
    assert!(matches!(end_of(log), SessionEnd::Stopped(_)));
}

/// The recorder writes as much as the disk takes.
#[test]
fn a_session_with_a_long_log_is_read_to_its_end() {
    let (start, end) = SESSION.trim_end().rsplit_once('\n').unwrap();
    let mut failure = event("preview-failure");
    let EventBody::PreviewFailure(facts) = &mut failure.body else {
        panic!("another event");
    };
    facts.message = "m".repeat(1_040_000);
    let failure = failure.to_json() + "\n";
    // The log is never in memory as a whole.
    let parts = iter::once(format!("{start}\n"))
        .chain(iter::repeat_n(failure, 65))
        .chain([format!("{end}\n")]);
    let mut bytes = 0;
    let log = parts.inspect(|part| bytes += part.len());
    let mut reader = LogReader::new(io::BufReader::new(Parts {
        parts: log,
        current: Cursor::default(),
    }));
    assert!(reader.by_ref().all(|entry| entry.content.is_ok()));
    let end = reader.session_end();
    drop(reader);
    assert!(bytes > 64 * 1024 * 1024);
    assert!(matches!(end, SessionEnd::Stopped(_)), "{end:?}");
}

struct Parts<I> {
    parts: I,
    current: Cursor<String>,
}

impl<I: Iterator<Item = String>> Read for Parts<I> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.current.read(buffer)?;
            if read > 0 {
                return Ok(read);
            }
            match self.parts.next() {
                Some(part) => self.current = Cursor::new(part),
                None => return Ok(0),
            }
        }
    }
}

#[test]
fn long_lines_are_skipped_and_long_logs_are_cut() {
    let first = SESSION.lines().next().unwrap().to_owned() + "\n";
    let shutdown = SESSION.lines().last().unwrap().to_owned() + "\n";
    let limits = ReadLimits {
        line_bytes: shutdown.len() as u64,
        total_bytes: 4000,
        ..ReadLimits::default()
    };
    let read = |log: &str| {
        // A small buffer spreads a long line over many reads.
        let input = io::BufReader::with_capacity(7, Cursor::new(log.to_owned()));
        let mut reader = LogReader::with_limits(input, limits);
        let entries: Vec<_> = reader.by_ref().collect();
        (entries, reader.session_end())
    };

    let long = "x".repeat(shutdown.len()) + "\n";
    let (entries, end) = read(&[&*first, &long, &shutdown].concat());
    assert!(matches!(
        entries[1].content,
        Err(LineProblem::TooLong { limit }) if limit == limits.line_bytes
    ));
    assert!(entries[2].content.is_ok());
    assert_eq!(end, SessionEnd::Unknown(UnknownEnd::Unreadable { line: 2 }));

    let (entries, end) = read(&"x".repeat(1000));
    assert_eq!(entries.len(), 1);
    assert_eq!(end, SessionEnd::Unknown(UnknownEnd::Truncated));

    for log in [first.repeat(40), "x".repeat(5000)] {
        let (entries, end) = read(&log);
        assert!(matches!(
            entries.last().unwrap().content,
            Err(LineProblem::LogTooLong { limit: 4000 })
        ));
        assert_eq!(end, SessionEnd::Unknown(UnknownEnd::NotRead));
    }

    let other = event("trigger-eligibility").to_json() + "\n";
    let exact = first.clone() + &other.repeat(10);
    let exact_limits = ReadLimits {
        total_bytes: exact.len() as u64,
        ..limits
    };
    let mut reader = LogReader::with_limits(exact.as_bytes(), exact_limits);
    assert!(reader.by_ref().all(|entry| entry.content.is_ok()));
    assert_eq!(
        reader.session_end(),
        SessionEnd::Unknown(UnknownEnd::NoShutdown)
    );
}

#[test]
fn a_reader_takes_at_most_one_byte_more_than_allowed() {
    // The line is too long, the log is too long, or both.
    for (line_bytes, total_bytes) in [(1, 3), (4, 3), (3, 3), (0, 0), (1, 9)] {
        let mut input = &b"123456789\nnext\n"[..];
        let limits = ReadLimits {
            line_bytes,
            total_bytes,
            ..ReadLimits::default()
        };
        let content = LogReader::with_limits(&mut input, limits)
            .next()
            .unwrap()
            .content;
        assert!(
            matches!(content, Err(LineProblem::LogTooLong { limit }) if limit == total_bytes),
            "{content:?}"
        );
        assert_eq!(15 - input.len() as u64, total_bytes + 1);
    }
}

proptest! {
    #[test]
    fn every_intact_line_survives_any_damage_around_it(
        damage in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..80), 1..12),
    ) {
        let intact = SESSION.lines().next().unwrap();
        let mut log = Vec::new();
        let mut lines = 0;
        for noise in &damage {
            log.extend(noise);
            log.push(b'\n');
            log.extend(intact.as_bytes());
            log.push(b'\n');
            lines += 2 + noise.iter().filter(|&&byte| byte == b'\n').count();
        }
        let entries: Vec<_> = LogReader::new(&log[..]).collect();
        prop_assert_eq!(entries.len(), lines);
        let read = entries.iter().filter(|entry| entry.content.is_ok()).count();
        prop_assert_eq!(read, damage.len());
    }

    #[test]
    fn a_log_cut_at_any_byte_keeps_its_complete_lines(cut in 0..SESSION.len()) {
        let part = &SESSION.as_bytes()[..cut];
        let mut reader = LogReader::new(part);
        let read = reader.by_ref().filter(|entry| entry.content.is_ok()).count();
        prop_assert_eq!(read, part.iter().filter(|&&byte| byte == b'\n').count());
        prop_assert!(matches!(reader.session_end(), SessionEnd::Unknown(_)));
    }
}
