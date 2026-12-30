//! Pages that are slow, stalled, gone, too many, or from elsewhere.

use crate::recorder::{PATIENCE, Page, Recorder, read, send};
use cam_recorder_model::PixelFormat;
use serde_json::json;
use std::{
    io::Read,
    thread,
    time::{Duration, Instant},
};

const CAMERAS: [(u8, u64, u64, u16); 2] = [(1, 1920, 1080, 0), (2, 1920, 1080, 0)];
/// So large that an answer does not fit into the buffers of a connection.
const LARGE: &str = "port = 0\nmax_width = 1920\nmax_height = 1080";

fn noise(group: u64, _: cam_recorder_model::CameraName, x: usize, y: usize) -> u16 {
    ((x as u64 * 7919 + y as u64 * 104_729 + group).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40)
        as u16
}

/// A page that asked for images and does not read them.
fn stalled(port: u16, name: &str) -> std::net::TcpStream {
    let mut page = Page::new(port, name);
    page.images();
    let mut stream = page.send();
    // The answer has begun.
    stream.read_exact(&mut [0; 1]).unwrap();
    stream
}

#[test]
fn status_only_sends_no_images_while_another_page_is_live() {
    let recorder = Recorder::start(&[(1, 64, 64, 0)], PixelFormat::Mono8, "port = 0", noise);
    let mut local = Page::new(recorder.port, "local");
    let mut other = Page::new(recorder.port, "other");
    local.images();
    local.wish = "&status_only=1".into();
    for _ in 0..2 {
        other.images();
        let (header, files) = local.ask();
        assert_eq!(header["number"], json!(null));
        assert_eq!(header["cameras"], json!([]));
        assert!(files.is_empty());
    }
    local.wish.clear();
    local.images();
}

#[test]
fn only_pages_of_this_machine_are_served() {
    let small = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&small, PixelFormat::Mono8, "port = 0", noise);
    let port = recorder.port;
    let session = recorder.state()["session"].as_str().unwrap().to_owned();
    let display = format!("/api/display?session={session}&camera=camera1&settings={{}}");
    let status =
        |method, target: &str, headers: String| read(send(port, method, target, &headers)).status;
    for (host, origin) in [
        ("evil.example".into(), None),
        (format!("evil.example:{port}"), None),
        (
            format!("localhost:{port}"),
            Some("http://evil.example".into()),
        ),
        (
            format!("localhost:{port}"),
            Some(format!("http://localhost:{}", port ^ 1)),
        ),
        (format!("localhost:{port}"), Some("null".to_owned())),
    ] {
        let origin = origin.map_or(String::new(), |origin| format!("Origin: {origin}\r\n"));
        let headers = format!("Host: {host}\r\n{origin}");
        for (method, target) in [
            ("GET", "/"),
            ("GET", "/api/state"),
            ("GET", "/api/live?client=a"),
            ("POST", &*display),
        ] {
            assert_eq!(
                status(method, target, headers.clone()),
                403,
                "{target} {headers}"
            );
        }
    }
    let cross_site = format!("Host: localhost:{port}\r\nSec-Fetch-Site: cross-site\r\n");
    assert_eq!(status("GET", "/api/live?client=a", cross_site), 403);
    let state = recorder.state();
    assert_eq!(
        (&state["display"], &state["clients"]),
        (&json!({}), &json!(0))
    );
    // A tunnel can use another port.
    let tunnel = "Host: 127.0.0.1:9000\r\nOrigin: http://127.0.0.1:9000\r\n";
    assert_eq!(status("GET", "/", tunnel.into()), 200);
    assert_eq!(status("POST", &display, tunnel.into()), 200);
}

#[test]
fn a_fifth_page_waits_until_another_one_is_gone() {
    let small = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&small, PixelFormat::Mono8, "port = 0", noise);
    let mut pages: Vec<_> = (0..4)
        .map(|number| Page::new(recorder.port, &format!("page{number}")))
        .collect();
    let mut fifth = Page::new(recorder.port, "fifth");
    for _ in 0..20 {
        for page in &mut pages {
            page.images();
        }
        let refused = read(fifth.send());
        assert_eq!(refused.status, 503);
        let problem = refused.json()["error"].as_str().unwrap().to_owned();
        assert!(
            problem.starts_with("4 pages show the live images already"),
            "{problem}"
        );
    }
    assert_eq!(recorder.state()["clients"], 4);
    pages.pop();
    let start = Instant::now();
    let answer = loop {
        for page in &mut pages {
            page.images();
        }
        let answer = read(fifth.send());
        if answer.status == 200 {
            break answer;
        }
        assert!(start.elapsed() < PATIENCE);
    };
    assert!(
        start.elapsed() > Duration::from_secs(1),
        "the page was only slow"
    );
    fifth.take(&answer);
    fifth.images();
}

#[test]
fn a_stalled_page_loses_its_images_and_the_others_keep_theirs() {
    let recorder = Recorder::start(&CAMERAS, PixelFormat::Mono8, LARGE, noise);
    let port = recorder.port;
    let _stalled = [
        stalled(port, "s1"),
        stalled(port, "s2"),
        stalled(port, "s3"),
    ];
    let mut page = Page::new(port, "good");
    let mut last = page.images().0["number"].as_u64().unwrap();
    let (offered, start) = (recorder.offered(), Instant::now());
    let mut count = 0;
    // On a busy computer, four images can take longer.
    while count < 4 || start.elapsed() < Duration::from_secs(2) {
        assert!(start.elapsed() < PATIENCE, "{count} images");
        let (header, _) = page.images();
        let number = header["number"].as_u64().unwrap();
        assert!(number > last, "each image only once");
        last = number;
        let age = header["cameras"][0]["age_ms"].as_f64().unwrap();
        // A finished picture is sent for a second at most. To make one of this size
        // takes a while without optimization. A queue would be older.
        assert!(age <= 3000.0, "{age}");
        count += 1;
    }
    assert!(recorder.offered() - offered > 100, "the recorder goes on");

    // A page that did not read its last answer gets no second one meanwhile.
    let again = Page::new(port, "s1");
    let refused = read(again.send());
    assert_eq!(refused.status, 503);
    assert_eq!(
        refused.json()["error"],
        "the last answer is still on its way"
    );
    // After a while it is given up, and could come back.
    let end = Instant::now() + PATIENCE;
    while read(again.send()).status == 503 {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_page_gets_no_more_images_than_configured() {
    let small = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let preview = "port = 0\nframe_rate_hz = 10";
    let recorder = Recorder::start(&small, PixelFormat::Mono8, preview, noise);
    let mut page = Page::new(recorder.port, "a");
    page.images();
    let start = Instant::now();
    let count = (0..).take_while(|_| {
        page.images();
        start.elapsed() < Duration::from_secs(2)
    });
    let count = count.count();
    assert!((10..=21).contains(&count), "{count} images in two seconds");

    // After a pause of the cameras nothing is made up for.
    recorder.stall(true);
    thread::sleep(Duration::from_millis(1000));
    recorder.stall(false);
    page.images();
    let start = Instant::now();
    for _ in 0..3 {
        page.images();
    }
    assert!(start.elapsed() >= Duration::from_millis(250));
}

#[test]
fn an_old_image_is_never_sent() {
    let small = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&small, PixelFormat::Mono8, "port = 0", noise);
    Page::new(recorder.port, "a").images();
    recorder.stall(true);
    thread::sleep(Duration::from_millis(1100));
    let mut page = Page::new(recorder.port, "b");
    let start = Instant::now();
    for _ in 0..3 {
        let (header, files) = page.ask();
        assert_eq!((&header["number"], files.len()), (&json!(null), 0));
    }
    // The first answer has the state. The others show that the recorder is there.
    let waited = start.elapsed();
    assert!(waited > Duration::from_millis(900) && waited < Duration::from_secs(5));
    recorder.stall(false);
    page.images();
}
