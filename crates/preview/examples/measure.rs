//! Measures how long the thread that receives images is held up by the preview.
//!
//! ```text
//! cargo run --release -p cam-recorder-preview --example measure -- [SECONDS] [CAMERAS]
//! ```
//!
//! Groups of full-size images are offered at 200 Hz, without browsers, with four
//! that read, and with four that stopped reading, each on an idle and on a busy
//! computer. For comparison, the same thread also makes the reduced copies
//! itself, which is the design that was not chosen, and only wakes a thread that
//! does nothing. Waking the preview is the only system call in an offer, and a
//! busy computer can suspend a thread there. The number of suspensions in the
//! calls is shown. Run this with a normal priority: a program that has the lowest
//! one already leaves no lower one to the preview.

use cam_recorder_images::ImageLease;
use cam_recorder_model::PixelFormat;
use cam_recorder_preview::{Feed, Preview, Started};
use simulation::{Cameras, settings};
use std::{
    hint::black_box,
    io::{Read, Write},
    net::TcpStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

mod simulation;

const RATE_HZ: u32 = 200;
const PORT_ANY: &str = "port = 0";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Browsers {
    None,
    Reading,
    Stalled,
}

fn main() {
    let seconds = std::env::args().nth(1);
    let seconds: u32 = seconds.map_or(5, |text| text.parse().expect("a number of seconds"));
    let only = std::env::args().nth(2);
    let only: Option<u8> = only.map(|text| text.parse().expect("a number of cameras"));
    println!(
        "cameras format  computer browsers  design |  median    99.9 %   longest | waits | suspended | shown/s"
    );
    for cameras in [2, 4] {
        if only.is_some_and(|only| only != cameras) {
            continue;
        }
        for format in [PixelFormat::Mono8, PixelFormat::Mono12] {
            for is_busy in [false, true] {
                let load = is_busy.then(Load::start);
                for browsers in [Browsers::None, Browsers::Reading, Browsers::Stalled] {
                    measure(cameras, format, browsers, seconds, is_busy);
                }
                compare(cameras, format, seconds, is_busy);
                wake(cameras, format, seconds, is_busy);
                drop(load);
            }
        }
    }
}

fn groups(
    count: u8,
    format: PixelFormat,
) -> (cam_recorder_config::Settings, Cameras, Vec<ImageLease>) {
    let cameras: Vec<_> = (1..=count).map(|number| (number, 2448, 2048, 0)).collect();
    let settings = settings(&cameras, format, RATE_HZ, PORT_ANY);
    let cameras = Cameras::new(&settings, 6);
    let groups = (0..6_usize).map(|group| {
        // Noise that does not compress well, as in a dark image.
        let sample = move |_, x: usize, y: usize| {
            ((x * 7919 + y * 104_729 + group * 31).wrapping_mul(0x9e37_79b9) >> 16) as u16 % 700
        };
        cameras.group(sample).expect("a free slot")
    });
    let groups = groups.collect();
    (settings, cameras, groups)
}

fn measure(count: u8, format: PixelFormat, browsers: Browsers, seconds: u32, is_busy: bool) {
    let (settings, _cameras, groups) = groups(count, format);
    let started = Preview::start(&settings, "/run".as_ref()).expect("the preview starts");
    let Started {
        preview, mut feed, ..
    } = started;
    let answers = Arc::new(AtomicU64::new(0));
    let is_over = Arc::new(AtomicBool::new(false));
    let clients: Vec<_> = (0..if browsers == Browsers::None { 0 } else { 4 })
        .map(|number| {
            let port = preview.url().rsplit(':').next().unwrap();
            let port: u16 = port.trim_end_matches('/').parse().unwrap();
            let (answers, is_over) = (Arc::clone(&answers), Arc::clone(&is_over));
            thread::spawn(move || read_images(port, number, browsers, &answers, &is_over))
        })
        .collect();
    let (times, waits) = offer_all(&groups, seconds, |group| feed_one(&mut feed, group));
    is_over.store(true, Ordering::Relaxed);
    let shown = answers.load(Ordering::Relaxed) as f64 / 4.0 / f64::from(seconds);
    report(
        count,
        format,
        is_busy,
        &format!("{browsers:?}"),
        "borrow",
        times,
        waits,
        shown,
    );
    assert!(preview.stop(None), "the preview stops in time");
    for client in clients {
        client.join().unwrap();
    }
}

fn feed_one(feed: &mut Feed, group: &ImageLease) {
    feed.offer(group);
}

/// The design that was not chosen: the receiving thread makes the reduced
/// copies, 30 times per second.
fn compare(count: u8, format: PixelFormat, seconds: u32, is_busy: bool) {
    let (_settings, _cameras, groups) = groups(count, format);
    let mut row = vec![0; 2448 * format.bytes_per_sample()];
    let mut small = Vec::with_capacity(490 * 410 * usize::from(count));
    let mut number = 0;
    let (times, waits) = offer_all(&groups, seconds, |group| {
        number += 1;
        if number % 7 != 0 {
            return;
        }
        small.clear();
        for &camera in group.cameras() {
            let image = group.image(camera).unwrap();
            for y in (0..2048).step_by(5) {
                image.copy_rows(y..y + 1, &mut row);
                let samples = row.chunks_exact(format.bytes_per_sample()).step_by(5);
                small.extend(samples.map(|sample| sample[0]));
            }
        }
        black_box(&small);
    });
    report(count, format, is_busy, "-", "copy", times, waits, f64::NAN);
}

/// Wakes a thread that does nothing, 30 times per second.
fn wake(count: u8, format: PixelFormat, seconds: u32, is_busy: bool) {
    let (_settings, _cameras, groups) = groups(count, format);
    let is_over = Arc::new(AtomicBool::new(false));
    let sleeper = thread::spawn({
        let is_over = Arc::clone(&is_over);
        move || {
            while !is_over.load(Ordering::Relaxed) {
                thread::park();
            }
        }
    });
    let mut number = 0;
    let (times, waits) = offer_all(&groups, seconds, |_| {
        number += 1;
        if number % 7 == 0 {
            sleeper.thread().unpark();
        }
    });
    is_over.store(true, Ordering::Relaxed);
    sleeper.thread().unpark();
    sleeper.join().unwrap();
    report(count, format, is_busy, "-", "wake", times, waits, f64::NAN);
}

/// The time of every call and how often this thread had to wait in one.
fn offer_all(
    groups: &[ImageLease],
    seconds: u32,
    mut offer: impl FnMut(&ImageLease),
) -> (Vec<Duration>, [i64; 2]) {
    let period = Duration::from_secs(1) / RATE_HZ;
    let mut times = Vec::with_capacity((seconds * RATE_HZ) as usize);
    let mut waits = [0; 2];
    let start = Instant::now();
    for number in 0..seconds * RATE_HZ {
        let due = start + period * number;
        thread::sleep(due.saturating_duration_since(Instant::now()));
        let group = &groups[number as usize % groups.len()];
        let before = switches();
        let began = Instant::now();
        offer(group);
        times.push(began.elapsed());
        for (sum, (now, before)) in waits.iter_mut().zip(switches().into_iter().zip(before)) {
            *sum += now - before;
        }
    }
    (times, waits)
}

/// How often this thread waited, and how often it was suspended.
fn switches() -> [i64; 2] {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
    ["voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:"].map(|name| {
        let count = status.lines().find_map(|line| line.strip_prefix(name));
        count.unwrap().trim().parse().unwrap()
    })
}

#[expect(clippy::too_many_arguments, reason = "one line of a table")]
fn report(
    count: u8,
    format: PixelFormat,
    is_busy: bool,
    browsers: &str,
    design: &str,
    mut times: Vec<Duration>,
    [waits, suspended]: [i64; 2],
    shown: f64,
) {
    times.sort();
    let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize].as_secs_f64() * 1e6;
    println!(
        "{count:>7} {:<7} {:<8} {browsers:<9} {design:<6} | {:>7.1} {:>9.1} {:>9.1} us | {waits:>5} | {suspended:>9} | {shown:>5.1}",
        format.name(),
        if is_busy { "busy" } else { "idle" },
        at(0.5),
        at(0.999),
        at(1.0),
    );
}

fn read_images(
    port: u16,
    number: u32,
    browsers: Browsers,
    answers: &AtomicU64,
    is_over: &AtomicBool,
) {
    let mut seen = String::from("0");
    let mut session = String::new();
    while !is_over.load(Ordering::Relaxed) {
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
            return;
        };
        let request = format!(
            "GET /api/live?client=c{number}&session={session}&seen={seen}&version=1 HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"
        );
        let mut answer = Vec::new();
        if stream.write_all(request.as_bytes()).is_err() {
            return;
        }
        if browsers == Browsers::Stalled && seen != "0" {
            while !is_over.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        if stream.read_to_end(&mut answer).is_err() {
            return;
        }
        let text = String::from_utf8_lossy(&answer[..answer.len().min(2000)]).into_owned();
        if let Some(rest) = text.split("\"session\":\"").nth(1) {
            session = rest.split('"').next().unwrap().to_owned();
        }
        if let Some(rest) = text.split("\"number\":").nth(1)
            && !rest.starts_with("null")
        {
            answers.fetch_add(1, Ordering::Relaxed);
            seen = rest.split(',').next().unwrap().to_owned();
        }
    }
}

/// Busy threads with the priority of the receiving one, three for every two
/// processors.
struct Load {
    is_over: Arc<AtomicBool>,
}

impl Load {
    fn start() -> Self {
        let is_over = Arc::new(AtomicBool::new(false));
        let processors = thread::available_parallelism().map_or(4, usize::from);
        for _ in 0..processors * 3 / 2 {
            let is_over = Arc::clone(&is_over);
            thread::spawn(move || {
                let mut memory = vec![0_u64; 1 << 20];
                while !is_over.load(Ordering::Relaxed) {
                    for value in &mut memory {
                        *value = black_box(value.wrapping_mul(31) + 1);
                    }
                }
            });
        }
        Self { is_over }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(100));
    }
}
