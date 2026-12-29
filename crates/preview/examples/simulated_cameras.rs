//! The live page with cameras that do not exist.
//!
//! ```text
//! cargo run --release -p cam-recorder-preview --example simulated_cameras -- \
//!     [CAMERAS] [Mono8|Mono10|Mono12] [PORT]
//! ```
//!
//! Each camera is mounted differently and shows a scene that moves, at 200 Hz.
//! The recorder pretends to record a segment every ten seconds. On the terminal,
//! `stall` stops the images, `go` lets them go on, `warn` adds a warning, `end`
//! ends the session and an empty line quits.

use cam_recorder_events::{Capacity, RecordingSummary};
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_preview::{Ending, Outcome, Preview, Started, Status, Warning};
use simulation::{Cameras, settings};
use std::{
    io::BufRead,
    num::NonZeroU64,
    sync::mpsc::{TryRecvError, channel},
    thread,
    time::{Duration, Instant},
};

mod simulation;

const WIDTH: usize = 1224;
const HEIGHT: usize = 1024;
const RATE_HZ: u32 = 200;
/// Images that are made before and then shown again and again.
const GROUPS: usize = 60;

fn main() {
    let mut arguments = std::env::args().skip(1);
    let count: u8 = arguments
        .next()
        .map_or(4, |text| text.parse().expect("the number of cameras"));
    let format = arguments.next().map_or(PixelFormat::Mono8, |text| {
        text.parse().expect("a pixel format")
    });
    let port = arguments.next().unwrap_or("0".into());
    let cameras: Vec<_> = [(1, 0), (2, 90), (3, 180), (4, 270)]
        .into_iter()
        .take(count.into())
        .map(|(number, turn)| (number, WIDTH as u64, HEIGHT as u64, turn))
        .collect();
    let settings = settings(&cameras, format, RATE_HZ, &format!("port = {port}"));
    let source = Cameras::new(&settings, GROUPS as u32);
    let groups: Vec<_> = (0..GROUPS)
        .map(|group| {
            let upper = format.significant_bits() - 8;
            let sample = |camera, x, y| scene(camera, group, x, y) << upper;
            source.group(sample).expect("a free slot")
        })
        .collect();

    let started = Preview::start(&settings, "/recordings/simulated-run".as_ref());
    let Started {
        preview,
        mut feed,
        mut reporter,
    } = started.unwrap_or_else(|failure| panic!("{}", failure.message));
    println!("{}", preview.url());

    let (send, commands) = channel();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    let mut warnings = Vec::new();
    let mut is_stalled = false;
    let start = Instant::now();
    for number in 0_u32.. {
        let due = start + Duration::from_secs(1) / RATE_HZ * number;
        thread::sleep(due.saturating_duration_since(Instant::now()));
        if !is_stalled {
            feed.offer(&groups[number as usize / 4 % GROUPS]);
        }
        if let Some(failure) = feed.take_failure() {
            println!("{}", failure.message);
        }
        match commands.try_recv().as_deref() {
            Ok("stall") => is_stalled = true,
            Ok("go") => is_stalled = false,
            Ok("warn") => warnings.push(Warning {
                summary: "A camera reported an invalid or missing frame.".into(),
                context: Some(format!("camera2 · image {number}")),
                details: serde_json::json!({ "event": "frame-loss", "image": number }),
            }),
            Ok("end") => break,
            Ok("") => return,
            Ok(other) => println!("unknown: {other}"),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
        }
        if number % 20 == 0 {
            let is_capturing = number / RATE_HZ % 10 >= 7;
            reporter.report(Status {
                state: if is_capturing {
                    "capturing_post"
                } else {
                    "armed"
                },
                publishing: u64::from(number / RATE_HZ % 10 < 2),
                capacity: Capacity {
                    recording_capacity: NonZeroU64::MIN,
                    outstanding_segments: is_capturing.into(),
                },
                last_decline: None,
                timing: None,
                omitted_warnings: 0,
                warnings: warnings.clone(),
            });
        }
    }
    let summary = RecordingSummary {
        saved_valid: 3,
        ..RecordingSummary::default()
    };
    preview.stop(Some(Outcome {
        ending: Ending::StoppedByOperator,
        summary,
    }));
}

/// A star, a moving disk, a bright bar that names the camera, and noise.
fn scene(camera: CameraName, group: usize, x: usize, y: usize) -> u16 {
    let number = camera as usize + 1;
    if (40..70).contains(&y) && (40..40 + 40 * number).contains(&x) {
        return 255;
    }
    let (left, up) = (
        x as f64 - WIDTH as f64 / 2.0,
        y as f64 - HEIGHT as f64 / 2.0,
    );
    let angle = group as f64 / GROUPS as f64 * std::f64::consts::TAU;
    if (left - 380.0 * angle.cos()).hypot(up - 380.0 * angle.sin()) < 60.0 {
        return 190;
    }
    let noise = (x * 7919 + y * 104_729 + group * 31).wrapping_mul(0x9e37_79b9) >> 16 & 15;
    let is_star = left.hypot(up) < 260.0 && (up.atan2(left) * 18.0).sin() > 0.0;
    (if is_star { 140 } else { 40 + x * 30 / WIDTH }) as u16 + noise as u16
}
