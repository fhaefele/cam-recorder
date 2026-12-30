//! The page in a real browser. These tests need a Chromium and are run with
//! `cargo test -p cam-recorder-playback --test player -- --ignored`.

use crate::{
    chromium::Chromium,
    synthetic::{Camera, Recording},
};
use cam_recorder_playback::{Collection, Directory, Player, Sources, page};
use cam_recorder_web::{Response, Server};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, RwLock},
    thread,
};

/// What each camera shows: the text of its gap, or the size and the samples of
/// its image.
const SHOWN: &str = "[...document.querySelectorAll('.card')].map(card => {
    const [canvas, gap] = [card.querySelector('canvas'), card.querySelector('.gap')];
    if (!gap.hidden) return gap.textContent;
    if (canvas.hidden) return null;
    const {width, height} = canvas;
    const {data} = canvas.getContext('2d').getImageData(0, 0, width, height);
    return {width, height, samples: [...data].filter((_, index) => index % 4 === 0)};
  })";

/// Notes what is on the screen in every frame of the browser.
const NOTE_EVERYTHING: &str = "window.notes = [];
  const note = () => {
    const first = canvas => canvas.hidden ? null
      : canvas.getContext('2d').getImageData(0, 0, 1, 1).data[0];
    const counter = document.querySelector('#counter')?.textContent ?? '';
    const samples = [...document.querySelectorAll('.card canvas')].map(first);
    const [text, last] = [JSON.stringify([counter, samples]), window.notes.at(-1)];
    if (last !== text) window.notes.push(text);
    requestAnimationFrame(note);
  };
  requestAnimationFrame(note);";

fn viewer(sources: Sources) -> Player {
    Player::new(Collection::open(sources).unwrap())
}

fn serve(sources: Sources) -> String {
    serve_current(&Arc::new(RwLock::new(viewer(sources))))
}

/// Another program can take the place of the first one behind the same address.
fn serve_current(current: &Arc<RwLock<Player>>) -> String {
    let current = Arc::clone(current);
    let server = Server::bind(0).unwrap();
    let url = server.url();
    thread::spawn(move || {
        server.serve(move |request| {
            if request.path == "/" {
                return page(request);
            }
            let answer = current.read().unwrap().answer(request);
            answer.unwrap_or_else(|| Response::error(404, "not found"))
        })
    });
    url
}

/// Writes each recording to its own directory, because each has its own log.
fn write(directory: &Path, recordings: &[Recording]) -> Sources {
    let files = recordings.iter().enumerate().map(|(index, recording)| {
        let directory = directory.join(index.to_string());
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join(format!("clip-{index}.h5"));
        recording.write_with_log(&path);
        path
    });
    Sources {
        files: files.collect(),
        ..Sources::default()
    }
}

fn open(recordings: &[Recording]) -> (tempfile::TempDir, Chromium) {
    let directory = tempfile::tempdir().unwrap();
    let url = serve(write(directory.path(), recordings));
    let mut browser = Chromium::start();
    browser.open(&url);
    (directory, browser)
}

fn status(browser: &mut Chromium, expected: &str) {
    let text = "document.querySelector('#status').textContent";
    browser.wait_for(&format!("{text} === {expected:?}"));
}

fn text(browser: &mut Chromium, id: &str) -> String {
    let text = browser.run(&format!("document.getElementById({id:?}).textContent"));
    text.as_str().unwrap().into()
}

fn image(camera: &Camera, shade: u16, frame: usize) -> Value {
    let samples = camera.samples(shade, frame);
    json!({ "width": camera.width, "height": camera.height, "samples": samples })
}

/// The first sample of the image of a pulse. The first camera has all of them.
fn first_samples(recording: &Recording, pulse: usize) -> Vec<Value> {
    let cameras = recording.cameras.iter();
    let samples = cameras.map(|camera| {
        let frame = camera.frames.iter().position(|f| f.pulse == pulse as u64);
        frame.map_or(Value::Null, |frame| {
            camera.sample(recording.shade, frame, 0, 0).into()
        })
    });
    samples.collect()
}

fn notes(browser: &mut Chromium) -> Vec<(String, Vec<Value>)> {
    let notes = browser.run("window.notes");
    let notes = notes.as_array().unwrap().iter();
    notes
        .map(|note| serde_json::from_str(note.as_str().unwrap()).unwrap())
        .collect()
}

#[test]
#[ignore = "needs a Chromium"]
fn images_are_shown_upright_whatever_way_the_camera_is_mounted() {
    let mut cameras = Vec::new();
    for (slot, orientation) in (1..).zip([0, 90, 180, 270]) {
        let mut camera = Camera::new(slot, 0..4);
        camera.orientation = orientation;
        cameras.push(camera);
    }
    let recording = Recording::new(cameras.clone());
    let (_directory, mut browser) = open(&[recording]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let shown = browser.run(SHOWN);
    for (camera, shown) in cameras.iter().zip(shown.as_array().unwrap()) {
        let (width, height) = (camera.width, camera.height);
        let sample = |row, column| camera.sample(0, 0, row, column);
        // Where the sample at a place of the upright image is stored.
        let (columns, rows, stored): (_, _, &dyn Fn(usize, usize) -> u16) = match camera.orientation
        {
            0 => (width, height, &|y, x| sample(y, x)),
            90 => (height, width, &|y, x| sample(height - 1 - x, y)),
            180 => (width, height, &|y, x| sample(height - 1 - y, width - 1 - x)),
            _ => (height, width, &|y, x| sample(x, width - 1 - y)),
        };
        let places = (0..rows).flat_map(|y| (0..columns).map(move |x| (y, x)));
        let samples: Vec<_> = places.map(|(y, x)| stored(y, x)).collect();
        let expected = json!({ "width": columns, "height": rows, "samples": samples });
        assert_eq!(*shown, expected, "{}", camera.orientation);
    }
    let captions = "[...document.querySelectorAll('summary')].map(e => e.textContent)";
    let captions = browser.run(captions).to_string();
    for expected in ["7 × 5 · orientation 0°", "5 × 7 · orientation 90°"] {
        assert!(captions.contains(expected), "{captions}");
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn a_camera_that_starts_later_has_a_gap_and_then_the_same_pulses() {
    let cameras = vec![Camera::new(1, 0..10), Camera::new(2, 1..11)];
    let recording = Recording::new(cameras.clone());
    let (_directory, mut browser) = open(&[recording]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    assert_eq!(text(&mut browser, "alignment"), "Timestamp estimate");
    let gap = "Frame unavailable · no frame at this timestamp";
    let expected = json!([image(&cameras[0], 0, 0), gap]);
    assert_eq!(browser.run(SHOWN), expected);

    browser.press("ArrowRight");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    let expected = json!([image(&cameras[0], 0, 2), image(&cameras[1], 0, 1)]);
    assert_eq!(browser.run(SHOWN), expected);

    browser.click("#about");
    browser.click("#align");
    browser.wait_for("document.querySelector('#alignment').textContent.endsWith('diagnostic')");
    let expected = "Recorded positions · diagnostic";
    assert_eq!(text(&mut browser, "alignment"), expected);
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    let expected = json!([image(&cameras[0], 0, 2), image(&cameras[1], 0, 2)]);
    assert_eq!(browser.run(SHOWN), expected);
    let warning = text(&mut browser, "alignment-text");
    assert!(warning.contains("different pulses"), "{warning}");

    browser.click("#align");
    browser.wait_for("document.querySelector('#alignment').textContent === 'Timestamp estimate'");
}

#[test]
#[ignore = "needs a Chromium"]
fn without_an_alignment_the_reason_is_shown_and_the_recorded_order_is_a_choice() {
    let recording = Recording::simple(3);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let url = serve(Sources {
        files: vec![path],
        ..Sources::default()
    });
    let mut browser = Chromium::start();
    browser.open(&url);
    status(&mut browser, "Nothing is shown");
    assert_eq!(text(&mut browser, "alignment"), "Alignment unknown");
    let reason = text(&mut browser, "notice-text");
    assert!(reason.contains("runtime.jsonl"), "{reason}");
    assert_eq!(browser.run(SHOWN), json!([null, null]));
    assert_eq!(
        browser.run("document.querySelector('#play').disabled"),
        true
    );

    browser.click("#try-again");
    browser.wait_for("!document.querySelector('#try-again').disabled");
    status(&mut browser, "Nothing is shown");
    browser.click("#show-recorded");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let expected = "Recorded positions · diagnostic";
    assert_eq!(text(&mut browser, "alignment"), expected);
    let expected = json!([0, 1].map(|camera| image(&recording.cameras[camera], 3, 0)));
    assert_eq!(browser.run(SHOWN), expected);
    assert_eq!(
        browser.run("document.querySelector('#align').disabled"),
        true
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn a_damaged_image_is_named_and_the_other_cameras_are_shown() {
    let recording = Recording::simple(5);
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), std::slice::from_ref(&recording));
    recording.damage(&sources.files[0], 1, 4);
    let mut browser = Chromium::start();
    browser.open(&serve(sources));
    let shown = |frame| json!([0, 1].map(|camera| image(&recording.cameras[camera], 5, frame)));
    let named = "document.querySelector('#status').textContent.startsWith('Paused · position 5 · \
                 trigger-relative 2 · camera2: stored image 4, counted from 0, cannot be read')";
    let damaged = json!([
        image(&recording.cameras[0], 5, 4),
        "Frame unavailable · unreadable"
    ]);

    // Playback stops there and shows nothing that comes after it.
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press(" ");
    browser.wait_for(named);
    assert_eq!(browser.run(SHOWN), damaged);
    assert_eq!(text(&mut browser, "counter"), "5 / 10");
    // The whole message can be read, and the images make room for it.
    for width in [1000, 850] {
        browser.resize(width, 800);
        let is_cut = "(() => { const line = document.querySelector('#status');
           const [box, below] = [line, document.querySelector('main')].map(e => e.getBoundingClientRect());
           return line.scrollWidth > line.clientWidth || box.top < 0 || box.bottom > below.top; })()";
        assert_eq!(browser.run(is_cut), false, "{width}");
    }
    browser.click("#adjust");
    browser.click("#edges");
    browser.click("#edges");
    browser.press("Escape");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 6 · trigger-relative 3");
    assert_eq!(browser.run(SHOWN), shown(5));
    browser.press("ArrowLeft");
    browser.wait_for(named);
    // From here playback goes on.
    browser.click(".view");
    browser.press(" ");
    status(&mut browser, "Paused · position 10 · trigger-relative 7");
}

/// The images look different by now, so the last one that could be shown is
/// loaded again. That must not cover the reason.
#[test]
#[ignore = "needs a Chromium"]
fn a_failure_stays_on_the_screen_if_an_adjustment_was_changed_just_before() {
    let recording = Recording::new(vec![Camera::new(1, 0..40)]);
    let directory = tempfile::tempdir().unwrap();
    let mut browser = Chromium::start();
    browser.prepare(
        "const load = window.fetch;
         window.fetch = async (url, options) => {
           if (!url.startsWith('/api/frame') || Number(new URLSearchParams(url.split('?')[1]).get('position')) < 20) {
             return load(url, options);
           }
           await new Promise(done => setTimeout(done, 200));
           if (!document.querySelector('#hdr').checked) document.querySelector('#hdr').click();
           return new Response('{\"error\": \"the file is gone\"}', {status: 422});
         };",
    );
    browser.open(&serve(write(directory.path(), &[recording])));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press(" ");
    let reason = "/^Cannot display position \\d+: the file is gone$/
                  .test(document.querySelector('#status').textContent)";
    browser.wait_for(reason);
    thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(
        browser.run(reason),
        true,
        "{}",
        text(&mut browser, "status")
    );
}

/// A file is copied again over the one that is listed.
#[test]
#[ignore = "needs a Chromium"]
fn a_replaced_recording_can_be_chosen_again_without_watching() {
    let recordings = [Recording::simple(0), Recording::simple(50)];
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), &recordings);
    let files = sources.files.clone();
    let mut browser = Chromium::start();
    browser.open(&serve(sources));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    // Nothing asks for the list any more after both are checked.
    browser.wait_for("!document.querySelector('#recordings').textContent.includes('checking')");
    let replace = |file: &Path, recording: &Recording| {
        let new = file.with_extension("new");
        recording.write(&new);
        std::fs::write(file.with_file_name("runtime.jsonl"), recording.log(&new)).unwrap();
        std::fs::rename(new, file).unwrap();
    };
    replace(&files[1], &Recording::simple(90));
    browser.click("#next-recording");
    let error = "document.querySelector('#collection-error').textContent";
    browser.wait_for(&format!("{error}.includes('has replaced this recording')"));
    browser.wait_for("!document.querySelector('#next-recording').disabled");
    thread::sleep(std::time::Duration::from_millis(100));
    browser.click("#next-recording");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let first = image(&recordings[0].cameras[0], 90, 0);
    assert_eq!(browser.run(SHOWN)[0], first);
    assert_eq!(browser.run(error), "");

    // Now the one that is open is overwritten, and every step says why.
    let content = std::fs::read(&files[0]).unwrap();
    std::fs::write(&files[1], content).unwrap();
    for _ in 0..3 {
        browser.press("ArrowRight");
        browser.wait_for(
            "/^Cannot display position \\d+: .*replaced/
             .test(document.querySelector('#status').textContent)",
        );
    }
    let open = "document.querySelector('#recordings').selectedOptions[0].text";
    browser.wait_for(&format!("{open} === 'Choose recording'"));
}

/// Takes a recording from the list.
fn choose(browser: &mut Chromium, name: &str) {
    browser.run(&format!(
        "(() => {{ const list = document.querySelector('#recordings');
           list.value = [...list.options].find(({{text}}) => text === '{name}').value;
           list.dispatchEvent(new Event('change')); }})()"
    ));
}

/// Runs a request as another window of the page does.
fn select_elsewhere(browser: &mut Chromium, name: &str) {
    browser.run(&format!(
        "fetch('/api/collection').then(answer => answer.json()).then(({{entries}}) => \
         fetch('/api/selection?id=' + entries.find(({{label}}) => label === '{name}').id,
           {{method: 'POST'}})).then(() => 0)"
    ));
}

/// The images, the camera and the position stay, for this window and the others.
#[cfg(unix)]
#[test]
#[ignore = "needs a Chromium"]
fn a_recording_with_a_new_name_goes_on_where_it_was() {
    let recordings = [Recording::simple(0), Recording::simple(50)];
    let directory = tempfile::tempdir().unwrap();
    let files = write(directory.path(), &recordings).files;
    let watched = |directory: &Path| Sources {
        directory: Some(Directory {
            path: directory.into(),
            recursive: true,
        }),
        watch: true,
        ..Sources::default()
    };
    let mut browser = Chromium::start();
    browser.open(&serve(watched(directory.path())));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.click("#large");
    browser.click("[aria-label='Select camera2']");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    browser.wait_for("!document.querySelector('#recordings').textContent.includes('checking')");
    select_elsewhere(&mut browser, "clip-1.h5");

    // The log of the session is not there yet.
    let moved = directory.path().join("moved");
    std::fs::create_dir(&moved).unwrap();
    std::fs::rename(&files[0], moved.join("renamed.h5")).unwrap();
    browser.wait_for("document.title === 'renamed.h5 · Player'");
    let second = image(&recordings[0].cameras[1], 0, 1);
    assert_eq!(browser.run(SHOWN)[1], second);
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    assert_eq!(text(&mut browser, "alignment"), "Timestamp estimate");
    let selected = "document.querySelector('[data-selected]').ariaLabel";
    assert_eq!(browser.run(selected), "camera2");
    let elsewhere =
        "fetch('/api/recording').then(answer => answer.json()).then(({label}) => label)";
    assert_eq!(browser.run(elsewhere), "clip-1.h5");
}

/// Another file gets the old name, so the old list would point to it.
#[cfg(unix)]
#[test]
#[ignore = "needs a Chromium"]
fn a_list_that_arrives_late_does_not_bring_an_old_name_back() {
    let directory = tempfile::tempdir().unwrap();
    let files = write(directory.path(), &[Recording::simple(0)]).files;
    let mut browser = Chromium::start();
    with_answers(
        &mut browser,
        "async (url, load) => {
           const answer = await load();
           if (url.startsWith('/api/collection') && window.holds) {
             window.holds = false;
             await new Promise(go => { window.go = go; });
           }
           return answer;
         }",
    );
    browser.open(&serve(Sources {
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: true,
        }),
        watch: true,
        ..Sources::default()
    }));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.run("window.holds = true");
    browser.wait_for("Boolean(window.go)");
    std::fs::rename(&files[0], files[0].with_file_name("renamed.h5")).unwrap();
    let names = "JSON.stringify([document.title, document.querySelector('#file').textContent,
      document.querySelector('#recordings').selectedOptions[0].text])";
    let renamed = json!(["renamed.h5 · Player", "renamed.h5", "renamed.h5"]).to_string();
    browser.wait_for(&format!(
        "(() => {{ document.dispatchEvent(new Event('visibilitychange'));
           return new Promise(done => setTimeout(done, 200)); }})().then(() => {names} === {renamed:?})"
    ));
    browser.run("window.go()");
    for _ in 0..10 {
        assert_eq!(browser.run(names), renamed);
        thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The positions that the page knows mean other images then.
#[test]
#[ignore = "needs a Chromium"]
fn a_recording_that_another_log_aligns_differently_is_loaded_again() {
    let mut other = Camera::new(3, 0..10);
    other.height = 3;
    for frame in &mut other.frames {
        frame.late_ns = 200_000;
    }
    let cameras = vec![Camera::new(1, 1..11), Camera::new(2, 1..11), other];
    let recordings = [
        Recording::new(cameras),
        Recording::simple(1),
        Recording::simple(2),
    ];
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), &recordings);
    let log_path = sources.files[0].with_file_name("runtime.jsonl");
    let mut browser = Chromium::start();
    browser.open(&serve(sources));
    browser.press("ArrowRight");
    browser.wait_for("document.querySelector('#counter').textContent === '2 / 11'");
    let first = image(&recordings[0].cameras[0], 0, 0);
    assert_eq!(browser.run(SHOWN)[0], first);

    let log = std::fs::read_to_string(&log_path).unwrap();
    let time = log.rfind("\"sensor_readout_time_us\":2000.0").unwrap();
    let changed = log[..time].to_owned() + &log[time..].replacen("2000.0", "1999.0", 1);
    std::fs::write(&log_path, changed).unwrap();
    for name in ["clip-1.h5", "clip-2.h5"] {
        select_elsewhere(&mut browser, name);
    }
    browser.press("ArrowRight");
    browser.wait_for(
        "/^Cannot display position 3: .* belong together differently/
         .test(document.querySelector('#status').textContent)",
    );
    assert_eq!(browser.run(SHOWN)[0], first);
    let open = "document.querySelector('#recordings').selectedOptions[0].text";
    browser.wait_for(&format!("{open} === 'Choose recording'"));

    choose(&mut browser, "clip-0.h5");
    browser.wait_for("document.querySelector('#counter').textContent === '1 / 10'");
    assert_eq!(browser.run(SHOWN)[0], first);
}

/// Nothing but its content tells that it is another recording.
#[cfg(unix)]
#[test]
#[ignore = "needs a Chromium"]
fn a_recording_that_was_overwritten_is_not_followed() {
    let recordings = [Recording::simple(0), Recording::simple(50)];
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), &recordings[..1]);
    let file = sources.files[0].clone();
    let mut browser = Chromium::start();
    browser.open(&serve(Sources {
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: true,
        }),
        watch: true,
        ..Sources::default()
    }));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");

    let other = file.with_extension("xx");
    recordings[1].write(&other);
    let log = recordings[1].log(&other);
    let content = std::fs::read(&other).unwrap();
    let before = std::fs::metadata(&file).unwrap();
    assert_eq!(content.len() as u64, before.len());
    std::fs::write(&file, content).unwrap();
    std::fs::write(file.with_file_name("runtime.jsonl"), log).unwrap();
    let writer = std::fs::File::options().write(true).open(&file).unwrap();
    writer.set_modified(before.modified().unwrap()).unwrap();
    thread::sleep(std::time::Duration::from_millis(2500));
    let old = image(&recordings[0].cameras[0], 0, 1);
    assert_eq!(browser.run(SHOWN)[0], old);

    browser.press("ArrowRight");
    browser.wait_for(
        "/^Cannot display position 3: another file has replaced this recording/
         .test(document.querySelector('#status').textContent)",
    );
    let open = "document.querySelector('#recordings').selectedOptions[0].text";
    browser.wait_for(&format!("{open} === 'Choose recording'"));
    thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(browser.run(SHOWN)[0], old);
    assert_eq!(browser.run(&format!("{open} === 'Choose recording'")), true);
}

/// Two other recordings are opened, so the viewer has to open the first one again.
#[cfg(unix)]
#[test]
#[ignore = "needs a Chromium"]
fn the_position_outlasts_a_file_that_cannot_be_reached_for_a_while() {
    let recordings = [0, 50, 100].map(Recording::simple);
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), &recordings);
    let file = sources.files[0].clone();
    let mut browser = Chromium::start();
    browser.open(&serve(sources));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let away = file.with_extension("away");
    std::fs::rename(&file, &away).unwrap();
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    for name in ["clip-1.h5", "clip-2.h5"] {
        select_elsewhere(&mut browser, name);
    }
    browser.press("ArrowRight");
    let problem = "Cannot display position 4: \
                   the file of this recording was deleted, moved or renamed";
    status(&mut browser, problem);
    std::fs::rename(&away, &file).unwrap();
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 5 · trigger-relative 2");
    let expected = image(&recordings[0].cameras[0], 0, 4);
    assert_eq!(browser.run(SHOWN)[0], expected);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_single_image_is_not_played() {
    let mut recording = Recording::new(vec![Camera::new(1, 0..1)]);
    recording.pre = 0;
    let (_directory, mut browser) = open(&[recording]);
    status(&mut browser, "Paused · position 1 · trigger-relative 0");
    browser.press(" ");
    browser.run("new Promise(requestAnimationFrame).then(() => 0)");
    status(&mut browser, "Paused · position 1 · trigger-relative 0");
}

#[test]
#[ignore = "needs a Chromium"]
fn the_timeline_accepts_clicks_and_drags_on_the_trigger_mark() {
    // The trigger is in the middle, exactly where click() presses the range.
    let camera = Camera::new(1, 0..5);
    let (_directory, mut browser) = open(&[Recording::new(vec![camera.clone()])]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.resize(1280, 720);
    let track = browser.run(
        "(() => {
           const mark = document.querySelector('#trigger');
           const box = mark.getBoundingClientRect();
           const x = box.x + box.width / 2, y = box.y + box.height / 2;
           const range = document.querySelector('#timeline').getBoundingClientRect();
           return [x, y, range.width, document.elementFromPoint(x, y).id, mark.ariaLabel];
         })()",
    );
    let x = track[0].as_f64().unwrap();
    let y = track[1].as_f64().unwrap();
    let width = track[2].as_f64().unwrap();
    assert_eq!(track[3], "timeline");
    assert_eq!(track[4], "Trigger frame: position 3");
    assert!(width >= 640.0, "{width}");
    browser.click("#timeline");
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    assert_eq!(browser.run(SHOWN), json!([image(&camera, 0, 2)]));
    browser.drag([x, y], [x + width / 2.0 - 4.0, y]);
    status(&mut browser, "Paused · position 5 · trigger-relative 2");
    assert_eq!(browser.run(SHOWN), json!([image(&camera, 0, 4)]));
}

/// Only the newest of many wishes has to be fulfilled, and the last one is.
#[test]
#[ignore = "needs a Chromium"]
fn the_handle_stays_where_it_is_held_while_the_images_follow() {
    let recording = Recording::new(vec![Camera::new(1, 0..40)]);
    let (_directory, mut browser) = open(&[recording]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let handles = browser.run(
        "(async () => {
           const [handle, seen] = [document.querySelector('#timeline'), []];
           for (let position = 1; position < 40; position++) {
             handle.value = position;
             handle.dispatchEvent(new Event('input'));
             await new Promise(requestAnimationFrame);
             seen.push(handle.valueAsNumber);
           }
           return seen;
         })()",
    );
    assert_eq!(handles, json!((1..40).collect::<Vec<_>>()));
    status(&mut browser, "Paused · position 40 · trigger-relative 37");
}

/// One camera is slower than the other, and the answers come in any order.
#[test]
#[ignore = "needs a Chromium"]
fn playback_never_mixes_two_positions_and_never_goes_back() {
    let recording = Recording::new(vec![Camera::new(1, 0..60), Camera::new(2, 0..60)]);
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), std::slice::from_ref(&recording));
    let mut browser = Chromium::start();
    browser.prepare(
        "let count = 0, busy = 5;
         const [decode, load] = [window.createImageBitmap, window.fetch];
         const wait = time => new Promise(done => setTimeout(done, time));
         window.createImageBitmap = async (...all) => {
           const time = count++ % 2 ? 150 - count % 5 * 30 : 0;
           await wait(time);
           return decode(...all);
         };
         window.fetch = async (url, options) => {
           if (url.startsWith('/api/frame') && busy-- > 0) {
             return new Response('{\"error\": \"busy\"}', {status: 503});
           }
           return load(url, options);
         };",
    );
    browser.prepare(NOTE_EVERYTHING);
    browser.open(&serve(sources));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press(" ");
    status(&mut browser, "Paused · position 60 · trigger-relative 57");

    let mut last = 0;
    let mut seen = 0;
    for (counter, samples) in notes(&mut browser) {
        let Some((position, _)) = counter.split_once(" / ") else {
            continue;
        };
        let position: usize = position.parse().unwrap();
        assert!(position >= last, "{position} after {last}");
        assert_eq!(samples, first_samples(&recording, position - 1));
        (last, seen) = (position, seen + 1);
    }
    assert!(seen > 5, "{seen} positions");
    browser.press(" ");
    browser.wait_for("document.querySelector('#status').textContent.startsWith('Playing')");
    browser.press(" ");
    browser.wait_for("document.querySelector('#status').textContent.startsWith('Paused')");
}

#[test]
#[ignore = "needs a Chromium"]
fn nothing_of_the_recording_before_is_shown_after_another_was_chosen() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let directory = tempfile::tempdir().unwrap();
    let url = serve(write(directory.path(), &recordings));
    let mut browser = Chromium::start();
    browser.prepare(
        "const load = window.fetch;
         window.fetch = async (url, options) => {
           const answer = await load(url, options);
           const isSlow = url.startsWith('/api/frame') && url.includes('position=3');
           if (isSlow) await new Promise(done => setTimeout(done, 300));
           return answer;
         };",
    );
    browser.prepare(NOTE_EVERYTHING);
    browser.open(&url);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    assert_eq!(browser.run("document.title"), "clip-0.h5 · Player");
    for _ in 0..3 {
        browser.press("ArrowRight");
    }
    browser.click("#next-recording");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    thread::sleep(std::time::Duration::from_millis(600));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let late = json!(first_samples(&recordings[0], 3));
    let notes = notes(&mut browser);
    assert!(notes.iter().all(|(_, samples)| json!(samples) != late));
    assert_eq!(notes.last().unwrap().1, first_samples(&recordings[1], 0));

    // The page goes on with its recording, also if another tab chose another.
    browser.run(
        "fetch('/api/collection').then(answer => answer.json()).then(list => \
         fetch('/api/selection?id=' + list.entries[0].id, {method: 'POST'})).then(() => 0)",
    );
    browser.reload();
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    browser.run("history.replaceState(null, '')");
    browser.reload();
    browser.wait_for("document.title === 'clip-0.h5 · Player'");
}

#[test]
#[ignore = "needs a Chromium"]
fn keys_work_unless_something_else_needs_them() {
    let recording = Recording::new(vec![Camera::new(1, 0..40)]);
    let (_directory, mut browser) = open(&[recording]);
    let at = |browser: &mut Chromium, position: i32| {
        let relative = position - 3;
        let text = format!("Paused · position {position} · trigger-relative {relative}");
        status(browser, &text);
    };
    at(&mut browser, 1);
    assert_eq!(text(&mut browser, "alignment"), "Recorded positions");
    browser.press_with("ArrowRight", true);
    at(&mut browser, 11);
    browser.press("ArrowLeft");
    at(&mut browser, 10);
    browser.click("[data-step='1']");
    browser.press("ArrowRight");
    at(&mut browser, 12);
    browser.press_with("ArrowLeft", true);
    browser.press_with("ArrowLeft", true);
    at(&mut browser, 1);

    // A number is typed here, and the arrows move the cursor.
    browser.click("#fps");
    browser.press("ArrowRight");
    browser.press(" ");
    assert_eq!(browser.run("document.activeElement.id"), "fps");
    at(&mut browser, 1);
    // Here the space bar only presses the button.
    browser.click("#adjust");
    browser.press(" ");
    assert_eq!(
        browser.run("document.querySelector('#adjustments').hidden"),
        true
    );
    at(&mut browser, 1);
    browser.press(" ");
    assert_eq!(
        browser.run("document.querySelector('#adjustments').hidden"),
        false
    );
    browser.press("Escape");
    assert_eq!(
        browser.run("document.querySelector('#adjustments').hidden"),
        true
    );
    // A camera is chosen already, so there the space bar plays.
    browser.click(".view");
    browser.press(" ");
    status(&mut browser, "Paused · position 40 · trigger-relative 37");
}

#[test]
#[ignore = "needs a Chromium"]
fn an_adjustment_shows_the_same_position_in_another_way() {
    let recording = Recording::new(vec![Camera::new(1, 0..6)]);
    let camera = &recording.cameras[0];
    let (_directory, mut browser) = open(std::slice::from_ref(&recording));
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let samples = format!("JSON.stringify(({SHOWN})[0].samples)");
    let plain = json!(camera.samples(0, 1)).to_string();
    assert_eq!(browser.run(&samples), plain);
    browser.click("#adjust");
    browser.click("#hdr");
    browser.wait_for(&format!("{samples} !== '{plain}'"));
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    browser.click("#hdr");
    browser.wait_for(&format!("{samples} === '{plain}'"));
}

#[test]
#[ignore = "needs a Chromium"]
fn peaking_keeps_native_detail_in_fit_and_comparison_is_temporary() {
    // A width eight above a multiple of 256 gives a vertical step of eight
    // at the first pixel. Fit normally fetches a reduced image.
    let mut camera = Camera::new(1, 0..4);
    (camera.width, camera.height) = (2568, 64);
    let (_directory, mut browser) = open(&[Recording::new(vec![camera])]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let width = "document.querySelector('.card canvas').width";
    browser.wait_for(&format!("{width} < 2568"));
    browser.click("#adjust");
    browser.run(
        "for (const [id, value] of [['edgeColor','cyan'], ['edgeMode','only']]) {
        const field = document.getElementById(id);
        field.value = value;
        field.dispatchEvent(new Event('input', {bubbles:true}));
    }",
    );
    let sample = "document.querySelector('.card canvas').getContext('2d')
                   .getImageData(0, 0, 1, 1).data.join()";
    let marked = format!("{width} === 2568 && {sample} === '0,255,255,255'");
    browser.wait_for(&marked);
    for release in [
        "document.body.dispatchEvent(new KeyboardEvent('keyup', {key:'p', bubbles:true}))",
        "window.dispatchEvent(new Event('blur'))",
    ] {
        browser.run(
            "document.body.dispatchEvent(new KeyboardEvent('keydown', {key:'p', bubbles:true}))",
        );
        browser.wait_for(&format!(
            "{width} === 2568 && {sample} === '101,101,101,255'"
        ));
        assert_eq!(
            browser.run("document.querySelector('#edges').checked"),
            true
        );
        browser.run(release);
        browser.wait_for(&marked);
    }
    browser.click("#edges");
    browser.wait_for(&format!("{width} < 2568"));
    browser.click("#edges");
    browser.wait_for(&marked);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
}

#[test]
#[ignore = "needs a Chromium"]
fn native_pixels_are_not_scaled_and_each_camera_keeps_its_place() {
    let mut cameras = vec![Camera::new(1, 0..4), Camera::new(2, 0..4)];
    for camera in &mut cameras {
        (camera.width, camera.height) = (2400, 1500);
    }
    let (_directory, mut browser) = open(&[Recording::new(cameras)]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    // The images are much smaller than what the camera delivers.
    assert_eq!(browser.run(SHOWN)[0]["width"], 600);
    browser.click("#large");
    browser.click("#native");
    browser.wait_for("document.querySelector('canvas').width === 2400");
    let view = |place: &str| format!("document.querySelector('[data-selected] .view').{place}");
    let width = "document.querySelector('canvas').getBoundingClientRect().width";
    assert_eq!(browser.run(width), 2400);
    let other = "document.querySelectorAll('canvas')[1].width";
    assert_eq!(browser.run(other), 600);
    let left = browser.run(&view("scrollLeft")).as_f64().unwrap();
    browser.drag([700.0, 400.0], [600.0, 370.0]);
    browser.wait_for(&format!("{} === {}", view("scrollLeft"), left + 100.0));

    browser.click("[aria-label='Select camera2']");
    let selected = "document.querySelector('[data-selected]').ariaLabel === 'camera2'";
    browser.wait_for(selected);
    assert_eq!(browser.run(&view("scrollLeft")), left);
    browser.click("[aria-label='Select camera1']");
    assert_eq!(browser.run(&view("scrollLeft")), left + 100.0);
    // The page is zoomed.
    browser.resize_scaled(960, 640, 1.25);
    browser.wait_for(&format!("{width} === 1920"));
    browser.click("#fit");
    assert_eq!(browser.run(&view("scrollLeft")), 0);
}

/// The details take space from the image as long as they are open.
#[test]
#[ignore = "needs a Chromium"]
fn an_image_gets_its_detail_back_when_the_details_are_closed() {
    let mut camera = Camera::new(1, 0..4);
    (camera.width, camera.height) = (2000, 1000);
    let (_directory, mut browser) = open(&[Recording::new(vec![camera])]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    // Just high enough for every pixel of the image at half its size.
    let height = browser.run("document.querySelector('.view').clientHeight");
    browser.resize(1200, 800 + 510 - height.as_u64().unwrap() as u32);
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let width = "document.querySelector('canvas').width";
    assert_eq!(browser.run(width), 2000);
    browser.click("summary");
    browser.press("ArrowRight");
    browser.wait_for(&format!("{width} === 1000"));
    browser.click("summary");
    browser.wait_for(&format!("{width} === 2000"));
}

#[test]
#[ignore = "needs a Chromium"]
fn measured_rates_are_shown_if_the_file_has_them() {
    let mut cameras = vec![Camera::new(1, 0..4), Camera::new(2, 0..4)];
    cameras[0].rates_hz = Some([199.987_654, 198.25, 197.5]);
    cameras[0].drift_ppm = 320.0;
    let (_directory, mut browser) = open(&[Recording::new(cameras)]);
    let details = "[...document.querySelectorAll('details')].map(e => e.lastChild.textContent)";
    let details = browser.run(details);
    let [first, second] = [0, 1].map(|camera| details[camera].as_str().unwrap());
    for expected in [
        "Observed 199.99 Hz",
        "Receive 198.25 Hz",
        "Segment 197.5 Hz",
        "Clock sdk-dma-transfer",
        "Sustained drift 320 ppm",
    ] {
        assert!(first.contains(expected), "{expected}: {first}");
    }
    assert!(second.contains("Clock sdk-dma-transfer"), "{second}");
    for unknown in ["Observed 1", "Receive", "Segment", "Sustained"] {
        assert!(!second.contains(unknown), "{unknown}: {second}");
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn the_first_recording_that_is_finished_opens_by_itself() {
    let directory = tempfile::tempdir().unwrap();
    let url = serve(Sources {
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: false,
        }),
        watch: true,
        ..Sources::default()
    });
    let mut browser = Chromium::start();
    browser.open(&url);
    status(&mut browser, "Waiting for completed recordings");
    let watching = text(&mut browser, "watch-status");
    assert_eq!(watching, "Watching for completed recordings");
    let hidden = directory.path().join("clip.part");
    let recording = Recording::simple(0);
    recording.write(&hidden);
    let path = directory.path().join("clip.h5");
    std::fs::write(path.with_file_name("runtime.jsonl"), recording.log(&hidden)).unwrap();
    std::fs::rename(&hidden, &path).unwrap();
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
}

#[test]
#[ignore = "needs a Chromium"]
fn waiting_for_the_first_recording_survives_a_viewer_restart() {
    let directory = tempfile::tempdir().unwrap();
    let sources = Sources {
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: false,
        }),
        watch: true,
        ..Sources::default()
    };
    let current = Arc::new(RwLock::new(viewer(sources.clone())));
    let mut browser = Chromium::start();
    browser.open(&serve_current(&current));
    status(&mut browser, "Waiting for completed recordings");
    *current.write().unwrap() = viewer(sources.clone());
    let path = directory.path().join("clip.h5");
    let recording = Recording::simple(4);
    std::fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    recording.write(&path);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    assert_eq!(text(&mut browser, "collection-error"), "");
    assert_eq!(browser.run(SHOWN)[0], image(&recording.cameras[0], 4, 0));

    // Now the tab belongs to this recording, like a tab that started with one.
    *current.write().unwrap() = viewer(sources);
    browser.wait_for(
        "document.querySelector('#collection-error').textContent.includes('was started again')",
    );
    assert_eq!(
        browser.run("document.querySelector('#recordings').value"),
        ""
    );
}

/// Every session numbers its recordings from one.
#[test]
#[ignore = "needs a Chromium"]
fn recordings_with_the_same_name_are_told_apart_by_their_directory() {
    let directory = tempfile::tempdir().unwrap();
    let write = |session: &str| {
        let session = directory.path().join(session);
        std::fs::create_dir(&session).unwrap();
        let path = session.join("clip-000001.h5");
        let unfinished = path.with_extension("part");
        Recording::simple(0).write(&unfinished);
        std::fs::rename(unfinished, path).unwrap();
    };
    write("session-a");
    let url = serve(Sources {
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: true,
        }),
        watch: true,
        ..Sources::default()
    });
    let mut browser = Chromium::start();
    browser.open(&url);
    let names = "JSON.stringify([document.title, document.querySelector('#file').textContent,
      ...[...document.querySelector('#recordings').options].map(option => option.text)])";
    let expect = |browser: &mut Chromium, names_now: [&str; 3]| {
        let [title, file, others] = names_now;
        let expected = [vec![title, file], others.split(' ').collect()].concat();
        let expected = json!(expected).to_string();
        browser.wait_for(&format!("{names} === {expected:?}"));
    };
    let alone = "clip-000001.h5";
    expect(&mut browser, ["clip-000001.h5 · Player", alone, alone]);

    // The one that is open gets its longer name when the other one appears.
    write("session-b");
    let [a, b] = ["session-a/clip-000001.h5", "session-b/clip-000001.h5"];
    let both = format!("{a} {b}");
    expect(&mut browser, [&format!("{a} · Player"), a, &both]);
    browser.click("#next-recording");
    expect(&mut browser, [&format!("{b} · Player"), b, &both]);
    browser.reload();
    expect(&mut browser, [&format!("{b} · Player"), b, &both]);
}

#[test]
#[ignore = "needs a Chromium"]
fn another_recording_can_be_chosen_during_playback() {
    let cameras = || vec![Camera::new(1, 0..60), Camera::new(2, 0..60)];
    let recordings = [Recording::new(cameras()), Recording::new(cameras())];
    let directory = tempfile::tempdir().unwrap();
    let url = serve(write(directory.path(), &recordings));
    let mut browser = Chromium::start();
    browser.open(&url);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press(" ");
    browser.wait_for("document.querySelector('#status').textContent.startsWith('Playing')");
    browser.click("#next-recording");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    // An error of the page fails the test.
    browser.run("new Promise(requestAnimationFrame).then(() => 0)");
}

#[test]
#[ignore = "needs a Chromium"]
fn an_adjustment_during_a_change_of_the_order_is_applied() {
    let recording = Recording::simple(5);
    let directory = tempfile::tempdir().unwrap();
    let url = serve(write(directory.path(), std::slice::from_ref(&recording)));
    let mut browser = Chromium::start();
    browser.prepare(
        "const load = window.fetch;
         window.fetch = async (url, options) => {
           const answer = await load(url, options);
           if (url.includes('alignment=recorded')) await new Promise(go => { window.go = go; });
           return answer;
         };",
    );
    browser.open(&url);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let samples = format!("JSON.stringify(({SHOWN})[0].samples)");
    let plain = browser.run(&samples);
    browser.click("#about");
    browser.click("#align");
    browser.wait_for("Boolean(window.go)");
    browser.run("(() => { window.before = window.go; return 0; })()");
    browser.click("#adjust");
    browser.click("#hdr");
    browser.wait_for("window.go !== window.before");
    browser.run("(() => { window.before(); window.go(); return 0; })()");
    browser.wait_for("document.querySelector('#alignment').textContent.endsWith('diagnostic')");
    browser.wait_for(&format!("{samples} !== {:?}", plain.as_str().unwrap()));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
}

#[test]
#[ignore = "needs a Chromium"]
fn a_gap_does_not_move_the_view_of_native_pixels() {
    let mut cameras = vec![Camera::new(1, (0..8).chain(9..18)), Camera::new(2, 0..17)];
    for camera in &mut cameras {
        (camera.width, camera.height) = (2400, 1500);
    }
    let (_directory, mut browser) = open(&[Recording::new(cameras)]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.click("#native");
    browser.wait_for("document.querySelector('canvas').width === 2400");
    browser.drag([400.0, 300.0], [340.0, 270.0]);
    let place = "(() => { const view = document.querySelector('[data-selected] .view');
      return [view.scrollLeft, view.scrollTop]; })()";
    let before = browser.run(place);
    assert_ne!(before, json!([0, 0]));
    for _ in 0..8 {
        browser.press("ArrowRight");
    }
    status(&mut browser, "Paused · position 9 · trigger-relative 6");
    let gap = "document.querySelector('.gap').textContent";
    let expected = "Frame unavailable · no frame at this timestamp";
    assert_eq!(browser.run(gap), expected);
    browser.run("new Promise(requestAnimationFrame).then(() => 0)");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 10 · trigger-relative 7");
    browser.run("new Promise(requestAnimationFrame).then(() => 0)");
    assert_eq!(browser.run(place), before);
}

/// Both cameras skipped a pulse right after the trigger. So few images before it
/// prove nothing.
#[test]
#[ignore = "needs a Chromium"]
fn an_unknown_trigger_is_not_given_a_number() {
    let camera = |slot| Camera::new(slot, (0..3).chain(4..16));
    let (_directory, mut browser) = open(&[Recording::new(vec![camera(1), camera(2)])]);
    status(
        &mut browser,
        "Paused · position 1 · trigger-relative unknown",
    );
    let is_marked = "!document.querySelector('#trigger').hidden";
    assert_eq!(browser.run(is_marked), false);
    browser.press("ArrowRight");
    status(
        &mut browser,
        "Paused · position 2 · trigger-relative unknown",
    );
    browser.click("#about");
    let explanation = text(&mut browser, "alignment-text");
    assert!(explanation.contains("exactly one period"), "{explanation}");
    // There is nothing better than the same position.
    browser.click("#align");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    assert_eq!(browser.run(is_marked), true);
}

/// The page works without a network, and at any size.
#[test]
#[ignore = "needs a Chromium"]
fn nothing_comes_from_elsewhere_and_nothing_is_out_of_reach() {
    let (_directory, mut browser) = open(&[Recording::simple(0)]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let elsewhere = "performance.getEntriesByType('resource')\
                     .filter(entry => !entry.name.startsWith(location.origin)).length";
    assert_eq!(browser.run(elsewhere), 0);
    for (width, height) in [(1440, 900), (800, 600), (430, 900)] {
        browser.resize(width, height);
        for layout in ["#grid", "#large"] {
            browser.click(layout);
            let overflow = "document.documentElement.scrollWidth - innerWidth";
            assert_eq!(browser.run(overflow), 0, "{width}");
            let hidden = "[...document.querySelectorAll('button, select, #timeline')]\
                 .filter(element => element.offsetParent && !element.closest('#rail'))\
                 .map(element => [element.id, element.getBoundingClientRect()])\
                 .filter(([, box]) => box.left < 0 || box.right > innerWidth\
                   || box.top < 0 || box.bottom > innerHeight).map(([id]) => id)";
            assert_eq!(browser.run(hidden), json!([]), "{width} {layout}");
        }
    }
}

/// Copying a session can bring the recording first and the log later.
#[test]
#[ignore = "needs a Chromium"]
fn a_log_that_arrives_later_can_be_used_without_a_reload() {
    let recording = Recording::simple(0);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let url = serve(Sources {
        files: vec![path.clone()],
        ..Sources::default()
    });
    let mut browser = Chromium::start();
    browser.open(&url);
    status(&mut browser, "Nothing is shown");
    std::fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    browser.click("#try-again");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    assert_eq!(text(&mut browser, "alignment"), "Timestamp estimate");
}

/// The images stay where they are until there is something better.
#[test]
#[ignore = "needs a Chromium"]
fn a_log_that_arrives_later_can_be_used_in_the_recorded_order() {
    let recording = Recording::simple(0);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let mut browser = Chromium::start();
    browser.open(&serve(Sources {
        files: vec![path.clone()],
        ..Sources::default()
    }));
    status(&mut browser, "Nothing is shown");
    browser.click("#show-recorded");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    browser.click("#about");
    browser.click("#align-again");
    browser.wait_for(
        "document.querySelector('#status').textContent.startsWith('Timestamp alignment unavailable')",
    );
    let expected = json!([0, 1].map(|camera| image(&recording.cameras[camera], 0, 1)));
    assert_eq!(browser.run(SHOWN), expected);

    std::fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    browser.click("#align-again");
    browser.wait_for("document.querySelector('#alignment').textContent === 'Timestamp estimate'");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let is_hidden = "document.querySelector('#align-again').hidden";
    assert_eq!(browser.run(is_hidden), true);
}

#[test]
#[ignore = "needs a Chromium"]
fn the_reason_alignment_failed_stays_visible_as_playback_continues() {
    let recording = Recording::simple(0);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let mut browser = Chromium::start();
    with_answers(
        &mut browser,
        "(() => {
        const gate = new Promise(done => { window.resumeFrames = done; });
        return async (url, load) => {
          if (/position=[1-9]/.test(url)) await gate;
          return load();
        };
      })()",
    );
    browser.open(&serve(Sources {
        files: vec![path.clone()],
        ..Sources::default()
    }));
    browser.click("#show-recorded");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.click("#about");
    browser.click("#play");
    browser.click("#align-again");
    browser.wait_for("!document.querySelector('#align-again').disabled");
    browser.run("window.resumeFrames()");
    status(&mut browser, "Paused · position 10 · trigger-relative 7");
    let reason = text(&mut browser, "alignment-error");
    assert!(reason.contains("runtime.jsonl"), "{reason}");
    assert_eq!(
        browser.run("document.querySelector('#alignment-error').checkVisibility()"),
        true
    );

    std::fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    browser.click("#align-again");
    browser.wait_for("document.querySelector('#alignment').textContent === 'Timestamp estimate'");
    assert_eq!(text(&mut browser, "alignment-error"), "");
}

/// Somebody looks at the tab again before it knows its recording.
#[test]
#[ignore = "needs a Chromium"]
fn a_restored_tab_keeps_its_recording() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let directory = tempfile::tempdir().unwrap();
    let url = serve(write(directory.path(), &recordings));
    let mut browser = Chromium::start();
    browser.prepare(
        "const load = window.fetch;
         window.asked = [];
         window.fetch = async (url, options) => {
           window.asked.push(url);
           if (url.startsWith('/api/recording')) {
             document.dispatchEvent(new Event('visibilitychange'));
             await new Promise(done => setTimeout(done, 300));
           }
           return load(url, options);
         };",
    );
    browser.open(&url);
    browser.click("#next-recording");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    browser.reload();
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let selections = "window.asked.filter(url => url.startsWith('/api/selection')).length";
    assert_eq!(browser.run(selections), 0);
}

// Keep one decoded bitmap alive across cancellation.
const HOLD_DECODE: &str = "(() => {
    const decode = window.createImageBitmap;
    window.createImageBitmap = async (...args) => {
        window.createImageBitmap = decode;
        const bitmap = await decode(...args);
        window.held = bitmap;
        return new Promise(done => { window.finishDecode = () => done(bitmap); });
    };
})()";

fn return_from_history(browser: &mut Chromium) {
    browser.run(
        "dispatchEvent(new PageTransitionEvent('pagehide', {persisted: true}));
         dispatchEvent(new PageTransitionEvent('pageshow', {persisted: true}))",
    );
}

fn finish_after_return(browser: &mut Chromium) {
    browser.wait_for("!!window.finishDecode");
    return_from_history(browser);
    browser.run("window.finishDecode()");
    browser.wait_for("window.held.width === 0");
}

#[test]
#[ignore = "needs a Chromium"]
fn returning_from_history_keeps_the_last_displayed_position_paused() {
    let recording = Recording::simple(0);
    let (_directory, mut browser) = open(std::slice::from_ref(&recording));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    seek(&mut browser, &[2]);
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    let before = browser.run(SHOWN);
    // Playback loads positions concurrently. A later one can reach the
    // decoder first, so hold all of them until the page returns.
    browser.run(
        "(() => {
            const decode = window.createImageBitmap;
            let release;
            const gate = new Promise(done => { release = done; });
            window.createImageBitmap = async (...args) => {
                const bitmap = await decode(...args);
                window.held ??= bitmap;
                window.finishDecode ??= () => { window.createImageBitmap = decode; release(); };
                await gate;
                return bitmap;
            };
        })()",
    );
    browser.click("#play");
    status(&mut browser, "Playing · position 3 · trigger-relative 0");
    finish_after_return(&mut browser);
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    assert_eq!(browser.run(SHOWN), before);
    browser.click("[data-step='1']");
    status(&mut browser, "Paused · position 4 · trigger-relative 1");
    let expected = recording.cameras.iter().map(|camera| image(camera, 0, 3));
    assert_eq!(browser.run(SHOWN), Value::Array(expected.collect()));
}

#[test]
#[ignore = "needs a Chromium"]
fn returning_from_history_cancels_a_paused_seek() {
    let (_directory, mut browser) = open(&[Recording::simple(0)]);
    let paused = "Paused · position 1 · trigger-relative -2";
    status(&mut browser, paused);
    let before = browser.run(SHOWN);
    browser.run(HOLD_DECODE);
    seek(&mut browser, &[5]);
    finish_after_return(&mut browser);
    assert_eq!(text(&mut browser, "status"), paused);
    assert_eq!(browser.run(SHOWN), before);
    assert_eq!(
        browser.run("document.querySelector('#timeline').value"),
        "0"
    );
    browser.click("[data-step='1']");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
}

#[test]
#[ignore = "needs a Chromium"]
fn returning_from_history_cancels_alignment_but_keeps_new_adjustments() {
    let (_directory, mut browser) = open(&[Recording::simple(5)]);
    let paused = "Paused · position 1 · trigger-relative -2";
    status(&mut browser, paused);
    let plain = browser.run(SHOWN);
    browser.run(HOLD_DECODE);
    browser.run(
        "document.querySelector('#align').click();
         document.querySelector('#hdr').click()",
    );
    status(&mut browser, "Changing playback alignment…");
    finish_after_return(&mut browser);
    status(&mut browser, paused);
    assert_ne!(browser.run(SHOWN), plain);
    assert_eq!(text(&mut browser, "alignment"), "Timestamp estimate");
    assert_eq!(
        browser.run(
            "['#align', '#play', '#timeline'].every(id => !document.querySelector(id).disabled)
             && document.querySelector('#align').checked && document.querySelector('#hdr').checked"
        ),
        true
    );
    browser.run("document.querySelector('#align').click()");
    browser.wait_for("document.querySelector('#alignment').textContent.endsWith('diagnostic')");
}

#[test]
#[ignore = "needs a Chromium"]
fn returning_from_history_cancels_an_alignment_retry_before_it_gets_the_log() {
    let recording = Recording::new(vec![Camera::new(1, 0..10), Camera::new(2, 1..11)]);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let mut browser = Chromium::start();
    with_answers(
        &mut browser,
        "async (url, load) => {
            const answer = await load();
            if (url.startsWith('/api/recording?') && url.includes('recording_id') && !window.resumeRetry) {
                const value = await answer.json();
                answer.json = async () => {
                    await new Promise(done => { window.resumeRetry = done; });
                    return value;
                };
            }
            return answer;
        }",
    );
    browser.open(&serve(Sources {
        files: vec![path.clone()],
        ..Sources::default()
    }));
    browser.click("#show-recorded");
    let paused = "Paused · position 1 · trigger-relative -2";
    status(&mut browser, paused);
    let before = browser.run(SHOWN);
    std::fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    browser.click("#about");
    browser.click("#align-again");
    browser.wait_for("!!window.resumeRetry");
    return_from_history(&mut browser);
    assert_eq!(
        browser.run("document.querySelector('#align-again').disabled"),
        false
    );
    browser.run("window.resumeRetry(); new Promise(requestAnimationFrame)");
    assert_eq!(text(&mut browser, "status"), paused);
    assert_eq!(
        text(&mut browser, "alignment"),
        "Recorded positions · diagnostic"
    );
    assert_eq!(browser.run(SHOWN), before);

    browser.click("#align-again");
    browser.wait_for("document.querySelector('#alignment').textContent === 'Timestamp estimate'");
    status(&mut browser, paused);
    assert_ne!(browser.run(SHOWN), before);
}

#[test]
#[ignore = "needs a Chromium"]
fn returning_from_history_reloads_an_unfinished_first_frame_and_keeps_errors() {
    let change = "(url, load) => url.includes('position=1&') ? failure('not now') : load()";
    let (_directory, mut browser) = start(
        |browser| {
            with_answers(browser, change);
            browser.prepare(HOLD_DECODE);
        },
        &[Recording::simple(0)],
    );
    finish_after_return(&mut browser);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let frames = "window.asked.filter(url => url.startsWith('/api/frame')).length";
    assert_eq!(browser.run(frames), 2);

    seek(&mut browser, &[1]);
    let failed = "Cannot display position 2: not now";
    status(&mut browser, failed);
    return_from_history(&mut browser);
    assert_eq!(text(&mut browser, "status"), failed);
    assert_eq!(browser.run(frames), 3);
    browser.click("[data-step='1']");
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
}

/// Provide the same marker as the remote gateway before Player modules run.
fn remote(browser: &mut Chromium, role: &str) {
    browser.prepare(&format!(
        "document.addEventListener('readystatechange', () => {{
           document.documentElement.dataset.remote = {role:?};
         }}, {{once: true}});"
    ));
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_selection_is_local_to_each_tab_for_both_roles() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    for role in ["viewer", "operator"] {
        let (_directory, mut browser) = start(
            |browser| {
                remote(browser, role);
                with_answers(
                    browser,
                    "async (url, load) => {
                       if (window.drop && url.startsWith('/api/recording')) {
                         window.drop = false;
                         throw new TypeError('offline');
                       }
                       return load();
                     }",
                );
            },
            &recordings,
        );
        status(&mut browser, "Paused · position 1 · trigger-relative -2");
        browser.run("window.drop = true");
        browser.click("#next-recording");
        browser.wait_for("document.title === 'clip-1.h5 · Player'");
        assert_eq!(browser.run("window.drop"), false);
        browser.click("#previous-recording");
        browser.wait_for("document.title === 'clip-0.h5 · Player'");
        choose(&mut browser, "clip-1.h5");
        browser.wait_for("document.title === 'clip-1.h5 · Player'");
        assert_eq!(
            browser.run("window.asked.some(url => url.startsWith('/api/selection'))"),
            false
        );
        let default = "fetch('/api/recording').then(r => r.json()).then(r => r.label)";
        assert_eq!(browser.run(default), "clip-0.h5");
        browser.reload();
        browser.wait_for("document.title === 'clip-1.h5 · Player'");
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_explicit_choice_retires_a_pending_automatic_first_selection() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let directory = tempfile::tempdir().unwrap();
    let collection = Collection::open(write(directory.path(), &recordings)).unwrap();
    // Both publications are ready before the pause. A standalone collection
    // normally checks the second file only after the first list request.
    for entry in collection.overview().recordings {
        collection.clip(entry.id).unwrap();
    }
    let url = serve_current(&Arc::new(RwLock::new(Player::new(collection))));
    let mut browser = Chromium::start();
    remote(&mut browser, "viewer");
    with_answers(
        &mut browser,
        "async (url, load) => {
           if (url.startsWith('/api/recording')) {
             if (!url.includes('recording_id=')) return Response.json(null);
             if (!window.resumed) return new Response(null, {status: 503});
           }
           if (window.resumed && url.startsWith('/api/collection')) {
             const list = await (await load()).json();
             list.watch = true;
             return Response.json(list);
           }
           return load();
         }",
    );
    browser.prepare(
        "window.deadline = AbortSignal.timeout;
         AbortSignal.timeout = () => window.deadline(300);",
    );
    browser.open(&url);
    let available = "!document.querySelector('#recordings').disabled";
    browser.wait_for(&format!(
        "{available} && document.querySelector('#collection-error').textContent.includes('no answer')"
    ));
    choose(&mut browser, "clip-1.h5");
    browser.wait_for(available);
    let reads = "window.asked.filter(url => url.includes('recording_id='))";
    assert_eq!(browser.run(&format!("new Set({reads}).size")), 2);

    // See the refreshed collection after the writer resumes. Nothing opens
    // unless the reader chooses a recording again.
    browser.run(
        "window.asked = [];
         window.resumed = true;
         AbortSignal.timeout = window.deadline;
         document.dispatchEvent(new Event('visibilitychange'));",
    );
    browser.wait_for("document.querySelector('#watch-status').textContent.includes('Watching')");
    assert_eq!(browser.run(&format!("{reads}.length")), 0);
    assert_eq!(browser.run("document.title"), "Player");
    choose(&mut browser, "clip-1.h5");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_reads_resume_the_same_image_and_stop_on_a_changed_session() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let (_directory, mut browser) = start(
        |browser| {
            remote(browser, "viewer");
            with_answers(
                browser,
                "async (url, load) => {
                   if (url.includes('position=2&')) {
                     const count = window.asked.filter(u => u === url).length;
                     if (count === 1) return new Response(null, {status: 502});
                     if (count === 2) return {ok: true, arrayBuffer: async () => {
                       throw new TypeError('disconnected');
                     }};
                   }
                   if (window.offline && url.startsWith('/api/frame')) throw new TypeError('offline');
                   if (url.includes('position=4&')) {
                     return new Response(JSON.stringify({error: 'changed'}), {status: 410});
                   }
                   return load();
                 }",
            );
        },
        &recordings,
    );
    browser.click("#next-recording");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    seek(&mut browser, &[2]);
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    let attempts = "window.asked.filter(url => url.includes('position=2&'))";
    assert_eq!(browser.run(&format!("{attempts}.length")), 3);
    assert_eq!(browser.run(&format!("new Set({attempts}).size")), 1);
    let camera = &recordings[1].cameras[0];
    assert_eq!(browser.run(SHOWN)[0], image(camera, 120, 2));

    // Let the overall request deadline expire while offline, then reconnect.
    browser.run(
        "window.offline = true;
         window.deadline = AbortSignal.timeout;
         AbortSignal.timeout = () => window.deadline(200);",
    );
    seek(&mut browser, &[3]);
    status(
        &mut browser,
        "Cannot display position 4: no answer before the time limit",
    );
    browser.run(
        "AbortSignal.timeout = window.deadline;
         window.offline = false;
         dispatchEvent(new Event('online'));",
    );
    status(&mut browser, "Paused · position 4 · trigger-relative 1");
    assert_eq!(browser.run(SHOWN)[0], image(camera, 120, 3));

    seek(&mut browser, &[4]);
    status(&mut browser, "Cannot display position 5: changed");
    browser.run("dispatchEvent(new Event('online'))");
    seek(&mut browser, &[5]);
    status(&mut browser, "Paused · position 6 · trigger-relative 3");
    assert_eq!(
        browser.run("window.asked.filter(url => url.includes('position=4&')).length"),
        1
    );

    // A Wi-Fi interruption can end without an online event.
    browser.run("window.offline = true; AbortSignal.timeout = () => window.deadline(200)");
    seek(&mut browser, &[6]);
    status(
        &mut browser,
        "Cannot display position 7: no answer before the time limit",
    );
    browser.run("window.offline = false; AbortSignal.timeout = window.deadline");
    status(&mut browser, "Paused · position 7 · trigger-relative 4");
    assert_eq!(browser.run(SHOWN)[0], image(camera, 120, 6));
}

/// Changes what the page gets. `change(url, load)` returns the answer.
fn with_answers(browser: &mut Chromium, change: &str) {
    browser.prepare(&format!(
        "{{
           const load = window.fetch;
           const wait = time => new Promise(done => setTimeout(done, time));
           const failure = text => new Response(JSON.stringify({{error: text}}), {{status: 422}});
           const change = {change};
           window.asked = [];
           window.fetch = (url, options) => {{
             window.asked.push(url);
             return change(url, () => load(url, options));
           }};
         }}"
    ));
}

/// Changes the header of the images of one position, and nothing else of them.
fn with_header(browser: &mut Chromium, position: usize, change: &str) {
    with_answers(
        browser,
        &format!(
            "async (url, load) => {{
               const answer = await load();
               if (!url.startsWith('/api/frame') || !url.includes('position={position}&')) return answer;
               const old = await answer.arrayBuffer();
               const start = 4 + new DataView(old).getUint32(0);
               const header = JSON.parse(new TextDecoder().decode(new Uint8Array(old, 4, start - 4)));
               ({change})(header);
               const text = new TextEncoder().encode(JSON.stringify(header));
               const length = new Uint8Array(4);
               new DataView(length.buffer).setUint32(0, text.length);
               return new Response(new Blob([length, text, new Uint8Array(old, start)]));
             }}"
        ),
    );
}

fn start(
    change: impl FnOnce(&mut Chromium),
    recordings: &[Recording],
) -> (tempfile::TempDir, Chromium) {
    let directory = tempfile::tempdir().unwrap();
    let url = serve(write(directory.path(), recordings));
    let mut browser = Chromium::start();
    change(&mut browser);
    browser.open(&url);
    (directory, browser)
}

fn seek(browser: &mut Chromium, positions: &[usize]) {
    browser.run(&format!(
        "for (const position of {positions:?}) {{
           const handle = document.querySelector('#timeline');
           handle.value = position;
           handle.dispatchEvent(new Event('input'));
         }}"
    ));
}

/// Nothing else is opened in its place, because it would look like the same one.
#[test]
#[ignore = "needs a Chromium"]
fn a_tab_whose_recording_cannot_be_opened_opens_no_other() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let change = "async (url, load) => (
        url.startsWith('/api/recording?') && url.includes('recording_id')
          && sessionStorage.getItem('fails') ? failure('it is damaged') : load())";
    let (_directory, mut browser) = start(
        |browser| {
            with_answers(browser, change);
            browser.prepare(NOTE_EVERYTHING);
        },
        &recordings,
    );
    browser.click("#next-recording");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let kept = "JSON.stringify(history.state.recording)";
    let before = browser.run(kept);
    select_elsewhere(&mut browser, "clip-0.h5");

    browser.run("sessionStorage.setItem('fails', 'yes')");
    browser.reload();
    // The list is complete, and it is asked for again.
    browser.wait_for("document.querySelector('#recordings').options.length === 3");
    thread::sleep(std::time::Duration::from_millis(500));
    status(&mut browser, "Nothing is shown");
    let reason = text(&mut browser, "notice-text");
    assert!(reason.contains("it is damaged"), "{reason}");
    browser.click("#try-again");
    browser.wait_for("!document.querySelector('#try-again').disabled");
    status(&mut browser, "Nothing is shown");
    assert_eq!(browser.run("document.title"), "Player");
    assert_eq!(browser.run(kept), before);
    let is_shown = |(_, samples): &(String, Vec<Value>)| samples.iter().any(|s| !s.is_null());
    assert!(!notes(&mut browser).iter().any(is_shown));

    browser.run("sessionStorage.removeItem('fails')");
    browser.click("#try-again");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let selected = "document.querySelector('#recordings').selectedOptions[0].text";
    browser.wait_for(&format!("{selected} === 'clip-1.h5'"));

    // Somebody can choose another one as well.
    browser.run("sessionStorage.setItem('fails', 'yes')");
    browser.reload();
    status(&mut browser, "Nothing is shown");
    browser.wait_for("document.querySelector('#recordings').options.length === 3");
    choose(&mut browser, "clip-0.h5");
    browser.wait_for("document.title === 'clip-0.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");

    // The numbers of an earlier start of the viewer mean nothing to this one.
    browser.run("sessionStorage.removeItem('fails')");
    browser.run(
        "history.replaceState({recording: {...history.state.recording, collection_id: 'old'}}, '')",
    );
    browser.reload();
    status(&mut browser, "Nothing is shown");
    let reason = text(&mut browser, "notice-text");
    assert!(reason.contains("was started again"), "{reason}");
    browser.wait_for("document.querySelector('#recordings').options.length === 3");
    let selected = "document.querySelector('#recordings').selectedOptions[0].text";
    assert_eq!(browser.run(selected), "Choose recording");
}

/// It does not know then which recording was selected last.
#[test]
#[ignore = "needs a Chromium"]
fn a_new_tab_that_gets_no_answer_selects_nothing() {
    let change = "async (url, load) => (
        url.startsWith('/api/recording?') && sessionStorage.getItem('fails')
          ? failure('it is damaged') : load())";
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let (_directory, mut browser) = start(|browser| with_answers(browser, change), &recordings);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    select_elsewhere(&mut browser, "clip-1.h5");
    browser.run("sessionStorage.setItem('fails', 'yes')");
    browser.run("history.replaceState(null, '')");
    browser.reload();
    browser.wait_for("document.querySelector('#recordings').options.length === 3");
    thread::sleep(std::time::Duration::from_millis(500));
    status(&mut browser, "Cannot display recording: it is damaged");
    let selections = "window.asked.filter(url => url.startsWith('/api/selection')).length";
    assert_eq!(browser.run(selections), 0);
    browser.run("sessionStorage.removeItem('fails')");
    browser.reload();
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
}

/// The numbers of the recordings can mean other ones then.
#[test]
#[ignore = "needs a Chromium"]
fn an_open_tab_can_choose_again_after_the_viewer_was_restarted() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let directory = tempfile::tempdir().unwrap();
    let mut sources = write(directory.path(), &recordings);
    let current = Arc::new(RwLock::new(viewer(sources.clone())));
    let mut browser = Chromium::start();
    with_answers(&mut browser, "(url, load) => load()");
    browser.open(&serve_current(&current));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let images = |shade, recording: &Recording| {
        json!([0, 1].map(|camera| image(&recording.cameras[camera], shade, 0)))
    };

    sources.files.reverse();
    *current.write().unwrap() = viewer(sources);
    browser.run("document.dispatchEvent(new Event('visibilitychange'))");
    let error = "document.querySelector('#collection-error').textContent";
    browser.wait_for(&format!("{error}.includes('was started again')"));
    browser.press("ArrowRight");
    browser.wait_for(
        "document.querySelector('#status').textContent.startsWith('Cannot display position 2: \
         the viewer was started again')",
    );
    thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(browser.run("document.title"), "clip-0.h5 · Player");
    assert_eq!(browser.run(SHOWN), images(0, &recordings[0]));
    let selected = "document.querySelector('#recordings').selectedOptions[0].text";
    assert_eq!(browser.run(selected), "Choose recording");
    let selections = "window.asked.filter(url => url.startsWith('/api/selection')).length";
    assert_eq!(browser.run(selections), 0);

    choose(&mut browser, "clip-1.h5");
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    assert_eq!(browser.run(SHOWN), images(120, &recordings[1]));
    assert_eq!(browser.run(error), "");
}

/// Both have the same cameras, so nothing else tells them apart.
#[test]
#[ignore = "needs a Chromium"]
fn an_answer_about_another_recording_is_not_used() {
    let recordings = [Recording::simple(0), Recording::simple(120)];
    let directory = tempfile::tempdir().unwrap();
    let sources = write(directory.path(), &recordings);
    let log = sources.files[0].with_file_name("runtime.jsonl");
    std::fs::remove_file(&log).unwrap();
    let mut browser = Chromium::start();
    let change = "async (url, load) => {
        const other = sessionStorage.getItem('other');
        return other && /^.api.(recording[?]|selection)/.test(url) ? new Response(other) : load();
      }";
    with_answers(&mut browser, change);
    browser.open(&serve(sources));
    // The one that can be aligned comes first.
    browser.wait_for("document.title === 'clip-1.h5 · Player'");
    let exchange = "fetch('/api/recording?recording_id=2').then(answer => answer.text())
       .then(text => sessionStorage.setItem('other', text))";
    browser.run(&format!("{exchange}.then(() => 0)"));
    let error = "document.querySelector('#collection-error').textContent";
    choose(&mut browser, "clip-0.h5");
    browser.wait_for(&format!("{error}.includes('is about another recording')"));
    assert_eq!(browser.run("document.title"), "clip-1.h5 · Player");

    browser.run("sessionStorage.removeItem('other')");
    browser.wait_for("!document.querySelector('#recordings').disabled");
    choose(&mut browser, "clip-0.h5");
    status(&mut browser, "Nothing is shown");
    browser.click("#show-recorded");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.run(&format!("{exchange}.then(() => {{ window.asked = []; }})"));
    browser.click("#about");
    browser.click("#align-again");
    browser.wait_for(
        "document.querySelector('#status').textContent.includes('is about another recording')",
    );
    thread::sleep(std::time::Duration::from_millis(300));
    let expected = json!([0, 1].map(|camera| image(&recordings[0].cameras[camera], 0, 0)));
    assert_eq!(browser.run(SHOWN), expected);
    let others = "window.asked.filter(url => url.startsWith('/api/frame')
        && url.includes('recording_id=2')).length";
    assert_eq!(browser.run(others), 0);

    browser.reload();
    let notice = "document.querySelector('#notice-text').textContent";
    browser.wait_for(&format!("{notice}.includes('is about another recording')"));
    assert_eq!(browser.run(SHOWN), json!([]));
}

/// Playback has gone on in the meantime, but nothing follows a failure.
#[test]
#[ignore = "needs a Chromium"]
fn playback_that_fails_at_its_first_image_shows_no_later_one() {
    let change = "async (url, load) => {
        if (!/[?&]position=0&/.test(url)) return load();
        await wait(250);
        return failure('the first one failed');
      }";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        &[Recording::simple(0)],
    );
    browser.wait_for("!document.querySelector('#play').disabled");
    browser.run(
        "(() => { const rate = document.querySelector('#fps');
           rate.value = 120;
           rate.dispatchEvent(new Event('input'));
           document.querySelector('#play').click(); })()",
    );
    let failed = "Cannot display position 1: the first one failed";
    status(&mut browser, failed);
    thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(browser.run(SHOWN), json!([null, null]));
    assert_eq!(text(&mut browser, "counter"), "");
    status(&mut browser, failed);
}

/// The last position would end the playback.
#[test]
#[ignore = "needs a Chromium"]
fn a_late_answer_does_not_stop_a_playback_that_started_since() {
    let change = "async (url, load) => {
        const answer = await load();
        if (url.includes('position=9&')) await wait(300);
        return answer;
      }";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        &[Recording::simple(0)],
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.run("document.querySelector('#fps').value = 1");
    browser.run("document.querySelector('#fps').dispatchEvent(new Event('input'))");
    seek(&mut browser, &[9, 2]);
    browser.run("document.querySelector('#play').click()");
    thread::sleep(std::time::Duration::from_millis(600));
    let playing = text(&mut browser, "status");
    assert_eq!(playing, "Playing · position 3 · trigger-relative 0");
}

#[test]
#[ignore = "needs a Chromium"]
fn images_that_cannot_be_drawn_leave_all_of_the_others_in_place() {
    let recording = Recording::simple(0);
    let (_directory, mut browser) = start(
        |browser| browser.prepare(NOTE_EVERYTHING),
        std::slice::from_ref(&recording),
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let before = browser.run(SHOWN);
    browser.run(
        "(() => {
           const [draw, all] = [CanvasRenderingContext2D.prototype.drawImage, CanvasRenderingContext2D.prototype];
           let count = 0;
           all.drawImage = function (...rest) {
             count += 1;
             if (count === 2) throw new DOMException('no memory', 'InvalidStateError');
             return draw.apply(this, rest);
           };
         })()",
    );
    browser.press("ArrowRight");
    status(&mut browser, "Cannot display position 2: no memory");
    assert_eq!(browser.run(SHOWN), before);
    assert_eq!(text(&mut browser, "counter"), "1 / 10");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 3 · trigger-relative 0");
    for (_, samples) in notes(&mut browser) {
        let is_whole = samples.is_empty()
            || samples.contains(&Value::Null)
            || (0..3).any(|pulse| samples == first_samples(&recording, pulse));
        assert!(is_whole, "{samples:?}");
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn images_go_to_the_camera_that_they_are_from() {
    let recording = Recording::simple(0);
    let (_directory, mut browser) = start(
        |browser| with_header(browser, 1, "header => header.cameras.reverse()"),
        std::slice::from_ref(&recording),
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let expected = json!([0, 1].map(|camera| image(&recording.cameras[camera], 0, 1)));
    assert_eq!(browser.run(SHOWN), expected);
}

#[test]
#[ignore = "needs a Chromium"]
fn an_answer_that_contradicts_the_description_is_not_shown() {
    let changes = [
        ("header => header.cameras.pop()", "other cameras"),
        (
            "header => { header.cameras[1].name = 'camera1'; }",
            "other cameras",
        ),
        (
            "header => { header.cameras[1].state = 'new'; }",
            "other cameras",
        ),
        (
            "header => { header.cameras[1].image = 5; }",
            "an image is missing",
        ),
        (
            "header => { header.cameras[1].image = 0; }",
            "the same image",
        ),
        (
            "header => { header.trigger_relative = null; }",
            "the trigger has moved",
        ),
        (
            "header => { header.trigger_relative = 5; }",
            "the trigger has moved",
        ),
    ];
    for (change, reason) in changes {
        let (_directory, mut browser) = start(
            |browser| with_header(browser, 1, change),
            &[Recording::simple(0)],
        );
        status(&mut browser, "Paused · position 1 · trigger-relative -2");
        let before = browser.run(SHOWN);
        browser.press("ArrowRight");
        browser.wait_for("document.querySelector('#status').textContent.startsWith('Cannot')");
        let problem = text(&mut browser, "status");
        assert!(problem.contains(reason), "{problem}");
        assert_eq!(browser.run(SHOWN), before);
        assert_eq!(text(&mut browser, "counter"), "1 / 10");
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn an_image_that_is_never_decoded_ends_the_wait() {
    let (_directory, mut browser) = open(&[Recording::simple(0)]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let get_stuck = "(() => { const decode = window.createImageBitmap;
       window.createImageBitmap = () => {
         window.createImageBitmap = decode;
         return new Promise(() => {});
       }; })()";
    browser.run(get_stuck);
    browser.click("#about");
    browser.click("#align");
    status(&mut browser, "Changing playback alignment…");
    status(
        &mut browser,
        "Cannot change playback alignment: no answer before the time limit",
    );
    assert_eq!(text(&mut browser, "alignment"), "Timestamp estimate");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");

    browser.run(get_stuck);
    browser.press("ArrowRight");
    status(
        &mut browser,
        "Cannot display position 3: no answer before the time limit",
    );
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 4 · trigger-relative 1");
}

#[test]
#[ignore = "needs a Chromium"]
fn pausing_after_the_view_grows_restores_detail_to_the_shown_frame() {
    let mut camera = Camera::new(1, 0..4);
    (camera.width, camera.height) = (2400, 1500);
    // Keep the next frame in flight until playback is stopped.
    let change = "(url, load) => /position=[1-9]/.test(url) ? new Promise(() => {}) : load()";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        &[Recording::new(vec![camera])],
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let width = "document.querySelector('canvas').width";
    assert!(browser.run(width).as_u64().unwrap() < 2400);
    // A playback tick sees the larger view before the layout notification.
    browser.run(
        "document.querySelector('#play').click();
         void Object.defineProperty(window, 'devicePixelRatio', {value: 4})",
    );
    browser.wait_for(
        "window.asked.some(url => /position=[1-9]/.test(url) && url.endsWith('reduction=1'))",
    );
    browser.run(
        "document.querySelector('#grid').click();
         document.querySelector('#play').click()",
    );
    browser.wait_for(
        "window.asked.some(url => url.includes('position=0&') && url.endsWith('reduction=1'))",
    );
    browser.wait_for(&format!("{width} === 2400"));
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
}

#[test]
#[ignore = "needs a Chromium"]
fn native_pixels_are_asked_for_again_after_a_failure() {
    let mut camera = Camera::new(1, 0..4);
    (camera.width, camera.height) = (2400, 1500);
    let change = "async (url, load) => (
        /reduction=1(&|$)/.test(url) && !window.works ? failure('not now') : load())";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        &[Recording::new(vec![camera])],
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.click("#native");
    status(&mut browser, "Cannot display position 1: not now");
    browser.click("#fit");
    browser.run("window.works = true");
    browser.click("#native");
    browser.wait_for("document.querySelector('canvas').width === 2400");
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
}

/// The first image is on its way when the adjustment is made.
#[test]
#[ignore = "needs a Chromium"]
fn an_image_without_the_adjustment_is_never_shown_as_adjusted() {
    let recording = Recording::new(vec![Camera::new(1, 0..6), Camera::new(2, 0..6)]);
    let change = "async (url, load) => {
        const answer = await load();
        if (url.includes('position=1&') || url.includes('alignment=recorded')) {
          await wait(url.includes('hdrEnabled%22%3Atrue') ? 600 : 200);
        }
        return answer;
      }";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        std::slice::from_ref(&recording),
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let first = browser.run(SHOWN);
    browser.run(&format!(
        "window.shown = [];
         const look = () => {{
           const {{textContent: text}} = document.querySelector('#status');
           const now = JSON.stringify([text, document.querySelector('#alignment').textContent, {SHOWN}]);
           if (window.shown.at(-1) !== now) window.shown.push(now);
           requestAnimationFrame(look);
         }}; look()"
    ));
    browser.press("ArrowRight");
    browser.run("document.querySelector('#hdr').click()");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let adjusted = browser.run(SHOWN);
    let second = json!([0, 1].map(|camera| image(&recording.cameras[camera], 0, 1)));
    assert_ne!(adjusted, second);
    let mut seen = Vec::new();
    for note in browser.run("window.shown").as_array().unwrap() {
        let note: Value = serde_json::from_str(note.as_str().unwrap()).unwrap();
        assert_ne!(note[2], second, "the image without the adjustment");
        if note[2] == first {
            seen.push(note[0].as_str().unwrap().to_owned());
        }
    }
    let waits = "Paused · position 1 · trigger-relative -2 · updating the images…";
    assert_eq!(seen.last().unwrap(), waits);

    // The same during a change of the order.
    browser.run("document.querySelector('#hdr').click()");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    browser.run("window.shown.length = 0");
    browser.run("document.querySelector('#align').click()");
    browser.run("document.querySelector('#hdr').click()");
    browser.wait_for("document.querySelector('#alignment').textContent.endsWith('diagnostic')");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    for note in browser.run("window.shown").as_array().unwrap() {
        let note: Value = serde_json::from_str(note.as_str().unwrap()).unwrap();
        if note[1] == "Recorded positions · diagnostic" {
            assert_eq!(note[2], adjusted);
        }
    }
}

/// The last step before it is still on its way, without the adjustment.
#[test]
#[ignore = "needs a Chromium"]
fn a_change_of_the_order_is_named_until_it_ends() {
    let change = "async (url, load) => {
        const answer = await load();
        if (url.includes('position=1&') && url.includes('alignment=timestamps')) await wait(200);
        if (url.includes('alignment=recorded')) await wait(700);
        return answer;
      }";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        &[Recording::simple(0)],
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.run(
        "window.shown = [];
         const look = () => {
           const [text, order] = ['#status', '#alignment'].map(id => document.querySelector(id).textContent);
           if (order.endsWith('diagnostic')) return;
           if (window.shown.at(-1) !== text) window.shown.push(text);
           requestAnimationFrame(look);
         };
         for (const control of ['[data-step=\"1\"]', '#align', '#hdr']) document.querySelector(control).click();
         look()",
    );
    browser.wait_for("document.querySelector('#counter').textContent === '2 / 10'");
    browser.wait_for("document.querySelector('#alignment').textContent.endsWith('diagnostic')");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    let expected = json!(["Changing playback alignment…"]);
    assert_eq!(browser.run("window.shown"), expected);
}

#[test]
#[ignore = "needs a Chromium"]
fn releasing_p_while_changing_alignment_discards_the_old_comparison() {
    let change = "async (url, load) => {
        const answer = await load();
        if (url.includes('alignment=recorded')) {
          const settings = new URL(url, location.href).searchParams.get('settings');
          await new Promise(go => { window.resumeOrder[JSON.parse(settings).edges] = go; });
        }
        return answer;
    }";
    let (_directory, mut browser) = start(
        |browser| {
            with_answers(browser, change);
            browser.prepare(NOTE_EVERYTHING);
        },
        &[Recording::simple(0)],
    );
    let paused = "Paused · position 1 · trigger-relative -2";
    status(&mut browser, paused);
    let plain = browser.run(SHOWN);
    browser.run("document.querySelector('#edges').click()");
    status(&mut browser, paused);
    let marked = browser.run(SHOWN);
    assert_ne!(marked, plain);

    // Both old-order bitmaps are ready, but their decoders haven't returned.
    browser.run(
        "window.notes.length = 0;
         window.resumeOrder = {};
         window.resumeImages = [];
         window.decodeImage = window.createImageBitmap;
         window.createImageBitmap = async (...args) => {
           const image = await window.decodeImage(...args);
           await new Promise(go => window.resumeImages.push(go));
           return image;
         };
         document.body.dispatchEvent(new KeyboardEvent('keydown', {key:'p', bubbles:true}))",
    );
    browser.wait_for("window.resumeImages.length === 2");
    browser.run(
        "window.createImageBitmap = window.decodeImage;
         document.querySelector('#align').click()",
    );
    browser.wait_for("typeof window.resumeOrder.false === 'function'");
    browser.run("document.body.dispatchEvent(new KeyboardEvent('keyup', {key:'p', bubbles:true}))");
    browser.wait_for("typeof window.resumeOrder.true === 'function'");
    // Give the old comparison a chance to draw before either new-order response.
    browser.run(
        "window.resumeImages.forEach(go => go());
         new Promise(requestAnimationFrame).then(() => new Promise(requestAnimationFrame))",
    );
    assert_eq!(text(&mut browser, "status"), "Changing playback alignment…");
    assert_eq!(browser.run(SHOWN), marked);
    browser.run("Object.values(window.resumeOrder).forEach(go => go())");
    browser.wait_for("document.querySelector('#alignment').textContent.endsWith('diagnostic')");
    status(&mut browser, paused);
    assert_eq!(browser.run(SHOWN), marked);
    let expected = json!([marked[0]["samples"][0], marked[1]["samples"][0]]);
    let seen = notes(&mut browser);
    assert!(!seen.is_empty());
    for (_, samples) in seen {
        assert_eq!(json!(samples), expected);
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn a_failed_peaking_restore_identifies_the_plain_images_until_retry() {
    let change = "async (url, load) => window.fail && url.startsWith('/api/frame')
        ? failure('not now') : load()";
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        &[Recording::simple(0)],
    );
    let paused = "Paused · position 1 · trigger-relative -2";
    status(&mut browser, paused);
    let plain = browser.run(SHOWN);
    browser.click("#adjust");
    browser.click("#edges");
    status(&mut browser, paused);
    let marked = browser.run(SHOWN);
    assert_ne!(marked, plain);
    browser
        .run("document.body.dispatchEvent(new KeyboardEvent('keydown', {key:'p', bubbles:true}))");
    status(
        &mut browser,
        &format!("Peaking off in displayed images · {paused}"),
    );
    assert_eq!(browser.run(SHOWN), plain);
    browser.run("window.fail = true; window.dispatchEvent(new Event('blur'))");
    status(
        &mut browser,
        "Peaking off in displayed images · Cannot display position 1: not now",
    );
    assert_eq!(
        browser.run("document.querySelector('#edges').checked"),
        true
    );
    assert_eq!(browser.run(SHOWN), plain);
    browser.run("window.fail = false");
    seek(&mut browser, &[0]);
    status(&mut browser, paused);
    assert_eq!(browser.run(SHOWN), marked);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_failure_counts_only_until_the_same_position_is_shown() {
    let change = "(() => {
        let count = 0;
        return async (url, load) => {
          if (!url.includes('position=1&')) return load();
          count += 1;
          if (count === 1) return wait(200).then(() => failure('not now'));
          if (count === 3) return failure('not again');
          return load();
        };
      })()";
    let recording = Recording::simple(0);
    let (_directory, mut browser) = start(
        |browser| with_answers(browser, change),
        std::slice::from_ref(&recording),
    );
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let second = json!([0, 1].map(|camera| image(&recording.cameras[camera], 0, 1)));
    seek(&mut browser, &[1, 2, 1]);
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    thread::sleep(std::time::Duration::from_millis(400));
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    assert_eq!(browser.run(SHOWN), second);

    // Asking for a position that has failed is a new attempt.
    seek(&mut browser, &[3]);
    status(&mut browser, "Paused · position 4 · trigger-relative 1");
    seek(&mut browser, &[1]);
    status(&mut browser, "Cannot display position 2: not again");
    seek(&mut browser, &[1]);
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    assert_eq!(browser.run(SHOWN), second);
}

#[test]
#[ignore = "needs a Chromium"]
fn steps_while_paused_do_not_count_towards_the_viewing_rate() {
    // Take the first rate reading immediately after starting playback.
    let prepare = |browser: &mut Chromium| {
        browser.prepare(
            "window.setInterval = show => { window.showRate = show; };
         window.now = 0;
         performance.now = () => window.now;",
        )
    };
    let (_directory, mut browser) = start(prepare, &[Recording::simple(0)]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    for position in 1..=2 {
        browser.run("window.now += 100");
        seek(&mut browser, &[position]);
        browser.wait_for(&format!(
            "document.querySelector('#counter').textContent === '{} / 10'",
            position + 1
        ));
    }
    let rate = browser.run(
        "document.querySelector('#play').click();
         window.showRate();
         document.querySelector('.rate').textContent",
    );
    assert_eq!(rate, "Target 30.0 fps · Viewing 0.0 fps");
}

/// Playback at one image per second, while the same image is drawn many times.
#[test]
#[ignore = "needs a Chromium"]
fn an_image_that_is_drawn_again_does_not_count_as_viewed() {
    let (_directory, mut browser) = open(&[Recording::simple(0)]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    let fastest = browser.run(
        "(async () => {
           const [fps, hdr] = [document.querySelector('#fps'), document.querySelector('#hdr')];
           fps.value = 1;
           fps.dispatchEvent(new Event('input'));
           document.querySelector('#play').click();
           let fastest = 0;
           for (let count = 0; count < 25; count++) {
             hdr.click();
             await new Promise(done => setTimeout(done, 100));
             const text = document.querySelector('.rate').textContent;
             fastest = Math.max(fastest, Number(text.match(/Viewing ([\\d.]+) fps/)?.[1] ?? 0));
           }
           return fastest;
         })()",
    );
    let fastest = fastest.as_f64().unwrap();
    assert!((0.5..2.0).contains(&fastest), "{fastest}");
}

#[test]
#[ignore = "needs a Chromium"]
fn native_pixels_can_be_moved_with_the_keyboard() {
    let mut camera = Camera::new(1, 0..4);
    (camera.width, camera.height) = (2400, 1500);
    let (_directory, mut browser) = open(&[Recording::new(vec![camera])]);
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.click("#native");
    browser.wait_for("document.querySelector('canvas').width === 2400");
    browser.run("document.querySelector('.view').focus()");
    let view = "document.querySelector('.view')";
    for (key, edge) in [
        ("d", "scrollLeft + view.clientWidth === view.scrollWidth"),
        ("a", "scrollLeft === 0"),
        ("s", "scrollTop + view.clientHeight === view.scrollHeight"),
        ("w", "scrollTop === 0"),
    ] {
        for _ in 0..12 {
            browser.press(key);
        }
        browser.wait_for(&format!("(view => view.{edge})({view})"));
    }
    status(&mut browser, "Paused · position 1 · trigger-relative -2");
    browser.press("ArrowRight");
    status(&mut browser, "Paused · position 2 · trigger-relative -1");
    assert_eq!(browser.run(&format!("{view}.scrollTop")), 0);
}
