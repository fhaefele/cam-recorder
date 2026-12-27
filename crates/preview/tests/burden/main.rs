//! What the preview costs the recorder, with as many pages as there can be. It
//! has a program of its own because it counts what the whole process does.

#[path = "../live/recorder.rs"]
#[allow(dead_code, reason = "the other tests use the rest")]
mod recorder;
#[path = "../../examples/simulation/mod.rs"]
mod simulation;

use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_preview::{Preview, Started};
use recorder::{PATIENCE, Page, get, post};
use simulation::{Cameras, settings};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    io::Read,
    net::TcpStream,
    thread,
    time::{Duration, Instant},
};

/// Counts how often each thread asks for memory.
struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: Every call goes to the allocator of the system unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        // SAFETY: The caller keeps to the same contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        // SAFETY: The caller keeps to the same contract.
        unsafe { System.dealloc(memory, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A number of `/proc`, such as how often this thread had to wait.
fn number(file: &str, name: &str) -> u64 {
    let text = std::fs::read_to_string(file).unwrap();
    let line = text.lines().find(|line| line.starts_with(name)).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn noise(_: CameraName, x: usize, y: usize) -> u16 {
    ((x as u64 * 7919 + y as u64 * 104_729).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as u16
}

fn port_of(preview: &Preview) -> u16 {
    let port = preview.url().trim_end_matches('/').rsplit(':').next();
    port.unwrap().parse().unwrap()
}

/// One test, because the threads of another one would be counted too.
#[test]
fn the_recorder_never_waits_and_memory_has_a_limit() {
    let cameras: Vec<_> = (1..=4).map(|number| (number, 2448, 2048, 0)).collect();
    // The largest pictures with the least memory.
    let preview = "port = 0\nmax_width = 1920\nmax_height = 1080\nworker_memory_mib = 256";
    let settings = settings(&cameras, PixelFormat::Mono12, 200, preview);
    let source = Cameras::new(&settings, 3);
    let groups = [source.group(noise).unwrap(), source.group(noise).unwrap()];
    let started = Preview::start(&settings, "/run".as_ref()).ok().unwrap();
    let Started {
        preview, mut feed, ..
    } = started;
    let port = port_of(&preview);
    let resident_before = number("/proc/self/status", "VmRSS:");

    let pages = thread::spawn(move || four_stalled_pages(port));
    let (mut waits, mut allocations, mut offers) = (0, 0, 0_u64);
    let (mut most_files, mut most_resident) = (0, 0);
    let start = Instant::now();
    let mut stalled_since = None;
    while stalled_since.is_none_or(|since: Instant| since.elapsed() < Duration::from_secs(3)) {
        if pages.is_finished() && stalled_since.is_none() {
            stalled_since = Some(Instant::now());
        }
        assert!(start.elapsed() < 3 * PATIENCE);
        let waits_before = number("/proc/thread-self/status", "voluntary_ctxt_switches:");
        let allocations_before = ALLOCATIONS.get();
        feed.offer(&groups[offers as usize % 2]);
        allocations += ALLOCATIONS.get() - allocations_before;
        waits += number("/proc/thread-self/status", "voluntary_ctxt_switches:") - waits_before;
        offers += 1;
        if offers.is_multiple_of(50) {
            most_resident = most_resident.max(number("/proc/self/status", "VmRSS:"));
            let state = get(port, "/api/state").json();
            most_files = most_files.max(state["image_file_bytes"].as_u64().unwrap());
        }
        thread::sleep(Duration::from_millis(5));
    }
    let streams = pages.join().unwrap();
    assert_eq!(streams.len(), 4);
    assert_eq!(allocations, 0, "allocations in {offers} offers");
    // Reading `/proc` can wait by itself, but not every time.
    assert!(waits <= offers / 100, "{waits} waits in {offers} offers");
    assert!(
        most_files > 40 << 20,
        "the pages were hardly a burden: {most_files} B"
    );
    assert!(most_files < 256 << 20, "{most_files} B");
    let grown = (most_resident - resident_before) >> 10;
    assert!(grown < 300, "{grown} MiB");

    let start = Instant::now();
    assert!(preview.stop(None));
    assert!(start.elapsed() < Duration::from_secs(2));
}

/// Pages with coloured images of all cameras that stop reading, each at another
/// group.
fn four_stalled_pages(port: u16) -> Vec<TcpStream> {
    let session = get(port, "/api/state").json()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    for camera in 1..=4 {
        let target = format!(
            "/api/display?session={session}&camera=camera{camera}&settings={{%22edges%22:true}}"
        );
        assert_eq!(post(port, &target).status, 200);
    }
    let pages = (0..4).map(|number| {
        let mut page = Page::new(port, &format!("page{number}"));
        page.images();
        let mut stream = page.send();
        stream.read_exact(&mut [0; 1]).unwrap();
        stream
    });
    pages.collect()
}
