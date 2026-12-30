//! The page in a real browser. These tests need a Chromium and are run with
//! `cargo test -p cam-recorder-preview --test live -- --ignored`.

use crate::{
    chromium::Chromium,
    recorder::{Recorder, status},
};
use cam_recorder_events::RecordingSummary;
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_preview::{Ending, Outcome, Warning};
use serde_json::{Value, json};

/// The size and the samples of what each camera shows.
pub const SHOWN: &str = "[...document.querySelectorAll('.card')].map(card => {
    const canvas = card.querySelector('canvas');
    if (canvas.hidden) return null;
    const {width, height} = canvas;
    const {data} = canvas.getContext('2d').getImageData(0, 0, width, height);
    return {width, height, samples: [...data].filter((_, index) => index % 4 === 0)};
  })";

/// What is said about each camera instead of or beside its image.
pub const GAPS: &str =
    "[...document.querySelectorAll('.gap')].map(gap => gap.hidden ? '' : gap.textContent)";

fn open(recorder: &Recorder, query: &str) -> Chromium {
    let mut browser = Chromium::start();
    browser.open(&format!("{}{query}", recorder.preview.url()));
    browser
}

pub fn wait_for_images(browser: &mut Chromium) {
    browser.wait_for(
        "document.querySelector('.card') && [...document.querySelectorAll('.card')].every(card =>
           !card.querySelector('canvas').hidden && card.querySelector('.gap').hidden)",
    );
}

pub fn text(browser: &mut Chromium, selector: &str) -> String {
    let text = browser.run(&format!("document.querySelector({selector:?}).textContent"));
    text.as_str().unwrap().into()
}

/// The same in every group, so that a test can compare whole images.
pub fn still(_: u64, camera: CameraName, x: usize, y: usize) -> u16 {
    let mixed = camera as u64 * 7919 + y as u64 * 4099 + x as u64;
    (mixed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as u16
}

/// Where the sample at a place of the upright image is stored.
fn stored(turn: u16, (width, height): (usize, usize), x: usize, y: usize) -> (usize, usize) {
    match turn {
        0 => (x, y),
        90 => (y, height - 1 - x),
        180 => (width - 1 - x, height - 1 - y),
        _ => (width - 1 - y, x),
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn images_are_upright_and_exact_however_the_camera_is_mounted() {
    let cameras = [
        (1, 48, 34, 0),
        (2, 48, 34, 90),
        (3, 48, 34, 180),
        (4, 48, 34, 270),
    ];
    for format in [PixelFormat::Mono10, PixelFormat::Mono12] {
        let recorder = Recorder::start(&cameras, format, "port = 0", still);
        let mut browser = open(&recorder, "");
        wait_for_images(&mut browser);
        let shown = browser.run(SHOWN);
        for (index, (_, width, height, turn)) in cameras.into_iter().enumerate() {
            let size = (width as usize, height as usize);
            let (columns, rows) = if turn % 180 == 0 {
                size
            } else {
                (size.1, size.0)
            };
            let places = (0..rows).flat_map(|y| (0..columns).map(move |x| (x, y)));
            let samples = places.map(|(x, y)| {
                let (x, y) = stored(turn, size, x, y);
                let sample = still(0, CameraName::ALL[index], x, y) & format.max_sample();
                sample >> (format.significant_bits() - 8)
            });
            let samples: Vec<_> = samples.collect();
            let expected = json!({"width": columns, "height": rows, "samples": samples});
            assert_eq!(shown[index], expected, "{format} {turn}");
        }
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn the_loupe_keeps_the_native_centre_upright_in_a_reduced_preview() {
    for turn in [0, 90, 180, 270] {
        let recorder = Recorder::start(
            &[(1, 960, 720, turn)],
            PixelFormat::Mono12,
            "port = 0\nmax_width = 160",
            still,
        );
        let mut tab = open(&recorder, "?panel=focus");
        wait_for_images(&mut tab);
        tab.click("#focus-enabled");
        tab.wait_for("!document.querySelector('#focus-loupe').hidden");
        let sample = tab.run(
            "(() => {
               const canvas = document.querySelector('#focus-loupe');
               const {width, height} = canvas;
               const data = canvas.getContext('2d').getImageData(0, 0, width, height).data;
               return [width, height, data[0], data[4], data[4 * width]];
             })()",
        );
        // Initial selection is the central square, half the shorter side.
        let at = |x, y| {
            let (x, y) = stored(turn, (360, 360), x, y);
            (still(0, CameraName::Camera1, 300 + x, 180 + y) & 4095) >> 4
        };
        assert_eq!(
            sample,
            json!([360, 360, at(0, 0), at(1, 0), at(0, 1)]),
            "{turn}"
        );
        tab.run(
            "const zoom = document.querySelector('#focus-zoom');
                 zoom.value = '4'; zoom.dispatchEvent(new Event('change')); 0",
        );
        assert_eq!(
            tab.run(
                "Math.round(document.querySelector('#focus-loupe')
                 .getBoundingClientRect().width * devicePixelRatio)"
            ),
            4 * 360
        );
    }
}

/// The part that is visible is exact, and nothing else is shown.
#[test]
#[ignore = "needs a Chromium"]
fn at_one_to_one_every_visible_pixel_is_a_sample() {
    for turn in [0, 90, 180, 270] {
        let cameras = [(1, 1600, 1500, turn), (2, 64, 64, 0)];
        let recorder = Recorder::start(&cameras, PixelFormat::Mono12, "port = 0", still);
        let mut browser = open(&recorder, "?layout=large");
        wait_for_images(&mut browser);
        browser.click("#native");
        let size = if turn % 180 == 0 {
            "1600,1500"
        } else {
            "1500,1600"
        };
        let card = "const canvas = document.querySelector('.card[data-selected] canvas');";
        let is_drawn = |left: usize, top: usize| {
            let expected: Vec<_> = (0..200)
                .map(|index| {
                    let (x, y) = stored(turn, (1600, 1500), left + index, top + index);
                    (still(0, CameraName::Camera1, x, y) & 4095) >> 4
                })
                .collect();
            format!(
                "(() => {{ {card}
                   if (`${{[canvas.width, canvas.height]}}` !== '{size}') return false;
                   const {{data}} = canvas.getContext('2d').getImageData({left}, {top}, 200, 200);
                   return {expected:?}.every((sample, index) => data[804 * index] === sample);
                 }})()"
            )
        };
        browser.run("document.querySelector('.card[data-selected] .view').scrollTo(0, 0)");
        browser.wait_for(&is_drawn(0, 0));
        browser.run("document.querySelector('.card[data-selected] .view').scrollTo(5000, 5000)");
        let (width, height) = if turn % 180 == 0 {
            (1600, 1500)
        } else {
            (1500, 1600)
        };
        browser.wait_for(&is_drawn(width - 200, height - 200));
        // What is not visible any more is not kept. The canvas is opaque, so every
        // fourth value says nothing.
        browser.wait_for(&format!(
            "(() => {{ {card}
               const {{data}} = canvas.getContext('2d').getImageData(0, 0, 9, 9);
               return data.every((sample, index) => index % 4 === 3 || sample === 0);
             }})()"
        ));
        browser.click("#fit");
        browser.wait_for(&format!(
            "(() => {{ {card} return canvas.width < 640; }})()"
        ));
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn a_held_native_drag_cannot_pan_in_a_new_control_epoch() {
    let cameras = [(1, 32, 32, 0), (2, 32, 32, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut tab = open(&recorder, "");
    // A separate stage lets the test transfer control between real pointer
    // events without racing the page's stream of images or status updates.
    let center = tab.run(
        "import('/live/stage.js').then(({LiveStage, SharedView}) => {
           const root = document.body.appendChild(document.createElement('div'));
           root.style.cssText = 'display:grid; position:fixed; inset:120px; z-index:100';
           const stage = new LiveStage(root, () => {});
           const sent = [];
           const shared = new SharedView(stage, async (edit, owner) => {
             sent.push(owner.unclaimed_epoch);
             const [x, y, width, height] = edit.region.split(',').map(Number);
             return {viewport: {...edit, revision: edit.revision + 1, region: {x, y, width, height}}};
           });
           const name = 'camera1';
           const region = {x: 400, y: 200, width: 800, height: 600};
           const viewport = {camera: name, mode: 'native', region, scale: 1, revision: 1};
           stage.open([{name, width: 1600, height: 1000, turn_clockwise: 0}]);
           shared.update(viewport, {unclaimed_epoch: '1'});
           const bitmap = new OffscreenCanvas(region.width, region.height);
           bitmap.getContext('2d').fillRect(0, 0, region.width, region.height);
           stage.draw([{name, bitmap, region, step: 1, taken: performance.now()}], viewport);
           const {view, canvas} = stage.selectedCard;
           const left = view.scrollLeft;
           if (view.scrollWidth - view.clientWidth - left < 100) throw Error('no room to pan');
           let transferred = false;
           // Bubble after the card has begun dragging and captured the pointer.
           root.addEventListener('pointerdown', event => {
             if (event.target !== canvas || !view.hasPointerCapture(event.pointerId)) return;
             shared.update(viewport, null);
             shared.update(viewport, {unclaimed_epoch: '2'});
             transferred = true;
           }, {once: true});
           window.pan = () => ({
             transferred, distance: view.scrollLeft - left, unchanged: shared.matches(viewport), sent,
           });
           const box = view.getBoundingClientRect();
           return [box.x + box.width / 2, box.y + box.height / 2];
         })",
    );
    let [x, y] = [0, 1].map(|i: usize| center[i].as_f64().unwrap());
    tab.drag([x, y], [x - 96.0, y]);
    // Allow scroll events to run. The old viewport still matches only if
    // there is neither an outstanding edit nor one waiting to be sent.
    assert_eq!(
        tab.run("new Promise(done => requestAnimationFrame(() => done(pan())))"),
        json!({"transferred": true, "distance": 0, "unchanged": true, "sent": []})
    );
    tab.drag([x, y], [x - 96.0, y]);
    tab.wait_for("pan().sent.length > 0");
    assert_eq!(
        tab.run("pan()"),
        json!({"transferred": true, "distance": 96, "unchanged": false, "sent": ["2"]})
    );
}

/// Drive a second stage so the test decides exactly when a frame finishes
/// decoding. As on a standalone Live page there is no shared viewport.
fn standalone_zoom() -> (Recorder, Chromium) {
    let cameras = [(1, 32, 32, 0), (2, 32, 32, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut tab = open(&recorder, "");
    tab.run(
        "import('/live/stage.js').then(({LiveStage, SharedView}) => {
           const root = document.body.appendChild(document.createElement('div'));
           root.style.cssText = 'display:grid; position:fixed; left:300px; top:200px; width:384px; height:304px; z-index:100';
           const stage = new LiveStage(root, () => {});
           new SharedView(stage, () => { throw Error('unexpected shared edit'); });
           const name = 'camera1';
           const whole = {x: 0, y: 0, width: 1024, height: 768};
           stage.open([{name, ...whole, turn_clockwise: 0}]);
           stage.setLayout({isNative: true, scale: 2});
           const card = stage.selectedCard;
           const frame = (region, level) => {
             const bitmap = new OffscreenCanvas(region.width, region.height);
             const ctx = bitmap.getContext('2d');
             ctx.fillStyle = `rgb(${level}, 0, 0)`;
             ctx.fillRect(0, 0, region.width, region.height);
             return [{name, bitmap, region, step: 1, taken: performance.now()}];
           };
           if (!stage.draw(frame(whole, 80))) throw Error('no initial image');
           card.view.scrollTo(800, 600);
           window.scene = {stage, card, view: card.view, frame, whole};
         })",
    );
    (recorder, tab)
}

#[test]
#[ignore = "needs a Chromium"]
fn live_zoom_stops_a_held_native_pan_when_the_scale_changes() {
    let (_recorder, mut tab) = standalone_zoom();
    let center = tab.run(
        "(() => {
           const {view, card} = scene;
           view.addEventListener('pointerdown', event => {
             if (event.target !== card.canvas || !view.hasPointerCapture(event.pointerId)) return;
             view.dispatchEvent(new KeyboardEvent('keydown', {key: '+', bubbles: true, cancelable: true}));
             scene.afterZoom = view.scrollLeft;
           }, {once: true});
           const box = view.getBoundingClientRect();
           return [box.x + box.width / 2, box.y + box.height / 2];
         })()",
    );
    let [x, y] = [0, 1].map(|i: usize| center[i].as_f64().unwrap());
    tab.drag([x, y], [x - 96.0, y]);
    assert_eq!(tab.run("scene.stage.scale"), 2.5);
    let distance = "scene.view.scrollLeft - scene.afterZoom";
    assert_eq!(tab.run(distance), 0);
    tab.drag([x, y], [x - 96.0, y]);
    assert_eq!(tab.run(distance), 96);
}

#[test]
#[ignore = "needs a Chromium"]
fn live_zoom_rejects_a_late_crop_that_no_longer_covers_the_view() {
    let (_recorder, mut tab) = standalone_zoom();
    // At 200% the visible area starts at (400, 300) and uses at most
    // 192 × 152 samples. The same crop is too narrow after zooming out.
    tab.run(
        "const {stage, card, view, frame, whole} = scene;
         const crop = {x: 384, y: 256, width: 256, height: 224};
         const sample = () => card.canvas.getContext('2d').getImageData(512, 384, 1, 1).data[0]; 0",
    );
    assert_eq!(tab.run("stage.draw(frame(crop, 37)) && sample()"), 37);
    tab.run("const late = frame(crop, 99); stage.zoom(0.5)");
    assert_eq!(
        tab.run("stage.scale === 1 && view.clientWidth > crop.width"),
        true
    );
    assert_eq!(tab.run("stage.draw(late)"), false);
    assert_ne!(tab.run("sample()"), 99);
    assert_eq!(tab.run("stage.draw(frame(whole, 129)) && sample()"), 129);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_tall_view_shows_the_last_row_at_one_to_one() {
    // The last column of the stored image is the last row on screen.
    let cameras = [(1, 2400, 320, 90), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", |_, _, x, _| {
        if x == 2399 { 217 } else { 42 }
    });
    let mut browser = open(&recorder, "?layout=large");
    browser.resize(1000, 2800);
    wait_for_images(&mut browser);
    browser.click("#native");
    browser.wait_for(
        "(() => {
           const view = document.querySelector('.card[data-selected] .view');
           const canvas = view.querySelector('canvas');
           return view.clientHeight >= 2400 && canvas.height === 2400 &&
             canvas.getContext('2d').getImageData(100, 2399, 1, 1).data[0] === 217;
         })()",
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn capture_rate_and_browser_clock_follow_the_live_group() {
    use crate::{
        recorder::PATIENCE,
        simulation::{Cameras, settings},
    };
    use cam_recorder_preview::Preview;
    use std::time::{Duration, Instant};

    let settings = settings(
        &[(1, 32, 32, 0), (2, 32, 32, 0)],
        PixelFormat::Mono8,
        200,
        "port = 0\nframe_rate_hz = 10",
    );
    let source = Cameras::new(&settings, 3);
    let mut started = Preview::start(&settings, "/run".as_ref()).ok().unwrap();
    let mut browser = Chromium::start();
    browser.open(started.preview.url());
    browser.wait_for("Boolean(document.querySelector('.card'))");
    // A real group every 10 ms of source time. Neither the configured
    // 200 Hz nor the preview target of 10 fps describes that rate.
    let start = Instant::now();
    let mut next = start;
    while text(&mut browser, "#capture-rate") != "100.0" {
        let now = Instant::now();
        assert!(now.duration_since(start) < PATIENCE);
        while next <= now {
            let group = source.group(|_, _, _| 89).unwrap();
            started.feed.offer_since(&group, next);
            next += Duration::from_millis(10);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(text(&mut browser, "#capture"), "Capture 100.0 groups/s");
    assert!(text(&mut browser, ".rate").contains("Target 10 fps · Viewing "));
    browser.run("window.oldCard = document.querySelector('.card'); 0");
    started.preview.replace(&settings);
    browser.wait_for("!window.oldCard.isConnected");
    assert_eq!(text(&mut browser, "#capture-rate"), "—");

    // The local clock keeps ticking without camera input.
    browser.wait_for(
        "document.querySelector('#local-time').textContent === new Date().toTimeString().slice(0, 8)",
    );
    let clock = text(&mut browser, "#clock");
    assert!(clock.starts_with("Browser local "));
    browser.wait_for(&format!(
        "document.querySelector('#clock').textContent !== {clock:?}"
    ));
}

#[test]
#[ignore = "needs a Chromium"]
fn pausing_images_keeps_status_and_retires_a_decode_even_after_resume() {
    let mut recorder = Recorder::start_with(
        &[(1, 64, 64, 0)],
        PixelFormat::Mono8,
        "port = 0",
        still,
        cam_recorder_preview::Services::default().presentation(|_, _, _, epoch| epoch == Some("7")),
    );
    let mut tab = Chromium::start();
    tab.prepare(include_str!("settings.js"));
    tab.prepare("fixture.unclaimed_epoch = '7'");
    tab.open(recorder.preview.url());
    wait_for_images(&mut tab);
    tab.wait_for("!byId('low-bandwidth').disabled");
    tab.run(
        r#"const request = window.fetch;
           window.edits = 0;
           window.fetch = (url, options) => {
             if (options?.method === 'POST') window.edits++;
             if (String(url).startsWith('/api/live?') && String(url).includes('status_only=1')) {
               window.pausedPoll = true;
             }
             return request(url, options);
           };
           const decode = window.createImageBitmap;
           window.createImageBitmap = async (...args) => {
             window.createImageBitmap = decode;
             const bitmap = await decode(...args);
             const close = bitmap.close.bind(bitmap);
             bitmap.close = () => {
               window.wasBlank = document.querySelector('#stage canvas').hidden;
               close();
             };
             await new Promise(resolve => window.finishDecode = resolve);
             return bitmap;
           };
           0"#,
    );
    tab.wait_for("!!window.finishDecode");
    tab.click("#pause-images");
    tab.wait_for("window.pausedPoll === true");
    assert_eq!(text(&mut tab, "#pause-images"), "Resume images");
    assert_eq!(
        tab.run("document.querySelector('#display-progress').hidden"),
        true
    );
    assert_eq!(tab.run(SHOWN), json!([null]));
    assert_eq!(tab.run(GAPS), json!(["images paused in this tab"]));
    assert_eq!(text(&mut tab, "#capture-rate"), "—");
    assert_eq!(tab.run("byId('low-bandwidth').disabled"), true);
    assert!(!text(&mut tab, "#status").contains("Checking view control"));

    recorder.reporter.report(status("capturing_post"));
    tab.wait_for("document.querySelector('#status').textContent.includes('capturing post')");
    tab.click("#pause-images");
    tab.run("finishDecode()");
    tab.wait_for("window.wasBlank === true");
    wait_for_images(&mut tab);
    tab.wait_for("!byId('low-bandwidth').disabled");
    assert_eq!(text(&mut tab, "#pause-images"), "Pause images");
    assert_eq!(
        tab.run("document.querySelector('#display-progress').hidden"),
        false
    );
    tab.run("window.pausedPoll = false");
    tab.click("#pause-images");
    tab.wait_for("window.pausedPoll === true");
    recorder.finish().stop(None);
    tab.wait_for("document.querySelector('#connection').dataset.state === 'over'");
    assert_eq!(tab.run(GAPS), json!(["the session is over"]));
    assert_eq!(tab.run("window.edits"), 0);
}

#[test]
#[ignore = "needs a Chromium"]
fn an_image_that_is_not_live_says_so() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let mut recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    recorder.reporter.report(status("capturing_post"));
    let mut browser = open(&recorder, "");
    wait_for_images(&mut browser);
    browser.wait_for("document.querySelector('#status').textContent.includes('capturing post')");
    let expected = "Mode: RecordState: capturing postPublishing: 1Capacity: 2/3 in flight";
    assert_eq!(text(&mut browser, "#status"), expected);
    let live = "document.querySelector('#connection').dataset.state === 'connected'";
    browser.wait_for(live);

    recorder.stall(true);
    browser.wait_for("document.querySelectorAll('.card[data-stale]').length === 2");
    let gaps = browser.run(GAPS);
    let gap = gaps[1].as_str().unwrap();
    assert!(
        gap.starts_with("Not live · no new images · last image "),
        "{gap}"
    );
    assert_eq!(browser.run(live), true, "the recorder still answers");
    recorder.stall(false);
    wait_for_images(&mut browser);
    assert_eq!(
        browser.run("document.querySelectorAll('[data-stale]').length"),
        0
    );

    let summary = RecordingSummary {
        saved_valid: 3,
        publication_failures: 1,
        ..RecordingSummary::default()
    };
    let ending = Ending::HardwareFailure("the link of camera2 is lost".into());
    recorder.finish().stop(Some(Outcome { ending, summary }));
    browser.wait_for("document.querySelector('#connection').dataset.state === 'over'");
    assert_eq!(text(&mut browser, "#capture-rate"), "—");
    let end = text(&mut browser, "#status");
    let expected = "Hardware failurethe link of camera2 is lost4 accepted · 3 saved valid · \
                    0 saved invalid · 0 incomplete · 1 publication failure · 0 rejected/runs/run-7";
    assert_eq!(end, expected);
    let gap = browser.run(GAPS)[0].as_str().unwrap().to_owned();
    assert!(gap.starts_with("Not live · the session is over"), "{gap}");
    // The last images stay, and so does the outcome.
    assert!(browser.run(SHOWN)[0].is_object());
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(text(&mut browser, "#status"), expected);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_lost_connection_claims_no_outcome_and_a_new_session_starts_afresh() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let port = recorder.port;
    let mut browser = open(&recorder, "?layout=large");
    wait_for_images(&mut browser);
    // The next session does not have the part of the image that this shows.
    browser.click("#native");
    // Requests fail from now on, as after the end of the recorder's process.
    browser
        .run("window.realFetch = fetch; window.fetch = () => Promise.reject(TypeError('gone')); 0");
    browser.wait_for("document.querySelector('#connection').dataset.state === 'lost'");
    let status = text(&mut browser, "#status");
    let expected = "Preview disconnected · Recording outcome unknown\
                    Reconnecting… Check the recorder terminal or /runs/run-7/runtime.jsonl";
    assert_eq!(status, expected);
    let gap = browser.run(GAPS)[0].as_str().unwrap().to_owned();
    assert!(
        gap.starts_with("Not live · disconnected · last image "),
        "{gap}"
    );
    // Another tab for a moment brings no news from the recorder.
    browser.run(
        "for (const isHidden of [true, false]) {
           Object.defineProperty(document, 'hidden', {value: isHidden, configurable: true});
           document.dispatchEvent(new Event('visibilitychange'));
         } 0",
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(text(&mut browser, "#status"), expected);
    drop(recorder.finish());

    let cameras = [(2, 32, 32, 0), (3, 32, 32, 0), (4, 32, 32, 0)];
    let recorder = Recorder::start(
        &cameras,
        PixelFormat::Mono8,
        &format!("port = {port}"),
        still,
    );
    // Its answer comes in two parts. The first one does not say whose it is.
    browser.run(
        "window.fetch = async (...request) => {
           const answer = await (await window.realFetch(...request)).arrayBuffer();
           const body = new ReadableStream({start(parts) {
             parts.enqueue(new Uint8Array(answer.slice(0, 4)));
             window.complete = () => {
               parts.enqueue(new Uint8Array(answer.slice(4)));
               parts.close();
             };
           }});
           return new Response(body);
         }; 0",
    );
    browser.wait_for("Boolean(window.complete)");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(text(&mut browser, "#status"), expected);
    browser.run("window.complete(); 0");
    browser.wait_for("document.querySelectorAll('.card').length === 3");
    wait_for_images(&mut browser);
    assert_eq!(
        browser.run("document.querySelector('#stage').dataset.layout"),
        "large"
    );
    drop(recorder);
}

#[test]
#[ignore = "needs a Chromium"]
fn display_settings_of_one_page_appear_on_the_other() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    // Dark, so that the automatic level is the highest.
    let dark = |_, _, x: usize, _| x as u16 % 8;
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", dark);
    let mut first = open(&recorder, "?panel=adjustments");
    let mut second = open(&recorder, "?panel=adjustments");
    for browser in [&mut first, &mut second] {
        wait_for_images(browser);
        browser.click(".card:nth-child(2) .view");
        browser.wait_for("document.querySelector('#adjusted-camera').textContent === 'camera2'");
    }
    let has_histogram = "document.querySelector('#histogram').getContext('2d')
                           .getImageData(0, 0, 256, 48).data.some(Boolean)";
    first.wait_for(has_histogram);
    first.click("#auto-hdr");
    let field =
        |name: &str, property: &str| format!("document.querySelector('[name={name}]').{property}");
    second.wait_for(&field("hdrEnabled", "checked"));
    assert_eq!(second.run(&field("hdrLevel", "value")), "6");
    // The last controls can be below the fold, depending on the fonts.
    // Exercise the scrollable panel and still hit-test both mouse clicks.
    second.resize(1200, 600);
    second.run("document.querySelector('#reset-display').scrollIntoView({block: 'end'})");
    second.click("[name=edges]");
    first.wait_for(&field("edges", "checked"));
    assert_eq!(first.run(&field("hdrEnabled", "checked")), true);
    // The images change, and those of the other camera do not.
    let brightest = "Math.max(...document.querySelector('#stage .card[aria-label=CAMERA] canvas').getContext('2d')
                       .getImageData(0, 0, 64, 64).data.filter((_, index) => index % 4 === 0))";
    first.wait_for(&format!("{} > 50", brightest.replace("CAMERA", "camera2")));
    assert_eq!(first.run(&brightest.replace("CAMERA", "camera1")), 7);
    assert_eq!(recorder.state()["display"]["camera1"], Value::Null);

    for (name, value) in [
        ("edgeMode", "only"),
        ("edgeColor", "magenta"),
        ("edgeSensitivity", "high"),
    ] {
        second.run(&format!(
            "(() => {{ const select = document.querySelector('[name={name}]');
             select.value = '{value}'; select.dispatchEvent(new Event('input', {{bubbles:true}})); }})()"
        ));
        first.wait_for(&format!("{} === '{value}'", field(name, "value")));
    }
    let peak = brightest.replace("CAMERA", "camera2");
    first.wait_for(&format!("{peak} === 255"));
    second.click("[name=edges]");
    first.wait_for(&format!("!{}", field("edges", "checked")));
    first.wait_for(&format!("{peak} < 255"));
    second.click("[name=edges]");
    first.wait_for(&format!("{peak} === 255"));
    assert_eq!(first.run(&field("edgeSensitivity", "value")), "high");
    second.click("#reset-display");
    first.wait_for(&format!("!{}", field("edges", "checked")));
    assert_eq!(first.run(&field("edgeMode", "value")), "overlay");
    assert_eq!(first.run(&field("edgeColor", "value")), "green");
    assert_eq!(text(&mut first, "#display-problem"), "");
}

#[test]
#[ignore = "needs a Chromium"]
fn holding_p_never_edits_peaking_or_paints_a_late_comparison() {
    let recorder = Recorder::start(&[(1, 64, 64, 0)], PixelFormat::Mono8, "port = 0", still);
    let mut tab = open(&recorder, "?panel=adjustments");
    wait_for_images(&mut tab);
    tab.run(
        r#"document.querySelector('[name=edges]').click();
           window.picture = () => document.querySelector('#stage .card canvas');
           window.coloured = () => {
             const data = picture().getContext('2d').getImageData(0, 0, 64, 64).data;
             return data.some((value, i) => i % 4 === 0 && value !== data[i+1]);
           };
           window.press = (target = window, options = {}) => target.dispatchEvent(
             new KeyboardEvent('keydown', {key:'p', bubbles:true, cancelable:true, ...options}));
           0"#,
    );
    tab.wait_for("coloured()");
    tab.click("#show-focus");
    tab.click("#focus-enabled");
    tab.wait_for("!document.querySelector('#focus-loupe').hidden");
    tab.run(
        r#"const request = window.fetch;
           window.edits = 0;
           window.fetch = (...args) => {
             if (args[1]?.method === 'POST') window.edits++;
             return request(...args);
           };
           0"#,
    );
    assert_eq!(tab.run("press(document.querySelector('select'))"), true);
    assert_eq!(tab.run("press(window, {ctrlKey:true})"), true);
    assert_eq!(tab.run("press()"), false);
    tab.wait_for("!picture().hidden && !coloured() && !document.querySelector('#focus-loupe').hidden && document.querySelector('#status').title.includes('Peaking hidden')");
    // Delay the next decode until keyup, then inspect the canvas just after
    // this bitmap closes, before another group can replace it.
    tab.run(
        r#"const decode = window.createImageBitmap;
           window.createImageBitmap = async (...args) => {
             window.createImageBitmap = decode;
             const bitmap = await decode(...args);
             const close = bitmap.close.bind(bitmap);
             bitmap.close = () => { close(); window.stayedHidden = picture().hidden; };
             await new Promise(resolve => window.resumeComparison = resolve);
             return bitmap;
           };
           0"#,
    );
    tab.wait_for("!!window.resumeComparison");
    assert_eq!(
        tab.run(
            "window.dispatchEvent(new KeyboardEvent('keyup', {key:'p'})); resumeComparison();
                  picture().hidden && document.querySelector('#focus-loupe').hidden
                    && document.querySelector('#focus-score').textContent === '—'
                    && !document.querySelector('#status').title.includes('Peaking hidden')"
        ),
        true
    );
    tab.wait_for("window.stayedHidden === true && !picture().hidden && coloured()");
    assert_eq!(tab.run("press()"), false);
    tab.wait_for("!picture().hidden && !coloured()");
    tab.run("window.dispatchEvent(new Event('blur'))");
    tab.wait_for("!picture().hidden && coloured()");
    assert_eq!(tab.run("window.edits"), 0);
    assert_eq!(recorder.state()["display"]["camera1"]["edges"], true);
}

#[test]
#[ignore = "needs a Chromium"]
fn auto_contrast_and_clip_entry_follow_the_selected_camera() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 90)];
    let recorder = Recorder::start(
        &cameras,
        PixelFormat::Mono12,
        "port = 0",
        |_, camera, x, _| {
            if camera == CameraName::Camera1 && x % 2 == 1 {
                3000
            } else {
                100
            }
        },
    );
    let mut tab = open(&recorder, "?panel=adjustments");
    wait_for_images(&mut tab);
    tab.wait_for("!document.querySelector('#auto-clahe').disabled");
    tab.click("#auto-clahe");
    let adjusted = "document.querySelector('[name=claheEnabled]').checked";
    let number = "document.querySelector('[name=clipNumber]')";
    let slider = "document.querySelector('[name=clipLimit]')";
    assert_eq!(tab.run(adjusted), true);
    assert_eq!(tab.run(&format!("{number}.value")), "16");
    // The operator can type several digits without a redraw replacing
    // the partial entry. The slider and the recorder only get legal values.
    for (entered, expected) in [("0", "1"), ("15.6", "16"), ("90", "64"), ("", "64")] {
        tab.run(&format!(
            "{number}.focus(); {number}.value = '{entered}';
             {number}.dispatchEvent(new Event('input', {{bubbles:true}}))"
        ));
        assert_eq!(tab.run(&format!("{number}.value")), entered);
        assert_eq!(tab.run(&format!("{slider}.value")), expected);
        tab.run(&format!("{number}.blur(); true"));
        assert_eq!(tab.run(&format!("{number}.value")), expected);
    }
    tab.wait_for("document.querySelector('#display-progress').textContent === ''");
    assert_eq!(recorder.state()["display"]["camera1"]["clipLimit"], 64);

    // A keyboard selection invalidates the first camera's recommendation.
    tab.run("document.querySelector('.card:nth-child(2) .view').focus(); true");
    tab.press("Enter");
    tab.wait_for(
        "document.querySelector('#adjusted-camera').textContent === 'camera2'
                  && !document.querySelector('#auto-clahe').disabled",
    );
    assert_eq!(tab.run(adjusted), false);
    assert_eq!(tab.run(&format!("{number}.value")), "3");
    tab.click("[name=claheEnabled]");
    tab.click("[name=hdrEnabled]");
    tab.click("#auto-clahe");
    tab.click("#auto-hdr");
    tab.wait_for("document.querySelector('#display-progress').textContent === ''");
    let state = recorder.state();
    assert_eq!(state["display"]["camera2"]["hdrEnabled"], false);
    assert_eq!(state["display"]["camera2"]["claheEnabled"], false);
    assert_eq!(state["display"]["camera1"]["clipLimit"], 64);
    assert_eq!(state["display"]["camera1"]["claheEnabled"], true);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_bandwidth_change_keeps_the_native_view_panned_while_images_are_paused() {
    let cameras = [(1, 1600, 1200, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", |_, _, x, y| {
        if x > 900 && y > 640 { 211 } else { 42 }
    });
    let mut operator = open(&recorder, "?panel=adjustments");
    let mut viewer = open(&recorder, "?layout=large");
    viewer.resize(900, 600);
    wait_for_images(&mut operator);
    wait_for_images(&mut viewer);
    viewer.click("#native");
    viewer.run(
        "window.view = document.querySelector('.card[data-selected] .view');
         window.canvas = () => view.querySelector('canvas');
         window.pixel = (x, y) => canvas().getContext('2d').getImageData(x, y, 1, 1).data[0];
         view.scrollTo(880, 600)",
    );
    viewer.wait_for("canvas().width === 1600 && pixel(960, 720) === 211 && pixel(0, 0) === 0");
    recorder.stall(true);
    viewer.wait_for("view.closest('.card').hasAttribute('data-stale')");
    let pan = "[view.scrollLeft, view.scrollTop]";
    let position = viewer.run(pan);
    operator.click("#low-bandwidth");
    viewer.wait_for("!document.querySelector('#bandwidth-status').hidden");
    assert_eq!(viewer.run(pan), position);
    assert_eq!(viewer.run("pixel(960, 720)"), 0);
    // Inspect the very first replacement. A second request could mask a
    // wrong crop by the time the test looks at the page again.
    viewer.run(
        "{
           const observer = new MutationObserver(() => {
             window.firstPixels = [pixel(960, 720), pixel(0, 0)];
             observer.disconnect();
           });
           observer.observe(view, {childList: true});
         } 0",
    );
    recorder.stall(false);
    viewer.wait_for("Boolean(window.firstPixels)");
    assert_eq!(viewer.run("window.firstPixels"), json!([211, 0]));
    assert_eq!(viewer.run(pan), position);
}

/// Lose the first POST reply before Live catches up. For the second, wait
/// until the page has asked for updates from the accepted version onwards.
fn drop_replies(browser: &mut Chromium, target: &str) {
    browser.run(&format!("window.dropTarget = {target:?}; 0"));
    browser.run(
        "{
           const load = window.fetch;
           window.holdLive = true;
           window.fetch = async (url, options) => {
             if (url.startsWith('/api/live')) {
               window.liveVersion = Number(new URL(url, location.href).searchParams.get('version'));
               if (window.holdLive) await new Promise(done => window.resumeLive = done);
             }
             const response = await load(url, options);
             if (url.startsWith(window.dropTarget)) {
               window.replyVersion = (await response.json()).version;
               if (!window.holdLive) await new Promise(done => window.dropReply = done);
               throw Error('connection lost');
             }
             return response;
           };
         } 0",
    );
    browser.wait_for("Boolean(window.resumeLive)");
}

#[test]
#[ignore = "needs a Chromium"]
fn a_dropped_focus_reply_is_reconciled_with_live_in_either_order() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut browser = open(&recorder, "?panel=focus");
    wait_for_images(&mut browser);
    drop_replies(&mut browser, "/api/focus");

    browser.click("#focus-enabled");
    browser
        .wait_for("document.querySelector('#focus-problem').textContent.includes('unconfirmed')");
    assert_eq!(recorder.state()["focus"]["camera"], "camera1");
    browser.run("window.holdLive = false; window.resumeLive(); 0");
    browser.wait_for("document.querySelector('#focus-enabled').checked");
    assert_eq!(text(&mut browser, "#focus-problem"), "");

    // The checkbox shows the pending edit already. Wait for the accepted
    // revision to arrive via Live before dropping the reply.
    browser.click("#focus-enabled");
    browser.wait_for("Boolean(window.dropReply) && window.liveVersion >= window.replyVersion");
    assert_eq!(recorder.state()["focus"]["camera"], Value::Null);
    browser.run("window.dropReply(); 0");
    browser.wait_for("!document.querySelector('#focus-enabled').disabled");
    assert_eq!(
        browser.run("document.querySelector('#focus-enabled').checked"),
        false
    );
    assert_eq!(text(&mut browser, "#focus-problem"), "");
}

#[test]
#[ignore = "needs a Chromium"]
fn a_dropped_bandwidth_reply_is_reconciled_with_live_in_either_order() {
    let cameras = [(1, 320, 128, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(
        &cameras,
        PixelFormat::Mono8,
        "port = 0\nmax_width = 160",
        still,
    );
    let mut browser = open(&recorder, "?panel=adjustments");
    wait_for_images(&mut browser);
    drop_replies(&mut browser, "/api/bandwidth");
    // The POST was accepted but no Live answer can confirm it yet.
    browser.click("#low-bandwidth");
    browser.wait_for(
        "document.querySelector('#bandwidth-problem').textContent.includes('unconfirmed')",
    );
    assert_eq!(recorder.state()["low_bandwidth"], true);
    browser.run("window.holdLive = false; window.resumeLive(); 0");
    browser.wait_for("document.querySelector('#low-bandwidth').checked");
    assert_eq!(text(&mut browser, "#bandwidth-problem"), "");

    // This time Live confirms the mode before the POST fails.
    browser.click("#low-bandwidth");
    browser.wait_for(
        "Boolean(window.dropReply) && document.querySelector('#bandwidth-status').hidden",
    );
    browser.run("window.dropReply(); 0");
    browser.wait_for("!document.querySelector('#low-bandwidth').disabled");
    assert_eq!(
        browser.run("document.querySelector('#low-bandwidth').checked"),
        false
    );
    assert_eq!(text(&mut browser, "#bandwidth-problem"), "");
}

#[test]
#[ignore = "needs a Chromium"]
fn a_late_jpeg_cannot_return_after_another_viewer_turns_bandwidth_saving_off() {
    let cameras = [(1, 320, 128, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(
        &cameras,
        PixelFormat::Mono8,
        "port = 0\nmax_width = 160",
        still,
    );
    let mut first = open(&recorder, "?panel=adjustments");
    let mut second = open(&recorder, "");
    wait_for_images(&mut first);
    wait_for_images(&mut second);
    let original = second.run(SHOWN);
    first.click("#low-bandwidth");
    for browser in [&mut first, &mut second] {
        browser.wait_for(
            "document.querySelector('#low-bandwidth').checked &&
                         !document.querySelector('#bandwidth-status').hidden",
        );
        wait_for_images(browser);
    }
    assert_ne!(second.run(SHOWN), original);
    second.run(
        "{
        const decode = window.createImageBitmap;
        window.createImageBitmap = async (...inputs) => {
          const bitmap = await decode(...inputs);
          if (inputs[0].type === 'image/jpeg') {
            window.late = bitmap;
            const close = bitmap.close;
            bitmap.close = () => { window.finished = true; close.call(bitmap); };
            await new Promise(resolve => window.resume = resolve);
          }
          return bitmap;
        };
        const draw = CanvasRenderingContext2D.prototype.drawImage;
        CanvasRenderingContext2D.prototype.drawImage = function(image, ...args) {
          if (image === window.late) window.drewLate = true;
          return draw.call(this, image, ...args);
        };
    } 0",
    );
    second.wait_for("Boolean(window.resume)");
    first.click("#low-bandwidth");
    second.wait_for(
        "document.querySelector('#bandwidth-status').hidden &&
                     !document.querySelector('#low-bandwidth').checked",
    );
    second.run("window.resume(); 0");
    second.wait_for("Boolean(window.finished)");
    wait_for_images(&mut second);
    assert_eq!(second.run("Boolean(window.drewLate)"), false);
    assert_eq!(second.run(SHOWN), original);
}

#[test]
#[ignore = "needs a Chromium"]
fn warnings_are_listed_and_counted() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let mut recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut browser = open(&recorder, "");
    browser.click("#show-warnings");
    assert_eq!(
        browser.run("document.querySelector('#no-warnings').hidden"),
        false
    );
    let mut now = status("armed");
    now.warnings = (0..20)
        .map(|number| Warning {
            summary: format!("<b>Warning</b> {number}"),
            context: Some("camera2".into()),
            details: json!({"number": number}),
        })
        .collect();
    recorder.reporter.report(now.clone());
    browser.wait_for("document.querySelectorAll('#warning-list li').length === 16");
    assert_eq!(text(&mut browser, "#warning-count"), "20");
    let first = text(&mut browser, "#warning-list li");
    assert_eq!(first, "<b>Warning</b> 4camera2Copy JSON");
    browser.run("document.querySelector('#warning-list li:last-child').isSame = true");
    now.warnings.push(now.warnings[0].clone());
    recorder.reporter.report(now);
    browser.wait_for("document.querySelector('#warning-count').textContent === '21'");
    let kept = "document.querySelector('#warning-list li:nth-last-child(2)').isSame";
    assert_eq!(browser.run(kept), true);
    browser.press("Escape");
    assert_eq!(
        browser.run("document.querySelector('#warnings').hidden"),
        true
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn a_fifth_page_says_why_it_shows_nothing() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut pages: Vec<_> = (0..4).map(|_| open(&recorder, "")).collect();
    for page in &mut pages {
        wait_for_images(page);
    }
    let mut fifth = open(&recorder, "");
    let refused = "document.querySelector('#status').textContent
                     .startsWith('4 pages show the live images already')";
    fifth.wait_for(refused);
    pages.pop();
    wait_for_images(&mut fifth);
}

#[test]
#[ignore = "needs a Chromium"]
fn the_page_fits_a_narrow_window_and_keeps_its_theme() {
    let cameras = [(1, 64, 64, 0), (3, 64, 64, 0), (4, 64, 64, 90)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut browser = open(&recorder, "");
    browser.resize(430, 800);
    wait_for_images(&mut browser);
    let fits = "document.documentElement.scrollWidth <= innerWidth
                && [...document.querySelectorAll('main, #status-bar, #status, #pause-images')]
                   .every(element => element.scrollWidth <= element.clientWidth)";
    assert_eq!(browser.run(fits), true);
    browser.click("#pause-images");
    assert_eq!(browser.run(fits), true);
    browser.click("#pause-images");
    wait_for_images(&mut browser);
    browser.click("#display");
    assert_eq!(browser.run(fits), true);
    let colour = "getComputedStyle(document.body).backgroundColor";
    let before = browser.run(colour);
    browser.click("#theme");
    let after = browser.run(colour);
    assert_ne!(before, after);
    browser.reload();
    assert_eq!(browser.run(colour), after);
    assert_eq!(
        browser.run("document.querySelector('#adjustments').hidden"),
        false
    );
}

fn href(tab: &mut Chromium, selector: &str) -> Value {
    tab.run(&format!(
        "document.querySelector({selector:?}).getAttribute('href')"
    ))
}

#[test]
#[ignore = "needs a Chromium"]
fn modified_layout_clicks_leave_the_current_view_alone() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut tab = open(
        &recorder,
        "?layout=constructor&panel=toString&lease=private#private",
    );
    wait_for_images(&mut tab);
    assert_eq!(href(&mut tab, "[data-page=Live]"), "/?layout=grid");
    tab.click("#show-focus");
    assert_eq!(href(&mut tab, "a#large"), "/?layout=large&panel=focus");
    // Intercept the browser's default action after the layout handler, so
    // this checks each modifier without actually opening five more viewers.
    let handled = tab.run(
        "(() => {
           const link = document.querySelector('#large');
           const handled = [];
           for (const modifier of [{ctrlKey:true}, {metaKey:true}, {shiftKey:true}, {altKey:true}, {button:1}]) {
             document.addEventListener('click', event => {
               handled.push(event.defaultPrevented);
               event.preventDefault();
             }, {once:true});
             link.dispatchEvent(new MouseEvent('click', {bubbles:true, cancelable:true, ...modifier}));
           }
           return handled;
         })()"
    );
    assert_eq!(handled, json!([false, false, false, false, false]));
    let layout = "document.querySelector('#stage').dataset.layout";
    assert_eq!(tab.run(layout), "grid");
    tab.run("document.querySelector('#large').focus()");
    tab.press("Enter");
    assert_eq!(tab.run(layout), "large");
    assert_eq!(href(&mut tab, "#grid"), "/?layout=grid&panel=focus");
    tab.click("#focus .close");
    assert_eq!(href(&mut tab, "#grid"), "/?layout=grid");
}

#[test]
#[ignore = "needs a Chromium"]
fn opening_player_keeps_the_live_tab_and_its_view() {
    use cam_recorder_playback::{Collection, Player, Sources, page};
    use cam_recorder_preview::{Preview, Services};

    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let settings = crate::simulation::settings(&cameras, PixelFormat::Mono8, 200, "port = 0");
    let player = Player::new(
        Collection::open(Sources {
            watch: true,
            ..Sources::default()
        })
        .unwrap(),
    );
    let (opened, ready) = std::sync::mpsc::sync_channel(1);
    let services =
        Services::default().player(player.collection_id().to_owned(), page, move |request| {
            if request.path == "/api/recording" {
                let _ = opened.try_send(());
            }
            player.answer(request)
        });
    let started = Preview::start_with(&settings, "/run".as_ref(), services)
        .ok()
        .unwrap();
    let mut browser = Chromium::start();
    browser.open(&format!(
        "{}player?layout=large&panel=session&recording_id=private#private",
        started.preview.url()
    ));
    ready.recv_timeout(crate::recorder::PATIENCE).unwrap();
    browser.run("history.replaceState({...history.state, marker: 1}, '')");
    browser.click("#grid");
    assert_eq!(browser.run("history.state.marker"), 1);
    assert_eq!(
        href(&mut browser, "#large"),
        "/player?layout=large&panel=session"
    );
    browser.click("#large");
    assert_eq!(href(&mut browser, "a[data-page=Live]"), "/?layout=large");
    browser.click("#adjust");
    browser.click("a[data-page=Live]");
    browser
        .wait_for("location.pathname === '/' && document.querySelectorAll('.card').length === 2");
    assert_eq!(
        browser.run("location.search"),
        "?layout=large&panel=adjustments"
    );
    assert_eq!(
        browser.run("document.querySelector('#stage').dataset.layout"),
        "large"
    );
    browser.click("#native");
    browser.click("#show-focus");
    assert_eq!(
        href(&mut browser, "a[data-page=Player]"),
        "/player?layout=large"
    );
    browser.click("#display");
    browser.run("window.original = document.querySelector('.card'); 0");
    browser.click("a[href='/player?layout=large&panel=adjustments']");
    ready.recv_timeout(crate::recorder::PATIENCE).unwrap();
    assert_eq!(browser.run("location.pathname === '/' && window.original.isConnected &&
        !document.querySelector('#adjustments').hidden && document.querySelector('#native').ariaPressed === 'true'"), true);
}

#[test]
#[ignore = "needs a Chromium"]
fn focus_box_tracks_stored_pixels_in_fit_and_native_views() {
    let cameras = [(1, 160, 96, 90), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", |_, _, x, _| {
        if x % 16 < 8 { 64 } else { 192 }
    });
    let mut tab = open(&recorder, "?layout=large&panel=focus");
    wait_for_images(&mut tab);
    tab.click("#focus-enabled");
    let ready = "!document.querySelector('#focus-reset').disabled";
    tab.wait_for(ready);
    let region = || recorder.state()["focus"]["region"].clone();
    assert_eq!(region(), json!({"x":56,"y":24,"width":48,"height":48}));

    // The full image is 96 × 160 upright. Fit leaves margins at the sides.
    let center = tab.run(
        "(() => {
           const rect = document.querySelector('.card[data-selected] canvas').getBoundingClientRect();
           return [rect.x + rect.width / 2, rect.y + rect.height / 2,
                   Math.min(rect.width / 96, rect.height / 160)];
         })()",
    );
    let [x, y, scale] = [0, 1, 2].map(|i: usize| center[i].as_f64().unwrap());
    // A click outside the selection moves its centre to the target.
    // Moving up on a clockwise view moves left on the sensor.
    let above = [x, y - 40.0 * scale];
    tab.drag(above, above);
    tab.wait_for(ready);
    assert_eq!(region(), json!({"x":16,"y":24,"width":48,"height":48}));
    tab.drag([x, y], [x, y]);
    tab.wait_for(ready);
    assert_eq!(region(), json!({"x":56,"y":24,"width":48,"height":48}));

    tab.drag([x, y], [x + 9.0 * scale, y + 12.0 * scale]);
    tab.wait_for(ready);
    assert_eq!(region(), json!({"x":68,"y":15,"width":48,"height":48}));

    // On a scaled display, three CSS pixels cover six pixels of this image.
    tab.resize_scaled(1200, 800, 2.0);
    tab.click("#native");
    tab.wait_for("document.querySelector('.focus-box').getBoundingClientRect().width === 24");
    let corner = tab.run(
        "(() => {
           const rect = document.querySelector('.focus-box').getBoundingClientRect();
           return [rect.right - 2, rect.bottom - 2];
         })()",
    );
    let [x, y] = [0, 1].map(|i: usize| corner[i].as_f64().unwrap());
    tab.drag([x, y], [x + 3.0, y + 4.0]);
    tab.wait_for(ready);
    assert_eq!(region(), json!({"x":68,"y":9,"width":56,"height":54}));
    tab.press("ArrowLeft");
    tab.wait_for(ready);
    assert_eq!(region(), json!({"x":68,"y":10,"width":56,"height":54}));
    tab.press_with("ArrowRight", true);
    tab.wait_for(ready);
    let saved = json!({"x":68,"y":9,"width":56,"height":55});
    assert_eq!(region(), saved);

    // A zoom between pointer motion and release must not reinterpret a
    // pending drag in the new coordinate system.
    let center = tab.run(
        "(() => {
           const box = document.querySelector('.focus-box');
           const rect = box.getBoundingClientRect();
           box.addEventListener('pointermove', () => document.querySelector('#zoom-in').click(),
             {once:true});
           return [rect.x + rect.width / 2, rect.y + rect.height / 2];
         })()",
    );
    let [x, y] = [0, 1].map(|i: usize| center[i].as_f64().unwrap());
    tab.drag([x, y], [x + 4.0, y + 3.0]);
    tab.wait_for("document.querySelector('#zoom-scale').textContent === '125%'");
    tab.wait_for(ready);
    assert_eq!(region(), saved);

    // A resize can also be detected by the last move inside pointerup,
    // before ResizeObserver has run.
    tab.run(
        "document.querySelector('.focus-box').addEventListener('pointerup', () => {
           const canvas = document.querySelector('.card[data-selected] canvas');
           canvas.style.width = '48px';
           canvas.style.height = '80px';
         }, {capture:true, once:true}); 0",
    );
    let center = tab.run(
        "(() => {
           const rect = document.querySelector('.focus-box').getBoundingClientRect();
           return [rect.x + rect.width / 2, rect.y + rect.height / 2];
         })()",
    );
    let [x, y] = [0, 1].map(|i: usize| center[i].as_f64().unwrap());
    tab.drag([x, y], [x + 4.0, y + 3.0]);
    tab.wait_for(ready);
    assert_eq!(region(), saved);

    tab.click("#fit");
    tab.click(".card:nth-child(2) .view");
    tab.wait_for(ready);
    assert_eq!(recorder.state()["focus"]["camera"], "camera2");
    assert_eq!(region(), json!({"x":16,"y":16,"width":32,"height":32}));
    tab.click(".card:first-child .view");
    tab.wait_for(ready);
    assert_eq!(region(), json!({"x":68,"y":9,"width":56,"height":55}));
    tab.click("#focus-enabled");
    tab.wait_for("!document.querySelector('#focus-enabled').disabled");
    assert_eq!(region(), Value::Null);
    assert_eq!(
        tab.run("document.querySelector('.focus-box') === null"),
        true
    );
}

/// A tab that only watches playback still needs to know when recording takes
/// priority, even if it is waiting for its first file.
#[test]
#[ignore = "needs a Chromium"]
fn the_embedded_player_shows_recorder_state_and_a_lost_connection() {
    use crate::simulation::settings;
    use cam_recorder_playback::{Player, page};
    use cam_recorder_preview::{Preview, Services};

    let cameras = [(1, 16, 8, 0), (2, 16, 8, 0)];
    let settings = settings(&cameras, PixelFormat::Mono8, 200, "port = 0");
    let (player, publications) = Player::embedded();
    let services =
        Services::default().player(player.collection_id().to_owned(), page, move |request| {
            player.answer(request)
        });
    let mut started = Preview::start_with(&settings, "/run".as_ref(), services)
        .ok()
        .unwrap();
    let mut armed = status("armed");
    armed.capacity.outstanding_segments = 0;
    armed.publishing = 0;
    started.reporter.report(armed);
    let mut browser = Chromium::start();
    browser.open(&format!("{}player", started.preview.url()));
    browser
        .wait_for("document.querySelector('#recorder-status').textContent === 'Recorder · armed'");
    assert_eq!(text(&mut browser, "a[data-page=Live]"), "Live");
    publications.pause(true);
    started.reporter.report(status("recording"));
    browser.wait_for(
        "document.querySelector('#recorder-status').textContent.includes('Playback paused')",
    );
    started.reporter.fail();
    browser.wait_for(
        "document.querySelector('#recorder-status').textContent === 'Recorder status unavailable'",
    );
    assert!(started.preview.stop(None));
}

#[test]
#[ignore = "needs a Chromium"]
fn a_missing_settings_module_tells_the_viewer_to_reload() {
    use crate::simulation::settings;
    use cam_recorder_preview::{Preview, Services};

    let settings = settings(
        &[(1, 64, 64, 0), (2, 64, 64, 0)],
        PixelFormat::Mono8,
        200,
        "port = 0",
    );
    let services = Services::default().presentation(|_, _, _, _| false);
    let started = Preview::start_with(&settings, "/run".as_ref(), services)
        .ok()
        .unwrap();
    let mut tab = Chromium::start();
    tab.call("Network.enable", json!({}));
    tab.call(
        "Network.setBlockedURLs",
        json!({"urls": ["*/live/settings.js"]}),
    );
    tab.open(started.preview.url());
    tab.wait_for("document.querySelector('#settings-link').textContent.includes('Reload')");
    tab.wait_for("document.querySelector('#status').textContent.includes('Mode: Record')");
    assert!(text(&mut tab, "#status").contains("Reload"));
    assert_eq!(
        tab.run("document.querySelector('#low-bandwidth').disabled"),
        true
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn a_remote_viewer_can_pan_without_tuning_or_changing_the_operator_view() {
    let recorder = Recorder::start_with(
        &[(1, 64, 64, 0), (2, 640, 480, 0)],
        PixelFormat::Mono8,
        "port = 0\nmax_width = 160",
        |_, _, x, _| (x % 128) as u16 + 32,
        cam_recorder_preview::Services::default().presentation(|_, _, _, epoch| epoch == Some("7")),
    );
    // The gateway marks the root element before the page module runs.
    let remote = |role: &str| {
        let mut tab = Chromium::start();
        tab.prepare(&format!(
            "document.addEventListener('readystatechange', () =>
               document.documentElement.dataset.remote = '{role}', {{once:true}})"
        ));
        tab
    };
    let mut operator = remote("operator");
    operator.prepare(include_str!("settings.js"));
    operator.prepare("fixture.unclaimed_epoch = '7'");
    operator.open(&format!("{}?panel=focus", recorder.preview.url()));
    operator.wait_for("!byId('focus-enabled').disabled && !byId('show-settings').hidden");
    operator.click("#focus-enabled");
    operator.wait_for("!byId('focus-loupe').hidden");
    operator.run("field('clipping').click()");
    assert_eq!(
        operator.run("byId('read-only').hidden && !byId('remote-display').hidden && byId('pause-images').hidden"),
        true
    );

    let mut viewer = remote("viewer");
    viewer.prepare(
        "window.forbidden = [];
         window.byId = id => document.getElementById(id);
         const load = window.fetch;
         window.fetch = (url, options) => {
           if (String(url).startsWith('/api/tuning') || options?.method === 'POST') forbidden.push(url);
           return load(url, options);
         }",
    );
    viewer.open(&format!(
        "{}?panel=settings#settings",
        recorder.preview.url()
    ));
    wait_for_images(&mut viewer);
    assert_eq!(
        viewer.run(
            "!byId('read-only').hidden && byId('settings').hidden && byId('show-settings').hidden
             && byId('pause-images').hidden"
        ),
        true
    );
    viewer.click("#display");
    viewer.wait_for("document.querySelector('[name=clipping]').checked");
    assert_eq!(
        viewer.run(
            "byId('low-bandwidth').disabled && !byId('remote-display').hidden
             && byId('remote-quality').value === 'auto' && !byId('remote-quality').disabled
             && !byId('display-settings').querySelector('input:enabled,select:enabled,button:enabled')"
        ),
        true
    );
    viewer.run("byId('remote-quality').value = 'original'");
    viewer.click("#show-focus");
    viewer.wait_for("!byId('focus-loupe').hidden && byId('focus-enabled').disabled && byId('focus-reset').disabled");
    viewer.click(".card:nth-child(2) .view");
    viewer.wait_for("byId('focus-loupe').hidden && byId('focus-camera').textContent === 'camera2'");
    viewer.run(
        "const view = document.querySelector('.card[data-selected] .view');
         const sample = (x,y) => view.querySelector('canvas').getContext('2d').getImageData(x,y,1,1).data[0];
         Object.assign(view.style, {flex:'none', width:'192px', height:'160px'}); 0",
    );
    viewer.click("#zoom-in");
    viewer.run("view.scrollTo(0,0)");
    viewer.wait_for(
        "view.querySelector('canvas').width === 640 && sample(0,0) === 32 && sample(639,479) === 0",
    );
    assert_eq!(recorder.state()["viewport"]["revision"], 1);
    operator.click("#native");
    operator.wait_for(
        "fetch('/api/state').then(r => r.json()).then(s => s.viewport.mode === 'native')",
    );
    viewer.run("view.scrollTo(5000,5000)");
    viewer.wait_for("sample(639,479) === 159 && sample(0,0) === 0");
    assert_eq!(text(&mut viewer, "#zoom-scale"), "125%");
    assert_eq!(recorder.state()["viewport"]["camera"], "camera1");
    assert_eq!(viewer.run("forbidden"), json!([]));
}

#[test]
#[ignore = "needs a Chromium"]
fn live_zoom_shares_rotated_pixels_and_tracks_a_new_controller() {
    use crate::{
        recorder::PATIENCE,
        simulation::{Cameras, settings},
    };
    use cam_recorder_preview::{Preview, Services};
    use std::time::{Duration, Instant};

    let cameras = [(1, 800, 640, 90), (2, 64, 64, 0)];
    let settings = settings(
        &cameras,
        PixelFormat::Mono8,
        200,
        "port = 0\nmax_width = 160",
    );
    let image = Cameras::new(&settings, 1)
        .group(|_, x, _| (x % 128) as u16 + 32)
        .unwrap();
    let services = Services::default()
        .presentation(|_, _, lease, epoch| epoch == Some("7") || lease == Some("8"));
    let mut started = Preview::start_with(&settings, "/run".as_ref(), services)
        .ok()
        .unwrap();
    let mut tab = Chromium::start();
    tab.resize_scaled(1200, 800, 2.0);
    tab.prepare(include_str!("settings.js"));
    tab.prepare("fixture.unclaimed_epoch = '7'");
    tab.open(started.preview.url());
    let mut offer = |tab: &mut Chromium, condition: &str| {
        let start = Instant::now();
        while tab.run(condition) != true {
            assert!(start.elapsed() < PATIENCE, "{condition}");
            started.feed.offer(&image);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    tab.wait_for("!byId('show-settings').hidden && !byId('zoom-in').disabled");
    tab.run(
        "const view = document.querySelector('.card[data-selected] .view');
         const canvas = () => view.querySelector('canvas');
         const pixel = (x, y) => canvas().getContext('2d').getImageData(x, y, 1, 1).data[0];
         const state = () => fetch('/api/state').then(r => r.json());
         Object.assign(view.style, {flex:'none', width:'192px', height:'160px'}); 0",
    );
    offer(&mut tab, "!canvas().hidden");
    tab.click("#zoom-in");
    tab.run("view.scrollTo(0, 0)");
    offer(
        &mut tab,
        "canvas().width === 640 && pixel(0, 0) === 32 && pixel(639, 799) === 0",
    );
    assert_eq!(text(&mut tab, "#zoom-scale"), "125%");
    // At 125% with two physical pixels per CSS pixel, 640 samples span 400 CSS pixels.
    // The top left of the view is the bottom left of the stored image.
    assert_eq!(tab.run("canvas().getBoundingClientRect().width"), 400);
    tab.wait_for(
        "state().then(({viewport: v}) => {
            const cover = n => Math.ceil(n * 2 / 1.25);
            return v.scale === 1.25 && v.region.x === 0 && v.region.width === cover(view.clientHeight)
              && v.region.height === cover(view.clientWidth) && v.region.y === 640 - v.region.height;
         })",
    );
    tab.run(
        "view.scrollTo(125, 170);
         const center = () => [view.scrollLeft + view.clientWidth/2, view.scrollTop + view.clientHeight/2];
         const anchor = center()",
    );
    tab.click("#zoom-out");
    assert_eq!(
        tab.run("center().every((n, i) => Math.abs(n - anchor[i] / 1.25) < 1)"),
        true
    );
    tab.wait_for("state().then(s => s.viewport.scale === 1 && s.viewport.mode === 'native')");
    assert_eq!(text(&mut tab, "#zoom-scale"), "100%");
    // At 16×, padding the shared crop to a grid of 16 samples can
    // move the follower's center by half a viewport.
    tab.run("for (let i=0; i<14; ++i) byId('zoom-in').click(); view.scrollTo(65,49)");
    tab.wait_for("state().then(s => s.viewport.scale === 16)");
    assert_eq!(
        tab.run(
            "state().then(({viewport: {region: r}}) => {
            const [x,y] = center().map(n => n * 2 / 16);
            return Math.abs(640 - r.y - r.height/2 - x) <= 0.5
              && Math.abs(r.x + r.width/2 - y) <= 0.5;
        })"
        ),
        true
    );
    tab.click("#native");
    tab.wait_for("state().then(s => s.viewport.scale === 1)");
    tab.click("#zoom-out");
    tab.wait_for("state().then(s => s.viewport.scale === 0.8)");
    tab.click("#native");
    tab.wait_for("state().then(s => s.viewport.scale === 1)");
    tab.click("#fit");
    tab.wait_for("state().then(s => s.viewport.mode === 'fit')");

    // The operator in another tab selects a crop centered at (260, 338).
    // It must appear at (302, 260) upright, at the new 200% scale.
    tab.run("fixture.controller = 'other'; advance()");
    tab.wait_for("['zoom-in','zoom-out','fit','native'].every(id => byId(id).disabled)");
    assert_eq!(
        tab.run(
            "state().then(({session, generation, viewport}) => {
               const fields = new URLSearchParams({session, generation, revision:viewport.revision,
                 client:'other', run:fixture.version.run, lease:'8', camera:'camera1',
                 mode:'native', scale:2, region:'140,210,240,256'});
               return fetch('/api/viewport?' + fields, {method:'POST'}).then(r => r.ok);
             })",
        ),
        true
    );
    offer(
        &mut tab,
        "byId('zoom-scale').textContent === '200%' && canvas().getBoundingClientRect().width === 640
         && Math.abs(view.scrollLeft + view.clientWidth/2 - 302) < 1
         && Math.abs(view.scrollTop + view.clientHeight/2 - 260) < 1 && pixel(302, 260) === 36",
    );
    tab.run("byId('zoom-in').click()");
    assert_eq!(text(&mut tab, "#zoom-scale"), "200%");
    assert!(started.preview.stop(None));
}

#[test]
#[ignore = "needs a Chromium"]
fn live_zoom_reports_an_oversized_crop_instead_of_trimming_the_image() {
    use crate::simulation::settings;
    use cam_recorder_preview::Preview;

    // No image pool needed. Even before the first image, the browser knows
    // that the selected view at 80% would exceed the 3840 × 2160 crop limit.
    let cameras = [(1, 4096, 2304, 0), (2, 64, 64, 0)];
    let settings = settings(&cameras, PixelFormat::Mono8, 200, "port = 0");
    let started = Preview::start(&settings, "/run".as_ref()).ok().unwrap();
    let mut tab = Chromium::start();
    tab.resize_scaled(1200, 800, 4.0);
    tab.open(started.preview.url());
    tab.wait_for("Boolean(document.querySelector('.view'))");
    tab.run(
        "const view = document.querySelector('.card[data-selected] .view');
         Object.assign(view.style, {flex:'none', width:'840px', height:'480px'}); 0",
    );
    tab.click("#zoom-out");
    tab.wait_for(
        "document.querySelector('#status').textContent.includes('Too many visible pixels')",
    );
    assert_eq!(text(&mut tab, "#zoom-scale"), "Fit");
    assert_eq!(tab.run("view.hasAttribute('data-native')"), false);
    assert!(started.preview.stop(None));
}
