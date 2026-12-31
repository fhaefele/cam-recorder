//! The page in a real browser that gets answers it does not expect, or none.

use crate::{
    browser::{GAPS, SHOWN, still, text, wait_for_images},
    chromium::Chromium,
    recorder::{Recorder, post},
};
use cam_recorder_model::{CameraName, PixelFormat};
use serde_json::json;
use std::{thread, time::Duration};

const SMALL: [(u8, u64, u64, u16); 2] = [(1, 64, 48, 0), (2, 64, 48, 0)];

/// `window.answer(url, load)` can be set to change what the page gets.
/// `withHeader` changes the header of images and nothing else.
const TOOLS: &str = "{
  const load = window.fetch;
  window.asked = 0;
  window.wait = time => new Promise(done => setTimeout(done, time));
  window.fetch = (url, options) => {
    window.asked += 1;
    const next = () => load(url, options);
    return window.answer ? window.answer(url, next, options) : next();
  };
  window.withHeader = change => async (url, next) => {
    const answer = await next();
    if (!url.startsWith('/api/live') || !answer.ok) return answer;
    const old = await answer.arrayBuffer();
    const start = 4 + new DataView(old).getUint32(0);
    const header = JSON.parse(new TextDecoder().decode(new Uint8Array(old, 4, start - 4)));
    if (header.number !== null) change(header);
    const text = new TextEncoder().encode(JSON.stringify(header));
    const length = new Uint8Array(4);
    new DataView(length.buffer).setUint32(0, text.length);
    return new Response(new Blob([length, text, new Uint8Array(old, start)]));
  };
  window.open = 0;
  window.stuck = null;
  const decode = window.createImageBitmap;
  window.createImageBitmap = async (...given) => {
    if (window.stuck) await new Promise(done => window.stuck.push(done));
    const bitmap = await decode(...given);
    const close = bitmap.close;
    window.open += 1;
    bitmap.close = () => { window.open -= 1; close.call(bitmap); };
    return bitmap;
  };
}";

/// All states of the connection that the page shows from now on.
const NOTE_LINKS: &str = "window.links = new Set();
  setInterval(() => window.links.add(document.querySelector('#connection').dataset.state), 20)";

fn start(recorder: &Recorder, query: &str) -> Chromium {
    let mut browser = Chromium::start();
    browser.prepare(TOOLS);
    browser.open(&format!("{}{query}", recorder.preview.url()));
    wait_for_images(&mut browser);
    browser
}

fn link(state: &str) -> String {
    format!("document.querySelector('#connection').dataset.state === '{state}'")
}

fn all_gaps_have(part: &str) -> String {
    format!("{GAPS}.every(text => text.includes({part:?}))")
}

#[test]
#[ignore = "needs a Chromium"]
fn camera_cadence_tracks_each_live_feed_and_expires_even_while_images_arrive() {
    let cameras = [SMALL[0], SMALL[1], (3, 64, 48, 0), (4, 64, 48, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    // Send the same evidence in every answer to keep timing independent of
    // the speed of the browser and the host.
    tab.run(&format!("window.latest = {}; 0", recorder.state()));
    tab.run(
        "window.phase = 'live';
         window.cadence = n => document.querySelectorAll('.cadence')[n].textContent;
         window.answer = withHeader(header => {
           if (phase === 'images-only') {
             delete header.state;
             return;
           }
           header.state = latest;
           latest.cameras.forEach((camera, i) => {
             camera.timing = {age_ms: 0, clock_source: 'simulated-transfer',
               observed_rate_hz: 123 + i, receive_rate_hz: 127 + i, interval_stddev_ns: 150000};
           });
           latest.cameras[1].timing = {age_ms: 0, observed_rate_hz: null, receive_rate_hz: 109};
           if (phase === 'expired') latest.cameras[0].timing.age_ms = 3500;
           if (phase === 'missing') header.cameras.shift();
           if (phase === 'stale') header.cameras[0].age_ms = 3000;
         }); 0",
    );
    let fresh = "cadence(0).includes('Observed 123 Hz') && cadence(1).includes('Host receive 109 Hz')
                 && cadence(2).includes('Observed 125 Hz') && cadence(3).includes('Host receive 130 Hz')";
    tab.wait_for(fresh);
    assert_eq!(
        tab.run(
            "cadence(0).includes('Configured 200 Hz') && cadence(0).includes('Host receive 127 Hz')
             && cadence(0).includes('simulated-transfer') && cadence(0).includes('0.15 ms')
             && cadence(0).includes('64') && cadence(1).includes('Observed unavailable')"
        ),
        true
    );
    for phase in ["expired", "missing", "stale"] {
        tab.run(&format!("window.phase = '{phase}'"));
        tab.wait_for(
            "cadence(0).includes('Camera timing unavailable') && cadence(1).includes('109 Hz')",
        );
        tab.run("window.phase = 'live'");
        tab.wait_for(fresh);
    }
    // The last timing was fresh when received. Keep drawing new images
    // without new state long enough for that reading to expire on the page.
    tab.run("window.phase = 'images-only'; window.lastUpdate = performance.now()");
    tab.wait_for(
        "performance.now() - lastUpdate >= 2000
         && !document.querySelector('.card[data-stale]')
         && document.querySelectorAll('.card').length === 4
         && [...document.querySelectorAll('.card')].every(card =>
              !card.querySelector('.rate').textContent.includes('Viewing 0.0 fps')
              && card.querySelector('.cadence').textContent.includes('Camera timing unavailable'))",
    );
    tab.run("window.phase = 'live'");
    tab.wait_for(fresh);
    recorder.stall(true);
    tab.wait_for("document.querySelectorAll('[data-stale]').length === 4");
    assert_eq!(
        tab.run("!cadence(0).includes('123 Hz') && !cadence(1).includes('109 Hz')"),
        true
    );
    recorder.stall(false);
    tab.wait_for(fresh);

    // Replace one source, keeping its slot and image size.
    tab.run("window.answer = null");
    let mut next = crate::simulation::settings(&cameras, PixelFormat::Mono8, 200, "");
    next.cameras
        .get_mut(&CameraName::Camera1)
        .unwrap()
        .hardware_id = "replacement".into();
    let mut preview = recorder.finish();
    preview.replace(&next);
    tab.wait_for("document.querySelector('.caption').textContent.includes('replacement')");
    assert_eq!(
        tab.run("cadence(0).includes('Camera timing unavailable')"),
        true
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn operator_status_stays_readable_beside_the_rate_clock_and_jpeg_indicator() {
    let mut recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut status = crate::recorder::status("writer_busy");
    status.last_decline = Some("The previous recording is still being published".into());
    recorder.reporter.report(status);
    let mut browser = start(&recorder, "?panel=adjustments");
    browser.resize(810, 800);
    browser.click("#low-bandwidth");
    browser.wait_for("!document.querySelector('#bandwidth-status').hidden");
    browser.wait_for(
        "document.querySelector('#status').textContent.includes('still being published')",
    );
    let visible = "(() => {
        const bar = document.querySelector('#status-bar');
        const status = document.querySelector('#status');
        return !document.querySelector('#adjustments').hidden
          && bar.scrollWidth <= bar.clientWidth && bar.getBoundingClientRect().right <= innerWidth
          && status.clientWidth >= 200 && status.scrollWidth <= status.clientWidth
          && status.scrollHeight <= status.clientHeight
          && document.querySelector('main').clientHeight >= 400;
      })()";
    assert_eq!(browser.run(visible), true);

    browser.run(
        "window.answer = () => new Response(JSON.stringify({
            error: 'The recorder refused this connection. Close another live page and try again.'
         }), {status: 503}); 0",
    );
    browser.wait_for("document.querySelector('#status').textContent.includes('try again.')");
    assert_eq!(browser.run(visible), true);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_gap_is_named_on_its_own_camera_even_at_one_to_one() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "?layout=large");
    for mode in ["#fit", "#native"] {
        browser.click(mode);
        browser.run("window.answer = withHeader(header => header.cameras.shift()); 0");
        browser.wait_for(&format!("{GAPS}[0].includes('missing from this group')"));
        assert_eq!(browser.run(&format!("{GAPS}[1]")), "");
        assert_eq!(text(&mut browser, "#capture-rate"), "—");
        // The other camera keeps replacing its canvas during the gap.
        browser.run("window.other = document.querySelectorAll('.card canvas')[1]; 0");
        browser.wait_for("!window.other.isConnected");
        assert_eq!(
            browser.run("document.querySelectorAll('[data-stale]').length"),
            1
        );
        browser.run("window.answer = null");
        wait_for_images(&mut browser);
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn releasing_p_retires_a_comparison_even_if_its_camera_goes_missing() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "?panel=adjustments&layout=large");
    tab.run(
        "document.querySelector('[name=edges]').click();
         window.image = () => document.querySelector('.card[data-selected] canvas');
         window.marked = () => {
           const data = image().getContext('2d').getImageData(0,0,64,48).data;
           return data.some((v,i) => i%4 === 0 && v !== data[i+1]);
         }; 0",
    );
    tab.wait_for("marked()");
    tab.run("window.dispatchEvent(new KeyboardEvent('keydown', {key:'p'}))");
    tab.wait_for("!image().hidden && !marked() && document.querySelector('#status').title.includes('Peaking hidden')");
    tab.run("window.answer = withHeader(header => header.cameras.shift()); 0");
    tab.wait_for(&format!("{GAPS}[0].includes('missing from this group')"));
    assert_eq!(
        tab.run("window.dispatchEvent(new KeyboardEvent('keyup', {key:'p'})); image().hidden"),
        true
    );
    tab.run("window.answer = null");
    tab.wait_for("!image().hidden && marked()");
}

#[test]
#[ignore = "needs a Chromium"]
fn the_viewing_rate_starts_over_after_a_stale_image() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "?panel=adjustments");
    let automatic = "[...document.querySelectorAll('#auto-hdr, #auto-clahe')]";
    browser.run(
        "window.viewing = () => [...document.querySelectorAll('.card .rate')]
           .map(rate => Number(rate.textContent.match(/Viewing ([0-9.]+) fps/)[1])); 0",
    );
    let live = "viewing().length === 2 && viewing().every(rate => rate > 0)";
    browser.wait_for(live);
    browser.wait_for(&format!("{automatic}.every(button => !button.disabled)"));

    // Keep delivering distinct groups, but the first camera's image is already old.
    browser.run("window.answer = withHeader(header => header.cameras[0].age_ms = 2000); 0");
    browser.wait_for("document.querySelector('.card').hasAttribute('data-stale')");
    assert_eq!(text(&mut browser, "#capture-rate"), "—");
    assert_eq!(
        browser.run(&format!("{automatic}.every(button => button.disabled)")),
        true
    );
    let rates = browser.run("viewing()");
    assert_eq!(rates[0].as_f64(), Some(0.0));
    assert!(rates[1].as_f64().unwrap() > 0.0);

    // Read the first fresh image before more images can establish a new rate.
    browser.run(
        "new MutationObserver((changes, observer) => {
           if (!document.querySelector('.card').hasAttribute('data-stale')) {
             window.firstRate = viewing()[0];
             observer.disconnect();
           }
         }).observe(document.querySelector('.card .view'), {childList: true});
         window.answer = null",
    );
    browser.wait_for("window.firstRate !== undefined");
    assert_eq!(browser.run("window.firstRate").as_f64(), Some(0.0));
    browser.wait_for(live);
    browser.wait_for(&format!("{automatic}.every(button => !button.disabled)"));

    browser.run("window.answer = () => Promise.reject(TypeError('disconnected')); 0");
    browser.wait_for(&link("lost"));
    assert_eq!(browser.run("viewing()"), json!([0, 0]));
    browser.run("window.answer = null");
    browser.wait_for(&link("connected"));
    browser.wait_for(live);
}

#[test]
#[ignore = "needs a Chromium"]
fn an_answer_that_contradicts_the_request_is_not_shown() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "");
    let shown = browser.run(SHOWN);
    for (change, problem) in [
        ("header.cameras[1].name = 'camera9'", "other cameras"),
        ("header.cameras[1].name = 'camera1'", "other cameras"),
        ("header.cameras[1].image = 0", "the same image"),
        ("header.cameras[1].image = 7", "an image is missing"),
        ("header.cameras[1].step = 2", "the size of its camera"),
        ("header.cameras[1].region.width = 32", "another part"),
        ("header.cameras[1].age_ms = null", "the age of an image"),
        ("header.cameras[1].age_ms = -5000", "the age of an image"),
        ("header.number = 1", "old images"),
        ("delete header.display_version", "the display settings"),
    ] {
        browser.run(&format!(
            "window.answer = withHeader(header => {{ {change}; }}); 0"
        ));
        browser.wait_for(&all_gaps_have(problem));
        assert_eq!(text(&mut browser, "#capture-rate"), "—");
        assert_eq!(browser.run(&link("connected")), true, "{change}");
        assert_eq!(browser.run(SHOWN), shown, "{change}");
        browser.run("window.answer = null");
        wait_for_images(&mut browser);
    }
    // Nothing is known about these answers, so they count as none.
    for change in ["header.waited_ms = null", "delete header.session"] {
        browser.run(&format!(
            "window.answer = withHeader(header => {{ {change}; }}); 0"
        ));
        browser.wait_for(&link("lost"));
        assert_eq!(text(&mut browser, "#capture-rate"), "—");
        browser.run("window.answer = null");
        wait_for_images(&mut browser);
    }
    // Another order is no contradiction.
    browser.run("window.answer = withHeader(header => header.cameras.reverse()); 0");
    thread::sleep(Duration::from_millis(1500));
    wait_for_images(&mut browser);
    assert_eq!(browser.run(SHOWN), shown);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_decoder_that_is_stuck_is_named_and_everything_else_goes_on() {
    let mut recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "");
    browser.run(NOTE_LINKS);
    browser.run("window.stuck = []; 0");
    browser.wait_for(&all_gaps_have("does not decode the images"));
    assert_eq!(browser.run("[...window.links]"), json!(["connected"]));
    recorder
        .reporter
        .report(crate::recorder::status("disarmed"));
    browser.wait_for("document.querySelector('#status').textContent.includes('disarmed')");
    // Even after the timeout and more answers, only the first group waits.
    browser.run("window.afterTimeout = window.asked");
    browser.wait_for("window.asked >= window.afterTimeout + 5");
    assert_eq!(browser.run("window.stuck.length"), 2);

    browser.run("for (const go of window.stuck) go(); window.stuck = null");
    wait_for_images(&mut browser);
    recorder.stall(true);
    // Also what came too late gives its memory back.
    browser.wait_for("window.open === 0");
}

/// Every group has another brightness.
#[test]
#[ignore = "needs a Chromium"]
fn images_that_cannot_be_drawn_leave_the_group_before_in_place() {
    let shade = |group: u64, _: CameraName, _: usize, _: usize| 20 * group as u16 + 10;
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", shade);
    let mut browser = start(&recorder, "");
    browser.run(
        "window.mixed = 0;
         window.looks = 0;
         (function look() {
           const [first, second] = [...document.querySelectorAll('.card canvas')]
             .map(canvas => canvas.getContext('2d').getImageData(5, 5, 1, 1).data[0]);
           window.looks += 1;
           if (first !== second) window.mixed += 1;
           requestAnimationFrame(look);
         })();
         window.draw = CanvasRenderingContext2D.prototype.drawImage;
         window.count = 0;
         CanvasRenderingContext2D.prototype.drawImage = function (...given) {
           window.count += 1;
           if (window.count % 2 === 0) throw new DOMException('no memory', 'InvalidStateError');
           return window.draw.apply(this, given);
         }; 0",
    );
    browser.wait_for(&all_gaps_have("no memory"));
    browser.run("CanvasRenderingContext2D.prototype.drawImage = window.draw; 0");
    wait_for_images(&mut browser);
    browser.wait_for("window.looks > 100");
    assert_eq!(browser.run("window.mixed"), 0);
    recorder.stall(true);
    browser.wait_for("window.open === 0");
}

#[test]
#[ignore = "needs a Chromium"]
fn an_answer_that_stops_is_given_up_and_a_slow_one_is_not() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "");
    browser.run(NOTE_LINKS);
    // Disturb only Live. A Settings probe can run at the same time and
    // must not count as one of the slow image packets.
    browser.run(
        "window.progress = [];
         window.note = what => progress.push([Math.round(performance.now()), what]);
         window.liveOnly = answer => (url, next, options) =>
           url.startsWith('/api/live?') ? answer(next, options) : next();
         import('/live/connection.js').then(({Connection}) => {
           const ask = Connection.prototype.ask;
           Connection.prototype.ask = async function () {
             try { return await ask.call(this); }
             catch (error) { note(String(error)); throw error; }
           };
         })",
    );
    // Each successful answer takes 2.4 seconds, with a chunk every 300 ms.
    // Passing through a refusal keeps its status and the page's retry logic.
    browser.run(
        "window.slow = 0;
         window.answer = liveOnly(async next => {
           note('request');
           const answer = await next();
           note(answer.status);
           if (!answer.ok) return answer;
           const bytes = new Uint8Array(await answer.arrayBuffer());
           const size = Math.ceil(bytes.length / 8);
           let start = 0;
           return new Response(new ReadableStream({async pull(stream) {
             await wait(300);
             note('chunk');
             stream.enqueue(bytes.slice(start, start += size));
             if (start >= bytes.length) { window.slow += 1; stream.close(); }
           }}), {status: answer.status});
         }); 0",
    );
    browser.wait_for("window.slow >= 3");
    assert_eq!(
        browser.run("[...window.links]"),
        json!(["connected"]),
        "Live events in milliseconds: {}",
        browser.run("window.progress")
    );
    let gaps = browser.run(GAPS);
    let gap = gaps[0].as_str().unwrap();
    assert!(gap.starts_with("Not live · no new images"), "{gap}");

    // One that stops in the middle holds up nothing for long.
    browser.run(
        "window.ended = 0;
         window.answer = liveOnly((next, {signal}) => new Response(new ReadableStream({start(stream) {
           stream.enqueue(new Uint8Array(9));
           const start = performance.now();
           signal.addEventListener('abort', () => { window.ended ||= performance.now() - start; stream.error(signal.reason); });
         }}))); 0",
    );
    browser.wait_for(&link("lost"));
    browser.wait_for("window.ended > 0");
    let ended = browser.run("window.ended").as_f64().unwrap();
    assert!((2500.0..6000.0).contains(&ended), "after {ended} ms");
    browser.run("window.answer = null");
    wait_for_images(&mut browser);
    browser.wait_for(&link("connected"));
}

#[test]
#[ignore = "needs a Chromium"]
fn a_tab_in_the_background_asks_for_nothing_and_comes_back_without_a_false_alarm() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "");
    browser.run(
        "window.isHidden = true;
         Object.defineProperty(document, 'hidden', {get: () => window.isHidden});
         document.dispatchEvent(new Event('visibilitychange'))",
    );
    thread::sleep(Duration::from_millis(600));
    let asked = browser.run("window.asked");
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(browser.run("window.asked"), asked);
    assert_eq!(recorder.state()["clients"], 0, "its place is free");
    let back = browser.run(&format!(
        "(() => {{ window.isHidden = false;
           document.dispatchEvent(new Event('visibilitychange'));
           return [document.querySelector('#connection').dataset.state, {GAPS}[0]]; }})()"
    ));
    assert_eq!(back[0], "connected");
    let gap = back[1].as_str().unwrap();
    assert!(
        gap.starts_with("Not live · no new images · last image "),
        "{gap}"
    );
    wait_for_images(&mut browser);
}

#[test]
#[ignore = "needs a Chromium"]
fn an_enlarged_image_does_not_pass_for_native_pixels() {
    let cameras = [(1, 1600, 1500, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "?layout=large");
    browser.run(
        "window.answer = async (url, next) => {
           if (url.includes('crop=')) await wait(1500);
           return next();
         }; 0",
    );
    browser.click("#native");
    let gap = "document.querySelector('.card[data-selected] .gap').textContent";
    browser.wait_for(&format!("/nlarged, not 1:1/.test({gap})"));
    browser.run("window.answer = null");
    let width = "document.querySelector('.card[data-selected] canvas').width";
    browser.wait_for(&format!("{width} === 1600 && {gap} === ''"));

    // The keyboard moves the image, and its pixels follow.
    let view = "document.querySelector('.card[data-selected] .view')";
    browser.run(&format!("{view}.scrollTo(0, 0); {view}.focus()"));
    for _ in 0..12 {
        browser.press("d");
        browser.press("s");
    }
    let corner = i32::from(still(0, CameraName::Camera1, 1599, 1499) & 255);
    browser.wait_for(&format!(
        "document.querySelector('.card[data-selected] canvas').getContext('2d')
           .getImageData(1599, 1499, 1, 1).data[0] === {corner}"
    ));
}

#[test]
#[ignore = "needs a Chromium"]
fn a_late_display_reply_does_not_undo_another_pages_change() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "?panel=adjustments");
    browser.run(
        "window.answer = async (url, next) => {
           if (url.startsWith('/api/live')) {
             window.version = Number(new URL(url, location.href).searchParams.get('version'));
           }
           const answer = await next();
           if (url.startsWith('/api/display')) await new Promise(done => window.releaseDisplayReply = done);
           return answer;
         }; 0",
    );
    browser.run("document.querySelector('[name=edges]').scrollIntoView({block: 'nearest'})");
    browser.click("[name=edges]");
    // The release button is already available as window.release. Wait for the
    // callback installed only after the recorder answered the first POST.
    browser.wait_for("typeof window.releaseDisplayReply === 'function'");
    let first = recorder.state();
    assert_eq!(first["display"]["camera1"]["edges"], true);
    let session = first["session"].as_str().unwrap();
    let target =
        format!("/api/display?session={session}&camera=camera1&settings={{%22clipping%22:true}}");
    let version = post(recorder.port, &target).json()["version"]
        .as_u64()
        .unwrap();
    // The next live request acknowledges the other page's change.
    browser.wait_for(&format!("window.version >= {version}"));
    browser.run("window.releaseDisplayReply(); 0");
    browser.wait_for("document.querySelector('#display-progress').textContent === ''");
    assert_eq!(text(&mut browser, "#display-problem"), "");
    assert_eq!(
        browser.run("document.querySelector('[name=edges]').checked"),
        false
    );
    assert_eq!(
        browser.run("document.querySelector('[name=clipping]').checked"),
        true
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn images_without_the_last_display_settings_are_named() {
    let dark = |_: u64, _: CameraName, _: usize, _: usize| 5;
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", dark);
    let mut browser = start(&recorder, "?panel=adjustments");
    browser.run(
        "window.answer = async (url, next) => {
           if (url.startsWith('/api/display')) await wait(400);
           return next();
         };
         window.wrong = 0;
         window.named = 0;
         (function look() {
           const isOn = document.querySelector('[name=hdrEnabled]').checked;
           const isNamed = document.querySelector('#display-progress').textContent !== '';
           const sample = document.querySelector('#stage .card[aria-label=camera1] canvas').getContext('2d')
             .getImageData(5, 5, 1, 1).data[0];
           if (isNamed) window.named += 1;
           else {
             if (isOn ? sample <= 5 : sample !== 5) window.wrong += 1;
             window.sampledHdr = isOn;
           }
           requestAnimationFrame(look);
         })(); 0",
    );
    // Also if another page has made the change. Without new images it stays so.
    let session = recorder.state()["session"].as_str().unwrap().to_owned();
    let progress = "document.querySelector('#display-progress').textContent";
    for is_on in [true, false] {
        recorder.stall(true);
        // The last group can still be in work, and would get the new settings.
        browser.wait_for("document.querySelectorAll('[data-stale]').length === 2");
        let target = format!(
            "/api/display?session={session}&camera=camera1&settings={{%22hdrEnabled%22:{is_on}}}"
        );
        assert_eq!(post(recorder.port, &target).status, 200);
        browser.wait_for(&format!(
            "{progress} !== '' && document.querySelector('[name=hdrEnabled]').checked === {is_on}"
        ));
        recorder.stall(false);
        // Clearing the progress message can precede the next animation frame.
        browser.wait_for(&format!(
            "{progress} === '' && window.sampledHdr === {is_on}"
        ));
        assert_eq!(browser.run("window.wrong"), 0);
    }

    browser.run("window.named = 0");
    browser.click("[name=hdrEnabled]");
    browser.wait_for(
        "window.named > 5 && document.querySelector('#display-progress').textContent === ''",
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(browser.run("window.wrong"), 0);

    // A lost request is named, and the form shows what holds.
    browser.run("window.answer = (url, next) => url.startsWith('/api/display') ? Promise.reject(TypeError('gone')) : next(); 0");
    browser.click("[name=hdrEnabled]");
    browser.wait_for("document.querySelector('#display-problem').textContent !== ''");
    let problem = text(&mut browser, "#display-problem");
    assert_eq!(
        problem,
        "The change was not accepted: the recorder does not answer"
    );
    assert_eq!(
        browser.run("document.querySelector('[name=hdrEnabled]').checked"),
        true
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn the_last_images_are_not_live_even_when_they_arrive_with_the_outcome() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut browser = start(&recorder, "");
    let mut state = recorder.state();
    state["is_over"] = true.into();
    // Read the labels when the canvases change, before the next periodic update.
    browser.run(&format!(
        "window.answer = withHeader(header => header.state = {state});
         new MutationObserver((changes, observer) => {{
           if ({over}) {{
             window.lastLabels = {GAPS};
             observer.disconnect();
           }}
         }}).observe(document.querySelector('.card canvas').parentNode, {{childList: true}}); 0",
        over = link("over")
    ));
    browser.wait_for("Boolean(window.lastLabels)");
    let labels = browser.run("window.lastLabels");
    let labels = labels.as_array().unwrap();
    assert_eq!(labels.len(), SMALL.len());
    for label in labels {
        assert!(
            label
                .as_str()
                .unwrap()
                .starts_with("Not live · the session is over"),
            "{label}"
        );
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn a_new_generation_clears_the_view_and_discards_late_decodes_and_answers() {
    replace_cameras_during_decode(false);
}

#[test]
#[ignore = "needs a Chromium"]
fn a_new_generation_keeps_the_warning_until_the_decoder_recovers() {
    replace_cameras_during_decode(true);
}

fn replace_cameras_during_decode(wait_for_timeout: bool) {
    use crate::{
        recorder::PATIENCE,
        simulation::{Cameras, settings},
    };
    use cam_recorder_preview::{Generation, Preview};
    use std::time::Instant;

    let first = settings(&SMALL, PixelFormat::Mono8, 200, "port = 0");
    let mut started = Preview::start(&first, "/run".as_ref()).ok().unwrap();
    let mut browser = Chromium::start();
    browser.prepare(TOOLS);
    browser.open(&format!("{}?panel=adjustments", started.preview.url()));
    let mut offer_until = |browser: &mut Chromium,
                           generation,
                           images: &cam_recorder_images::ImageLease,
                           condition| {
        let start = Instant::now();
        while browser.run(condition) != true {
            assert!(start.elapsed() < PATIENCE, "{condition}");
            started.feed.offer_for(generation, images, Instant::now());
            thread::sleep(Duration::from_millis(5));
        }
    };
    let old = Cameras::new(&first, 1).group(|_, _, _| 77).unwrap();
    offer_until(
        &mut browser,
        Generation::INITIAL,
        &old,
        "document.querySelectorAll('.card canvas:not([hidden])').length === 2",
    );
    browser.click(".card:nth-child(2) .view");
    browser.click("#native");
    browser.run(
        "fetch('/api/live?client=late').then(r => r.arrayBuffer()).then(b => { window.old = b; })",
    );
    browser.run("window.stuck = []; 0");
    offer_until(
        &mut browser,
        Generation::INITIAL,
        &old,
        "window.stuck.length === 2",
    );
    let warning = all_gaps_have("does not decode the images");
    if wait_for_timeout {
        browser.wait_for(&warning);
    }

    // Same names, but a different orientation even for the image of unchanged size.
    let cameras = [(1, 64, 48, 90), (2, 32, 16, 180), (4, 32, 32, 0)];
    let next = settings(&cameras, PixelFormat::Mono12, 200, "");
    let generation = started.preview.replace(&next);
    browser.wait_for("document.querySelectorAll('.card').length === 3");
    assert_eq!(browser.run(SHOWN), json!([null, null, null]));
    if wait_for_timeout {
        assert_eq!(browser.run(&warning), true);
    }
    assert_eq!(text(&mut browser, "#adjusted-camera"), "camera2");
    assert_eq!(
        browser.run("document.querySelector('#auto-clahe').disabled"),
        true
    );
    assert_eq!(
        browser.run("document.querySelector('#native').ariaPressed"),
        "true"
    );
    assert_eq!(
        browser.run(
            "document.querySelector('#histogram').getContext('2d')
        .getImageData(0,0,256,48).data.some(Boolean)"
        ),
        false
    );
    browser.run(
        "window.draws = 0; window.released = 0;
        const draw = CanvasRenderingContext2D.prototype.drawImage;
        CanvasRenderingContext2D.prototype.drawImage = function (...args) {
          window.draws++; return draw.apply(this, args);
        };
        const close = ImageBitmap.prototype.close;
        ImageBitmap.prototype.close = function () { window.released++; close.call(this); };
        for (const go of window.stuck) go(); window.stuck = null",
    );
    browser.wait_for("window.released === 2");
    assert_eq!(browser.run("window.draws"), 0);

    // Replay a complete old packet, including its descriptions.
    browser.run(
        "window.cards = [...document.querySelectorAll('.card')];
        window.replayed = 0;
        window.answer = () => { window.replayed++; return new Response(window.old); }; 0",
    );
    browser.wait_for("window.replayed >= 2");
    assert_eq!(
        browser.run("window.cards.every(card => card.isConnected)"),
        true
    );
    browser.run("window.answer = null");
    let new = Cameras::new(&next, 1)
        .group(|_, x, _| (100 + x as u16) << 4)
        .unwrap();
    offer_until(
        &mut browser,
        generation,
        &new,
        "document.querySelectorAll('.card canvas:not([hidden])').length === 3
         && !document.querySelector('.card .gap:not([hidden])')",
    );
    let shown = browser.run(SHOWN);
    assert_eq!(shown[0]["width"], 48);
    assert_eq!(shown[0]["height"], 64);
    assert_eq!(shown[0]["samples"][48], 101);
    assert_eq!(shown[1]["samples"][0], 131);
    assert_eq!(shown[2]["samples"][0], 100);
}

#[test]
#[ignore = "needs a Chromium"]
fn sparse_focus_samples_remain_visible_without_a_line_across_the_gaps() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "?panel=focus");
    tab.run(
        "window.point = 0;
         window.answer = withHeader(header => {
           window.intercepted = true;
           const sample = header.cameras[0]?.focus;
           if (!sample) return;
           const ratio = 53 - window.point;
           Object.assign(sample, {score: 1, peak: 100 / ratio, quality: 'reliable',
             time_ms: window.point * 250, sweep: 'confirmed', relative_percent: ratio});
         }); 0",
    );
    // Let the last unmodified request finish before enabling focus.
    tab.wait_for("window.intercepted");
    tab.click("#focus-enabled");
    // A reply can be skipped during decoding or while focus is pending.
    // Repeat its source time until the panel shows that point's ratio.
    for point in 0..4 {
        tab.run(&format!("window.point = {point}"));
        let ratio = 53 - point;
        tab.wait_for(&format!(
            "document.querySelector('#focus-ratio').textContent === '{ratio}.0%'"
        ));
    }
    // All four dots must survive even at a fraction of the preview target.
    // The sample row is half way between zero and the dashed peak line.
    let marks = tab.run(
        "(() => {
           const plot = document.querySelector('#focus-history');
           const row = plot.getContext('2d').getImageData(0, plot.height/2, plot.width, 1).data;
           const hits = Array.from({length:plot.width}, (_,x) => row[4*x+1] > 200);
           return hits.filter((hit,x) => hit && !hits[x-1]).length;
         })()",
    );
    assert_eq!(marks, 4);
}

#[test]
#[ignore = "needs a Chromium"]
fn focus_values_require_a_fresh_matching_sample_even_after_a_late_reset() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", |_, camera, x, _| {
        if camera == CameraName::Camera2 {
            1
        } else if x % 16 < 8 {
            64
        } else {
            192
        }
    });
    let mut first = start(&recorder, "?panel=focus");
    first.click("#focus-enabled");
    // A stationary test chart can establish a stable score, never a lens sweep.
    let peak = "document.querySelector('#focus-peak').textContent !== '—'
        && document.querySelector('#focus-ratio').textContent === '—'
        && !document.querySelector('#focus-loupe').hidden
        && !document.querySelector('#focus-history').hidden";
    let empty =
        "[...document.querySelectorAll('#focus-values dd')].every(d => d.textContent === '—')
         && document.querySelector('#focus-loupe').hidden
         && document.querySelector('#focus-history').hidden";
    first.wait_for(peak);
    assert_eq!(text(&mut first, "#focus-quality"), "Reliable");
    assert!(text(&mut first, "#focus-age").ends_with(" ms"));
    for change in [
        "header.cameras.shift()",
        "delete header.cameras[0].focus",
        "if (header.cameras[0].focus) header.cameras[0].focus.revision = '0'",
    ] {
        first.run(&format!(
            "window.answer = withHeader(header => {{ {change}; }}); 0"
        ));
        first.wait_for(empty);
        first.run("window.answer = null");
        first.wait_for(peak);
    }
    recorder.stall(true);
    first.wait_for("document.querySelector('.card').hasAttribute('data-stale')");
    assert_eq!(first.run(empty), true);
    recorder.stall(false);
    first.wait_for(peak);

    // Keep the accepted reset reply in flight. A second viewer changes the camera.
    let mut second = start(&recorder, "?panel=focus");
    second.wait_for(peak);
    second.run(
        "window.answer = (url, next) => {
           if (url.startsWith('/api/live')) {
             window.seenVersion = Number(new URL(url, location.href).searchParams.get('version'));
           }
           return next();
         }; 0",
    );
    first.run(
        "window.answer = async (url, next) => {
           if (url.startsWith('/api/live')) {
             window.seenVersion = Number(new URL(url, location.href).searchParams.get('version'));
           }
           const response = await next();
           if (url.startsWith('/api/focus?')) {
             window.reset = new URL(url, location.href).searchParams.get('reset');
             await new Promise(resolve => window.resume = resolve);
           }
           return response;
         }; 0",
    );
    first.click("#focus-reset");
    first.wait_for("window.reset === 'true'");
    assert_eq!(first.run(empty), true);
    // Queue a key against the old region. Once the second tab takes over
    // it must not be sent with the other viewer's revision.
    first.run(
        "document.querySelector('.focus-box').dispatchEvent(
           new KeyboardEvent('keydown', {key: 'ArrowRight'})); 0",
    );
    // The second page needs the new revision to make a valid edit.
    second.wait_for(&format!(
        "window.seenVersion >= {}",
        recorder.state()["version"]
    ));
    second.click(".card:nth-child(2) .view");
    second.wait_for("document.querySelector('#focus-quality').textContent === 'Too dark'");
    assert_eq!(text(&mut second, "#focus-peak"), "—");
    first.wait_for(&format!(
        "window.seenVersion >= {}",
        recorder.state()["version"]
    ));
    first.run("window.resume(); 0");
    first.wait_for("document.querySelector('#focus-state').textContent === 'Measuring camera2'");
    assert_eq!(text(&mut first, "#focus-problem"), "");
    assert_eq!(first.run(empty), true);
    assert_eq!(recorder.state()["focus"]["camera"], "camera2");
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_live_bounds_push_and_resumes_polling_the_confirmed_grid() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let reports = tab.run(
        r#"import('/live/connection.js').then(async ({Connection}) => {
          const wish = {independent: 1, quality: 'auto'};
          const live = new Connection({wish: () => wish, changed() {}});
          live.remote = true;
          const packet = n => {
            const header = {parts: [], session: 'cafe-20', generation: '2', number: n, waited_ms: 0};
            if (n === null) header.state = {generation: '2', version: 9, target_rate_hz: 30, frame_rate_hz: 60};
            const data = new TextEncoder().encode(JSON.stringify(header));
            const wire = new Uint8Array(4 + data.length);
            new DataView(wire.buffer).setUint32(0, data.length);
            wire.set(data, 4);
            return wire.buffer;
          };
          const sent = [];
          let socket;
          window.WebSocket = class {
            constructor(url) { this.url = url; socket = this; }
            send(value) { sent.push(value); }
            close() { this.closed = true; }
          };
          Object.defineProperty(document, 'hidden', {value: true, configurable: true});
          document.dispatchEvent(new Event('visibilitychange'));
          delete document.hidden;
          document.dispatchEvent(new Event('visibilitychange'));
          let handshake;
          live.receive = async url => {
            handshake = new URL(url, location).searchParams.get('quality');
            return packet(null);
          };
          const hello = await live.ask();
          live.take(hello.header.state, hello.made);
          const first = live.ask();
          socket.onopen();
          const start = performance.now();
          for (const n of [10, 15, 20]) socket.onmessage({data: packet(n)});
          const a = await first;
          const initial = socket;
          live.quality.factor = 2;
          const b = await live.ask();
          live.quality.factor = 1;
          const c = await live.ask();
          const stayed = socket === initial && !socket.closed;
          const samples = live.quality.intervals.length;
          live.seen = c.header.number;
          const pending = live.ask().catch(() => null);
          socket.onclose();
          const ended = await pending;
          const queries = [];
          live.receive = async url => {
            queries.push(new URL(url, location).searchParams);
            return packet(21);
          };
          await live.ask();
          wish.crop = 'camera1:0,0,20,20';
          await live.ask();
          delete wish.crop;
          wish.quality = 'original';
          await live.ask();
          return [handshake, socket.url === 'wss://' + location.host + '/api/stream',
            sent[0].endsWith('&session=cafe-20&generation=2&seen=0&version=9&independent=1&quality=4'),
            stayed, sent.slice(1), [a,b,c].map(reply => reply.header.number),
            c.made <= start, ended, socket.closed, queries[0].get('seen'),
            queries.map(query => query.get('quality')), samples];
        })"#,
    );
    assert_eq!(
        reports,
        json!([
            "1",
            true,
            true,
            true,
            ["1:2", "2:1", "3"],
            [10, 15, 20],
            true,
            null,
            true,
            "20",
            ["1", null, null],
            0
        ])
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_live_auto_follows_delivered_grids_and_waits_after_a_failed_upgrade() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let report = tab.run(
        r#"import('/live/connection.js').then(async ({Connection}) => {
          let now = 0, number = 0, generation = '1';
          performance.now = () => now;
          const live = new Connection({wish: () => ({quality: 'auto'}), changed() {}});
          live.remote = true;
          live.retry = Infinity; // Exercise the same policy over HTTPS.
          const requests = [];
          live.receive = async url => {
            const factor = new URL(url, location).searchParams.get('quality');
            if (requests.at(-1) !== factor) requests.push(factor);
            const header = {parts: [], session: 'ab', generation, number: ++number, waited_ms: 0};
            if (generation !== live.generation) {
              header.state = {generation, version: 1, target_rate_hz: 30, frame_rate_hz: 60};
              header.number = null;
            }
            const data = new TextEncoder().encode(JSON.stringify(header));
            const wire = new Uint8Array(4 + data.length);
            new DataView(wire.buffer).setUint32(0, data.length);
            wire.set(data, 4);
            return wire.buffer;
          };
          const receive = async (count, interval) => {
            for (let i = 0; i < count; i++) {
              now += interval;
              const answer = await live.ask();
              if (answer.header.state) live.take(answer.header.state, answer.made);
            }
            return live.quality.factor;
          };
          await receive(1, 0); // state establishes the generation
          const results = [
            await receive(19, 52), // keep useful detail at 19 grids per second
            await receive(6, 33),  // try the next size
            await receive(7, 84),  // too slow, step back
            await receive(60, 33), // no immediate second attempt
            await receive(1, 21000), // one isolated stall
            await receive(6, 33),
            await receive(7, 33), // fast link reaches the original
            await receive(7, 65), // full packets cut delivery to 15 per second
            await receive(60, 33),
          ];
          generation = '2';
          results.push(await receive(1, 0), await receive(7, 33));
          return [results, requests];
        })"#,
    );
    assert_eq!(
        report,
        json!([
            [4, 2, 4, 4, 4, 2, 1, 2, 2, 4, 2],
            ["1", "4", "2", "4", "2", "1", "2", "4"]
        ])
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_live_auto_reduces_detail_only_after_sustained_moderate_delay() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let report = tab.run(
        r#"import('/live/connection.js').then(({Connection}) => {
          let now = 0;
          performance.now = () => now;
          const {quality} = new Connection({});
          const receive = (count, interval, waited = 0, capture = 60) => {
            for (let i = 0; i < count; i++) quality.observe(now += interval, waited, 30, capture);
            return quality.factor;
          };
          receive(1, 0);
          const transient = [
            receive(12, 40), receive(6, 33), // short slowdown, then recovery
            receive(12, 40), receive(6, 60, 60), // the recorder waited
            receive(24, 50, 0, 20), // the camera delivers 20 fps
            receive(24, 36), // near target
          ];
          const sustained = [
            receive(17, 40), receive(1, 40), // 25 fps at full size
            receive(61, 33), // wait before retrying full size
            receive(18, 45), // 22 fps even at half size
            receive(24, 45), // preserve the coarser overview
          ];
          return [transient, sustained];
        })"#,
    );
    assert_eq!(report, json!([[1, 1, 1, 1, 1, 1], [1, 2, 2, 4, 4]]));
}

#[test]
#[ignore = "needs a Chromium"]
fn remote_live_does_not_charge_a_slow_camera_for_the_wait_between_packets() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let report = tab.run(
        r#"import('/live/connection.js').then(async ({Connection}) => {
          let now = 0;
          performance.now = () => now;
          let sockets = 0;
          window.WebSocket = class {
            constructor() { sockets++; throw Error('unexpected stream'); }
          };
          const run = async (rate, idle) => {
            const live = new Connection({wish: () => ({quality: 'auto'}), changed() {}});
            live.remote = true;
            live.session = 'cafe-20';
            const state = {generation: '2', version: 1, frame_rate_hz: 60, target_rate_hz: rate};
            live.take(state, now);
            let greatest = 0, polls = 0;
            live.receive = async () => {
              now += 510;
              const number = ++polls % 2 && idle ? null : polls;
              const header = {parts: [], session: live.session, generation: '2', number,
                waited_ms: 500, capture_rate_hz: rate};
              const data = new TextEncoder().encode(JSON.stringify(header));
              const wire = new Uint8Array(4 + data.length);
              new DataView(wire.buffer).setUint32(0, data.length);
              wire.set(data, 4);
              return wire.buffer;
            };
            for (let n = 0; n < 36; n++) {
              const reply = await live.ask();
              greatest = Math.max(greatest, now - reply.made);
              // The preview target is raised, but the source is still slow.
              if (n === 0) live.take({...state, version: 2, target_rate_hz: 30}, now);
            }
            return [live.quality.factor, greatest];
          };
          return [await run(2, false), await run(1, true), sockets];
        })"#,
    );
    assert_eq!(report, json!([[1, 10], [1, 10], 0]));
}

#[test]
#[ignore = "needs a Chromium"]
fn only_a_timeout_partway_through_an_online_auto_image_reduces_the_grid() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let report = tab.run(
        r#"import('/live/connection.js').then(async ({Connection}) => {
          const wish = {quality: 'auto'};
          const live = new Connection({wish: () => wish});
          live.remote = true;
          let stop;
          const schedule = window.setTimeout;
          window.setTimeout = (action, delay) => {
            if (delay === 10000) stop = action;
            else return schedule(action, delay);
          };
          const interrupted = async (online, image) => {
            Object.defineProperty(navigator, 'onLine', {value: online, configurable: true});
            window.fetch = async (url, {signal}) => {
              const header = new TextEncoder().encode(JSON.stringify({
                number: image ? 10 : null, parts: image ? [128] : []
              }));
              const chunks = [Uint8Array.of(0, 0), Uint8Array.of(0, header.length, ...header)];
              if (image) chunks.push(Uint8Array.of(137));
              return new Response(new ReadableStream({
                pull(controller) {
                  if (chunks.length) controller.enqueue(chunks.shift());
                  else { stop(); controller.error(signal.reason); }
                }
              }));
            };
            await live.ask().catch(() => {});
            return live.quality.factor;
          };
          const steps = [await interrupted(true, false), await interrupted(false, true),
            await interrupted(true, true), await interrupted(true, false)];
          wish.quality = 'original';
          return [...steps, await interrupted(true, true)];
        })"#,
    );
    assert_eq!(report, json!([1, 1, 2, 1, 1]));
}

#[test]
#[ignore = "needs a Chromium"]
fn a_late_reduced_https_image_cannot_replace_the_original_grid() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let report = tab.run(
        r#"import('/live/connection.js').then(async ({Connection}) => {
          const wish = {quality: 'auto'};
          const requests = [], states = [], widths = [];
          const live = new Connection({wish: () => wish,
            changed: state => states.push(state.version),
            draw: ([image]) => widths.push(image.bitmap.width)});
          live.remote = true;
          live.retry = Infinity; // HTTPS fallback
          live.receive = async url => {
            const step = Number(new URL(url, location).searchParams.get('quality')) || 1;
            requests.push(step);
            const canvas = document.createElement('canvas');
            canvas.width = canvas.height = 8 / step;
            const png = await new Promise(done => canvas.toBlob(done));
            const name = 'camera1', number = requests.length;
            const state = {generation: '1', version: number, cameras: [{name, width: 8, height: 8}]};
            const region = {x: 0, y: 0, width: 8, height: 8};
            const header = new TextEncoder().encode(JSON.stringify({
              session: 'a-b', generation: '1', waited_ms: 0, number, display_version: 1,
              state, parts: [png.size], cameras: [{name, step, image: 0, age_ms: 0, region}]
            }));
            const prefix = new Uint8Array(4);
            new DataView(prefix.buffer).setUint32(0, header.length);
            return new Blob([prefix, header, png]).arrayBuffer();
          };
          const poll = async () => {
            const answer = await live.ask();
            live.take(answer.header.state, answer.made);
            await live.show(answer);
          };
          await poll();
          live.quality.factor = 2;
          const pending = poll();
          wish.quality = 'original';
          await pending;
          await poll();
          wish.quality = 'auto';
          await poll();
          return [requests, states, widths, live.imageProblem];
        })"#,
    );
    assert_eq!(report, json!([[1, 2, 1, 4], [1, 2, 3, 4], [8, 8, 2], null]));
}

#[test]
#[ignore = "needs a Chromium"]
fn an_oversized_remote_grid_polls_until_a_group_of_that_grid_fits() {
    let recorder = Recorder::start(&SMALL, PixelFormat::Mono8, "port = 0", still);
    let mut tab = start(&recorder, "");
    let report = tab.run(
        r#"import('/live/connection.js').then(async ({Connection}) => {
          const wish = {independent: 1, quality: 'auto'};
          const live = new Connection({wish: () => wish, changed() {}});
          live.remote = true;
          let now = 0, number = 0;
          performance.now = () => now;
          const packet = size => {
            const header = {parts: size ? [size] : [], session: 'a-b', generation: '2',
              number: size ? ++number : null, waited_ms: 0};
            if (!live.session) header.state = {generation: '2', version: 1, target_rate_hz: 30, frame_rate_hz: 60};
            const data = new TextEncoder().encode(JSON.stringify(header));
            const wire = new Uint8Array(4 + data.length + size);
            new DataView(wire.buffer).setUint32(0, data.length);
            wire.set(data, 4);
            return wire.buffer;
          };
          const sockets = [], queries = [];
          window.WebSocket = class {
            closed = false;
            sent = [];
            constructor() { sockets.push(this); queueMicrotask(() => this.onopen()); }
            send(value) {
              this.sent.push(value);
              queueMicrotask(() => this.onmessage({data: packet(1)}));
            }
            close() { this.closed = true; }
          };
          let bytes = 4 * 2 ** 20;
          live.receive = async url => {
            const fields = new URL(url, location).searchParams;
            queries.push([fields.get('quality'), fields.get('histogram')]);
            return packet(bytes);
          };
          const first = await live.ask();
          live.take(first.header.state, first.made);
          now += 20000;
          bytes = 0;
          await live.ask(); // status only
          wish.histogram = 'camera1';
          bytes = 1;
          await live.ask(); // small inspection view
          delete wish.histogram;
          await live.ask(); // the first small group in the original grid
          const before = sockets.length;
          await live.ask(); // Auto can now stream
          wish.quality = 'original';
          await live.ask(); // new view, old stream closed
          now += 1000;
          await live.ask();
          await live.ask();
          wish.histogram = 'camera1';
          const inspection = live.ask(); // leave the Original stream for inspection
          // Close Display in Auto while that histogram is on the way.
          delete wish.histogram;
          wish.quality = 'auto';
          await inspection;
          now += 1000;
          await live.ask();
          return [before, queries, sockets.map(s => [s.closed,
            new URLSearchParams(s.sent[0]).get('quality'), s.sent.slice(1)])];
        })"#,
    );
    assert_eq!(
        report,
        json!([
            0,
            [
                ["1", null],
                ["4", null],
                [null, "camera1"],
                ["4", null],
                [null, null],
                [null, "camera1"]
            ],
            [[true, "4", []], [true, null, ["1"]], [false, "4", []]]
        ])
    );
}
