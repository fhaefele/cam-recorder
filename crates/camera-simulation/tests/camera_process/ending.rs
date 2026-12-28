//! Every way in which the process ends without being asked by its recorder.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::{
    CameraDriver, ENDING_LIMIT, HELLO_LIMIT, READING_LIMIT, SHORT_RUN_LIMIT,
};
use cam_recorder_camera_protocol::{
    ExitReason, FromCameras, Hello, MessageReader, Role, StartCapture, ToCameras, VERSION, encode,
    send_all,
};
use cam_recorder_camera_simulation::{
    Fault, Incident, PlannedFault, Script, SimulatedDriver, Step,
};
use cam_recorder_model::CameraName::Camera2;
use rustix::{
    io::ioctl_fionread,
    pipe::fcntl_getpipe_size,
    process::{Pid, Resource, Rlimit, Signal, prlimit},
};

use crate::{
    numbers,
    recorder::{Recorder, accept},
    support::{Bench, PATIENCE, PROGRAM, START, eventually, request},
};

const FOREVER: Duration = Duration::from_secs(1000);
const OPENING_LIMIT: Duration = SimulatedDriver::LONGEST_OPENING;
const TAKE_IMAGE: Step = Step::TakeImage {
    camera: Camera2,
    pulse: 3,
};

/// Runs a test for each case at the same time, because most of them wait.
fn at_once<T: Send + 'static>(cases: impl IntoIterator<Item = T>, test: fn(T)) {
    let cases = cases.into_iter();
    let tests: Vec<_> = cases
        .map(|case| thread::spawn(move || test(case)))
        .collect();
    for test in tests {
        test.join().unwrap();
    }
}

/// Starts a capture in which everything is on, as far as the script lets it.
fn all_on(bench: &Bench, script: Script) -> Recorder {
    let mut recorder = Recorder::start(script);
    let _pool = recorder.default_capture(&request(2));
    recorder.raise_acknowledgement(FOREVER);
    bench.wait_for_board("a high acknowledgement", |board| board.acknowledgement_high);
    recorder
}

#[test]
fn a_signal_leads_to_an_orderly_end() {
    at_once(
        [Signal::TERM, Signal::INT, Signal::HUP, Signal::QUIT],
        |signal| {
            let bench = Bench::new();
            let mut recorder = all_on(&bench, bench.script());
            bench.wait_for_board("pulses", |board| board.pulses_running);
            recorder.signal(signal);
            let last = recorder.until_end().pop();
            let Some(FromCameras::Closed(Some(report))) = last else {
                panic!("unexpected {last:?}");
            };
            assert!(report.outputs_are_safe() && report.released.is_ok());
            assert_eq!(recorder.reason(), Some(ExitReason::Terminated));
            assert!(bench.board().is_safe() && bench.board().closed);
        },
    );
}

#[test]
fn a_dead_recorder_leads_to_an_orderly_end() {
    let bench = Bench::new();
    let mut recorder = all_on(&bench, bench.script());
    bench.wait_for_board("pulses", |board| board.pulses_running);
    recorder.die();
    assert_eq!(recorder.reason(), Some(ExitReason::RecorderGone));
    assert!(bench.board().is_safe() && bench.board().closed);
}

/// The system still takes everything for a recorder that was stopped as a whole, and
/// without a capture nothing is sent. In the middle of a message it is the same.
#[test]
fn a_recorder_without_a_sign_of_life_ends_the_process() {
    at_once(
        [(false, None), (true, None), (true, Some([9, 0, 0, 0, 5]))],
        |(captures, part)| {
            let bench = Bench::new();
            let mut recorder = Recorder::start(bench.script());
            let mut pool = None;
            if captures {
                pool = Some(recorder.default_capture(&request(2)));
            } else {
                recorder.open(&request(2));
            }
            recorder.raise_acknowledgement(FOREVER);
            bench.wait_for_board("a high acknowledgement", |board| board.acknowledgement_high);
            recorder.freeze();
            let begin = Instant::now();
            if let Some(part) = part {
                recorder.write(&part);
            }
            // Its reading goes on.
            let messages = recorder.until_end();
            assert!(matches!(
                messages.last(),
                Some(FromCameras::Closed(Some(_)))
            ));
            assert_eq!(recorder.reason(), Some(ExitReason::RecorderNotReading));
            assert!(begin.elapsed() + Duration::from_secs(1) >= READING_LIMIT);
            assert!(bench.board().is_safe() && bench.board().closed);
            drop(pool);
        },
    );
}

/// Another thread of the recorder shows that it lives.
#[test]
fn a_recorder_that_lives_and_does_not_read_ends_the_process() {
    let bench = Bench::new();
    let mut recorder = all_on(&bench, bench.script());
    let begin = Instant::now();
    assert_eq!(recorder.reason(), Some(ExitReason::RecorderNotReading));
    assert!(begin.elapsed() + Duration::from_secs(1) >= READING_LIMIT);
    assert!(bench.board().is_safe() && bench.board().closed);
    // Hundreds of readings of the pulses left enough room for the last message.
    let unread = recorder.until_end();
    let last = unread.last();
    assert!(
        matches!(last, Some(FromCameras::Closed(Some(_)))),
        "{last:?}"
    );
}

/// The socket always has room for the next message soon, but the messages get older
/// and older.
#[test]
fn a_recorder_that_reads_too_slowly_ends_the_process() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        front_input_flutter: Some(Duration::from_micros(200)),
        ..bench.script()
    });
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    let _pool = recorder.capture(&request(2), 1, start);
    let begin = Instant::now();
    // About a fifth of what arrives.
    while recorder.process.try_wait().unwrap().is_none() {
        recorder.receive_if_any();
        assert!(begin.elapsed() < READING_LIMIT + PATIENCE);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(recorder.reason(), Some(ExitReason::RecorderNotReading));
    assert!(bench.board().is_safe());
}

/// Thousands of samples would fill the memory of a recorder that is busy with the fault.
#[test]
fn the_front_input_is_not_read_after_a_fault() {
    let mut recorder = Recorder::start(Script {
        front_input_flutter: Some(Duration::from_micros(200)),
        incidents: vec![Incident::CorruptImage {
            camera: Camera2,
            pulse: 15,
        }],
        ..Script::default()
    });
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    let pool = recorder.capture(&request(2), 7, start);
    let is_input = |message: &FromCameras| {
        use FromCameras::{Input, InputPaused};
        matches!(message, Input(..) | InputPaused { .. })
    };
    let (mut before, mut has_started) = (0, false);
    loop {
        match recorder.next() {
            FromCameras::Fault(..) => break,
            // Without new slots the bad image cannot come before the end of the start.
            FromCameras::Group(_, group) => drop(accept(&pool, group)),
            FromCameras::Started(_, result) => has_started = result.is_ok(),
            message => before += u32::from(is_input(&message)),
        }
        if has_started {
            recorder.grant(&pool);
        }
    }
    assert!(before > 0);
    thread::sleep(Duration::from_millis(300));
    let after = recorder.until_now();
    // The reading that was under way, and what had not been sent yet.
    assert!(after.len() <= 3 && after.iter().all(is_input), "{after:?}");
}

/// The text about the wrong message can never be written, because nobody empties the
/// pipe.
#[test]
fn a_wrong_message_ends_the_process_although_its_errors_cannot_be_written() {
    at_once(
        [
            vec![ToCameras::Alive { read: 1 << 40 }],
            // The first one never has an answer.
            vec![ToCameras::Close, ToCameras::Close],
        ],
        |wrong| {
            let bench = Bench::new();
            let print = PlannedFault::new(Step::ReadFrontInput, Fault::Print(1 << 20));
            let script = Script {
                faults: vec![print],
                ..bench.script()
            };
            let mut recorder = Recorder::start_with_errors(script, Stdio::piped());
            let start = StartCapture {
                watch_front_input: true,
                ..START
            };
            let _pool = recorder.capture(&request(2), 6, start);
            bench.wait_for_board("pulses", |board| board.pulses_running);
            let errors = recorder.process.stderr.take().unwrap();
            // Far less than what is printed.
            eventually("a full pipe", || {
                (ioctl_fionread(&errors).unwrap() > 50_000).then_some(())
            });
            let begin = Instant::now();
            for message in wrong {
                recorder.send(message);
            }
            assert_eq!(recorder.reason(), Some(ExitReason::Hung));
            assert!(begin.elapsed() < ENDING_LIMIT + PATIENCE / 3);
            assert!(!bench.board().pulses_running);
        },
    );
}

/// Starts a capture that sends more than the system takes for the recorder.
fn full_socket() -> Recorder {
    let mut recorder = Recorder::start(Script {
        front_input_flutter: Some(Duration::from_micros(200)),
        ..Script::default()
    });
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    recorder.capture(&request(2), 1, start);
    thread::sleep(Duration::from_secs(1));
    recorder
}

#[test]
fn a_process_has_finished_only_if_every_message_can_be_read() {
    at_once([true, false], |reads| {
        let mut recorder = full_socket();
        recorder.send(ToCameras::Close);
        if reads {
            thread::sleep(Duration::from_secs(3));
            let last = recorder.until_end().pop();
            assert!(
                matches!(last, Some(FromCameras::Closed(Some(_)))),
                "{last:?}"
            );
            assert_eq!(recorder.reason(), Some(ExitReason::Finished));
        } else {
            assert_eq!(recorder.reason(), Some(ExitReason::RecorderNotReading));
        }
    });
}

/// The input changes as fast as it is read, which gives the most messages.
#[test]
fn a_recorder_that_pauses_for_seconds_loses_nothing() {
    let mut recorder = Recorder::start(Script {
        front_input_flutter: Some(Duration::from_micros(200)),
        ..Script::default()
    });
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    let pool = recorder.capture(&request(2), 40, start);
    thread::sleep(READING_LIMIT / 2);
    let mut groups = 0;
    let mut inputs = 0;
    let mut samples = Vec::new();
    for message in recorder.until_now() {
        match message {
            FromCameras::Group(_, group) => {
                groups += 1;
                assert_eq!(numbers(&group.frames), [groups; 2]);
                drop(pool.accept(group.slot).unwrap());
            }
            FromCameras::Input(_, next) => {
                inputs += 1;
                samples.extend(next);
            }
            FromCameras::Started(_, Ok(_)) | FromCameras::InputPaused { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(groups, 40);
    let time = samples[samples.len() - 1].at.since(samples[0].at);
    assert!(time > READING_LIMIT / 4);
    assert!(inputs <= time.as_millis() + 2, "{inputs} in {time:?}");
    let changes = samples
        .windows(2)
        .filter(|pair| pair[0].high != pair[1].high);
    // Far more than there are messages, so no message hides one.
    assert!(changes.count() as u128 > inputs);
}

/// A library may allow other calls while one hangs, or none.
#[test]
fn a_hanging_call_does_not_keep_the_process_alive() {
    let before = |step| PlannedFault::new(step, Fault::Hang);
    let with_lock = |step| PlannedFault::new(step, Fault::HangWithLock);
    at_once(
        [
            (before(Step::StartAcquisition), ExitReason::Hung),
            // It may still switch the pulses on, whatever the others do.
            (before(Step::StartTriggers), ExitReason::OutputsUnknown),
            (
                before(Step::StartTriggers).after_effect(),
                ExitReason::OutputsUnknown,
            ),
            (before(TAKE_IMAGE), ExitReason::Hung),
            (before(Step::StopAcquisition), ExitReason::Hung),
            (before(Step::Close), ExitReason::Hung),
            (with_lock(TAKE_IMAGE), ExitReason::OutputsUnknown),
        ],
        |(fault, reason)| {
            let bench = Bench::new();
            let (step, only_this) = (fault.step, fault.fault == Fault::Hang);
            let script = Script {
                faults: vec![fault],
                ..bench.script()
            };
            let mut recorder = if only_this {
                all_on(&bench, script)
            } else {
                let mut recorder = Recorder::start(script);
                let _pool = recorder.default_capture(&request(2));
                recorder
            };
            if matches!(step, Step::StopAcquisition | Step::Close) {
                recorder.send(ToCameras::Close);
            }
            bench.wait_for_board("the call that hangs", |board| board.has_begun(step));

            let begin = Instant::now();
            recorder.die();
            assert_eq!(recorder.reason(), Some(reason), "{step:?}");
            assert!(begin.elapsed() >= ENDING_LIMIT, "{step:?}");
            assert_eq!(bench.board().is_safe(), only_this, "{step:?}");
        },
    );
}

/// The threads that make the outputs safe exist from the beginning.
#[test]
fn a_system_without_threads_does_not_keep_the_outputs_on() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::StartAcquisition, Fault::Hang)],
        ..bench.script()
    };
    let mut recorder = all_on(&bench, script);
    let none = Rlimit {
        current: Some(1),
        maximum: Some(1),
    };
    let id = Pid::from_raw(recorder.process.id().try_into().unwrap());
    prlimit(id, Resource::Nproc, none).unwrap();
    recorder.die();
    assert_eq!(recorder.reason(), Some(ExitReason::Hung));
    assert!(bench.board().is_safe());
}

/// The board is as an earlier process left it, so its outputs are on until it has
/// been opened.
#[test]
fn a_recorder_that_dies_during_the_opening_leaves_the_board_safe() {
    at_once(
        [
            (
                Fault::Slow(ENDING_LIMIT + Duration::from_secs(1)),
                ExitReason::RecorderGone,
            ),
            (Fault::Hang, ExitReason::OutputsUnknown),
        ],
        |(fault, reason)| {
            let bench = Bench::new();
            bench.leave_outputs_on();
            let mut recorder = Recorder::start(Script {
                faults: vec![PlannedFault::new(Step::Open, fault)],
                ..bench.script()
            });
            recorder.send(ToCameras::Open(request(2)));
            bench.wait_for_board("the opening", |board| board.has_begun(Step::Open));
            let begin = Instant::now();
            recorder.die();
            assert_eq!(recorder.reason(), Some(reason));
            assert!(begin.elapsed() < OPENING_LIMIT + ENDING_LIMIT + PATIENCE);
            let is_open = reason == ExitReason::RecorderGone;
            assert!(is_open || begin.elapsed() >= OPENING_LIMIT);
            assert_eq!(bench.board().is_safe(), is_open);
            assert_eq!(bench.board().closed, is_open);
        },
    );
}

#[test]
fn no_output_is_switched_on_after_the_recorder_has_died() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(300));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::StopAcquisition, slow)],
        ..bench.script()
    });
    recorder.open(&request(2));
    // The process ends slowly, and gets more requests in the meantime.
    recorder.send(ToCameras::Close);
    bench.wait_for_board("the end", |board| board.has_begun(Step::StopAcquisition));
    recorder.signal(Signal::TERM);
    thread::sleep(Duration::from_millis(50));
    recorder.raise_acknowledgement(FOREVER);
    recorder.wait();
    let log = bench.board().log;
    assert!(!log.contains(&"acknowledgement high".to_owned()), "{log:?}");

    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(300));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::StartTriggers, slow)],
        ..bench.script()
    });
    let _pool = recorder.default_capture(&request(2));
    bench.wait_for_board("the start", |board| board.has_begun(Step::StartTriggers));
    // The pulses start after the first attempt to stop them.
    recorder.die();
    assert_eq!(recorder.reason(), Some(ExitReason::RecorderGone));
    let board = bench.board();
    assert!(board.log.contains(&"pulses on".to_owned()));
    assert!(board.is_safe());
}

#[test]
fn a_panic_on_any_thread_makes_the_outputs_safe_and_ends_the_process() {
    at_once(
        [
            Step::StartAcquisition,
            TAKE_IMAGE,
            Step::ReadFrontInput,
            Step::ReadCounters,
            Step::StopAcquisition,
            Step::Close,
        ],
        |step| {
            let bench = Bench::new();
            let ending = matches!(step, Step::StopAcquisition | Step::Close);
            // The others wait until everything is on.
            let slow = Fault::Slow(Duration::from_millis(if ending { 0 } else { 200 }));
            let mut recorder = Recorder::start(Script {
                faults: vec![
                    PlannedFault::new(step, slow),
                    PlannedFault::new(step, Fault::Panic),
                ],
                ..bench.script()
            });
            let start = StartCapture {
                watch_front_input: true,
                ..START
            };
            let _pool = recorder.capture(&request(2), 6, start);
            recorder.raise_acknowledgement(FOREVER);
            bench.wait_for_board("a high acknowledgement", |board| board.acknowledgement_high);
            if ending {
                recorder.send(ToCameras::Close);
            }
            assert_eq!(recorder.reason(), Some(ExitReason::Panicked), "{step:?}");
            assert!(bench.board().is_safe(), "{step:?}");
        },
    );
}

/// Nothing is left to wait for, and only a cleanup can stop the pulses.
#[test]
fn a_panic_while_the_board_is_opened_ends_the_process_at_once() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Panic)],
        ..bench.script()
    });
    let begin = Instant::now();
    recorder.send(ToCameras::Open(request(2)));
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
    assert!(begin.elapsed() < OPENING_LIMIT);
}

/// The recorder's end of the socket stays open, as in a child that it started.
#[test]
fn a_dead_recorder_is_noticed_although_its_socket_is_open() {
    let bench = Bench::new();
    let (socket, theirs) = UnixStream::pair().unwrap();
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    // The shell is the recorder. This test only writes in its name.
    let mut shell = Command::new("/bin/sh")
        .args([
            "-c",
            r#"exec 3<&0; "$0" "$@" <&3 3<&- >/dev/null 2>&1 & echo; wait"#,
        ])
        .args([PROGRAM, &bench.script().into_argument()])
        .arg(Role::Serve.argument())
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let output = shell.stdout.take().unwrap();
    BufReader::new(output).read_line(&mut line).unwrap();
    let hello = Hello {
        process_id: shell.id(),
        ..Hello::of_this_process()
    };
    send_all(&socket, &hello.into_bytes()).unwrap();
    send_all(&socket, &encode(ToCameras::Open(request(2))).unwrap()).unwrap();
    let raise = ToCameras::PulseAcknowledgement { length: FOREVER };
    bench.wait_for_board("the opening", |board| board.has_begun(Step::Open));
    let mut hello = [0; Hello::BYTES];
    std::io::Read::read_exact(&mut &socket, &mut hello).unwrap();
    let mut reader = MessageReader::new();
    let opened = reader.read(&socket).unwrap();
    assert!(matches!(opened, Some(FromCameras::Opened(Ok(_)))));
    send_all(&socket, &encode(raise).unwrap()).unwrap();
    bench.wait_for_board("a high acknowledgement", |board| board.acknowledgement_high);

    shell.kill().unwrap();
    shell.wait().unwrap();
    // The messages end only with the process, because it has the other end.
    let messages = std::iter::from_fn(|| reader.read::<FromCameras>(&socket).unwrap());
    messages.for_each(drop);
    assert!(bench.board().is_safe() && bench.board().closed);
}

#[test]
fn a_process_that_was_not_started_by_its_recorder_ends() {
    let bench = Bench::new();
    let mut other = Command::new("sleep").arg("1000").spawn().unwrap();
    let mut recorder = Recorder::silent(bench.script(), Role::Serve);
    let hello = Hello {
        process_id: other.id(),
        ..Hello::of_this_process()
    };
    recorder.write(&hello.into_bytes());
    let reason = recorder.reason();
    other.kill().unwrap();
    other.wait().unwrap();
    assert_eq!(reason, Some(ExitReason::RecorderGone));
}

#[test]
fn another_version_is_refused_even_when_stderr_is_full() {
    let bench = Bench::new();
    for role in Role::ALL {
        // Keep the read end open without draining it until the process exits.
        let (_reader, mut errors) = io::pipe().unwrap();
        let capacity = fcntl_getpipe_size(&errors).unwrap();
        errors.write_all(&vec![0; capacity]).unwrap();
        let mut recorder = Recorder::spawn(bench.script(), role.argument(), errors.into());
        let mut bytes = [0; Hello::BYTES];
        recorder.socket.read_exact(&mut bytes).unwrap();
        let camera = Hello::from_bytes(&bytes).unwrap();
        assert_eq!(camera.process_id, recorder.process.id());
        let hello = Hello {
            version: VERSION + 1,
            ..Hello::of_this_process()
        };
        recorder.write(&hello.into_bytes());
        assert_eq!(
            recorder.reason(),
            Some(ExitReason::OtherVersion),
            "{role:?}"
        );
    }
    assert!(bench.board().log.is_empty());
}

/// The versions tell the recorder what is wrong, before anything else can.
#[test]
fn a_program_that_does_not_know_the_request_still_says_its_version() {
    for (version, reason) in [
        (VERSION, None),
        (VERSION + 1, Some(ExitReason::OtherVersion)),
    ] {
        let bench = Bench::new();
        let mut recorder = Recorder::asking_for(bench.script(), "something-new");
        let hello = Hello {
            version,
            ..Hello::of_this_process()
        };
        recorder.write(&hello.into_bytes());
        let mut theirs = [0; Hello::BYTES];
        recorder.socket.read_exact(&mut theirs).unwrap();
        assert!(Hello::from_bytes(&theirs).is_ok());
        assert_eq!(recorder.reason(), reason);
        assert_eq!(bench.board().log, [""; 0]);
    }
}

/// An output that stays on must not look like a board that is being opened, which
/// gets more time.
#[test]
fn a_close_that_hangs_with_an_output_on_ends_soon() {
    at_once(
        [Step::LowerAcknowledgement, Step::GroundTriggerOutput],
        |step| {
            let bench = Bench::new();
            let refuse = Fault::Fail("stays high".to_owned());
            let script = Script {
                faults: vec![
                    PlannedFault::new(step, refuse).times(u32::MAX),
                    PlannedFault::new(Step::Close, Fault::Hang),
                ],
                ..bench.script()
            };
            let mut recorder = all_on(&bench, script);
            let begin = Instant::now();
            recorder.send(ToCameras::Close);
            assert_eq!(
                recorder.reason(),
                Some(ExitReason::OutputsUnknown),
                "{step:?}"
            );
            assert!(begin.elapsed() < OPENING_LIMIT / 2, "{:?}", begin.elapsed());
        },
    );
}

#[test]
fn a_recorder_that_says_nothing_ends_the_process() {
    let bench = Bench::new();
    let begin = Instant::now();
    let mut recorder = Recorder::silent(bench.script(), Role::Serve);
    assert_eq!(recorder.reason(), Some(ExitReason::RecorderGone));
    assert!(begin.elapsed() >= HELLO_LIMIT);
    assert_eq!(bench.board().log, [""; 0]);
}

#[test]
fn a_cleanup_says_whether_it_has_succeeded() {
    let fault = |fault| vec![PlannedFault::new(Step::CleanUp, fault)];
    at_once(
        [
            (vec![], ExitReason::Finished),
            (
                fault(Fault::Fail("no board".to_owned())),
                ExitReason::OutputsUnknown,
            ),
            (fault(Fault::Hang), ExitReason::OutputsUnknown),
            (fault(Fault::Panic), ExitReason::OutputsUnknown),
        ],
        |(faults, reason)| {
            let bench = Bench::new();
            bench.leave_outputs_on();
            let begin = Instant::now();
            let hangs = faults.iter().any(|fault| fault.fault == Fault::Hang);
            let script = Script {
                faults,
                ..bench.script()
            };
            let mut recorder = Recorder::silent(script, Role::CleanUp);
            recorder.write(&Hello::of_this_process().into_bytes());
            assert_eq!(recorder.reason(), Some(reason));
            assert_eq!(bench.board().is_safe(), reason == ExitReason::Finished);
            assert_eq!(begin.elapsed() >= SHORT_RUN_LIMIT, hangs);
        },
    );
}

/// The cameras that it has found are no reason to call the outputs safe.
#[test]
fn a_search_ends_with_the_state_of_the_outputs() {
    let refuse = Fault::Fail("stays high".to_owned());
    for (faults, reason) in [
        (vec![], ExitReason::Finished),
        (
            vec![PlannedFault::new(Step::MakeSafe, refuse)],
            ExitReason::OutputsUnknown,
        ),
    ] {
        let bench = Bench::new();
        bench.leave_outputs_on();
        let script = Script {
            faults,
            ..bench.script()
        };
        let mut recorder = Recorder::silent(script, Role::Discover);
        recorder.write(&Hello::of_this_process().into_bytes());
        assert_eq!(recorder.reason(), Some(reason));
        assert_eq!(bench.board().is_safe(), reason == ExitReason::Finished);
    }
}
