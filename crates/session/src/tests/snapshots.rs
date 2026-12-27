//! Exercise the real run directory worker with synthetic camera readback.

use std::{
    fs,
    num::NonZeroU64,
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime},
};

use cam_recorder_config::AppliedSession;
use cam_recorder_model::RunId;
use cam_recorder_output::RunDirectory;

use super::bench::{Story, settings};
use crate::files::{Files, FilesAnswer, FilesOrder};

const LIMIT: Duration = Duration::from_secs(30);

fn setup() -> (tempfile::TempDir, RunDirectory, AppliedSession) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().canonicalize().unwrap();
    let (requested, mut readback) = settings(&Story::default(), &directory);
    readback.frame_rate_hz = 199.75;
    let applied = requested.applied(&readback).unwrap();
    assert_ne!(applied.sha256(), requested.sha256());
    let run = RunDirectory::create(&directory, SystemTime::now()).unwrap();
    (root, run, applied)
}

#[test]
fn snapshot_reports_the_applied_settings_and_the_actual_revision() {
    for occupied in [false, true] {
        let (_root, run, applied) = setup();
        let first = run.path().join("effective-session-0001.toml");
        if occupied {
            fs::write(&first, "earlier settings").unwrap();
        }
        let mut files = Files::start(run, |_| panic!("unexpected session answer")).unwrap();
        let mut pending = files
            .save_snapshot(1, applied.clone(), Instant::now() + LIMIT)
            .unwrap();
        let run = files.close(LIMIT).unwrap();
        let saved = pending.poll().unwrap().unwrap();
        assert_eq!(saved.configuration_sha256, applied.sha256());
        assert_eq!(saved.revision, if occupied { 2 } else { 1 });
        if occupied {
            assert_eq!(fs::read_to_string(first).unwrap(), "earlier settings");
            assert_eq!(saved.path, run.path().join("effective-session-0002.toml"));
        } else {
            assert_eq!(saved.path, first);
        }
        assert_eq!(
            fs::read_to_string(saved.path).unwrap(),
            applied.effective_toml()
        );
        assert!(pending.poll().is_none());
    }
}

#[test]
fn exhausted_revision_numbers_are_an_error_even_if_the_file_exists() {
    let (_root, run, applied) = setup();
    let path = run.path().join("effective-session-4294967295.toml");
    fs::write(&path, "other file").unwrap();
    let mut files = Files::start(run, |_| panic!("unexpected session answer")).unwrap();
    let mut pending = files
        .save_snapshot(u32::MAX, applied, Instant::now() + LIMIT)
        .unwrap();
    let _run = files.close(LIMIT).unwrap();
    assert!(pending.poll().unwrap().is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "other file");
}

#[test]
fn a_timeout_discards_even_a_success_already_in_the_queue() {
    let (_root, run, applied) = setup();
    let (sent, checks) = mpsc::channel();
    let mut files = Files::start(run, move |answer| {
        assert!(matches!(answer, FilesAnswer::Location(Ok(()))));
        sent.send(()).unwrap();
    })
    .unwrap();
    let mut pending = files
        .save_snapshot(1, applied.clone(), Instant::now())
        .unwrap();
    files.order(FilesOrder::CheckLocation);
    checks.recv_timeout(LIMIT).unwrap();
    // Even after the worker finishes, the first answer is outstanding.
    assert!(files.snapshot_pending());
    assert!(
        files
            .save_snapshot(1, applied, Instant::now() + LIMIT)
            .is_err()
    );
    assert!(pending.poll().unwrap().unwrap_err().contains("timed out"));
    assert!(!files.snapshot_pending());
    assert!(pending.poll().is_none());
    let run = files.close(LIMIT).unwrap();
    assert!(run.path().join("effective-session-0001.toml").is_file());
}

#[test]
fn a_stalled_snapshot_stays_pending_after_timeout_and_cannot_answer_a_retry() {
    for timeout in [false, true] {
        let (_root, run, applied) = setup();
        // Hold the worker at a location check before the write, then wait
        // for the next check to show it has finished. No sleeps or races.
        let (resume, wait) = mpsc::channel();
        let (sent, checks) = mpsc::channel();
        let mut files = Files::start(run, move |answer| {
            assert!(matches!(answer, FilesAnswer::Location(Ok(()))));
            sent.send(()).unwrap();
            wait.recv_timeout(LIMIT).unwrap();
        })
        .unwrap();
        assert!(!files.snapshot_pending());
        files.order(FilesOrder::CheckLocation);
        checks.recv_timeout(LIMIT).unwrap();
        let deadline = Instant::now() + LIMIT;
        let mut pending = files
            .save_snapshot(
                1,
                applied.clone(),
                if timeout { Instant::now() } else { deadline },
            )
            .unwrap();
        if timeout {
            assert!(pending.poll().unwrap().is_err());
        } else {
            assert!(pending.poll().is_none());
        }
        drop(pending);
        assert!(files.directory_busy());
        assert!(files.snapshot_pending());
        assert!(files.save_snapshot(1, applied.clone(), deadline).is_err());
        files.order(FilesOrder::CheckLocation);
        resume.send(()).unwrap();
        checks.recv_timeout(LIMIT).unwrap();
        assert!(!files.snapshot_pending());
        assert!(!files.directory_busy());
        let mut retry = files.save_snapshot(1, applied.clone(), deadline).unwrap();
        assert!(retry.poll().is_none());
        resume.send(()).unwrap();
        let run = files.close(LIMIT).unwrap();
        assert_eq!(retry.poll().unwrap().unwrap().revision, 2);
        let first = run.path().join("effective-session-0001.toml");
        assert_eq!(fs::read_to_string(first).unwrap(), applied.effective_toml());
    }
}

#[test]
fn abandoned_reservations_keep_the_directory_busy_until_their_answers_arrive() {
    let (_root, run, applied) = setup();
    let (resume, wait) = mpsc::channel();
    let (sent, answers) = mpsc::channel();
    let mut files = Files::start(run, move |answer| {
        let pause = matches!(answer, FilesAnswer::Location(_));
        sent.send(answer).unwrap();
        if pause {
            wait.recv_timeout(LIMIT).unwrap();
        }
    })
    .unwrap();
    // Stall the worker before two tickets that will both be abandoned.
    files.order(FilesOrder::CheckLocation);
    assert!(matches!(
        answers.recv_timeout(LIMIT).unwrap(),
        FilesAnswer::Location(Ok(()))
    ));
    for request in 1..=2 {
        files.order(FilesOrder::Reserve {
            request,
            recording: NonZeroU64::MIN,
            settings: Arc::new(applied.clone()),
            run_id: RunId::from_bytes([9; 16]),
        });
    }
    assert!(files.directory_busy());
    assert!(
        files
            .save_snapshot(1, applied, Instant::now() + LIMIT)
            .is_err()
    );
    resume.send(()).unwrap();
    for expected in 1..=2 {
        let answer = answers.recv_timeout(LIMIT).unwrap();
        assert!(files.directory_busy());
        files.received(&answer);
        let FilesAnswer::Reserved { request, result } = answer else {
            panic!("expected a reservation");
        };
        assert_eq!(request, expected);
        files.order(FilesOrder::Release(result.unwrap()));
    }
    assert!(!files.directory_busy());
    let _run = files.close(LIMIT).unwrap();
}
