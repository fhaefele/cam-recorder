//! Settings in the Live page, with controllable replies and simulated pixels.

use crate::{
    browser::{still, wait_for_images},
    chromium::Chromium,
    recorder::Recorder,
};
use cam_recorder_model::PixelFormat;
use serde_json::json;

fn page(setup: &str) -> (Recorder, Chromium) {
    let cameras = [(1, 120, 80, 90), (2, 120, 80, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", still);
    let mut tab = Chromium::start();
    tab.prepare(&format!("{}\n{setup}", include_str!("settings.js")));
    tab.open(&format!("{}#settings", recorder.preview.url()));
    wait_for_images(&mut tab);
    (recorder, tab)
}

#[test]
#[ignore = "needs a Chromium"]
fn an_early_page_can_use_settings_after_the_controller_starts() {
    let (_recorder, mut tab) = page("window.starting = true;");
    tab.wait_for("window.probed === true");
    assert_eq!(tab.run("sent.length"), 0);
    tab.run("window.starting = false");
    tab.wait_for("!byId('settings').hidden && !byId('settings-content').hidden");
    click(&mut tab, "claim");
    tab.wait_for("byId('controller').textContent.includes('This tab')");
    assert_eq!(tab.run("sent.length"), 1);
}

fn open() -> (Recorder, Chromium) {
    let (recorder, mut tab) = page("");
    tab.wait_for("!byId('settings').hidden && !byId('settings-content').hidden");
    assert_eq!(tab.run("sent.length"), 0, "opening is read-only");
    click(&mut tab, "claim");
    click(&mut tab, "unlock");
    tab.wait_for("!field('camera1.gain_db').disabled");
    (recorder, tab)
}

fn click(tab: &mut Chromium, id: &str) {
    tab.wait_for(&format!("!byId('{id}').hidden && !byId('{id}').disabled"));
    tab.run(&format!("byId('{id}').click()"));
}

#[test]
#[ignore = "needs a Chromium"]
fn a_lost_answer_repeats_the_same_draft_and_lock_waits_for_history() {
    let (_recorder, mut tab) = open();
    tab.run("dropAnswer = true; edit('camera1.exposure_time_us', '4000.4999999999995')");
    click(&mut tab, "stage-edits");
    click(&mut tab, "retry");
    tab.wait_for("!byId('apply').disabled");
    assert_eq!(tab.run("sent[2]"), tab.run("sent[3]"));
    assert_eq!(tab.run("sent[2].version.number"), "9007199254740995");
    assert_eq!(tab.run("sent[2].lease.number"), "18446744073709551614");
    assert_eq!(
        tab.run("sent[2].request.stage.cameras.camera1.exposure_time_us"),
        json!(4000.4999999999995_f64)
    );
    assert_eq!(
        tab.run("byId('lock').disabled && byId('save').disabled"),
        true
    );
    click(&mut tab, "apply");
    click(&mut tab, "lock");
    tab.wait_for("byId('phase').textContent.startsWith('Locking')");
    assert_eq!(tab.run("byId('operation').textContent"), "");
    tab.run("fixture.phase = 'Locked'; advance()");
    tab.wait_for("byId('phase').textContent === 'Locked'");
    tab.press("Escape");
    assert_eq!(tab.run("byId('settings').hidden"), true);
    assert_eq!(tab.run("sent.length"), 6);
}

#[test]
#[ignore = "needs a Chromium"]
fn stale_settings_and_takeover_cannot_submit_local_edits() {
    let (_recorder, mut tab) = open();
    tab.run("edit('camera1.gain_db', -1)");
    click(&mut tab, "stage-edits");
    tab.wait_for("byId('field-errors').textContent.includes('Gain must be positive')");
    tab.run("fixture.controller = 'another'; advance()");
    tab.wait_for("!byId('take-over').hidden");
    assert_eq!(tab.run("byId('stage-edits').disabled"), true);
    click(&mut tab, "take-over");
    tab.wait_for("byId('controller').textContent.includes('This tab')");
    assert_eq!(tab.run("byId('stage-edits').disabled"), true);
    click(&mut tab, "undo-edits");
    assert_eq!(tab.run("field('camera1.gain_db').value"), "1.5");
    tab.run("offline = true");
    tab.wait_for("byId('settings-link').textContent.includes('Disconnected')");
    assert_eq!(tab.run("byId('lock').disabled"), true);
    tab.run("offline = false");
    tab.wait_for("!byId('lock').disabled");
    tab.run("fixture.version.run = '1'.repeat(32)");
    tab.wait_for("byId('settings-link').textContent.includes('run changed')");
    assert_eq!(tab.run("byId('lock').disabled"), true);
    assert_eq!(tab.run("sent.length"), 4);
}

#[test]
#[ignore = "needs a Chromium"]
fn drawing_on_a_turned_sensor_stages_the_nearest_camera_steps() {
    let (_recorder, mut tab) = open();
    tab.resize(390, 800);
    tab.wait_for("byId('region').hasAttribute('data-editable')");
    assert_eq!(
        tab.run("byId('settings').scrollWidth <= byId('settings').clientWidth"),
        true
    );
    tab.run(
        "(() => {
            const canvas = byId('region');
            const box = canvas.getBoundingClientRect();
            canvas.setPointerCapture = () => {};
            const pointer = (kind, x, y) => canvas.dispatchEvent(new PointerEvent(kind, {
              isPrimary: true, pointerId: 7, button: 0,
              clientX: box.x + box.width * x, clientY: box.y + box.height * y,
            }));
            pointer('pointerdown', .125, .25);
            pointer('pointermove', .75, .75);
            pointer('pointerup', .75, .75);
        })()",
    );
    // On the 80 x 120 upright image [10,30,50,60] maps to [30,20,60,50]
    // before the camera's four-pixel steps are taken into account.
    assert_eq!(tab.run("sent.length"), 2);
    click(&mut tab, "stage-edits");
    tab.wait_for("sent.length === 3");
    assert_eq!(
        tab.run("sent[2].request.stage.cameras.camera1.roi"),
        json!([32, 20, 60, 52])
    );
    assert_eq!(
        tab.run("sent[2].request.stage.cameras.camera2.roi"),
        json!([0, 0, 120, 80])
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn an_old_read_cannot_replace_a_new_receipt_or_export_a_changed_revision() {
    let (_recorder, mut tab) = open();
    tab.run("delayRead = true");
    tab.wait_for("typeof window.resumeRead === 'function'");
    tab.run("edit('camera1.gain_db', 4)");
    click(&mut tab, "stage-edits");
    tab.wait_for("sent.length === 3 && !byId('settings').hidden");
    tab.run("delayRead = false; resumeRead()");
    tab.wait_for("!byId('apply').disabled");
    assert_eq!(tab.run("field('camera1.gain_db').value"), "4");
    tab.run("replaced = true");
    click(&mut tab, "export");
    tab.wait_for("byId('export-error').textContent.includes('changed during export')");
}

#[test]
#[ignore = "needs a Chromium"]
fn a_new_controller_cannot_hide_the_result_of_our_apply() {
    let (_recorder, mut tab) = open();
    tab.run("edit('camera1.gain_db', 4)");
    click(&mut tab, "stage-edits");
    tab.run("window.takeoverOnApply = true");
    click(&mut tab, "apply");
    tab.wait_for("byId('operation').textContent.includes('apply · failed · not verified')");
    assert_eq!(
        tab.run("byId('operation').textContent.includes('stage · complete')"),
        true
    );
    assert_eq!(tab.run("byId('lock').disabled"), true);
}

#[test]
#[ignore = "needs a Chromium"]
fn fit_waits_for_a_whole_image_before_showing_the_region_editor() {
    let (_recorder, mut tab) = open();
    tab.wait_for("!byId('region').hidden");
    tab.run(
        "const view = document.querySelector('.card[data-selected] .view');
        Object.assign(view.style, {flex: 'none', width: '32px', height: '32px'});
        const corner = () => {
            const canvas = view.querySelector('canvas');
            const ctx = canvas.getContext('2d');
            return ctx.getImageData(canvas.width - 8, canvas.height - 8, 8, 8).data;
        };
        const padded = () => corner().every((byte, i) => i % 4 === 3 || byte === 0);
        byId('native').click();
        view.scrollTo(0, 0)",
    );
    tab.wait_for(
        "padded() && byId('region').hidden && !view.closest('.card').hasAttribute('data-stale')",
    );
    // Hold the first request for a whole image and force an immediate editor
    // redraw, while the pixels of the crop are still fresh.
    tab.run(
        "const originalFetch = window.fetch;
        window.fetch = async (target, options) => {
            if (target.startsWith('/api/live?') && !target.includes('crop=')) {
                window.fetch = originalFetch;
                await new Promise(resolve => window.resumeFit = resolve);
            }
            return originalFetch(target, options);
        };
        byId('fit').click();
        edit('camera1.gain_db', 4)",
    );
    tab.wait_for("typeof window.resumeFit === 'function'");
    assert_eq!(
        tab.run("padded() && byId('region').hidden && !field('camera1.gain_db').disabled
            && !view.hasAttribute('data-native') && !view.closest('.card').hasAttribute('data-stale')"),
        true
    );
    tab.run("resumeFit()");
    tab.wait_for(
        "!padded() && !byId('region').hidden && byId('region').hasAttribute('data-editable')",
    );
}
