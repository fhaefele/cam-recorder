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
fn run_details_are_literal_and_copyable_without_claiming_control() {
    let (_recorder, mut tab) = page(
        "fixture.session_file = '/examples/<trial> & lights.toml';
         Object.defineProperty(navigator, 'clipboard', {value: {
           async writeText(text) { window.copied = text; }
         }});",
    );
    tab.wait_for("!byId('session-source').hidden && !byId('run-files').hidden");
    click(&mut tab, "show-run");
    assert_eq!(tab.run("byId('filename-template').childElementCount"), 0);
    assert_eq!(
        tab.run("byId('filename-template').textContent"),
        "cam-<timestamp>-<recording:06>"
    );
    assert_eq!(tab.run("byId('writer-workers').textContent"), "1");
    assert_eq!(tab.run("byId('session-file').childElementCount"), 0);
    tab.run("byId('copy-session').focus()");
    tab.press(" ");
    tab.wait_for("window.copied === '/examples/<trial> & lights.toml'");
    click(&mut tab, "copy-directory");
    tab.wait_for("window.copied === '/runs/run-7'");
    tab.run("navigator.clipboard.writeText = async () => { throw Error('unavailable'); }; 0");
    click(&mut tab, "copy-session");
    tab.wait_for("byId('copy-result').textContent.includes('Clipboard unavailable')");
    assert_eq!(
        tab.run("getSelection().toString()"),
        "/examples/<trial> & lights.toml"
    );
    assert_eq!(tab.run("sent.length"), 0);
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
fn pausing_images_does_not_lock_settings_or_prevent_handover() {
    let (_recorder, mut tab) = open();
    tab.wait_for("!byId('edit-region').disabled");
    click(&mut tab, "pause-images");
    assert_eq!(
        tab.run("byId('region').hidden && byId('edit-region').disabled && !byId('lock').disabled"),
        true
    );
    click(&mut tab, "release");
    tab.wait_for("fixture.controller === null && !byId('claim').hidden");
    assert_eq!(tab.run("fixture.phase"), "Unlocked");
    assert_eq!(
        tab.run("sent.map(order => order.request)"),
        json!(["claim", "unlock", "release"])
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn timing_guidance_separates_local_draft_and_applied_frames() {
    let (_recorder, mut tab) = open();
    assert_eq!(
        tab.run("byId('hardware.frame_rate_hz-range').textContent"),
        "Board 1–500"
    );
    assert_eq!(
        tab.run(
            "field('camera1.exposure_time_us').getAttribute('aria-describedby')
            .split(' ').map(id => byId(id).textContent)[0]"
        ),
        "Camera 10–10000 · step 1"
    );
    assert_eq!(
        tab.run("byId('recording.post_trigger_frames-help').textContent.includes('including the Trigger Frame')"),
        true
    );
    let applied = "Last applied · 25 ms before · 25 ms from trigger";
    assert_eq!(tab.run("byId('applied-window').textContent"), applied);
    for (field, invalid) in [
        ("hardware.frame_rate_hz", ""),
        ("hardware.frame_rate_hz", "0"),
        ("recording.post_trigger_frames", "0"),
        ("recording.pre_trigger_frames", "2.5"),
        ("recording.pre_trigger_frames", "99996"),
    ] {
        tab.run(&format!("edit('{field}', '{invalid}')"));
        assert_eq!(
            tab.run("byId('draft-window').textContent.startsWith('Local · Check')"),
            true
        );
        click(&mut tab, "undo-edits");
        assert_eq!(tab.run("field('hardware.frame_rate_hz').value"), "200");
    }
    tab.run(
        "edit('recording.pre_trigger_frames', 0);
         edit('recording.post_trigger_frames', 125);
         edit('hardware.frame_rate_hz', 100)",
    );
    assert_eq!(
        tab.run("byId('draft-window').textContent"),
        "Local · 0 ms before · 1.25 s from trigger"
    );
    assert_eq!(tab.run("sent.length"), 2);
    click(&mut tab, "stage-edits");
    tab.wait_for(
        "byId('draft-window').textContent === 'Draft · 0 ms before · 1.25 s from trigger'",
    );
    assert_eq!(tab.run("byId('applied-window').textContent"), applied);
    click(&mut tab, "apply");
    tab.wait_for(
        "byId('applied-window').textContent === 'Last applied · 0 ms before · 1.25 s from trigger'",
    );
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
    tab.run("fixture.session_file = '/examples/original.toml'; advance()");
    tab.wait_for("byId('session-file').textContent === '/examples/original.toml'");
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
    tab.run(
        "window.delayRead = true;
         fixture.session_file = '/other/session.toml';
         fixture.version.run = '1'.repeat(32)",
    );
    tab.wait_for("typeof window.resumeRead === 'function'");
    tab.run("delayRead = false; resumeRead()");
    tab.wait_for("byId('settings-link').textContent.includes('run changed')");
    assert_eq!(tab.run("byId('session-source').hidden"), false);
    assert_eq!(
        tab.run("byId('session-file').textContent"),
        "/examples/original.toml"
    );
    assert_eq!(tab.run("byId('lock').disabled"), true);
    assert_eq!(tab.run("sent.length"), 4);
}

#[test]
#[ignore = "needs a Chromium"]
fn takeover_cancels_the_pending_focus_box_and_queued_arrow_key() {
    use crate::{
        recorder::PATIENCE,
        simulation::{Cameras, settings},
    };
    use cam_recorder_preview::{Preview, Services};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    let config = settings(
        &[(1, 120, 80, 90), (2, 120, 80, 0)],
        PixelFormat::Mono8,
        200,
        "port = 0",
    );
    let image = Cameras::new(&config, 1).group(|_, _, _| 51).unwrap();
    let transferred = Arc::new(AtomicBool::new(false));
    let peer = transferred.clone();
    let services = Services::default().presentation(move |client, _, lease, _| {
        if peer.load(Ordering::Acquire) {
            client == "peer" && lease == Some("8")
        } else {
            client != "peer" && lease.is_some()
        }
    });
    let mut started = Preview::start_with(&config, "/run".as_ref(), services)
        .ok()
        .unwrap();
    let mut tab = Chromium::start();
    tab.prepare(include_str!("settings.js"));
    tab.open(&format!("{}?layout=large#settings", started.preview.url()));
    tab.wait_for("byId('settings-content') && !byId('settings-content').hidden");
    click(&mut tab, "claim");
    tab.wait_for("byId('controller').textContent.includes('This tab')");
    click(&mut tab, "show-focus");
    let start = Instant::now();
    while tab.run("!document.querySelector('.card[data-selected] canvas').hidden") != true {
        assert!(start.elapsed() < PATIENCE);
        started.feed.offer(&image);
        std::thread::sleep(Duration::from_millis(5));
    }

    // Hold the original POST before it reaches Live. Changing the box
    // should redraw it immediately, but the edit must wait for that reply.
    tab.run(
        "const send = window.fetch;
         window.attempts = 0;
         window.fetch = async (target, options) => {
           if (!String(target).startsWith('/api/focus?') || ++attempts > 1) return send(target, options);
           const query = new URL(target, location.href).searchParams;
           window.fromOwner = query.get('client') === fixture.controller && query.has('lease');
           await new Promise(resolve => window.resumeFocus = resolve);
           const response = await send(target, options);
           window.focusStatus = response.status;
           return response;
         }; 0",
    );
    click(&mut tab, "focus-enabled");
    tab.wait_for(
        "typeof window.resumeFocus === 'function' && !!document.querySelector('.focus-box')",
    );
    assert_eq!(tab.run("fromOwner"), true);
    let before = tab.run("byId('focus-region').textContent");
    tab.run("document.querySelector('.focus-box').focus()");
    tab.press("ArrowRight");
    assert_ne!(tab.run("byId('focus-region').textContent"), before);
    assert_eq!(tab.run("attempts"), 1);

    transferred.store(true, Ordering::Release);
    tab.run("fixture.controller = 'peer'; advance(); 0");
    tab.wait_for("!byId('take-over').hidden && byId('focus-enabled').disabled");
    assert_eq!(
        tab.run("byId('focus-enabled').checked || !!document.querySelector('.focus-box')"),
        false
    );
    tab.run("resumeFocus()");
    tab.wait_for("window.focusStatus === 422");

    // The new controller can still select a region at the original revision.
    assert_eq!(
        tab.run(
            "send('/api/state').then(r => r.json()).then(({session, generation}) => {
               const fields = new URLSearchParams({session, generation, client:'peer',
                 run:fixture.version.run, lease:'8', revision:'0', camera:'camera1',
                 enabled:true, region:'3,5,18,16'});
               return send('/api/focus?' + fields, {method:'POST'}).then(r => r.ok);
             })",
        ),
        true
    );
    tab.wait_for("byId('focus-region').textContent === '18 × 16 at (3, 5)'");
    assert_eq!(tab.run("document.querySelector('.focus-box').inert"), true);
    assert_eq!(tab.run("byId('focus-problem').textContent"), "");
    assert_eq!(tab.run("attempts"), 1);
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
        "pointer('pointerdown', .125, .25);
         pointer('pointermove', .75, .75);
         pointer('pointerup', .75, .75)",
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
fn full_sensor_edit_waits_for_matching_images_and_cancels_a_drag_on_takeover() {
    use crate::{
        recorder::PATIENCE,
        simulation::{Cameras, settings},
    };
    use cam_recorder_preview::{Generation, Preview};
    use std::time::{Duration, Instant};

    let configuration = |width, height| {
        settings(
            &[(1, width, height, 90), (2, 120, 80, 0)],
            PixelFormat::Mono8,
            200,
            "port = 0",
        )
    };
    let first = configuration(120, 80);
    let full = configuration(160, 120);
    let crop = Cameras::new(&first, 1).group(|_, _, _| 51).unwrap();
    let sensor = Cameras::new(&full, 1).group(|_, _, _| 193).unwrap();
    let mut started = Preview::start(&first, "/run".as_ref()).ok().unwrap();
    let mut tab = Chromium::start();
    tab.prepare(include_str!("settings.js"));
    tab.open(&format!("{}#settings", started.preview.url()));
    tab.wait_for("byId('settings-content') && !byId('settings-content').hidden");
    tab.run(
        "fixture.limits.cameras.camera1.width.highest = 160;
             fixture.limits.cameras.camera1.height.highest = 120; advance(); 0",
    );
    let mut offer =
        |tab: &mut Chromium, generation, images: &cam_recorder_images::ImageLease, condition| {
            let start = Instant::now();
            while tab.run(condition) != true {
                assert!(start.elapsed() < PATIENCE, "{condition}");
                started.feed.offer_for(generation, images, Instant::now());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
    offer(
        &mut tab,
        Generation::INITIAL,
        &crop,
        "byId('region-hint').textContent.includes('160 × 120')",
    );
    click(&mut tab, "claim");
    click(&mut tab, "unlock");
    offer(
        &mut tab,
        Generation::INITIAL,
        &crop,
        "!byId('edit-region').disabled",
    );
    click(&mut tab, "edit-region");
    tab.wait_for("byId('phase').textContent.startsWith('Changing preview')");
    assert_eq!(tab.run("sent[2].request"), json!({"edit-region":"camera1"}));
    tab.run("finishRegion()");
    tab.wait_for("byId('verification').textContent.includes('Previewing camera1')");
    // Settings can confirm the preview while Live still has the old crop.
    assert_eq!(
        tab.run("byId('region').hidden && byId('lock').disabled"),
        true
    );
    let generation = started.preview.replace(&full);
    let editable = "byId('region').hasAttribute('data-editable')";
    offer(&mut tab, generation, &sensor, editable);
    assert_eq!(
        tab.run("byId('region').getContext('2d').getImageData(8,8,1,1).data[0]"),
        193
    );
    tab.run(
        "window.choose = name => {
            byId('settings-camera').value = name;
            byId('settings-camera').dispatchEvent(new Event('change'));
         };
         choose('camera2')",
    );
    assert_eq!(
        tab.run("byId('region').hidden && !byId('end-region-edit').disabled"),
        true
    );
    tab.run("choose('camera1')");
    offer(&mut tab, generation, &sensor, editable);
    // Cross the freshness limit between pointer events, before the next
    // periodic update has had a chance to mark the displayed image stale.
    tab.run(
        "pointer('pointerdown', .125, .25);
         const beforeExpiry = performance.now();
         performance.now = () => beforeExpiry + 1001;
         try { pointer('pointerup', .75, .75); } finally { delete performance.now; }",
    );
    assert_eq!(tab.run("field('camera1.roi.width').value"), "120");
    offer(&mut tab, generation, &sensor, editable);
    tab.run("pointer('pointerdown', .125, .25); fixture.controller = 'other'; advance(); 0");
    tab.wait_for("!byId('take-over').hidden");
    tab.run("pointer('pointerup', .75, .75)");
    assert_eq!(
        tab.run("byId('region').hidden && byId('end-region-edit').disabled"),
        true
    );
    assert_eq!(tab.run("field('camera1.roi.width').value"), "120");
    click(&mut tab, "take-over");
    offer(&mut tab, generation, &sensor, editable);
    tab.run("pointer('pointerdown', .125, .25); pointer('pointerup', .75, .75)");
    assert_eq!(tab.run("byId('end-region-edit').disabled"), true);
    click(&mut tab, "stage-edits");
    tab.wait_for("!byId('end-region-edit').disabled");
    assert_eq!(
        tab.run("fixture.draft.cameras.camera1.roi"),
        json!([40, 32, 80, 76])
    );
    assert_eq!(
        tab.run("byId('apply').disabled && byId('lock').disabled"),
        true
    );
    click(&mut tab, "end-region-edit");
    tab.wait_for("byId('phase').textContent.startsWith('Changing preview')");
    assert_eq!(tab.run("sent.at(-1).request"), "end-region-edit");
    tab.run("finishRegion()");
    tab.wait_for("byId('verification').textContent.includes('Verified')");
    assert_eq!(tab.run("byId('region').hidden"), true);
    let generation = started.preview.replace(&first);
    offer(&mut tab, generation, &crop, editable);
    assert_eq!(tab.run("field('camera1.roi.width').value"), "80");
    assert_eq!(
        tab.run("!byId('apply').disabled && byId('lock').disabled"),
        true
    );
    assert_eq!(tab.run("sent.length"), 6);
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

#[test]
#[ignore = "needs a Chromium"]
fn readout_handles_and_keys_edit_only_the_local_turned_region() {
    let (_recorder, mut tab) = open();
    tab.wait_for("byId('region').hasAttribute('data-editable')");
    tab.run(
        "window.roi = () => ['x','y','width','height'].map(k => Number(field('camera1.roi.' + k).value));
         window.key = (key, shiftKey = false) => byId('region').dispatchEvent(
             new KeyboardEvent('keydown', {key, shiftKey, bubbles: true, cancelable: true}));
         pointer('pointerdown', .2, .2); pointer('pointerup', .7, .6)",
    );
    assert_eq!(tab.run("roi()"), json!([24, 24, 48, 40]));
    // Right and down on screen mean up and right on the 90° sensor.
    tab.run("pointer('pointerdown', .45, .4); pointer('pointerup', .55, .5)");
    assert_eq!(tab.run("roi()"), json!([36, 16, 48, 40]));
    // The top left handle moves the left and bottom sensor edges.
    tab.run("pointer('pointerdown', .3, .3); pointer('pointerup', .4, .4)");
    assert_eq!(tab.run("roi()"), json!([48, 16, 36, 32]));
    tab.run("key('ArrowRight'); key('ArrowDown', true)");
    assert_eq!(tab.run("roi()"), json!([48, 12, 40, 32]));
    click(&mut tab, "cancel-region");
    assert_eq!(tab.run("roi()"), json!([0, 0, 120, 80]));
    assert_eq!(tab.run("byId('stage-edits').disabled"), true);
    tab.run("key('ArrowUp', true)");
    click(&mut tab, "stage-edits");
    tab.wait_for("!byId('apply').disabled");
    tab.run("edit('camera2.gain_db', '2')");
    click(&mut tab, "applied-region");
    assert_eq!(tab.run("roi()"), json!([0, 0, 120, 80]));
    assert_eq!(
        tab.run("fixture.draft.cameras.camera1.roi"),
        json!([0, 0, 116, 80])
    );
    click(&mut tab, "cancel-region");
    assert_eq!(tab.run("roi()"), json!([0, 0, 116, 80]));
    assert_eq!(tab.run("field('camera2.gain_db').value"), "2");
    assert_eq!(tab.run("byId('stage-edits').disabled"), false);
    assert_eq!(tab.run("sent.length"), 3);
}

#[test]
#[ignore = "needs a Chromium"]
fn expanded_readout_zoom_and_pan_do_not_change_live_or_bypass_control() {
    let (_recorder, mut tab) = open();
    tab.wait_for("byId('region').hasAttribute('data-editable')");
    click(&mut tab, "expand-region");
    tab.wait_for("byId('region-dialog').open");
    click(&mut tab, "region-in");
    tab.run(
        "window.pan = (kind, x) => {
            const c = byId('region'), r = c.getBoundingClientRect();
            c.setPointerCapture = () => {};
            c.dispatchEvent(new PointerEvent(kind, {isPrimary:true, pointerId:7, button:1,
                clientX:r.x + r.width * x, clientY:r.y + r.height / 2}));
         };
         pan('pointerdown', .7); pan('pointermove', .1); pan('pointerup', .1);
         pointer('pointerdown', .25, .25); pointer('pointerup', .75, .75)",
    );
    // The right edge of the zoomed view is at the top of the sensor.
    assert_eq!(tab.run("field('camera1.roi.y').value"), "12");
    click(&mut tab, "cancel-region");
    click(&mut tab, "region-fit");
    tab.press("Escape");
    assert_eq!(
        tab.run("byId('region-dialog').open || byId('settings').hidden"),
        false
    );
    tab.run("pointer('pointerdown', .25, .25); fixture.controller = 'other'; advance(); 0");
    tab.wait_for("!byId('take-over').hidden");
    tab.run(
        "pointer('pointerup', .75, .75);
         byId('region').dispatchEvent(new KeyboardEvent('keydown', {key:'ArrowUp', shiftKey:true}))",
    );
    assert_eq!(tab.run("field('camera1.roi.width').value"), "120");
    assert_eq!(tab.run("sent.length"), 2);
}

#[test]
#[ignore = "needs a Chromium"]
fn readout_zoom_stays_in_the_dialog_and_small_handles_use_the_nearest_corner() {
    let (_recorder, mut tab) = open();
    tab.wait_for("byId('region').hasAttribute('data-editable')");
    click(&mut tab, "expand-region");
    click(&mut tab, "region-pixels");
    tab.run(
        "window.zoomKey = key => document.activeElement.dispatchEvent(
             new KeyboardEvent('keydown', {key, bubbles: true, cancelable: true}));
         byId('region-fit').focus();
         zoomKey('+')",
    );
    assert_eq!(tab.run("byId('region').clientWidth"), 160);
    tab.run("zoomKey('-')");
    assert_eq!(tab.run("byId('region').clientWidth"), 80);
    assert_eq!(
        tab.run("byId('region-dialog').open && byId('fit').ariaPressed === 'true'"),
        true
    );
    // All four handles of a 4 × 4 region overlap at this scale. Pull the
    // bottom left handle of the turned view to extend both sensor axes.
    tab.run(
        "pointer('pointerdown', .5, .2); pointer('pointerup', .55, 28/120);
         pointer('pointerdown', .5, 28/120); pointer('pointerup', .45, 32/120)",
    );
    assert_eq!(
        tab.run("['x','y','width','height'].map(k => Number(field('camera1.roi.' + k).value))"),
        json!([24, 36, 8, 8])
    );
    assert_eq!(tab.run("sent.length"), 2);
}

#[test]
#[ignore = "needs a Chromium"]
fn readout_keys_stay_local_when_a_focused_button_becomes_disabled() {
    let (_recorder, mut tab) = open();
    tab.wait_for("byId('region').hasAttribute('data-editable')");
    click(&mut tab, "region-pixels");
    click(&mut tab, "region-in");
    // The Chromium helper sends a character for Space. Use native button
    // activation so the browser also handles focus when the button disables.
    tab.run("byId('region-out').focus()");
    assert_eq!(tab.run("document.activeElement.id"), "region-out");
    tab.press(" ");
    assert_eq!(tab.run("byId('region-out').disabled"), true);
    assert_eq!(tab.run("document.activeElement.id"), "region");
    tab.run(
        "document.activeElement.dispatchEvent(new KeyboardEvent('keydown',
            {key: '+', bubbles: true, cancelable: true}))",
    );
    assert_eq!(tab.run("byId('region').clientWidth"), 160);
    assert_eq!(tab.run("byId('fit').ariaPressed"), "true");

    click(&mut tab, "expand-region");
    tab.press_with("ArrowRight", true);
    tab.wait_for("!byId('cancel-region').disabled");
    tab.run("byId('cancel-region').focus()");
    assert_eq!(tab.run("document.activeElement.id"), "cancel-region");
    tab.press(" ");
    assert_eq!(tab.run("byId('cancel-region').disabled"), true);
    tab.wait_for("document.activeElement === document.body");
    tab.press("Escape");
    assert_eq!(
        tab.run("byId('region-dialog').open || byId('settings').hidden"),
        false
    );
    assert_eq!(tab.run("sent.length"), 2);
}
