//! Looking for cameras without a session.

use std::time::{Duration, Instant};

use cam_recorder_camera_protocol::{
    CameraError, Discovery, ExitReason, FromCameras, Hello, Inventory, ReleaseReport, encode,
};
use cam_recorder_camera_simulation::{Fault, PlannedFault, Script, Step, inventory};
use cam_recorder_camera_supervisor::{CameraProgram, DiscoverError, Limits, Outputs, StartError};

use crate::{
    assert_cleaned_up,
    session::{long_limits, open, shell, simulated},
    support::{Bench, PROGRAM, request},
};

#[test]
fn a_search_reports_what_is_there_and_leaves_the_board_to_the_next_process() {
    let bench = Bench::new();
    let empty = Inventory {
        cameras: vec![],
        ..inventory()
    };
    for planned in [None, Some(empty)] {
        let expected = planned.clone().unwrap_or_else(inventory);
        let script = Script {
            inventory: planned,
            ..bench.script()
        };
        let mut supervisor = bench.supervisor(simulated(script), long_limits());
        assert_eq!(supervisor.discover().found.unwrap(), expected);
        // No cleanup was necessary.
        assert_eq!(supervisor.settle(), None);
        let board = bench.board();
        assert!(board.is_safe() && !board.has_begun(Step::Open));
        assert!(!board.has_begun(Step::StartTriggers));
        assert_eq!(supervisor.discover().found.unwrap(), expected);
    }
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    supervisor.discover().found.unwrap();
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

#[test]
fn a_search_that_fails_says_why_and_the_outputs_are_made_safe() {
    let search = |fault, limits| {
        let bench = Bench::new();
        bench.leave_outputs_on();
        let script = Script {
            faults: vec![PlannedFault::new(Step::Discover, fault)],
            ..bench.script()
        };
        let mut supervisor = bench.supervisor(simulated(script), limits);
        let error = supervisor.discover().found.unwrap_err();
        let text = error.to_string();
        if let DiscoverError::Cameras(_) = error {
            assert_eq!(supervisor.settle(), None);
            assert!(bench.board().is_safe());
        } else {
            assert_cleaned_up(&bench, &mut supervisor);
        }
        text
    };
    let failed = search(Fault::Fail("no board".to_owned()), long_limits());
    assert_eq!(failed, "no board");
    let crashed = search(Fault::Crash, long_limits());
    assert!(
        crashed.contains("the search for cameras failed: "),
        "{crashed}"
    );
    assert!(crashed.contains("signal 6"), "{crashed}");
    let panicked = search(Fault::Panic, long_limits());
    let unknown = ExitReason::OutputsUnknown.to_string();
    assert!(panicked.contains(&unknown), "{panicked}");
    let limits = Limits {
        discover: Duration::from_millis(700),
        ..long_limits()
    };
    let hanging = search(Fault::Hang, limits);
    assert_eq!(hanging, "the search for cameras did not end in time");
}

/// A search has the board like any other process, so it can end what a cleanup could
/// not.
#[test]
fn a_search_makes_the_outputs_safe_after_a_failed_cleanup() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::CleanUp, Fault::Crash)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    drop(process);
    assert!(!supervisor.settle().unwrap().outputs_are_safe());
    supervisor.discover().found.unwrap();
    assert_eq!(supervisor.settle(), None);
    assert!(bench.board().is_safe());
}

#[test]
fn only_the_answer_to_a_search_is_one() {
    let bench = Bench::new();
    let answer = bench.path("answer");
    let mut bytes = Hello::of_this_process().into_bytes().to_vec();
    let error = CameraError::Failed("nobody asked".to_owned());
    bytes.extend(encode(FromCameras::InputFailed(1, error)).unwrap());
    std::fs::write(&answer, bytes).unwrap();
    // It cannot be asked for a cleanup either.
    let program = shell("cat \"$0\" >&0", &answer);
    let mut supervisor = bench.supervisor(program, long_limits());
    let error = supervisor.discover().found.unwrap_err();
    assert!(matches!(error, DiscoverError::NoAnswer(_)), "{error}");
    assert!(supervisor.settle().unwrap().report.is_err());

    std::fs::write(&answer, "").unwrap();
    let error = supervisor.discover().found.unwrap_err();
    let started = matches!(error, DiscoverError::Start(StartError::NoAnswer { .. }));
    assert!(started, "{error}");
}

/// Whatever it has found, the state of the outputs is unknown then.
#[test]
fn a_search_that_contradicts_itself_is_no_answer() {
    let found = |released| {
        let found = Ok(inventory());
        encode(FromCameras::Found(Discovery { found, released })).unwrap()
    };
    let safe = found(Some(ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Ok(()),
    }));
    let untouched = found(None);
    let part = safe[..1].to_vec();
    let (finished, unknown) = (ExitReason::Finished, ExitReason::OutputsUnknown);
    for (messages, reason, is_answer) in [
        (vec![&safe], finished, true),
        (vec![&safe], unknown, false),
        (vec![&untouched], unknown, false),
        (vec![&safe, &untouched], finished, false),
        (vec![&safe, &part], finished, false),
    ] {
        let bench = Bench::new();
        let answer = bench.path("answer");
        let mut bytes = Hello::of_this_process().into_bytes().to_vec();
        bytes.extend(messages.into_iter().flatten());
        std::fs::write(&answer, bytes).unwrap();
        let script = format!("cat \"$0\" >&0; exit {}", reason.code());
        let mut supervisor = bench.supervisor(shell(&script, &answer), long_limits());
        let result = supervisor.discover().found;
        assert_eq!(result.is_ok(), is_answer, "{result:?}");
        if !is_answer {
            assert!(matches!(result, Err(DiscoverError::NoAnswer(_))));
        }
        assert_eq!(supervisor.settle().is_some(), !is_answer);
    }
}

/// The recorder can be held up while it waits for the version. The search goes on in the
/// meantime, so it may have the board when it is killed.
#[test]
fn a_search_killed_during_the_greeting_is_followed_by_a_cleanup() {
    let bench = Bench::new();
    bench.leave_outputs_on();
    let script = "if [ $2 = discover ]; then exec sleep 1000; else exec \"$0\" \"$1\" $2; fi";
    let program = CameraProgram {
        path: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            script.into(),
            PROGRAM.into(),
            bench.script().into_argument().into(),
        ],
        environment: vec![],
    };
    let limits = Limits {
        hello: Duration::from_millis(200),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(program, limits);
    let error = supervisor.discover().found.unwrap_err();
    assert!(matches!(error, DiscoverError::Start(_)), "{error}");
    assert!(error.to_string().contains("cam-recorder list"), "{error}");
    assert_cleaned_up(&bench, &mut supervisor);
}

#[test]
fn a_search_killed_after_its_answer_keeps_the_inventory_and_the_output_warning() {
    let bench = Bench::new();
    let answer = bench.path("answer");
    let discovery = Discovery {
        found: Ok(inventory()),
        released: Some(ReleaseReport {
            triggers_stopped: Ok(()),
            acknowledgement_low: Err(CameraError::failed("still high")),
            released: Ok(()),
        }),
    };
    let mut bytes = Hello::of_this_process().into_bytes().to_vec();
    bytes.extend(encode(FromCameras::Found(discovery)).unwrap());
    std::fs::write(&answer, bytes).unwrap();
    let script = "[ $1 = discover ] || exit 1; cat \"$0\" >&0; exec sleep 1000";
    let limits = Limits {
        discover: Duration::from_millis(700),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(shell(script, &answer), limits);
    let error = supervisor.discover().found.unwrap_err();
    let DiscoverError::Incomplete {
        inventory: shown,
        reason,
        release_failure_only: false,
    } = error
    else {
        panic!("expected display-only inventory: {error}");
    };
    assert_eq!(*shown, inventory());
    assert!(
        reason.contains("still high") && reason.contains("did not end in time"),
        "{reason}"
    );
    assert!(!supervisor.settle().unwrap().outputs_are_safe());
    assert!(supervisor.recheck().is_err());
}

/// The errors of the vendor's library often say less than the lines that it prints.
#[test]
fn what_the_program_prints_reaches_the_caller_whatever_the_search_finds() {
    let released = None;
    let failed = Err(CameraError::Failed("synthetic reason".to_owned()));
    for (found, code) in [(Some(Ok(inventory())), 0), (Some(failed), 0), (None, 9)] {
        let bench = Bench::new();
        let answer = bench.path("answer");
        let mut bytes = Hello::of_this_process().into_bytes().to_vec();
        let expected = found.as_ref().map(Result::is_ok);
        if let Some(found) = found {
            bytes.extend(
                encode(FromCameras::Found(Discovery {
                    found,
                    released: released.clone(),
                }))
                .unwrap(),
            );
        }
        std::fs::write(&answer, bytes).unwrap();
        let script = format!("echo printed >&2; cat \"$0\" >&0; exit {code}");
        let mut supervisor = bench.supervisor(shell(&script, &answer), long_limits());
        let search = supervisor.discover();
        assert_eq!(search.output.text, "printed\n");
        assert_eq!(search.found.is_ok(), expected == Some(true));
        if let Err(error) = search.found {
            assert!(!error.to_string().contains("printed"), "{error}");
        }
    }
    // Even its version is missing.
    let bench = Bench::new();
    let program = shell("echo printed; exit 7", &bench.path(""));
    let search = bench.supervisor(program, long_limits()).discover();
    assert_eq!(search.output.text, "printed\n");
    let error = search.found.unwrap_err().to_string();
    assert!(
        error.contains("code 7") && !error.contains("printed"),
        "{error}"
    );
}

/// Until a cleanup has succeeded, the board may still write to the memory of the computer, so
/// the device file stays open for a while.
#[test]
fn a_search_that_fails_to_release_the_board_keeps_inventory_for_display_only() {
    let good = ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Ok(()),
    };
    let bad = || Err(CameraError::Failed("synthetic reason".to_owned()));
    let unknown = ExitReason::OutputsUnknown;
    for (released, reason) in [
        (
            ReleaseReport {
                triggers_stopped: bad(),
                ..good.clone()
            },
            unknown,
        ),
        (
            ReleaseReport {
                acknowledgement_low: bad(),
                ..good.clone()
            },
            unknown,
        ),
        (
            ReleaseReport {
                released: bad(),
                ..good.clone()
            },
            ExitReason::Finished,
        ),
    ] {
        let bench = Bench::new();
        let answer = bench.path("answer");
        let discovery = Discovery {
            found: Ok(inventory()),
            released: Some(released),
        };
        let mut bytes = Hello::of_this_process().into_bytes().to_vec();
        bytes.extend(encode(FromCameras::Found(discovery)).unwrap());
        std::fs::write(&answer, bytes).unwrap();
        // It can only search.
        let script = format!(
            "[ $1 = discover ] || exit 1; cat \"$0\" >&0; exit {}",
            reason.code()
        );
        let mut supervisor = bench.supervisor(shell(&script, &answer), long_limits());
        let error = supervisor.discover().found.unwrap_err();
        let DiscoverError::Incomplete {
            inventory: shown,
            reason: diagnostic,
            release_failure_only: true,
        } = error
        else {
            panic!("expected display-only inventory");
        };
        assert_eq!(*shown, inventory());
        if reason == ExitReason::Finished {
            assert!(diagnostic.contains("synthetic reason"), "{diagnostic}");
        }
        assert!(!supervisor.settle().unwrap().outputs_are_safe());
        let begin = Instant::now();
        drop(supervisor);
        assert!(begin.elapsed() >= Duration::from_millis(500));
    }
}
