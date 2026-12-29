//! How a preview starts, ends and fails.

use crate::{
    recorder::{PATIENCE, Page, Recorder, get, read, status},
    simulation::{Cameras, settings},
};
use cam_recorder_events::RecordingSummary;
use cam_recorder_model::PixelFormat;
use cam_recorder_preview::{Ending, Outcome, Preview, Started};
use serde_json::json;
use std::{
    io::Read,
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

const SMALL: [(u8, u64, u64, u16); 2] = [(1, 64, 64, 0), (2, 64, 64, 0)];

fn outcome() -> Option<Outcome> {
    Some(Outcome {
        ending: Ending::StoppedByOperator,
        summary: RecordingSummary {
            saved_valid: 2,
            ..RecordingSummary::default()
        },
    })
}

#[test]
fn a_port_in_use_is_a_warning() {
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = other.local_addr().unwrap().port();
    let settings = settings(&SMALL, PixelFormat::Mono8, 200, &format!("port = {port}"));
    let failure = Preview::start(&settings, "/run".as_ref()).err().unwrap();
    let expected = format!("preview unavailable: cannot listen on port {port}: ");
    assert!(
        failure.message.starts_with(&expected),
        "{}",
        failure.message
    );
    drop(other);
    let started = Preview::start(&settings, "/run".as_ref()).ok().unwrap();
    let ready = started.preview.ready();
    assert_eq!(ready.url, format!("http://127.0.0.1:{port}/"));
    let command = format!("ssh -N -L {port}:127.0.0.1:{port} <camera-host>");
    assert_eq!(ready.ssh_forwarding, Some(command));
}

fn preview_port(preview: &Preview) -> u16 {
    let port = preview
        .url()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .unwrap();
    port.parse().unwrap()
}

#[test]
fn the_age_on_the_page_includes_time_in_transit() {
    let settings = settings(&SMALL, PixelFormat::Mono8, 200, "port = 0");
    let cameras = Cameras::new(&settings, 1);
    let group = cameras.group(|_, _, _| 7).unwrap();
    let mut started = Preview::start(&settings, "/run".as_ref()).ok().unwrap();
    let mut page = Page::new(preview_port(&started.preview), "a");
    let reader = thread::spawn(move || page.images().0);
    let start = Instant::now();
    let finished = start - Duration::from_secs(2);
    while !reader.is_finished() {
        started.feed.offer_since(&group, finished);
        assert!(start.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(5));
    }
    let header = reader.join().unwrap();
    for index in 0..SMALL.len() {
        let age = header["cameras"][index]["age_ms"].as_f64().unwrap();
        assert!(age >= 2000.0, "{age}");
    }
}

#[test]
fn a_page_learns_the_state_and_the_outcome() {
    let mut recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", |_, _, _, _| 3);
    let port = recorder.port;
    let mut page = Page::new(port, "a");
    page.images();
    assert_eq!(page.state["status"], json!(null));
    assert_eq!(page.state["run_directory"], "/runs/run-7");
    assert_eq!(
        page.state["filename_template"],
        "cam-<timestamp>-<recording:06>"
    );
    assert_eq!(page.state["writer_workers"], 1);
    assert!(page.state.get("session_file").is_none());
    recorder.reporter.report(status("arming"));
    recorder.reporter.report(status("armed"));
    let start = Instant::now();
    while page.state["status"]["state"] != "armed" {
        page.ask();
        assert!(start.elapsed() < PATIENCE);
    }
    let shown = &page.state["status"];
    assert_eq!(
        (&shown["in_flight"], &shown["capacity"]),
        (&json!(2), &json!(3))
    );

    // Also a state that is reported right before the end arrives.
    recorder.reporter.report(status("shutting-down"));
    let waiting = page.send();
    let preview = recorder.finish();
    let reader = thread::spawn(move || {
        let answer = read(waiting);
        page.take(&answer);
        while page.state["is_over"] == false {
            page.ask();
        }
        page.state
    });
    assert!(preview.stop(outcome()));
    let state = reader.join().unwrap();
    assert_eq!(state["outcome"]["title"], "Stopped by operator");
    assert_eq!(state["outcome"]["accepted"], 2);
    assert_eq!(state["status"]["state"], "shutting-down");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
}

#[test]
fn the_end_does_not_wait_for_pages() {
    let large = [(1, 1920, 1080, 0), (2, 1920, 1080, 0)];
    let limits = "port = 0\nmax_width = 1920\nmax_height = 1080";
    let noise = |group: u64, _, x: usize, y: usize| {
        ((x as u64 * 7919 + y as u64 * 104_729 + group).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40)
            as u16
    };
    for is_stopped in [true, false] {
        let recorder = Recorder::start(&large, PixelFormat::Mono8, limits, noise);
        let port = recorder.port;
        let mut stalled = Vec::new();
        for name in ["a", "b", "c", "d"] {
            let mut page = Page::new(port, name);
            page.images();
            let mut stream = page.send();
            stream.read_exact(&mut [0; 1]).unwrap();
            stalled.push(stream);
        }
        let preview = recorder.finish();
        let start = Instant::now();
        if is_stopped {
            assert!(preview.stop(outcome()));
        } else {
            drop(preview);
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }
}

/// The recorder gets one warning and can offer images as before.
#[test]
fn a_preview_that_fails_gives_everything_back() {
    let configured = settings(&SMALL, PixelFormat::Mono8, 200, "port = 0");
    let other = settings(
        &[(1, 64, 64, 0), (2, 64, 32, 0)],
        PixelFormat::Mono8,
        200,
        "port = 0",
    );
    let cameras = Cameras::new(&other, 2);
    let started = Preview::start(&configured, "/run".as_ref()).ok().unwrap();
    let Started {
        preview,
        mut feed,
        reporter: _reporter,
    } = started;
    let port = preview_port(&preview);
    let mut page = Page::new(port, "a");
    page.ask();
    let waiting = page.send();
    let start = Instant::now();
    let failure = loop {
        let group = cameras
            .group(|_, _, _| 1)
            .expect("one group at most is lent");
        feed.offer(&group);
        if let Some(failure) = feed.take_failure() {
            break failure.message;
        }
        assert!(start.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        failure,
        "preview stopped: an image of camera2 has 64 x 32 pixels in Mono8 instead of 64 x 64 in Mono8"
    );
    page.take(&read(waiting));
    while page.state["failure"] == json!(null) {
        page.ask();
    }
    assert_eq!(page.state["failure"], failure);
    assert_eq!(page.state["is_over"], false);
    assert_eq!(get(port, "/").status, 200);
    for _ in 0..10 {
        let group = cameras.group(|_, _, _| 1).unwrap();
        feed.offer(&group);
    }
    assert_eq!(feed.take_failure(), None);
    assert!(feed.withdraw());
    assert!(cameras.pool.free().is_ok(), "no image is held");
    assert!(preview.stop(None));
}
